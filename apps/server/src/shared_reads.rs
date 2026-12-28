//! One request for a release that several want at once, as the identification of an album
//! and the credits of another may. Each caller keeps what it makes of the reply, and one
//! that is dropped takes the reply from no other. A listener who waits has a request of
//! their own, as it goes before all others and is given up sooner.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use ritornel_source::{
    BoxFuture, CreditDescription, CreditSource, Description, EditionSource, Error, ExternalId,
    Priority, ReleaseCredits,
};
use tokio::sync::watch;
use tokio::task::AbortHandle;

use crate::dispatch::lock;

type Reply = Result<Option<ReleaseCredits>, Error>;

/// A request under way. It ends with the last who waits for it.
#[derive(Debug)]
struct Read {
    priority: Priority,
    reply: watch::Receiver<Option<Reply>>,
    task: AbortHandle,
}

impl Drop for Read {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A source whose releases are asked for once while they are on their way.
#[derive(Debug)]
pub(crate) struct SharedReads {
    source: Arc<dyn CreditSource>,
    under_way: Mutex<HashMap<ExternalId, Weak<Read>>>,
}

impl SharedReads {
    pub(crate) fn of(source: Arc<dyn CreditSource>) -> Self {
        Self {
            source,
            under_way: Mutex::default(),
        }
    }

    /// The request to wait for: one under way that goes no later than this would, or a new
    /// one.
    fn read(&self, release: &ExternalId, priority: Priority) -> Arc<Read> {
        let mut under_way = lock(&self.under_way);
        under_way.retain(|_, read| read.strong_count() > 0);
        let read = under_way.get(release).and_then(Weak::upgrade);
        if let Some(read) = read.filter(|read| read.priority <= priority) {
            return read;
        }
        let (tell, reply) = watch::channel(None);
        let (source, of) = (Arc::clone(&self.source), release.clone());
        // It is nobody's own, so that it goes on without whoever was first.
        let task = tokio::spawn(async move {
            tell.send_replace(Some(source.release_credits(&of, priority).await));
        });
        let read = Arc::new(Read {
            priority,
            reply,
            task: task.abort_handle(),
        });
        under_way.insert(release.clone(), Arc::downgrade(&read));
        read
    }
}

impl CreditSource for SharedReads {
    fn gate(&self) -> Option<&ritornel_source::client::Gate> {
        self.source.gate()
    }

    fn description(&self) -> &Description {
        self.source.description()
    }

    fn credit_description(&self) -> &'static CreditDescription {
        self.source.credit_description()
    }

    fn takes(&self, release: &ExternalId) -> bool {
        self.source.takes(release)
    }

    fn page(&self, release: &ExternalId) -> Option<String> {
        self.source.page(release)
    }

