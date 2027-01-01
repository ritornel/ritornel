//! Whose request starts next, and when. Every request of the client goes
//! through one [`Gate`], which keeps to the limits the client declares
//! and leaves a service alone that refuses one.

use std::collections::BTreeMap;
use std::hash::{BuildHasher, RandomState};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use crate::Priority;

/// Server policy for a quota bucket. Called outside the scheduler lock.
pub trait Control: std::fmt::Debug + Send + Sync {
    /// Check the current grant, pause and hub circuit before every send.
    fn check(&self) -> Result<(), crate::Error>;
    /// Persist a provider deadline independently of the hub circuit.
    fn wait(&self, search: bool, until: Instant) -> crate::BoxFuture<'static, ()>;
    /// Count one completed provider operation after decoding the reply.
    fn outcome(&self, error: Option<&crate::Error>) -> crate::BoxFuture<'static, ()>;
}

/// One allowance, which several clients may share.
#[derive(Debug)]
pub struct Gate {
    control: std::sync::OnceLock<std::sync::Arc<dyn Control>>,
    /// The service's name, for the log.
    name: &'static str,
    /// The least time between the starts of two requests.
    pace: Duration,
    /// The most requests under way at once.
    concurrency: usize,
    /// How long to rest after each refusal in a row.
    backoff: &'static [Duration],
    /// The most that chance adds to a rest, so that those who were told to
    /// wait equally long do not all come back at once.
    jitter: Duration,
    /// Every waiting lookup watches this, and looks again when it changes.
    schedule: watch::Sender<Schedule>,
}

#[derive(Debug)]
struct Waiting {
    zone: Zone,
    passed: u64,
}

/// A request that is under way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Active {
    /// Who waits for it.
    pub priority: Priority,
    /// When it was sent.
    pub since: Instant,
}

/// Priority and recency belong to the original request across retries and pages.
type Ticket = (Priority, u64);

/// A search shares the service's pace and global limits, but can exhaust
/// its own allowance while other requests are still welcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Zone {
    Global,
    Search,
}

#[derive(Debug)]
struct Cooldown {
    until: Instant,
    refusals: usize,
}

impl Cooldown {
    fn new() -> Self {
        Self {
            until: Instant::now(),
            refusals: 0,
        }
    }
}

#[derive(Debug)]
struct Schedule {
    /// The first lookup whose zone is ready has the next turn.
    waiting: BTreeMap<Ticket, Waiting>,
    /// How many tickets were given out.
    tickets: u64,
    /// The requests under way, by when each began to wait.
    running: BTreeMap<u64, Active>,
    /// Includes the pace shared by every request.
    global: Cooldown,
    search: Cooldown,
}

impl Schedule {
    fn next_start(&self, zone: Zone) -> Instant {
        match zone {
            Zone::Global => self.global.until,
            Zone::Search => self.global.until.max(self.search.until),
        }
    }

    fn first(&self, now: Instant) -> Option<Ticket> {
        use std::cmp::Reverse;

        #[derive(PartialEq, Eq, PartialOrd, Ord)]
        enum Order {
            Overdue(Reverse<u64>, u64),
            Normal(Priority, Reverse<u64>),
        }

        self.waiting
            .iter()
            .filter(|(_, w)| w.zone == Zone::Global || now >= self.search.until)
            .min_by_key(|&(&(priority, id), w)| {
                if w.passed >= 8 {
                    Order::Overdue(Reverse(w.passed), id)
                } else {
                    Order::Normal(priority, Reverse(id))
                }
            })
            .map(|(&ticket, _)| ticket)
    }
}

impl Gate {
    /// A bad retry date must not disable a provider indefinitely.
    pub const MAX_WAIT: Duration = Duration::from_secs(24 * 60 * 60);

    /// Bind the shared bucket once, before publishing any of its clients.
    pub fn bind(&self, control: std::sync::Arc<dyn Control>, global: Instant, search: Instant) {
        if self.control.set(control).is_ok() {
            self.schedule.send_modify(|s| {
                s.global.until = s.global.until.max(global);
                s.search.until = s.search.until.max(search);
            });
        }
    }

    /// Whether a [`Control`] was bound to it.
    pub fn is_bound(&self) -> bool {
        self.control.get().is_some()
    }

    /// The requests that are under way, the one that was sent first before the others.
    /// There are never more than the service takes at once.
    pub fn active(&self) -> Vec<Active> {
        let running = &self.schedule.borrow().running;
        let mut active: Vec<_> = running.values().copied().collect();
        active.sort_by_key(|of| of.since);
        active
    }

    /// Until when no search is sent, though anything else may be.
    pub fn search_rests_until(&self) -> Option<Instant> {
        let until = self.schedule.borrow().search.until;
        (until > Instant::now()).then_some(until)
    }

    pub(crate) fn new(
        name: &'static str,
        pace: Duration,
        concurrency: usize,
        backoff: &'static [Duration],
        jitter: Duration,
    ) -> Self {
        Self {
            control: Default::default(),
            name,
            pace,
            concurrency,
            backoff,
            jitter,
            schedule: watch::Sender::new(Schedule {
                waiting: BTreeMap::new(),
                tickets: 0,
                running: BTreeMap::new(),
                global: Cooldown::new(),
                search: Cooldown::new(),
            }),
        }
    }

    /// How long it is until a request may start.
    pub(super) fn rests(&self, zone: Zone) -> Duration {
        let next_start = self.schedule.borrow().next_start(zone);
        next_start.saturating_duration_since(Instant::now())
    }

    /// Starts no request in this zone until the service has had the
    /// rest that it advises, or without advice the one after this many
    /// refusals in a row. A longer one that it has already stays.
    fn rest(&self, cooldown: &mut Cooldown, advice: Option<Duration>, refusals: usize) {
        let step = self.backoff.get(refusals).or(self.backoff.last());
        let wait = advice.or(step.copied()).unwrap_or_default();
        let chance = RandomState::new().hash_one(()) as f64 / u64::MAX as f64;
        let wait = wait.saturating_add(self.jitter.mul_f64(chance));
        let until = Instant::now() + wait.min(Self::MAX_WAIT);
        cooldown.until = cooldown.until.max(until);
    }

    /// Allocate a recency stamp. Only a send that is ready to run joins the queue.
    pub(super) fn join(&self, priority: Priority, zone: Zone) -> Place<'_> {
        let mut ticket = (priority, 0);
        self.schedule.send_modify(|schedule| {
            schedule.tickets += 1;
            ticket.1 = schedule.tickets;
        });
        Place {
            gate: self,
            ticket,
            zone,
        }
    }
}

/// The priority and recency shared by a lookup's sends.
#[derive(Debug)]
pub(crate) struct Place<'a> {
    gate: &'a Gate,
    ticket: Ticket,
    pub(super) zone: Zone,
}

impl<'a> Place<'a> {
    pub(crate) fn priority(&self) -> Priority {
        self.ticket.0
    }

