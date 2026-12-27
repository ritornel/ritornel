//! Whose request starts next, and when. Every request of the client goes
//! through one [`Limiter`], which keeps to the limits the client declares
//! and leaves a service alone that refuses one.

use std::collections::BTreeMap;
use std::hash::{BuildHasher, RandomState};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use crate::Priority;

/// The longest that a service is left alone, whatever it asks for: a wrong
/// header would otherwise end every lookup until a restart.
const LONGEST_REST: Duration = Duration::from_secs(300);

/// Hands out turns to send a request: an interactive lookup's before a
/// background one's, and in the order they were asked for among equals.
#[derive(Debug)]
pub(crate) struct Limiter {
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

/// A lookup's place in the order: its priority, then when it joined.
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
    waiting: BTreeMap<Ticket, Zone>,
    /// How many tickets were given out.
    tickets: u64,
    /// Requests under way.
    running: usize,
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

    fn join(&mut self, priority: Priority, zone: Zone) -> Ticket {
        self.tickets += 1;
        let ticket = (priority, self.tickets);
        self.waiting.insert(ticket, zone);
        ticket
    }
}

impl Limiter {
    pub(crate) fn new(
        pace: Duration,
        concurrency: usize,
        backoff: &'static [Duration],
        jitter: Duration,
    ) -> Self {
        Self {
            pace,
            concurrency,
            backoff,
            jitter,
            schedule: watch::Sender::new(Schedule {
                waiting: BTreeMap::new(),
                tickets: 0,
                running: 0,
                global: Cooldown::new(),
                search: Cooldown::new(),
            }),
        }
    }

    /// How long it is until a request may start.
    pub(crate) fn rests(&self, zone: Zone) -> Duration {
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
        let until = Instant::now() + wait.min(LONGEST_REST);
        cooldown.until = cooldown.until.max(until);
    }

    /// Queues a lookup, which keeps a place until it is dropped.
    pub(crate) fn join(&self, priority: Priority, zone: Zone) -> Place<'_> {
        let mut ticket = (priority, 0);
        self.schedule
            .send_modify(|schedule| ticket = schedule.join(priority, zone));
        Place {
            limiter: self,
            ticket,
            zone,
        }
    }
}

/// A lookup's place in the queue, held for all its requests.
#[derive(Debug)]
pub(crate) struct Place<'a> {
    limiter: &'a Limiter,
    ticket: Ticket,
    pub(super) zone: Zone,
}

impl<'a> Place<'a> {
    pub(crate) fn priority(&self) -> Priority {
        self.ticket.0
    }

    /// Waits for this lookup's next turn. The request it is for is under
    /// way until the turn is dropped. `None` as soon as it is clear that this
    /// one cannot start by `latest`, and at `latest` whatever it waits for.
    pub(crate) async fn turn(&mut self, latest: Option<Instant>) -> Option<Turn<'_, 'a>> {
        let Limiter {
            pace,
            concurrency,
            schedule,
            ..
        } = self.limiter;
        let mut changes = schedule.subscribe();
        loop {
            // When to look again if nothing changes: once this lookup may
            // start, if only time is in its way, or else at `latest`.
            let mut again = latest;
            let mut too_late = false;
            let started = schedule.send_if_modified(|schedule| {
                let now = Instant::now();
                let next = schedule.next_start(self.zone);
                let first = schedule
                    .waiting
                    .iter()
                    .find(|(_, zone)| **zone == Zone::Global || now >= schedule.search.until);
                let blocked = schedule.running >= *concurrency
                    || first.map(|(ticket, _)| *ticket) != Some(self.ticket);
                too_late = latest
                    .is_some_and(|latest| now.max(next) > latest || (blocked && now == latest));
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
                schedule.running += 1;
                schedule.global.until = now + *pace;
                true
            });
            if started {
                return Some(Turn { place: self });
            }
            if too_late {
                return None;
            }
            // The sender is in the limiter, so it outlives every wait on it.
            if let Some(at) = again {
                let _ = tokio::time::timeout_at(at, changes.changed()).await;
            } else {
                let _ = changes.changed().await;
            }
        }
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.limiter.schedule.send_modify(|schedule| {
            schedule.waiting.remove(&self.ticket);
        });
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
    pub(super) fn refused(&mut self, zone: Zone, advice: Option<Duration>) {
        if zone == Zone::Search {
            self.place.zone = zone;
        }
        self.rest(zone, advice, true);
    }

    /// The service takes no more requests in this zone for now.
    pub(super) fn spent(&self, zone: Zone, advice: Option<Duration>) {
        self.rest(zone, advice, false);
    }

    fn rest(&self, zone: Zone, advice: Option<Duration>, refused: bool) {
        let limiter = self.place.limiter;
        limiter.schedule.send_modify(|schedule| {
            let cooldown = match zone {
                Zone::Global => &mut schedule.global,
                Zone::Search => &mut schedule.search,
            };
            let step = if refused { cooldown.refusals } else { 0 };
            limiter.rest(cooldown, advice, step);
            if refused {
                cooldown.refusals += 1;
            }
        });
    }

    /// Only a successful search can end a streak of refused searches.
    pub(crate) fn answered(&self) {
        self.place.limiter.schedule.send_modify(|schedule| {
            schedule.global.refusals = 0;
            if self.zone() == Zone::Search {
                schedule.search.refusals = 0;
            }
        });
    }
}

impl Drop for Turn<'_, '_> {
    /// Ends the request and queues the lookup again behind its equals, in
    /// one step: a lookup with a page to come is not overtaken by one of a
    /// lower priority while it reads the last.
    fn drop(&mut self) {
        let place = &mut *self.place;
        place.limiter.schedule.send_modify(|schedule| {
            schedule.running -= 1;
            place.ticket = schedule.join(place.ticket.0, place.zone);
        });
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
    use crate::client::Client;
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
            self.client.limiter.schedule.borrow().running
        }

