//! One request for a release that several want at once, as the identification of an album
//! and the credits of another may. Each caller keeps what it makes of the reply, and one
//! that is dropped takes the reply from no other.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use ritornel_source::{
    BoxFuture, CreditDescription, CreditSource, Description, EditionSource, Error, ExternalId,
    Priority, ReleaseCredits,
};
use tokio::sync::OnceCell;

use crate::dispatch::lock;

type Read = OnceCell<Result<Option<ReleaseCredits>, Error>>;

/// A source whose releases are asked for once while they are on their way.
#[derive(Debug)]
pub(crate) struct SharedReads {
    source: Arc<dyn CreditSource>,
    under_way: Mutex<HashMap<ExternalId, (Priority, Weak<Read>)>>,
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
        under_way.retain(|_, (_, read)| read.strong_count() > 0);
        let as_urgent = under_way.get(release).filter(|(of, _)| *of <= priority);
        if let Some(read) = as_urgent.and_then(|(_, read)| read.upgrade()) {
            return read;
        }
        let read = Arc::<Read>::default();
        under_way.insert(release.clone(), (priority, Arc::downgrade(&read)));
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
            let read = self.read(release, priority);
            let asked = || self.source.release_credits(release, priority);
            read.get_or_init(asked).await.clone()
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
                under_way
                    .values()
                    .map(|(_, of)| of.strong_count())
                    .sum::<usize>()
                    == callers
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
