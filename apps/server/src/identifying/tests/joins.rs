//! How long the reconciler rests between two looks for artists and albums to join.

use std::sync::atomic::Ordering;

use ritornel_engine::{InvalidationSet, Written};

use super::*;

/// The setting that a look leaves when it finds nothing to join.
const NOTE: &str = "key = 'identity.reconciled'";
/// A little more than the shortest rest.
const SHORT_REST: Duration = Duration::from_secs(31);

/// Albums that MusicBrainz never answers about, so that there are more matches to come for
/// minutes. The senders keep it from answering.
fn busy() -> (Rig, Vec<std::sync::mpsc::SyncSender<()>>) {
    let mut rig = Rig::with("", |music| write_all_tagged(music, 7));
    let held = (1..=7).map(|number| rig.fake.hold(&release_id(number)));
    let held = held.collect();
    rig.start();
    (rig, held)
}

impl Rig {
    fn listener_changes_match(&self, replayed: bool) {
        self.core.reconciler().listener_changed_match(&Written {
            revision: 1,
            catalog_revision: 1,
            result_json: String::new(),
            replayed,
            touched: InvalidationSet::NONE,
        });
    }

    /// Once a short rest is over, has a look take five seconds and does `meanwhile` before
    /// it has read anything. Any note is gone then.
    async fn slow_look(&self, meanwhile: impl FnOnce()) {
        wait_for_plan(&self.core, false).await;
        let (release, held) = std::sync::mpsc::sync_channel::<()>(0);
        let (locked, is_locked) = tokio::sync::oneshot::channel();
        let core = Arc::clone(&self.core);
        let holder = std::thread::spawn(move || {
            let _answering = lock(&core.answering);
            locked.send(()).unwrap();
            let _ = held.recv();
        });
        is_locked.await.unwrap();
        self.pass_time_within_look().await;
        meanwhile();
        drop(release);
        holder.join().unwrap();
        wait_for_plan(&self.core, false).await;
        self.tamper(&format!("DELETE FROM library_setting WHERE {NOTE}"));
    }

    /// Has a look begin, which waits for the lock that is held, and five seconds pass.
    async fn pass_time_within_look(&self) {
        tokio::time::pause();
        tokio::time::advance(SHORT_REST).await;
        tokio::time::resume();
        self.listener_changes_match(false);
        // The loop waits for nothing between taking this and the look.
        let changed = &self.core.reconciler().has_listener_changed_match;
        until("began to look", || !changed.load(Ordering::Acquire)).await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::time::resume();
    }

    fn has_looked(&self) -> bool {
        let library = self.scratch.path().join("data/library.db");
        let db = rusqlite::Connection::open(library).unwrap();
        let sql = format!("SELECT count(*) FROM library_setting WHERE {NOTE}");
        db.query_row(&sql, [], |row| row.get::<_, i64>(0)).unwrap() > 0
    }

    async fn looks(&self) {
        until("looked for joins", || self.has_looked()).await;
    }
}

#[tokio::test]
async fn look_that_took_long_is_followed_by_a_long_rest() {
    let (rig, held) = busy();
    rig.slow_look(|| ()).await;
    rig.pass_time(SHORT_REST).await;
    // An answer that is only given again changes nothing.
    rig.listener_changes_match(true);
    rig.pass_time(SHORT_REST).await;
    assert!(!rig.has_looked());
    drop(held);
    rig.stop().await;
}

#[tokio::test]
async fn listener_ends_a_long_rest_that_is_past_the_shortest() {
    let (rig, held) = busy();
    rig.slow_look(|| ()).await;
    rig.pass_time(SHORT_REST).await;
    assert!(!rig.has_looked());
    rig.listener_changes_match(false);
    rig.looks().await;
    drop(held);
    rig.stop().await;
}

#[tokio::test]
async fn listener_shortens_a_long_rest_that_has_just_begun() {
    let (rig, held) = busy();
    rig.slow_look(|| ()).await;
    rig.listener_changes_match(false);
    wait_for_plan(&rig.core, false).await;
    assert!(!rig.has_looked());
    rig.pass_time(SHORT_REST).await;
    rig.looks().await;
    drop(held);
    rig.stop().await;
}

#[tokio::test]
async fn look_that_failed_is_made_again_after_the_shortest_rest() {
    let (rig, held) = busy();
    rig.slow_look(|| rig.tamper("ALTER TABLE sidecar RENAME TO put_away"))
        .await;
    rig.tamper("ALTER TABLE put_away RENAME TO sidecar");
    rig.pass_time(SHORT_REST).await;
    rig.looks().await;
    drop(held);
    rig.stop().await;
}