        /// How many lookups of this priority wait.
        fn waiting(&self, priority: Priority) -> usize {
            let schedule = self.client.limiter.schedule.borrow();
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
                self.client.limiter.rests(Zone::Global) == rest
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
        service.starts(4, MOSS, 1, wait + secs(2)).await;
        assert_eq!(ended(refused).await, Ok(1));
        service.starts(5, FERN, 2, wait + secs(3)).await;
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
    async fn no_rest_is_longer_than_five_minutes() {
        for wait in [
            "3600",
            "Fri, 01 Jan 9999 00:00:00 GMT",
            // More milliseconds than 64 bits hold: 384 of them are left over.
            "18446744073709552",
            "18446744073709551615",
        ] {
            let service = Service::start();
            service.refuse(MOSS, 503, &[("Retry-After", wait)]);
            let refused = service.ask(MOSS, Background);
            service.sees(1, MOSS, 1).await;
            service.starts(2, MOSS, 1, secs(300)).await;
            assert_eq!(ended(refused).await, Ok(1));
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
    async fn refused_later_page_keeps_the_ones_before_it() {
        let service = Service::start();
        service.reply(FERN, 1, 200, MORE);
        service
            .fake
            .refuse_once(path(FERN, 2), 503, &[("Retry-After", "7")]);
        let paged = service.ask(FERN, Background);
        service.sees(1, FERN, 1).await;
        service.starts(2, FERN, 2, secs(1)).await;
        service.starts(3, FERN, 2, secs(8)).await;
        assert_eq!(ended(paged).await, Ok(2));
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
    async fn requests_keep_the_pace_described() {
        let service = Service::start();
        ended(service.ask(MOSS, Interactive)).await.unwrap();
        for (nth, at) in [(2, 1), (3, 2)] {
            let next = service.queue(MOSS, Interactive).await;
            service.starts(nth, MOSS, 1, secs(at)).await;
            ended(next).await.unwrap();
        }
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
            .limiter
            .schedule
            .borrow()
            .next_start(Zone::Global);
        assert_eq!(next_start, service.began);
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_interrupts_pacing() {
        let service = Service::start();
        ended(service.ask(MOSS, Interactive)).await.unwrap();
        stop_ends_both(&service).await;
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
        let limiter = Limiter::new(Duration::ZERO, 1, BACKOFF, Duration::ZERO);
        let mut place = limiter.join(Interactive, Zone::Global);
        let began = Instant::now();
        let mut turn = in_time(place.turn(None)).await.unwrap().unwrap();
        turn.refused(Zone::Global, Some(secs(9)));
        turn.refused(Zone::Global, Some(secs(2)));
        turn.refused(Zone::Global, None);
        turn.spent(Zone::Global, Some(secs(3)));
        turn.answered();
        assert_eq!(limiter.rests(Zone::Global), secs(9));
        drop(turn);
        in_time(place.turn(None)).await.unwrap();
        assert_eq!(began.elapsed(), secs(9));
    }

    #[tokio::test(start_paused = true)]
    async fn chance_adds_a_little_to_a_rest() {
        let half = Duration::from_millis(500);
        let mut rests = BTreeSet::new();
        for _ in 0..32 {
            let limiter = Limiter::new(Duration::ZERO, 1, &[], half);
            let mut place = limiter.join(Interactive, Zone::Global);
            let mut turn = in_time(place.turn(None)).await.unwrap().unwrap();
            turn.refused(Zone::Global, Some(secs(7)));
            let rest = limiter.rests(Zone::Global);
            assert!((secs(7)..=secs(7) + half).contains(&rest), "{rest:?}");
            rests.insert(rest);
            turn.refused(Zone::Global, Some(secs(300)));
            assert_eq!(limiter.rests(Zone::Global), secs(300));
        }
        assert!(rests.len() > 1);
    }

    #[tokio::test(start_paused = true)]
    async fn turns_run_together_up_to_the_declared_limit() {
        let limiter = Limiter::new(Duration::ZERO, 2, &[], Duration::ZERO);
        let mut places =
            [Background, Background, Interactive].map(|of| limiter.join(of, Zone::Global));
        let [first, second, third] = &mut places;
        let _third = in_time(third.turn(None)).await.unwrap();
        let first = in_time(first.turn(None)).await.unwrap();
        assert!(in_time(second.turn(None)).await.is_none());
        drop(first);
        // The first queued again, behind the second.
        in_time(second.turn(None)).await.unwrap();
    }
}
