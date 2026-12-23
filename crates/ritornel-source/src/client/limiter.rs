//! Whose request starts next, and when. Every request of the client goes
//! through one [`Limiter`], which keeps to the limits the client declares
//! and to any wait the service asks for.

use std::collections::BTreeSet;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use crate::Priority;

/// Hands out turns to send a request: an interactive lookup's before a
/// background one's, and in the order they were asked for among equals.
#[derive(Debug)]
pub(crate) struct Limiter {
    /// The least time between the starts of two requests.
    pace: Duration,
    /// The most requests under way at once.
    concurrency: usize,
    /// Every waiting lookup watches this, and looks again when it changes.
    schedule: watch::Sender<Schedule>,
}

/// A lookup's place in the order: its priority, then when it joined.
type Ticket = (Priority, u64);

#[derive(Debug)]
struct Schedule {
    /// The lookups with no request under way. The first has the next turn.
    waiting: BTreeSet<Ticket>,
    /// How many tickets were given out.
    tickets: u64,
    /// Requests under way.
    running: usize,
    /// When the next request may start, at the earliest.
    next_start: Instant,
}

impl Schedule {
    fn join(&mut self, priority: Priority) -> Ticket {
        self.tickets += 1;
        let ticket = (priority, self.tickets);
        self.waiting.insert(ticket);
        ticket
    }
}

impl Limiter {
    pub(crate) fn new(pace: Duration, concurrency: usize) -> Self {
        Self {
            pace,
            concurrency,
            schedule: watch::Sender::new(Schedule {
                waiting: BTreeSet::new(),
                tickets: 0,
                running: 0,
                next_start: Instant::now(),
            }),
        }
    }

    /// Queues a lookup, which keeps a place until it is dropped.
    pub(crate) fn join(&self, priority: Priority) -> Place<'_> {
        let mut ticket = (priority, 0);
        self.schedule
            .send_modify(|schedule| ticket = schedule.join(priority));
        Place {
            limiter: self,
            ticket,
        }
    }
}

/// A lookup's place in the queue, held for all its requests.
#[derive(Debug)]
pub struct Place<'a> {
    limiter: &'a Limiter,
    ticket: Ticket,
}