    fn release_credits<'a>(
        &'a self,
        release: &'a ExternalId,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<ReleaseCredits>, Error>> {
        Box::pin(async move {
            if priority == Priority::Interactive {
                return self.source.release_credits(release, priority).await;
            }
            let read = self.read(release, priority);
            let mut reply = read.reply.clone();
            let said = reply.wait_for(Option::is_some).await;
            let said = said.ok().and_then(|said| said.clone());
            said.unwrap_or_else(|| Err(Error::source("the request broke off")))
        })
    }

    fn editions(&self) -> Option<&dyn EditionSource> {
        self.source.editions()
    }

    fn stop(&self) {
        self.source.stop();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ritornel_musicbrainz::MusicBrainz;
    use ritornel_musicbrainz::fake::FakeMusicBrainz;

    use super::*;
    use crate::identifying::tests::{fitting_release, release_id, until};

    struct Rig {
        fake: FakeMusicBrainz,
        shared: Arc<SharedReads>,
        held: Option<std::sync::mpsc::SyncSender<()>>,
    }

    type Asked = tokio::task::JoinHandle<Result<Option<ReleaseCredits>, Error>>;

    impl Rig {
        /// A release that the service is slow to give.
        fn new() -> Self {
            let fake = FakeMusicBrainz::start();
            fake.release(&release_id(1), &fitting_release(&release_id(1)));
            let source = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
            Self {
                held: Some(fake.hold(&release_id(1))),
                shared: Arc::new(SharedReads::of(Arc::new(source))),
                fake,
            }
        }

        fn ask(&self, priority: Priority) -> Asked {
            let shared = Arc::clone(&self.shared);
            tokio::spawn(async move {
                let release = ExternalId::new("musicbrainz:release", release_id(1));
                shared.release_credits(&release, priority).await
            })
        }

        async fn waiting(&self, callers: usize) {
            until("waited for by all", || {
                let under_way = lock(&self.shared.under_way);
                let waiting = under_way.values().map(Weak::strong_count);
                waiting.sum::<usize>() == callers
            })
            .await;
        }
    }

    #[tokio::test]
    async fn two_callers_make_one_request() {
        let mut rig = Rig::new();
        let both = [rig.ask(Priority::InView), rig.ask(Priority::Background)];
        rig.waiting(2).await;
        until("asked", || !rig.fake.seen().is_empty()).await;
        drop(rig.held.take());
        for asked in both {
            assert_eq!(asked.await.unwrap().unwrap().unwrap().title, "Album 1");
        }
        assert_eq!(rig.fake.seen().len(), 1);
        // What is over is not given again.
        rig.ask(Priority::Background).await.unwrap().unwrap();
        assert_eq!(rig.fake.seen().len(), 2);
    }

    #[tokio::test]
    async fn caller_that_is_dropped_leaves_the_other_its_reply() {
        let mut rig = Rig::new();
        let first = rig.ask(Priority::Background);
        rig.waiting(1).await;
        until("asked", || !rig.fake.seen().is_empty()).await;
        let second = rig.ask(Priority::Background);
        rig.waiting(2).await;
        first.abort();
        first.await.unwrap_err();
        drop(rig.held.take());
        let said = tokio::time::timeout(Duration::from_secs(60), second);
        assert!(said.await.unwrap().unwrap().unwrap().is_some());
        assert_eq!(rig.fake.seen().len(), 1);
    }

    /// Nobody waits for it any more.
    #[tokio::test]
    async fn request_ends_with_the_last_caller() {
        let rig = Rig::new();
        let both = [Priority::InView, Priority::Background].map(|of| rig.ask(of));
        rig.waiting(2).await;
        let task = {
            let under_way = lock(&rig.shared.under_way);
            let read = under_way.values().next().unwrap().upgrade().unwrap();
            read.task.clone()
        };
        for asked in both {
            assert!(!task.is_finished());
            asked.abort();
            asked.await.unwrap_err();
        }
        until("ended", || task.is_finished()).await;
    }

    /// A listener is told after 20 seconds that nothing came, which says nothing of a
    /// request that nobody waits at.
    #[tokio::test]
    async fn background_request_outlasts_a_listener_who_gives_up() {
        let mut rig = Rig::new();
        let listener = rig.ask(Priority::Interactive);
        until("asked", || !rig.fake.seen().is_empty()).await;
        let background = rig.ask(Priority::Background);
        rig.waiting(1).await;
        tokio::time::pause();
        tokio::time::advance(ritornel_source::LISTENER_WAITS).await;
        tokio::time::resume();
        listener.await.unwrap().unwrap_err();
        assert!(!background.is_finished());
        drop(rig.held.take());
        assert!(background.await.unwrap().unwrap().is_some());
    }

    /// It would wait behind all that is less urgent.
    #[tokio::test]
    async fn listener_waits_for_no_background_request() {
        let mut rig = Rig::new();
        let background = rig.ask(Priority::Background);
        until("asked", || !rig.fake.seen().is_empty()).await;
        let listener = rig.ask(Priority::Interactive);
        rig.waiting(1).await;
        drop(rig.held.take());
        background.await.unwrap().unwrap();
        listener.await.unwrap().unwrap();
        assert_eq!(rig.fake.seen().len(), 2);
    }
}