    /// Waits for this lookup's next turn. The request it is for is under
    /// way until the turn is dropped. `None` as soon as it is clear that this
    /// one cannot start by `latest`, and at `latest` whatever it waits for. Errs
    /// when the hub admits nothing.
    pub(crate) async fn turn(
        &mut self,
        latest: Option<Instant>,
    ) -> Result<Option<Turn<'_, 'a>>, crate::Error> {
        let Gate {
            pace,
            concurrency,
            schedule,
            ..
        } = self.gate;
        let _queued = Queued(schedule, self.ticket);
        schedule.send_modify(|s| {
            s.waiting.insert(
                self.ticket,
                Waiting {
                    zone: self.zone,
                    passed: 0,
                },
            );
        });
        // Queue the next page before releasing the previous turn. Otherwise
        // a lower-priority caller can overtake us between the two.
        let _ = LAST.try_with(|last| last.borrow_mut().permit.take());
        let mut changes = schedule.subscribe();
        loop {
            // When to look again if nothing changes: once this lookup may
            // start, if only time is in its way, or else at `latest`.
            self.gate.check()?;
            let mut again = latest;
            let mut too_late = false;
            let started = schedule.send_if_modified(|schedule| {
                let now = Instant::now();
                let next = schedule.next_start(self.zone);
                let blocked = schedule.running.len() >= *concurrency
                    || schedule.first(now) != Some(self.ticket);
                too_late = latest
                    .is_some_and(|latest| now.max(next) > latest || (blocked && now == latest));
                // A hub worker must be free to serve other providers. Return
                // long cooldowns to its planner instead of sleeping here.
                too_late |= latest.is_none()
                    && self.gate.control.get().is_some()
                    && next > now + super::LISTENER_WAITS;
                if too_late {
                    return false;
                }
                if now < next {
                    again = Some(next);
                    return false;
                }
                if blocked {
                    return false;
                }
                schedule.waiting.remove(&self.ticket);
                for w in schedule.waiting.values_mut() {
                    if w.zone == Zone::Global || now >= schedule.search.until {
                        w.passed += 1;
                    }
                }
                let (priority, id) = self.ticket;
                let since = now;
                schedule.running.insert(id, Active { priority, since });
                schedule.global.until = now + *pace;
                true
            });
            if started {
                return Ok(Some(Turn { place: self }));
            }
            if too_late {
                return Ok(None);
            }
            // The sender is in the gate, so it outlives every wait on it.
            if let Some(at) = again {
                let _ = tokio::time::timeout_at(at, changes.changed()).await;
            } else {
                let _ = changes.changed().await;
            }
        }
    }
}

struct Queued<'a>(&'a watch::Sender<Schedule>, Ticket);

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        self.0
            .send_if_modified(|s| s.waiting.remove(&self.1).is_some());
    }
}

/// A turn to send one request.
#[derive(Debug)]
pub(crate) struct Turn<'p, 'a> {
    place: &'p mut Place<'a>,
}

impl Turn<'_, '_> {
    pub(super) fn zone(&self) -> Zone {
        self.place.zone
    }

    /// A refusal may be the first indication that this lookup is a search.
    /// Its retries must wait for the same zone.
    pub(super) async fn refused(&mut self, zone: Zone, advice: Option<Duration>) {
        if zone == Zone::Search {
            self.place.zone = zone;
        }
        self.rest(zone, advice, true).await;
    }

    /// The service takes no more requests in this zone for now.
    pub(super) async fn spent(&self, zone: Zone, advice: Option<Duration>) {
        self.rest(zone, advice, false).await;
    }

    async fn rest(&self, zone: Zone, advice: Option<Duration>, refused: bool) {
        let gate = self.place.gate;
        if let Some(wait) = advice.filter(|wait| *wait > Gate::MAX_WAIT) {
            let (service, seconds) = (gate.name, wait.as_secs());
            tracing::warn!(service, seconds, "provider wait limited to 24 hours");
        }
        let mut until = Instant::now();
        gate.schedule.send_modify(|schedule| {
            if zone == Zone::Search {
                for w in schedule.waiting.values_mut().filter(|w| w.zone == zone) {
                    w.passed = 0;
                }
            }
            let cooldown = match zone {
                Zone::Global => &mut schedule.global,
                Zone::Search => &mut schedule.search,
            };
            let step = if refused { cooldown.refusals } else { 0 };
            gate.rest(cooldown, advice, step);
            if refused {
                cooldown.refusals += 1;
            }
            until = cooldown.until;
        });
        if let Some(control) = gate.control.get() {
            control.wait(zone == Zone::Search, until).await;
        }
    }

    /// Only a successful search can end a streak of refused searches.
    pub(crate) fn answered(&self) {
        self.place.gate.schedule.send_modify(|schedule| {
            schedule.global.refusals = 0;
            if self.zone() == Zone::Search {
                schedule.search.refusals = 0;
            }
        });
    }
}

// An adapter may decode on a blocking thread, or use two clients for one
// operation. Hold its last send until the result is counted, never across
// another page. Dropping the operation also releases the permit.
tokio::task_local! {
    static LAST: std::cell::RefCell<Operation>;
}

#[derive(Default)]
struct Operation {
    permit: Option<Permit>,
    sent: Option<super::Wanted>,
}

/// What says nothing of the service, unlike a refusal that is on hold for its cooldown.
const UNSENT: Option<crate::Lasting> = Some(crate::Lasting::Held { sent: false });

/// One request under way, by its ticket.
struct Permit(watch::Sender<Schedule>, u64);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.send_modify(|s| {
            s.running.remove(&self.1);
        });
    }
}

impl Drop for Turn<'_, '_> {
    fn drop(&mut self) {
        let (_, id) = self.place.ticket;
        let permit = Permit(self.place.gate.schedule.clone(), id);
        let _ = LAST.try_with(|last| last.borrow_mut().permit.replace(permit));
    }
}

impl Gate {
    pub(super) fn check(&self) -> Result<(), crate::Error> {
        self.control.get().map_or(Ok(()), |control| control.check())
    }

    /// Notes that a request is sent. Says whether it is the first of its operation. A
    /// connection that fails ends one, so any before it counts as having reached the
    /// service. So does a request outside of one, of which nothing before it is known.
    pub(super) fn sending(&self, wanted: super::Wanted) -> bool {
        let is_first = LAST.try_with(|last| last.borrow_mut().sent.replace(wanted).is_none());
        is_first.unwrap_or(false)
    }