impl<'a> Place<'a> {
    /// Waits for this lookup's next turn. The request it is for is under
    /// way until the turn is dropped.
    pub(crate) async fn turn(&mut self) -> Turn<'_, 'a> {
        let Limiter {
            pace,
            concurrency,
            schedule,
        } = self.limiter;
        let mut changes = schedule.subscribe();
        loop {
            // When this lookup may start, once only time is in its way.
            let mut opens = None;
            let started = schedule.send_if_modified(|schedule| {
                if schedule.running >= *concurrency
                    || schedule.waiting.first() != Some(&self.ticket)
                {
                    return false;
                }
                let now = Instant::now();
                if now < schedule.next_start {
                    opens = Some(schedule.next_start);
                    return false;
                }
                schedule.waiting.remove(&self.ticket);
                schedule.running += 1;
                schedule.next_start = now + *pace;
                true
            });
            if started {
                return Turn { place: self };
            }
            // The sender is in the limiter, so it outlives every wait on it.
            if let Some(at) = opens {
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
    /// Starts no request until `delay` from now, whoever it is for.
    pub(crate) fn cool_down(&self, delay: Duration) {
        let until = Instant::now() + delay;
        self.place.limiter.schedule.send_modify(|schedule| {
            schedule.next_start = schedule.next_start.max(until);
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
            place.ticket = schedule.join(place.ticket.0);
        });
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "each test has a runtime")]
mod tests {
    use std::sync::Arc;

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

    fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    async fn ended(asking: Asking) -> Result<usize, Error> {
        until("ended a lookup", || asking.is_finished()).await;
        asking.await.unwrap()
    }

    /// Asks for a thing's first page, and for the next while there is one.
    async fn look_up(client: &Client, thing: &str, priority: Priority) -> Result<usize, Error> {
        let mut place = client.join(priority);
        let mut page = 1;
        loop {
            let reply = client.get(&mut place, &path(thing, page), 1024).await?;
            if reply.body != MORE {
                return Ok(page);
            }
            page += 1;
        }
    }

    fn path(thing: &str, page: usize) -> String {
        format!("{thing}?page={page}")
    }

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

        /// Answers a thing's first page as a busy service from now on.
        fn busy(&self, thing: &str, status: u16, headers: &[(&str, &str)]) {
            self.fake
                .reply(path(thing, 1), status, headers, "slow down");
        }

        fn running(&self) -> usize {
            self.client.limiter.schedule.borrow().running
        }

        /// How many lookups of this priority wait.
        fn waiting(&self, priority: Priority) -> usize {
            let schedule = self.client.limiter.schedule.borrow();
            let of_priority = schedule.waiting.iter().filter(|(of, _)| *of == priority);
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

    /// A busy reply with these headers holds every lookup back for `wait`.
    /// Then those queued meanwhile go in order of priority, and one a
    /// listener asks for goes between the pages of a background one.
    async fn order_after_a_busy_reply(
        status: u16,
        headers: &[(&str, &str)],
        advice: Option<Duration>,
        wait: Duration,
    ) {
        let service = Service::start();
        service.busy(MOSS, status, headers);
        service.reply(FERN, 1, 200, MORE);
        service.reply(FERN, 2, 200, "{}");

        let busy = ended(service.ask(MOSS, Background)).await.unwrap_err();
        assert_eq!(
            busy.to_string(),
            format!("Tin Weather is busy ({status}): ask again later")
        );
        assert_eq!(busy.retry_after(), advice);

        let paged = service.queue(FERN, Background).await;
        let first = service.queue(GLASS, Interactive).await;
        service.starts(2, GLASS, 1, wait).await;
        ended(first).await.unwrap();
        service.starts(3, FERN, 1, wait + secs(1)).await;
        let second = service.queue(HOLLOW, Interactive).await;
        service.starts(4, HOLLOW, 1, wait + secs(2)).await;
        ended(second).await.unwrap();
        service.starts(5, FERN, 2, wait + secs(3)).await;
        assert_eq!(ended(paged).await, Ok(2));
        // The busy lookup was not sent again.
        assert_eq!(service.fake.seen().len(), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn retry_after_in_seconds_holds_every_lookup_back() {
        order_after_a_busy_reply(503, &[("Retry-After", "7")], Some(secs(7)), secs(7)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn retry_after_as_a_date_holds_every_lookup_back() {
        let headers = [
            ("Date", "Wed, 04 Mar 2026 10:00:00 GMT"),
            ("Retry-After", "Wed, 04 Mar 2026 10:01:30 GMT"),
        ];
        order_after_a_busy_reply(429, &headers, Some(secs(90)), secs(90)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn busy_reply_without_advice_leaves_the_pace() {
        order_after_a_busy_reply(429, &[], None, secs(1)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn busy_reply_with_malformed_advice_leaves_the_pace() {
        order_after_a_busy_reply(503, &[("Retry-After", "soon")], None, secs(1)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn advice_shorter_than_the_pace_leaves_the_pace() {
        order_after_a_busy_reply(503, &[("Retry-After", "0")], Some(secs(0)), secs(1)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn busy_later_page_fails_the_lookup_and_holds_the_next_back() {
        let service = Service::start();
        service.reply(FERN, 1, 200, MORE);
        let busy = [("Retry-After", "7")];
        service.fake.reply(path(FERN, 2), 503, &busy, "slow down");
        let paged = service.ask(FERN, Background);
        service.sees(1, FERN, 1).await;
        service.starts(2, FERN, 2, secs(1)).await;
        assert_eq!(ended(paged).await.unwrap_err().retry_after(), Some(secs(7)));
        let next = service.queue(GLASS, Interactive).await;
        service.starts(3, GLASS, 1, secs(8)).await;
        ended(next).await.unwrap();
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
        service.busy(MOSS, 503, &[("Retry-After", "7")]);
        ended(service.ask(MOSS, Background)).await.unwrap_err();
        let cancelled = service.queue(GLASS, Interactive).await;
        let next = service.queue(FERN, Background).await;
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
        let next_start = service.client.limiter.schedule.borrow().next_start;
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
        service.busy(MOSS, 429, &[("Retry-After", "3600")]);
        ended(service.ask(MOSS, Interactive)).await.unwrap_err();
        tokio::time::advance(secs(60)).await;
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
    async fn shorter_cooldown_leaves_a_longer_one() {
        let limiter = Limiter::new(Duration::ZERO, 1);
        let mut place = limiter.join(Interactive);
        let began = Instant::now();
        let turn = in_time(place.turn()).await.unwrap();
        turn.cool_down(secs(7));
        turn.cool_down(secs(2));
        drop(turn);
        in_time(place.turn()).await.unwrap();
        assert_eq!(began.elapsed(), secs(7));
    }

    #[tokio::test(start_paused = true)]
    async fn turns_run_together_up_to_the_declared_limit() {
        let limiter = Limiter::new(Duration::ZERO, 2);
        let mut places = [Background, Background, Interactive].map(|of| limiter.join(of));
        let [first, second, third] = &mut places;
        let _third = in_time(third.turn()).await.unwrap();
        let first = in_time(first.turn()).await.unwrap();
        assert!(in_time(second.turn()).await.is_none());
        drop(first);
        // The first queued again, behind the second.
        in_time(second.turn()).await.unwrap();
    }
}