    pub(super) async fn operation<T>(
        &self,
        stopped: &watch::Sender<bool>,
        work: impl Future<Output = Result<T, crate::Error>>,
    ) -> Result<T, crate::Error> {
        LAST.scope(Default::default(), async {
            let result = work.await;
            if let Some(control) = self.control.get()
                && let Some(wanted) = LAST.with(|last| last.borrow().sent)
                && !*stopped.borrow()
                && !result.as_ref().is_err_and(|error| error.lasting == UNSENT)
            {
                let error = result
                    .as_ref()
                    .err()
                    .filter(|error| wanted != super::Wanted::Picture || !error.is_too_large());
                control.outcome(error).await;
            }
            result
        })
        .await
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "each test has a runtime")]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use std::sync::mpsc::SyncSender;

    use tokio::task::JoinHandle;

    use super::*;
    use crate::Priority::*;
    use crate::client::{Client, Lookup};
    use crate::fake::{Fake, until};
    use crate::{Description, Error};

    const MOSS: &str = "moss-arcade";
    const FERN: &str = "fern-depot";
    const GLASS: &str = "glass-orchard";
    const HOLLOW: &str = "hollow-pines";

    /// A lookup, which ends with the number of requests it sent.
    type Asking = JoinHandle<Result<usize, Error>>;

    const JSON: [(&str, &str); 1] = [("Content-Type", "application/json")];

    /// The body of a page with another after it.
    const MORE: &str = r#"{"more":true}"#;

    const fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    async fn ended(asking: Asking) -> Result<usize, Error> {
        until("ended a lookup", || asking.is_finished()).await;
        asking.await.unwrap()
    }

    /// Asks for a thing's first page, and for the next while there is one.
    async fn look_up(client: &Client, thing: &str, priority: Priority) -> Result<usize, Error> {
        let mut lookup = client.join(priority);
        let mut page = 1;
        loop {
            let reply = lookup.get(&path(thing, page), 1024).await?;
            if reply.body != MORE {
                return Ok(page);
            }
            page += 1;
        }
    }

    fn path(thing: &str, page: usize) -> String {
        format!("{thing}?page={page}")
    }

    const BACKOFF: &[Duration] = &[secs(2), secs(4), secs(8), secs(16), secs(30)];

    /// A client of a service that takes a request a second, a fake to ask,
    /// and the time it began.
    struct Service {
        fake: Fake,
        client: Arc<Client>,
        began: Instant,
    }

    impl Service {
        fn start() -> Self {
            let fake = Fake::start("/", |path| vec![path.to_owned()]);
            let description = Description {
                key: "tin-weather",
                name: "Tin Weather",
                pace: secs(1),
                concurrency: 1,
                backoff: BACKOFF,
            };
            let client = Client::on_loopback(&description, &fake.base_url(), None).unwrap();
            Self {
                fake,
                client: Arc::new(client),
                began: Instant::now(),
            }
        }

        /// Answers a page with this status from now on.
        fn reply(&self, thing: &str, page: usize, status: u16, body: &str) {
            self.fake.reply(path(thing, page), status, &JSON, body);
        }

        /// Refuses the next request for a thing's first page.
        fn refuse(&self, thing: &str, status: u16, headers: &[(&str, &str)]) {
            self.fake.refuse_once(path(thing, 1), status, headers);
        }

        fn running(&self) -> usize {
            self.client.gate.active().len()
        }

        /// How many lookups of this priority wait.
        fn waiting(&self, priority: Priority) -> usize {
            let schedule = self.client.gate.schedule.borrow();
            let of_priority = schedule.waiting.keys().filter(|(of, _)| *of == priority);
            of_priority.count()
        }

        /// Asks about a thing, and returns once the lookup is queued. No
        /// other of its priority may have a request under way: that one
        /// queues again when its reply comes.
        async fn queue(&self, thing: &'static str, priority: Priority) -> Asking {
            let queued = self.waiting(priority) + 1;
            let asking = self.ask(thing, priority);
            until("queued a lookup", || {
                assert!(!asking.is_finished(), "the lookup had no wait");
                self.waiting(priority) == queued
            })
            .await;
            asking
        }

        fn ask(&self, thing: &'static str, priority: Priority) -> Asking {
            let client = Arc::clone(&self.client);
            tokio::spawn(async move { look_up(&client, thing, priority).await })
        }

        /// Waits for the `nth` request, and checks what it asks for.
        async fn sees(&self, nth: usize, thing: &str, page: usize) {
            until("sent the request", || self.fake.seen().len() >= nth).await;
            let seen = self.fake.seen();
            assert_eq!(seen.len(), nth);
            assert_eq!(seen[nth - 1].path, format!("/{}", path(thing, page)));
        }

        /// Waits for the service to be left alone for this long from now.
        async fn rests(&self, rest: Duration) {
            until("left it alone", || {
                self.client.gate.rests(Zone::Global) == rest
            })
            .await;
        }

        /// Checks that the `nth` request starts `at` after the beginning,
        /// and not a millisecond sooner.
        async fn starts(&self, nth: usize, thing: &str, page: usize, at: Duration) {
            until("ended the last request", || self.running() == 0).await;
            // sleep: a paused clock moves only once every other task waits,
            // so a lookup that could start sooner has.
            tokio::time::sleep_until(self.began + at - Duration::from_millis(1)).await;
            assert_eq!(self.running(), 0);
            assert_eq!(self.fake.seen().len(), nth - 1);
            tokio::time::advance(Duration::from_millis(1)).await;
            self.sees(nth, thing, page).await;
        }
    }

    /// A refusal with these headers holds every request back for `wait`. Then
    /// a listener's goes first, and the refused one behind the one of its own
    /// priority that waited already.
    async fn order_after_a_refusal(status: u16, headers: &[(&str, &str)], wait: Duration) {
        let service = Service::start();
        service.refuse(MOSS, status, headers);
        service.reply(FERN, 1, 200, MORE);
        let held = service.fake.hold(&path(MOSS, 1));
        let refused = service.ask(MOSS, Background);
        service.sees(1, MOSS, 1).await;
        let paged = service.queue(FERN, Background).await;
        drop(held);
        let first = service.queue(GLASS, Interactive);
        let first = until_refused(&service, first).await;

        service.starts(2, GLASS, 1, wait).await;
        ended(first).await.unwrap();
        service.starts(3, FERN, 1, wait + secs(1)).await;
        service.starts(4, FERN, 2, wait + secs(2)).await;
        service.starts(5, MOSS, 1, wait + secs(3)).await;
        assert_eq!(ended(refused).await, Ok(1));
        assert_eq!(ended(paged).await, Ok(2));
    }

    /// Queues a lookup once the first request was refused.
    async fn until_refused(service: &Service, queue: impl Future<Output = Asking>) -> Asking {
        until("ended the first request", || service.running() == 0).await;
        queue.await
    }

    #[tokio::test(start_paused = true)]
    async fn refused_request_is_sent_again_when_the_service_says() {
        let now = ("Date", "Wed, 04 Mar 2026 10:00:00 GMT");
        for (status, headers, wait) in [
            (503, &[("Retry-After", "7")][..], 7),
            (429, &[("Retry-After", "7")], 7),
            (
                429,
                &[now, ("Retry-After", "Wed, 04 Mar 2026 10:00:09 GMT")],
                9,
            ),
            (503, &[("X-RateLimit-Reset-In", "5")], 5),
            (503, &[now, ("X-RateLimit-Reset", "1772618406")], 6),
            (
                503,
                &[("Retry-After", "0"), ("X-RateLimit-Reset-In", "5")],
                5,
            ),
        ] {
            order_after_a_refusal(status, headers, secs(wait)).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn refused_request_is_sent_again_after_a_while_without_advice() {
        for headers in [
            &[][..],
            &[("Retry-After", "0")],
            &[("Retry-After", "soon")],
            &[("X-RateLimit-Reset-In", "0")],
        ] {
            order_after_a_refusal(503, headers, secs(2)).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn provider_waits_are_limited_to_one_day() {
        for (wait, seconds) in [
            ("3600", 3600),
            ("86400", 86400),
            ("86401", 86400),
            ("Fri, 01 Jan 9999 00:00:00 GMT", 86400),
            ("18446744073709552", 86400),
            ("18446744073709551615", 86400),
            ("18446744073709551616", 86400),
        ] {
            let service = Service::start();
            service.refuse(MOSS, 503, &[("Retry-After", wait)]);
            let refused = service.ask(MOSS, Interactive);
            let error = ended(refused).await.unwrap_err();
            assert_eq!(error.retry_after(), Some(secs(seconds)));
            assert_eq!(service.fake.seen().len(), 1);
        }
    }

    fn search(service: &Service) -> Asking {
        let client = Arc::clone(&service.client);
        tokio::spawn(async move {
            let mut lookup = client.join_search(Interactive);
            lookup.get(&path(MOSS, 1), 1024).await.map(|_| 1)
        })
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_search_ends_a_search_refusal_streak() {
        let service = Service::start();
        let headers = [
            ("X-RateLimit-Zone", "search"),
            ("X-RateLimit-Remaining", "0"),
        ];
        service.refuse(MOSS, 503, &headers);
        service.refuse(MOSS, 503, &[]);
        service.reply(FERN, 1, 200, "{}");
        service.reply(MOSS, 1, 200, "{}");
        // Even a lookup that only learns its zone from the reply waits there.
        let first = service.ask(MOSS, Interactive);
        service.sees(1, MOSS, 1).await;
        let lookup = until_refused(&service, service.queue(FERN, Background)).await;
        service.starts(2, FERN, 1, secs(1)).await;
        ended(lookup).await.unwrap();
        service.starts(3, MOSS, 1, secs(2)).await;
        // The second refusal costs four seconds despite the intervening 200.
        service.starts(4, MOSS, 1, secs(6)).await;
        ended(first).await.unwrap();
        service.refuse(MOSS, 503, &headers);
        let again = search(&service);
        service.starts(5, MOSS, 1, secs(7)).await;
        service.starts(6, MOSS, 1, secs(9)).await;
        ended(again).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn listener_gets_the_rest_of_the_zone_that_is_busy() {
        for zone in ["search", "global"] {
            let service = Service::start();
            let headers = [("X-RateLimit-Zone", zone), ("Retry-After", "45")];
            service.refuse(MOSS, 503, &headers);
            let first = ended(search(&service)).await.unwrap_err();
            assert_eq!(first.retry_after(), Some(secs(45)));
            let again = ended(search(&service)).await.unwrap_err();
            assert_eq!(again.retry_after(), Some(secs(45)));
            assert_eq!(service.fake.seen().len(), 1);
            let other = service.ask(FERN, Interactive);
            if zone == "global" {
                assert_eq!(
                    ended(other).await.unwrap_err().retry_after(),
                    Some(secs(45))
                );
            } else {
                service.starts(2, FERN, 1, secs(1)).await;
                ended(other).await.unwrap();
                let busy = ended(search(&service)).await.unwrap_err();
                assert_eq!(busy.retry_after(), Some(secs(44)));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn rest_grows_with_each_refusal_until_an_answer() {
        let service = Service::start();
        service.reply(MOSS, 1, 503, "slow down");
        let refused = service.ask(MOSS, Background);
        service.sees(1, MOSS, 1).await;
        for (nth, at) in [(2, 2), (3, 6), (4, 14), (5, 30)] {
            service.starts(nth, MOSS, 1, secs(at)).await;
        }
        // Five are all, and the caller is told how long the service rests.
        let busy = ended(refused).await.unwrap_err();
        assert_eq!(
            busy.to_string(),
            "Tin Weather is busy (503): ask again later"
        );
        assert_eq!(busy.retry_after(), Some(secs(30)));

        // The longest is for every refusal after it too.
        let again = service.queue(MOSS, Background).await;
        service.starts(6, MOSS, 1, secs(60)).await;
        until("ended the request", || service.running() == 0).await;
        again.abort();
        until("left the queue", || service.waiting(Background) == 0).await;
        let answered = service.queue(GLASS, Background).await;
        service.starts(7, GLASS, 1, secs(90)).await;
        ended(answered).await.unwrap();
        let again = service.queue(MOSS, Background).await;
        service.starts(8, MOSS, 1, secs(91)).await;
        service.starts(9, MOSS, 1, secs(93)).await;
        again.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn refusal_with_advice_counts_towards_the_rest_without() {
        let service = Service::start();
        service.refuse(MOSS, 503, &[("Retry-After", "7")]);
        service.refuse(MOSS, 503, &[]);
        let refused = service.ask(MOSS, Background);
        service.sees(1, MOSS, 1).await;
        service.starts(2, MOSS, 1, secs(7)).await;
        service.starts(3, MOSS, 1, secs(11)).await;
        assert_eq!(ended(refused).await, Ok(1));
    }

    #[tokio::test(start_paused = true)]
    async fn answer_that_says_none_remain_ends_the_refusals_in_a_row() {
        let service = Service::start();
        let headers = [&JSON[..], &[("X-RateLimit-Remaining", "0")]].concat();
        service.fake.reply(path(MOSS, 1), 200, &headers, "{}");
        service.refuse(MOSS, 503, &[]);
        let answered = service.ask(MOSS, Background);
        service.sees(1, MOSS, 1).await;
        service.starts(2, MOSS, 1, secs(2)).await;
        assert_eq!(ended(answered).await, Ok(1));
        service.refuse(FERN, 503, &[]);
        let refused = service.queue(FERN, Background).await;
        service.starts(3, FERN, 1, secs(4)).await;
        service.starts(4, FERN, 1, secs(6)).await;
        ended(refused).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn reply_that_is_not_utf_8_leaves_the_refusals_in_a_row() {
        let service = Service::start();
        service.refuse(MOSS, 503, &[("Retry-After", "1")]);
        service.fake.reply(path(MOSS, 1), 200, &JSON, [0xff]);
        let garbled = service.ask(MOSS, Background);
        service.sees(1, MOSS, 1).await;
        service.starts(2, MOSS, 1, secs(1)).await;
        let failed = ended(garbled).await.unwrap_err();
        assert_eq!(
            failed,
            Error::unreadable("Tin Weather's reply was not UTF-8")
        );
        // The second refusal in a row, so four seconds and not two.
        service.refuse(FERN, 503, &[]);
        let refused = service.queue(FERN, Background).await;
        service.starts(3, FERN, 1, secs(2)).await;
        service.starts(4, FERN, 1, secs(6)).await;
        assert_eq!(ended(refused).await, Ok(1));
    }

    #[tokio::test(start_paused = true)]
    async fn listeners_request_is_sent_five_times() {
        let service = Service::start();
        let busy = [("Retry-After", "2")];
        service.fake.reply(path(MOSS, 1), 503, &busy, "slow down");
        let refused = service.ask(MOSS, Interactive);
        service.sees(1, MOSS, 1).await;
        service.starts(2, MOSS, 1, secs(2)).await;
        // It keeps its priority over one that waited longer.
        let background = service.queue(FERN, Background).await;
        for (nth, at) in [(3, 4), (4, 6), (5, 8)] {
            service.starts(nth, MOSS, 1, secs(at)).await;
        }
        let failed = ended(refused).await.unwrap_err();
        assert_eq!(failed.retry_after(), Some(secs(2)));
        service.starts(6, FERN, 1, secs(10)).await;
        ended(background).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn listeners_time_is_up_before_the_attempts_are() {
        let service = Service::start();
        service.reply(MOSS, 1, 429, "slow down");
        let refused = service.ask(MOSS, Interactive);
        service.sees(1, MOSS, 1).await;
        // A fifth would start after 30 seconds.
        for (nth, at) in [(2, 2), (3, 6), (4, 14)] {
            service.starts(nth, MOSS, 1, secs(at)).await;
        }
        let failed = ended(refused).await.unwrap_err();
        assert_eq!(
            failed.to_string(),
            "Tin Weather is busy (429): ask again later"
        );
        assert_eq!(failed.retry_after(), Some(secs(16)));
        assert_eq!(service.fake.seen().len(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn listener_does_not_wait_longer_than_20_seconds() {
        let service = Service::start();
        service.refuse(MOSS, 503, &[("Retry-After", "20")]);
        let patient = service.ask(MOSS, Interactive);
        service.sees(1, MOSS, 1).await;
        service.starts(2, MOSS, 1, secs(20)).await;
        ended(patient).await.unwrap();

        // At once, when it is clear that the wait is longer: for the one that
        // is refused, for one that waits already, and for one that comes.
        let service = Service::start();
        service.refuse(MOSS, 503, &[("Retry-After", "21")]);
        let held = service.fake.hold(&path(MOSS, 1));
        let refused = service.ask(MOSS, Interactive);
        service.sees(1, MOSS, 1).await;
        let waiting = service.queue(GLASS, Interactive).await;
        let background = service.queue(FERN, Background).await;
        drop(held);
        let refused = ended(refused).await.unwrap_err();
        assert_eq!(
            refused.to_string(),
            "Tin Weather is busy (503): ask again later"
        );
        let coming = service.ask(HOLLOW, Interactive);
        for asking in [waiting, coming] {
            let failed = ended(asking).await.unwrap_err();
            assert_eq!(failed.to_string(), "Tin Weather is busy: ask again later");
            assert_eq!(failed.retry_after(), Some(secs(21)));
        }
        assert_eq!(refused.retry_after(), Some(secs(21)));
        assert_eq!(service.began.elapsed(), Duration::ZERO);
        // Nobody waits for the last, so it waits.
        service.starts(2, FERN, 1, secs(21)).await;
        ended(background).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn listener_gives_up_behind_a_request_that_takes_too_long() {
        let service = Service::start();
        let _held = service.fake.hold(&path(MOSS, 1));
        let _slow = service.ask(MOSS, Background);
        service.sees(1, MOSS, 1).await;
        let waiting = service.queue(GLASS, Interactive).await;
        // sleep: a paused clock moves only once every other task waits, here
        // for the reply that is held.
        tokio::time::sleep(secs(19)).await;
        assert!(!waiting.is_finished());
        // sleep: as above.
        tokio::time::sleep(secs(6)).await;
        assert!(waiting.is_finished());
        let failed = ended(waiting).await.unwrap_err();
        assert_eq!(failed.to_string(), "Tin Weather is busy: ask again later");
        // Nobody knows when the request ahead will end.
        assert_eq!(failed.retry_after(), None);
        assert_eq!(service.fake.seen().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn refused_listener_gives_up_behind_a_request_that_takes_too_long() {
        let service = Service::start();
        service.refuse(MOSS, 429, &[("Retry-After", "2")]);
        let first = service.fake.hold(&path(MOSS, 1));
        let refused = service.ask(MOSS, Interactive);
        service.sees(1, MOSS, 1).await;
        let next = service.queue(GLASS, Interactive).await;
        let held = service.fake.hold(&path(GLASS, 1));
        drop(first);
        service.starts(2, GLASS, 1, secs(2)).await;
        // sleep: a paused clock moves only once every other task waits, here
        // for the reply that is held.
        tokio::time::sleep(secs(24)).await;
        assert!(refused.is_finished());
        drop(held);
        ended(next).await.unwrap();
        let failed = ended(refused).await.unwrap_err();
        assert_eq!(
            failed.to_string(),
            "Tin Weather is busy (429): ask again later"
        );
        assert_eq!(service.fake.seen().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn listener_whose_turn_the_clock_jumps_past_gives_up() {
        let service = Service::start();
        service.refuse(MOSS, 503, &[("Retry-After", "15")]);
        let refused = service.ask(MOSS, Interactive);
        service.sees(1, MOSS, 1).await;
        until("ended the request", || service.running() == 0).await;
        assert_eq!(service.waiting(Interactive), 1);
        tokio::time::advance(secs(25)).await;
        ended(refused).await.unwrap_err();
        assert_eq!(service.fake.seen().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn failure_of_the_service_is_tried_twice() {
        for status in [500, 502, 504] {
            let service = Service::start();
            service.reply(MOSS, 1, status, "no");
            let failing = service.ask(MOSS, Background);
            service.sees(1, MOSS, 1).await;
            service.starts(2, MOSS, 1, secs(2)).await;
            let failed = ended(failing).await.unwrap_err();
            assert_eq!(failed.to_string(), format!("Tin Weather failed ({status})"));
            assert_eq!(failed.retry_after(), Some(secs(4)));
            assert_eq!(service.fake.seen().len(), 2);

            // After the rest it advises, if it does.
            let service = Service::start();
            service.refuse(MOSS, status, &[("Retry-After", "7")]);
            let failing = service.ask(MOSS, Background);
            service.sees(1, MOSS, 1).await;
            service.starts(2, MOSS, 1, secs(7)).await;
            assert_eq!(ended(failing).await, Ok(1));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn request_that_runs_out_of_time_is_tried_twice() {
        let service = Service::start();
        let _held = service.fake.hold(&path(MOSS, 1));
        let slow = service.ask(MOSS, Background);
        service.sees(1, MOSS, 1).await;
        // sleep: a paused clock moves only once every other task waits, here
        // for the reply that does not come.
        tokio::time::sleep(secs(31)).await;
        let _held = service.fake.hold(&path(MOSS, 1));
        service.starts(2, MOSS, 1, secs(32)).await;
        // sleep: as above.
        tokio::time::sleep(secs(31)).await;
        let failed = ended(slow).await.unwrap_err();
        assert_eq!(failed.to_string(), "Tin Weather did not answer in time");
        // Longer after the second than after the first.
        assert_eq!(failed.retry_after(), Some(secs(4)));
        assert_eq!(service.fake.seen().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn reply_whose_body_runs_out_of_time_is_tried_twice() {
        let service = Service::start();
        let headers = [&JSON[..], &[("X-RateLimit-Remaining", "0")]].concat();
        service.fake.reply(path(MOSS, 1), 200, &headers, "{}");
        let _cut = service.fake.cut(&path(MOSS, 1));
        let slow = service.ask(MOSS, Background);
        // The rest that it starts shows that the head of the reply is in.
        service.rests(secs(2)).await;
        assert_eq!(service.running(), 1);
        // sleep: a paused clock moves only once every other task waits, here
        // for the body that does not come.
        tokio::time::sleep(secs(31)).await;
        service.starts(2, MOSS, 1, secs(32)).await;
        assert_eq!(ended(slow).await, Ok(1));
    }

    #[tokio::test(start_paused = true)]
    async fn request_that_the_service_will_not_take_is_sent_once() {
        for status in [400, 401, 403, 408, 418, 422, 501] {
            let service = Service::start();
            service.reply(MOSS, 1, status, "no");
            let failed = ended(service.ask(MOSS, Background)).await.unwrap_err();
            assert_eq!(failed.retry_after(), None, "{status}");
            assert_eq!(service.fake.seen().len(), 1, "{status}");
            // The next goes at the usual pace.
            let next = service.queue(GLASS, Interactive).await;
            service.starts(2, GLASS, 1, secs(1)).await;
            ended(next).await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn redirect_is_followed_on_a_turn_of_its_own() {
        let service = Service::start();
        let there = path(FERN, 1);
        let moved = [("Location", there.as_str())];
        service.fake.reply(path(MOSS, 1), 301, &moved, "");
        for _ in 0..4 {
            service.refuse(FERN, 503, &[("Retry-After", "7")]);
        }
        let asking = service.ask(MOSS, Background);
        service.sees(1, MOSS, 1).await;
        service.starts(2, FERN, 1, secs(1)).await;
        // It may be sent five times, as any request may.
        for (nth, at) in [(3, 8), (4, 15), (5, 22), (6, 29)] {
            service.starts(nth, FERN, 1, secs(at)).await;
        }
        assert_eq!(ended(asking).await, Ok(1));
    }

    #[tokio::test(start_paused = true)]
    async fn redirect_gives_a_listener_no_more_time() {
        let service = Service::start();
        let there = path(FERN, 1);
        let moved = [("Location", there.as_str())];
        service.fake.reply(path(MOSS, 1), 301, &moved, "");
        service.refuse(MOSS, 503, &[("Retry-After", "15")]);
        service.refuse(FERN, 503, &[("Retry-After", "10")]);
        let asking = service.ask(MOSS, Interactive);
        service.sees(1, MOSS, 1).await;
        service.starts(2, MOSS, 1, secs(15)).await;
        service.starts(3, FERN, 1, secs(16)).await;
        // It could start again after 26, within 20 of the redirect only.
        ended(asking).await.unwrap_err();
        assert_eq!(service.began.elapsed(), secs(16));
        assert_eq!(service.fake.seen().len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn service_rests_once_it_takes_no_more_requests() {
        for (headers, at) in [
            (
                &[
                    ("X-RateLimit-Remaining", "0"),
                    ("X-RateLimit-Reset-In", "5"),
                ][..],
                5,
            ),
            (&[("X-RateLimit-Remaining", "0")], 2),
            (&[("X-RateLimit-Remaining", "00")], 2),
            (
                &[
                    ("X-RateLimit-Remaining", "1"),
                    ("X-RateLimit-Remaining", "0"),
                ],
                2,
            ),
            (&[("X-RateLimit-Remaining", "1, 0")], 2),
            (&[("X-RateLimit-Remaining", "none")], 1),
            (&[("X-Discogs-Ratelimit-Remaining", "0")], 2),
            (
                &[
                    ("X-RateLimit-Remaining", "1"),
                    ("X-RateLimit-Reset-In", "5"),
                ],
                1,
            ),
            (&[("X-Discogs-Ratelimit-Remaining", "10")], 1),
        ] {
            for status in [200, 404, 403] {
                let service = Service::start();
                let headers = [&JSON[..], headers].concat();
                service.fake.reply(path(MOSS, 1), status, &headers, "{}");
                let answered = ended(service.ask(MOSS, Interactive)).await;
                assert_eq!(answered.is_ok(), status != 403);
                let next = service.queue(GLASS, Interactive).await;
                service.starts(2, GLASS, 1, secs(at)).await;
                ended(next).await.unwrap();
            }
        }
    }

    /// A reply that says no requests remain for 90 seconds.
    const SPENT: [(&str, &str); 3] = [
        JSON[0],
        ("X-RateLimit-Remaining", "0"),
        ("X-RateLimit-Reset-In", "90"),
    ];

    #[tokio::test(start_paused = true)]
    async fn service_rests_once_it_takes_no_more_whatever_becomes_of_the_reply() {
        let ends: [fn(&Service, Asking, SyncSender<()>); 2] = [
            // The connection closes short of the body.
            |_, _, cut| drop(cut),
            // The caller goes away.
            |_, asking, cut| {
                asking.abort();
                std::mem::forget(cut);
            },
        ];
        for end in ends {
            let service = Service::start();
            service.fake.reply(path(MOSS, 1), 200, &SPENT, "{}");
            let cut = service.fake.cut(&path(MOSS, 1));
            let asking = service.ask(MOSS, Background);
            // While the request still has its turn.
            service.rests(secs(90)).await;
            assert_eq!(service.running(), 1);
            end(&service, asking, cut);
            let next = until_refused(&service, service.queue(GLASS, Background)).await;
            service.starts(2, GLASS, 1, secs(90)).await;
            ended(next).await.unwrap();
        }

        // A body one byte too large.
        let service = Service::start();
        let over = "1".repeat(1025);
        service.fake.reply(path(MOSS, 1), 200, &SPENT, over);
        let failed = ended(service.ask(MOSS, Background)).await.unwrap_err();
        assert_eq!(failed.to_string(), "Tin Weather's reply was too large");
        let next = service.queue(GLASS, Background).await;
        service.starts(2, GLASS, 1, secs(90)).await;
        ended(next).await.unwrap();

        // A body that never comes, which does not shorten the rest.
        let service = Service::start();
        service.fake.reply(path(MOSS, 1), 200, &SPENT, "{}");
        let _cut = service.fake.cut(&path(MOSS, 1));
        let slow = service.ask(MOSS, Background);
        service.rests(secs(90)).await;
        // sleep: a paused clock moves only once every other task waits, here
        // for the body.
        tokio::time::sleep(secs(31)).await;
        service.starts(2, MOSS, 1, secs(90)).await;
        ended(slow).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn picture_keeps_the_pace_and_the_rests_too() {
        let service = Service::start();
        service.refuse(MOSS, 503, &[]);
        service.fake.reply(path(MOSS, 1), 200, &[], "a picture");
        let (client, address) = (
            Arc::clone(&service.client),
            format!("{}{}", service.fake.base_url(), path(MOSS, 1)),
        );
        let picture = tokio::spawn(async move { client.join(Background).picture(&address).await });
        service.sees(1, MOSS, 1).await;
        service.starts(2, MOSS, 1, secs(2)).await;
        until("downloaded it", || picture.is_finished()).await;
        assert!(picture.await.unwrap().unwrap().is_some());
        let next = service.ask(FERN, Interactive);
        service.starts(3, FERN, 1, secs(3)).await;
        ended(next).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn request_under_way_ends_before_an_interactive_one_starts() {
        let service = Service::start();
        let held = service.fake.hold(&path(MOSS, 1));
        let slow = service.ask(MOSS, Background);
        service.sees(1, MOSS, 1).await;
        let next = service.queue(GLASS, Interactive).await;
        // sleep: a paused clock moves only once every other task waits.
        tokio::time::sleep(secs(5)).await;
        assert_eq!(
            (service.waiting(Interactive), service.fake.seen().len()),
            (1, 1)
        );
        drop(held);
        ended(slow).await.unwrap();
        service.sees(2, GLASS, 1).await;
        ended(next).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn background_lookup_does_not_go_between_interactive_pages() {
        let service = Service::start();
        service.reply(FERN, 1, 200, MORE);
        let held = service.fake.hold(&path(FERN, 1));
        let paged = service.ask(FERN, Interactive);
        service.sees(1, FERN, 1).await;
        let background = service.queue(MOSS, Background).await;
        // The first page takes longer than the pace, so the next turn is
        // open while it is read.
        tokio::time::advance(secs(5)).await;
        drop(held);
        service.sees(2, FERN, 2).await;
        assert_eq!(ended(paged).await, Ok(2));
        service.starts(3, MOSS, 1, secs(6)).await;
        ended(background).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_wait_gives_up_its_turn() {
        let service = Service::start();
        service.refuse(MOSS, 503, &[("Retry-After", "7")]);
        let refused = service.ask(MOSS, Background);
        service.sees(1, MOSS, 1).await;
        let cancelled = until_refused(&service, service.queue(GLASS, Interactive)).await;
        let next = service.queue(FERN, Background).await;
        refused.abort();
        cancelled.abort();
        until("left the queue", || service.waiting(Interactive) == 0).await;
        service.starts(2, FERN, 1, secs(7)).await;
        ended(next).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_request_gives_up_its_turn() {
        let service = Service::start();
        let _held = service.fake.hold(&path(MOSS, 1));
        let cancelled = service.ask(MOSS, Interactive);
        service.sees(1, MOSS, 1).await;
        let next = service.queue(FERN, Background).await;
        cancelled.abort();
        service.starts(2, FERN, 1, secs(1)).await;
        ended(next).await.unwrap();
    }

    /// Stops the client while lookups of both priorities wait, with the
    /// clock standing still.
    async fn stop_ends_both(service: &Service) {
        let interactive = service.queue(GLASS, Interactive).await;
        let background = service.queue(FERN, Background).await;
        let sent = service.fake.seen().len();
        service.client.stop();
        for asking in [interactive, background] {
            let stopped = ended(asking).await.unwrap_err();
            assert_eq!(stopped.to_string(), "Tin Weather lookup stopped");
        }
        assert_eq!(service.fake.seen().len(), sent);
    }

    #[tokio::test(start_paused = true)]
    async fn stopped_client_takes_no_open_turn() {
        let service = Service::start();
        service.client.stop();
        // Many, as a select with no order of its own would pick at random.
        for _ in 0..32 {
            let stopped = ended(service.ask(MOSS, Interactive)).await.unwrap_err();
            assert_eq!(stopped.to_string(), "Tin Weather lookup stopped");
        }
        // A turn taken would have put the next one a second off.
        let next_start = service
            .client
            .gate
            .schedule
            .borrow()
            .next_start(Zone::Global);
        assert_eq!(next_start, service.began);
    }

    #[tokio::test(start_paused = true)]
    async fn lookup_stops_between_pages_when_stopped() {
        let service = Service::start();
        service.reply(FERN, 1, 200, MORE);
        let paged = service.ask(FERN, Interactive);
        service.sees(1, FERN, 1).await;
        until("ended the first page", || service.running() == 0).await;
        service.client.stop();
        let stopped = ended(paged).await.unwrap_err();
        assert_eq!(stopped.to_string(), "Tin Weather lookup stopped");
        assert_eq!(service.fake.seen().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_interrupts_a_cooldown() {
        let service = Service::start();
        service.refuse(MOSS, 429, &[("Retry-After", "15")]);
        let refused = service.ask(MOSS, Background);
        service.sees(1, MOSS, 1).await;
        until("ended the request", || service.running() == 0).await;
        refused.abort();
        tokio::time::advance(secs(10)).await;
        stop_ends_both(&service).await;
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_interrupts_a_request_and_those_behind_it() {
        let service = Service::start();
        let _held = service.fake.hold(&path(MOSS, 1));
        let active = service.ask(MOSS, Interactive);
        service.sees(1, MOSS, 1).await;
        stop_ends_both(&service).await;
        ended(active).await.unwrap_err();
    }

    /// What comes of this, or `None` if nothing would: the paused clock
    /// runs such a wait out at once.
    async fn in_time<T>(waited_for: impl Future<Output = T>) -> Option<T> {
        tokio::time::timeout(secs(60), waited_for).await.ok()
    }

    #[tokio::test(start_paused = true)]
    async fn shorter_rest_leaves_a_longer_one() {
        let gate = Gate::new("Tin Weather", Duration::ZERO, 1, BACKOFF, Duration::ZERO);
        let mut place = gate.join(Interactive, Zone::Global);
        let began = Instant::now();
        let mut turn = in_time(place.turn(None)).await.unwrap().unwrap().unwrap();
        turn.refused(Zone::Global, Some(secs(9))).await;
        turn.refused(Zone::Global, Some(secs(2))).await;
        turn.refused(Zone::Global, None).await;
        turn.spent(Zone::Global, Some(secs(3))).await;
        turn.answered();
        assert_eq!(gate.rests(Zone::Global), secs(9));
        drop(turn);
        in_time(place.turn(None)).await.unwrap().unwrap();
        assert_eq!(began.elapsed(), secs(9));
    }

    #[tokio::test(start_paused = true)]
    async fn chance_adds_a_little_to_a_rest() {
        let half = Duration::from_millis(500);
        let mut rests = BTreeSet::new();
        for _ in 0..32 {
            let gate = Gate::new("Tin Weather", Duration::ZERO, 1, &[], half);
            let mut place = gate.join(Interactive, Zone::Global);
            let mut turn = in_time(place.turn(None)).await.unwrap().unwrap().unwrap();
            turn.refused(Zone::Global, Some(secs(7))).await;
            let rest = gate.rests(Zone::Global);
            assert!((secs(7)..=secs(7) + half).contains(&rest), "{rest:?}");
            rests.insert(rest);
            turn.refused(Zone::Global, Some(secs(300))).await;
            assert!((secs(300)..=secs(300) + half).contains(&gate.rests(Zone::Global)));
        }
        assert!(rests.len() > 1);
    }

    #[tokio::test(start_paused = true)]
    async fn turns_run_together_up_to_the_declared_limit() {
        let gate = Gate::new("Tin Weather", Duration::ZERO, 2, &[], Duration::ZERO);
        let mut places =
            [Background, Background, Interactive].map(|of| gate.join(of, Zone::Global));
        let [first, second, third] = &mut places;
        let _third = in_time(third.turn(None)).await.unwrap().unwrap();
        let first = in_time(first.turn(None)).await.unwrap().unwrap();
        assert!(in_time(second.turn(None)).await.is_none());
        drop(first);
        // Releasing a send frees one slot.
        in_time(second.turn(None)).await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn newest_within_class_after_asked_before_background() {
        let service = Service::start();
        let start = service.ask(MOSS, Background);
        ended(start).await.unwrap();
        let old = service.queue(MOSS, InView).await;
        let asked = service.queue(FERN, Interactive).await;
        let new = service.queue(GLASS, InView).await;
        let last = service.queue(HOLLOW, Background).await;
        for (nth, name, handle) in [
            (2, FERN, asked),
            (3, GLASS, new),
            (4, MOSS, old),
            (5, HOLLOW, last),
        ] {
            service.starts(nth, name, 1, secs(nth as u64 - 1)).await;
            ended(handle).await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn oldest_background_gets_ninth_send_in_a_busy_bucket() {
        let service = Service::start();
        ended(service.ask(GLASS, Interactive)).await.unwrap();
        let oldest = service.queue(MOSS, Background).await;
        for n in 1..=8 {
            let request = service.queue(FERN, Interactive).await;
            service.starts(n + 1, FERN, 1, secs(n as u64)).await;
            ended(request).await.unwrap();
        }
        let last = service.queue(HOLLOW, Interactive).await;
        service.starts(10, MOSS, 1, secs(9)).await;
        ended(oldest).await.unwrap();
        service.starts(11, HOLLOW, 1, secs(10)).await;
        ended(last).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn search_wait_does_not_earn_a_turn_while_ineligible() {
        let gate = Gate::new("Tin Weather", Duration::ZERO, 1, &[], Duration::ZERO);
        let mut first = gate.join(Background, Zone::Global);
        let mut send = first.turn(None).await.unwrap().unwrap();
        send.refused(Zone::Search, Some(secs(5))).await;
        drop(send);
        let mut search = gate.join(Background, Zone::Search);
        let mut waiting = std::pin::pin!(search.turn(None));
        tokio::select! {
            biased;
            _ = &mut waiting => panic!("search should be cooling down"),
            () = std::future::ready(()) => {}
        }
        let mut other = gate.join(Interactive, Zone::Global);
        for _ in 0..9 {
            drop(other.turn(None).await.unwrap().unwrap());
        }
        tokio::time::advance(secs(5)).await;
        drop(in_time(other.turn(None)).await.unwrap().unwrap().unwrap());
        drop(waiting.await.unwrap().unwrap());
    }

    #[derive(Debug, Default)]
    struct Outcomes(std::sync::Mutex<Vec<bool>>);

    impl Control for Outcomes {
        fn check(&self) -> Result<(), Error> {
            Ok(())
        }

        fn wait(&self, _: bool, _: Instant) -> crate::BoxFuture<'static, ()> {
            Box::pin(async {})
        }

        fn outcome(&self, error: Option<&Error>) -> crate::BoxFuture<'static, ()> {
            self.0.lock().unwrap().push(error.is_none());
            Box::pin(async {})
        }
    }

    #[tokio::test]
    async fn refusal_that_outlasts_the_caller_counts_once() {
        let service = Service::start();
        let client = &service.client;
        let outcomes = Arc::new(Outcomes::default());
        client
            .gate
            .bind(outcomes.clone(), service.began, service.began);
        service.refuse(MOSS, 429, &[("Retry-After", "120")]);
        for _ in 0..2 {
            let result = client.operation(look_up(client, MOSS, Interactive)).await;
            assert!(result.unwrap_err().is_busy());
        }
        assert_eq!(service.fake.seen().len(), 1);
        assert_eq!(*outcomes.0.lock().unwrap(), [false]);
    }

    /// Asks as a hub does, whose gate has a control, and gives what it was told.
    async fn hub_asks(service: &Service, zone: Zone, priority: Priority) -> (Error, Vec<bool>) {
        let outcomes = Arc::new(Outcomes::default());
        let (client, began) = (Arc::clone(&service.client), service.began);
        client.gate.bind(outcomes.clone(), began, began);
        let asking = tokio::spawn(async move {
            let place = client.gate.join(priority, zone);
            let mut lookup = Lookup {
                client: &client,
                place,
                allowed: None,
            };
            let page = path(MOSS, 1);
            client.operation(lookup.get(&page, 1024)).await.map(|_| 1)
        });
        // The clock moves only while the lookup waits for its next turn.
        let rests = || service.running() == 0 && service.waiting(priority) == 1;
        loop {
            until("ended the request", || asking.is_finished() || rests()).await;
            if asking.is_finished() {
                break;
            }
            tokio::time::advance(secs(1)).await;
        }
        let failed = ended(asking).await.unwrap_err();
        let counted = outcomes.0.lock().unwrap().clone();
        (failed, counted)
    }

    #[tokio::test(start_paused = true)]
    async fn refusal_that_begins_a_long_cooldown_is_on_hold_and_counted() {
        for zone in ["global", "search"] {
            for priority in [Interactive, InView, Background] {
                let service = Service::start();
                let headers = [("Retry-After", "120"), ("X-RateLimit-Zone", zone)];
                service.refuse(MOSS, 429, &headers);
                let (failed, counted) = hub_asks(&service, Zone::Search, priority).await;
                assert!(failed.is_held() && failed.is_busy(), "{zone} {priority:?}");
                assert_eq!(failed.retry_after(), Some(secs(120)));
                assert!(failed.to_string().contains("is busy (429"), "{failed}");
                assert_eq!(counted, [false]);
                // Nothing is sent before it is over, so nothing more is counted.
                let mut again = service.client.join_search(priority);
                let held = again.get(&path(FERN, 1), 1024).await.unwrap_err();
                assert!(held.is_held() && held.is_busy());
                assert_eq!(held.retry_after(), Some(secs(120)));
                assert_eq!(service.fake.seen().len(), 1);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn page_behind_a_spent_quota_is_on_hold_and_not_counted() {
        let service = Service::start();
        let outcomes = Arc::new(Outcomes::default());
        let began = service.began;
        service.client.gate.bind(outcomes.clone(), began, began);
        let spent = [
            JSON[0],
            ("X-RateLimit-Remaining", "0"),
            ("Retry-After", "60"),
        ];
        service.fake.reply(path(MOSS, 1), 200, &spent, MORE);
        let client = Arc::clone(&service.client);
        let pages = async move { client.operation(look_up(&client, MOSS, Background)).await };
        let failed = ended(tokio::spawn(pages)).await.unwrap_err();
        assert!(failed.is_held());
        assert_eq!(failed.retry_after(), Some(secs(60)));
        assert!(outcomes.0.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn failure_and_spent_attempts_are_not_on_hold() {
        for (status, wait, sends) in [(500, "120", 1), (502, "1", 2), (429, "1", 5)] {
            let service = Service::start();
            let headers = [("Retry-After", wait)];
            service.fake.reply(path(MOSS, 1), status, &headers, "");
            let (failed, counted) = hub_asks(&service, Zone::Global, Background).await;
            assert!(!failed.is_held() && failed.is_busy(), "{status}");
            assert_eq!(service.fake.seen().len(), sends, "{status}");
            assert_eq!(counted, [false]);
        }
    }

    /// Counts the warnings of the thread that it is the default of.
    struct Warnings(Arc<std::sync::atomic::AtomicUsize>);

    impl tracing::Subscriber for Warnings {
        fn enabled(&self, of: &tracing::Metadata<'_>) -> bool {
            *of.level() == tracing::Level::WARN
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, _: &tracing::Event<'_>) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// The first reply has quota left, so its reset is no wait.
    #[tokio::test(start_paused = true)]
    async fn only_a_wait_that_applies_is_said_to_be_limited() {
        // With another beside it, tracing asks each whether it wants an event, and
        // not only the default of the thread that comes by first.
        let _another = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let warned = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _logs = tracing::subscriber::set_default(Warnings(warned.clone()));
        const WEEK: (&str, &str) = ("X-RateLimit-Reset-In", "604800");
        for (status, left, is_applied, warnings) in [
            (200, "5", false, 0),
            (200, "0", true, 1),
            (429, "0", true, 1),
            (500, "0", true, 1),
        ] {
            warned.store(0, std::sync::atomic::Ordering::Relaxed);
            let service = Service::start();
            let headers = [JSON[0], ("X-RateLimit-Remaining", left), WEEK];
            service.fake.reply(path(MOSS, 1), status, &headers, "{}");
            let answer = ended(service.ask(MOSS, Interactive)).await;
            assert_eq!(answer.is_ok(), status == 200);
            let rest = service.client.gate.rests(Zone::Global);
            assert_eq!(rest > secs(3600), is_applied, "{status}, {left}");
            let warned = warned.load(std::sync::atomic::Ordering::Relaxed);
            assert_eq!(warned, warnings, "{status}, {left}");
        }
    }

    #[tokio::test]
    async fn stopping_a_send_does_not_report_an_outage() {
        let service = Service::start();
        let client = Arc::clone(&service.client);
        let outcomes = Arc::new(Outcomes::default());
        client
            .gate
            .bind(outcomes.clone(), service.began, service.began);
        let _held = service.fake.hold(&path(MOSS, 1));
        let active =
            tokio::spawn(
                async move { client.operation(look_up(&client, MOSS, Interactive)).await },
            );
        service.sees(1, MOSS, 1).await;
        service.client.stop();
        assert!(active.await.unwrap().is_err());
        assert!(outcomes.0.lock().unwrap().is_empty());
        assert_eq!(service.running(), 0);
    }
}
