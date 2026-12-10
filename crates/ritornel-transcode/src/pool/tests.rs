use super::*;
use crate::testing::{CountingEntropy, FixedClock};
use crate::{FakeEncoder, GainTag, tests::mp3};
use ritornel_store::{JobStop, ServerStore};
use std::fs;
use std::io;
use std::path::Path;
use std::sync::mpsc;

const WAIT: Duration = Duration::from_secs(60);

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/audio")
        .join(name)
}

struct Setup {
    pool: Arc<TranscodePool>,
    store: Arc<ServerStore>,
    dir: tempfile::TempDir,
}

impl Setup {
    fn new(workers: usize, budget: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            ServerStore::open_in_memory(
                Arc::new(FixedClock::at(100)),
                Arc::new(CountingEntropy::default()),
            )
            .unwrap(),
        );
        let cache = TranscodeCache::open(&store, dir.path(), budget).unwrap();
        let pool =
            TranscodePool::new(store.clone(), cache, NonZeroUsize::new(workers).unwrap()).unwrap();
        Self {
            pool: Arc::new(pool),
            store,
            dir,
        }
    }

    fn job(&self, id: i64) -> JobCancel {
        self.store.job_cancel(id, Arc::default()).unwrap()
    }
}

fn master(n: u8) -> Master {
    let path = fixture("a.flac");
    Master {
        asset: AudioAsset {
            scheme: 1,
            hash: blake3::hash(&[n]),
        },
        facts: FileFacts::of(&path.metadata().unwrap()),
        path,
        gain: Some(GainTags::default()),
    }
}

fn encoding(backend: Arc<dyn Encoder>) -> Encoding {
    Encoding {
        id: backend.probe().unwrap().unwrap(),
        profile: mp3(),
        backend,
    }
}

fn item(n: u8, backend: &Arc<dyn Encoder>) -> EncodeItem {
    EncodeItem {
        master: master(n),
        encoding: encoding(backend.clone()),
    }
}

/// Every item's encode, in order, or the first that failed.
async fn batch<'pool>(
    pool: &'pool TranscodePool,
    items: Vec<EncodeItem>,
    job: &JobCancel,
) -> Result<Vec<Encoded<'pool>>, Arc<Error>> {
    let mut results = Vec::new();
    pool.encode_batch(items, job, |index, result| results.push((index, result)))
        .await?;
    results.sort_unstable_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

struct Started {
    key: blake3::Hash,
    priority: Priority,
    finish: mpsc::Sender<io::Result<()>>,
    thread: std::thread::ThreadId,
}

async fn wait_for_encoder(
    batch: &mut (impl Future + Unpin),
    started: &mut tokio::sync::mpsc::UnboundedReceiver<Started>,
) -> Started {
    tokio::time::timeout(WAIT, async {
        tokio::select! {
            _ = batch => panic!("batch returned before an encode started"),
            started = started.recv() => started.unwrap(),
        }
    })
    .await
    .unwrap()
}

struct Held(tokio::sync::mpsc::UnboundedSender<Started>);

#[expect(clippy::disallowed_methods)]
fn held() -> (
    Arc<dyn Encoder>,
    tokio::sync::mpsc::UnboundedReceiver<Started>,
) {
    let (send, receive) = tokio::sync::mpsc::unbounded_channel();
    (Arc::new(Held(send)), receive)
}

impl Encoder for Held {
    fn probe(&self) -> io::Result<Option<EncoderId>> {
        FakeEncoder.probe()
    }
    fn supports(&self, profile: Profile) -> bool {
        FakeEncoder.supports(profile)
    }
    #[expect(clippy::disallowed_methods)]
    fn encode(
        &self,
        _pcm: Pcm,
        _profile: Profile,
        key: blake3::Hash,
        output: &Path,
        cancel: &AtomicBool,
        priority: Priority,
    ) -> io::Result<()> {
        let (finish, result) = mpsc::channel();
        self.0
            .send(Started {
                key,
                priority,
                finish,
                thread: std::thread::current().id(),
            })
            .unwrap();
        loop {
            super::super::check_cancel(cancel)?;
            match result.recv_timeout(Duration::from_millis(5)) {
                Ok(outcome) => {
                    outcome?;
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => return Err(io::Error::other("test encoder abandoned")),
            }
        }
        fs::copy(fixture("a.mp3"), output)?;
        Ok(())
    }
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn two_workers_encode_together_and_a_third_item_waits() {
    let setup = Setup::new(2, u64::MAX);
    let (encoder, mut started) = held();
    let job = setup.job(1);
    let run = batch(
        &setup.pool,
        (0..3).map(|n| item(n, &encoder)).collect(),
        &job,
    );
    let control = async {
        let a = started.recv().await.unwrap();
        let b = started.recv().await.unwrap();
        assert_ne!(a.thread, b.thread);
        assert_ne!(a.thread, std::thread::current().id());
        assert!(started.try_recv().is_err());
        // An unrelated writer can commit with both encoders still held.
        setup.store.transact(|_, _, _| Ok(())).unwrap();
        b.finish.send(Ok(())).unwrap();
        let c = started.recv().await.unwrap();
        a.finish.send(Ok(())).unwrap();
        c.finish.send(Ok(())).unwrap();
    };
    let (batch, ()) = tokio::time::timeout(WAIT, async { tokio::join!(run, control) })
        .await
        .unwrap();
    let batch = batch.unwrap();
    assert_eq!(batch.len(), 3);
    for (n, encoded) in batch.iter().enumerate() {
        let e = encoding(encoder.clone());
        assert_eq!(
            encoded.entry().key(),
            e.id.derivative_key(master(n as u8).asset, e.profile, GainTags::default())
                .unwrap()
        );
    }
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn a_limited_batch_leaves_the_other_workers_to_others() {
    let setup = Setup::new(2, u64::MAX);
    let (encoder, mut started) = held();
    let fast: Arc<dyn Encoder> = Arc::new(FakeEncoder);
    let (job, other) = (setup.job(1), setup.job(2));
    let mut done = Vec::new();
    let run = setup.pool.encode_batch_limited(
        vec![item(0, &encoder), item(1, &encoder)],
        NonZeroUsize::MIN,
        &job,
        |_, result| done.push(result.unwrap().entry().key()),
    );
    let control = async {
        let first = started.recv().await.unwrap();
        // The second worker takes another's encode from start to finish. A
        // second item of the batch would have been ahead of it, and held.
        batch(&setup.pool, vec![item(2, &fast)], &other)
            .await
            .unwrap();
        assert!(started.try_recv().is_err());
        first.finish.send(Ok(())).unwrap();
        let second = started.recv().await.unwrap();
        second.finish.send(Ok(())).unwrap();
    };
    let (run, ()) = tokio::time::timeout(WAIT, async { tokio::join!(run, control) })
        .await
        .unwrap();
    run.unwrap();
    assert_eq!(done.len(), 2);
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn cancelling_one_job_leaves_its_shared_encode_and_surviving_pin_intact() {
    let setup = Setup::new(1, 0);
    let (encoder, mut started) = held();
    let a = setup.job(1);
    let b = setup.job(2);
    let mut first = Box::pin(batch(&setup.pool, vec![item(0, &encoder)], &a));
    let mut second = Box::pin(batch(&setup.pool, vec![item(0, &encoder)], &b));
    let only = wait_for_encoder(&mut first, &mut started).await;
    assert!(second.as_mut().now_or_never().is_none());
    setup.store.mark_cancelled_for_test(1).unwrap();
    let e = tokio::time::timeout(WAIT, first)
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(&*e, Error::JobStopped(JobStop::Cancelled)));
    only.finish.send(Ok(())).unwrap();
    let survivor = tokio::time::timeout(WAIT, second).await.unwrap().unwrap();
    let path = survivor[0].entry().path().to_owned();
    assert!(path.exists());
    assert!(started.try_recv().is_err());
    // The second batch independently pins a hit, even under a zero-byte budget.
    let another = batch(&setup.pool, vec![item(0, &encoder)], &b)
        .await
        .unwrap();
    drop(survivor);
    assert!(path.exists());
    let pressure = batch(&setup.pool, vec![item(1, &encoder)], &b);
    let complete = async { started.recv().await.unwrap().finish.send(Ok(())).unwrap() };
    let (pressure, ()) = tokio::time::timeout(WAIT, async { tokio::join!(pressure, complete) })
        .await
        .unwrap();
    let pressure = pressure.unwrap();
    let other_path = pressure[0].entry().path().to_owned();
    drop(pressure);
    tokio::time::timeout(WAIT, async {
        while other_path.exists() {
            // sleep: eviction runs on a worker after the last pin drops.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(path.exists(), "the surviving batch must still own its pin");
    drop(another);
    drop(setup.pool);
    assert!(!path.exists());
    assert_eq!(setup.dir.path().join("tmp").read_dir().unwrap().count(), 0);
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn a_shared_error_reaches_both_callers_and_the_next_attempt_can_retry() {
    let setup = Setup::new(1, 0);
    let (encoder, mut started) = held();
    let job = setup.job(1);
    let mut a = Box::pin(batch(&setup.pool, vec![item(0, &encoder)], &job));
    let mut b = Box::pin(batch(&setup.pool, vec![item(0, &encoder)], &job));
    let run = async {
        let once = wait_for_encoder(&mut a, &mut started).await;
        assert!(b.as_mut().now_or_never().is_none());
        once.finish
            .send(Err(io::Error::other("codec failure")))
            .unwrap();
        let a = a.await.unwrap_err();
        assert!(a.to_string().contains("codec failure"));
        let retry = batch(&setup.pool, vec![item(0, &encoder)], &job);
        let control = async {
            started.recv().await.unwrap().finish.send(Ok(())).unwrap();
        };
        tokio::join!(retry, control).0.unwrap();
        // This waiter still receives the original error after the retry succeeded.
        assert!(Arc::ptr_eq(&a, &b.await.unwrap_err()));
    };
    tokio::time::timeout(WAIT, run).await.unwrap();
}

fn transfer(n: u8, audio: TransferAudio, packaging: Packaging) -> TransferItem {
    TransferItem {
        master: master(n),
        audio,
        packaging: Arc::new(packaging),
    }
}

fn titled(title: &str) -> Packaging {
    Packaging {
        tags: Tags {
            title: Some(title.into()),
            replay_gain: GainTags {
                track: GainTag {
                    gain_db: Some(-3.0),
                    peak: Some(0.5),
                },
                ..GainTags::default()
            },
            ..Tags::default()
        },
        cover: None,
        id3v1: false,
        minimal_id3: false,
    }
}

async fn bytes_of(transfer: &PreparedTransfer) -> Vec<u8> {
    let mut bytes = Vec::new();
    transfer
        .reader()
        .await
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    bytes
}

fn scratch_files(setup: &Setup) -> usize {
    setup.dir.path().join("tmp").read_dir().unwrap().count()
}

fn encodes(setup: &Setup) -> i64 {
    setup
        .store
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM transcode_entry WHERE present = 1",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap()
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn retags_share_one_encode_and_each_copy_is_what_it_says() {
    let setup = Setup::new(2, u64::MAX);
    let (encoder, mut started) = held();
    let encode = || TransferAudio::Encode(encoding(encoder.clone()));
    let work = async {
        let one = setup.pool.prepare(transfer(0, encode(), titled("One")));
        let two = setup.pool.prepare(transfer(0, encode(), titled("Two")));
        let control = async {
            started.recv().await.unwrap().finish.send(Ok(())).unwrap();
        };
        let (one, two, ()) = tokio::join!(one, two, control);
        let (one, two) = (one.unwrap(), two.unwrap());
        assert_ne!(one.digest, two.digest);
        assert_ne!(one.id(), two.id());
        assert!(started.try_recv().is_err());
        for copy in [&one, &two] {
            let bytes = bytes_of(copy).await;
            assert_eq!(copy.bytes, bytes.len() as u64);
            assert_eq!(copy.digest, blake3::hash(&bytes));
            assert_eq!(copy.codec(), Codec::Mp3);
            // A short file's sample is all of it.
            assert_eq!(copy.sampled, copy.digest);
        }
        // Made again later, the copy is the same bytes.
        let again = setup
            .pool
            .prepare(transfer(0, encode(), titled("One")))
            .await
            .unwrap();
        assert_eq!(again.digest, one.digest);
    };
    tokio::time::timeout(WAIT, work).await.unwrap();
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn gain_in_the_audio_is_not_tagged_as_well() {
    let setup = Setup::new(1, u64::MAX);
    let (encoder, mut started) = held();
    let mut baked = encoding(encoder.clone());
    baked.profile.dsp.replay_gain = ReplayGain::Track;
    let tagged = encoding(encoder);
    let mut copies = Vec::new();
    for encoding in [baked.clone(), tagged] {
        let run = setup
            .pool
            .prepare(transfer(0, TransferAudio::Encode(encoding), titled("One")));
        let control = async { started.recv().await.unwrap().finish.send(Ok(())).unwrap() };
        let (copy, ()) = tokio::time::timeout(WAIT, async { tokio::join!(run, control) })
            .await
            .unwrap();
        copies.push(bytes_of(&copy.unwrap()).await);
    }
    let says = |bytes: &[u8]| {
        bytes
            .windows(21)
            .any(|part| part == b"REPLAYGAIN_TRACK_GAIN")
    };
    assert_eq!((says(&copies[0]), says(&copies[1])), (false, true));

    // A gain that has not been read is not taken for none.
    let mut unread = transfer(0, TransferAudio::Encode(baked), titled("One"));
    unread.master.gain = None;
    assert!(setup.pool.prepare(unread).await.is_err());
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn a_transfer_owns_its_file_and_a_reader_holds_it() {
    let setup = Setup::new(1, 0);
    let flac = || transfer(0, TransferAudio::PassThrough(Codec::Flac), titled("One"));
    let copy = setup.pool.prepare(flac()).await.unwrap();
    assert_eq!(scratch_files(&setup), 1);
    let first = bytes_of(&copy).await;
    // A reader that has ended leaves the file to the next.
    assert_eq!(scratch_files(&setup), 1);
    assert_eq!(bytes_of(&copy).await, first);
    let mut reader = copy.reader().await.unwrap();
    drop(copy);
    assert_eq!(scratch_files(&setup), 1);
    let mut held = Vec::new();
    reader.seek(SeekFrom::Start(100)).unwrap();
    reader.read_to_end(&mut held).unwrap();
    assert_eq!(held, first[100..]);
    drop(reader);
    assert_eq!(scratch_files(&setup), 0);
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn a_copy_whose_file_has_gone_is_made_again_only_if_it_is_the_same() {
    let setup = Setup::new(1, 0);
    let path = setup.dir.path().join("master.flac");
    fs::copy(fixture("a.flac"), &path).unwrap();
    let mut item = transfer(0, TransferAudio::PassThrough(Codec::Flac), titled("One"));
    item.master.facts = FileFacts::of(&path.metadata().unwrap());
    item.master.path = path.clone();
    let copy = setup.pool.prepare(item).await.unwrap();
    let first = bytes_of(&copy).await;
    let lose = || {
        for entry in setup.dir.path().join("tmp").read_dir().unwrap() {
            fs::remove_file(entry.unwrap().path().join("audio.part")).unwrap();
        }
    };
    lose();
    assert_eq!(bytes_of(&copy).await, first);
    lose();
    fs::copy(fixture("b.flac"), &path).unwrap();
    assert!(matches!(
        copy.reader().await.unwrap_err(),
        TransferError::Changed
    ));
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn a_copy_a_reader_holds_still_counts_among_those_that_stand() {
    let setup = Setup::new(1, 0);
    let flac = |n| transfer(n, TransferAudio::PassThrough(Codec::Flac), titled("One"));
    let mut standing = Vec::new();
    for n in 0..PREPARED {
        standing.push(setup.pool.prepare(flac(n as u8)).await.unwrap());
    }
    let last = standing.pop().unwrap();
    let reader = last.reader().await.unwrap();
    drop(last);
    // Its transfer has ended, and its file is still on the disk.
    assert_eq!(scratch_files(&setup), PREPARED);
    let mut more = Box::pin(setup.pool.prepare(flac(90)));
    assert!(more.as_mut().now_or_never().is_none());
    assert_eq!(scratch_files(&setup), PREPARED);
    drop(reader);
    let _more = tokio::time::timeout(WAIT, more).await.unwrap().unwrap();
    assert_eq!(scratch_files(&setup), PREPARED);
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn readers_of_a_lost_copy_share_the_one_that_is_made_again() {
    let setup = Setup::new(2, 0);
    let flac = transfer(0, TransferAudio::PassThrough(Codec::Flac), titled("One"));
    let copy = setup.pool.prepare(flac).await.unwrap();
    let first = bytes_of(&copy).await;
    for entry in setup.dir.path().join("tmp").read_dir().unwrap() {
        fs::remove_file(entry.unwrap().path().join("audio.part")).unwrap();
    }
    let (one, two, three) = tokio::time::timeout(WAIT, async {
        tokio::join!(copy.reader(), copy.reader(), copy.reader())
    })
    .await
    .unwrap();
    let mut readers = [one.unwrap(), two.unwrap(), three.unwrap()];
    for pair in readers.windows(2) {
        assert!(Arc::ptr_eq(&pair[0].scratch, &pair[1].scratch));
    }
    for reader in &mut readers {
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, first);
    }
    assert_eq!(scratch_files(&setup), 1);
    // It stands in the place of the one that was lost: no other is taken.
    assert_eq!(
        setup.pool.context.prepared.available_permits(),
        PREPARED - 1
    );
    drop(readers);
    drop(copy);
    assert_eq!(setup.pool.context.prepared.available_permits(), PREPARED);
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn a_rebuild_that_was_abandoned_keeps_its_place_until_its_worker_is_done() {
    let setup = Setup::new(2, 0);
    let flac = |n| transfer(n, TransferAudio::PassThrough(Codec::Flac), titled("One"));
    let context = setup.pool.context.clone();
    let free = || context.prepared.available_permits();
    let copy = setup.pool.prepare(flac(0)).await.unwrap();
    let first = bytes_of(&copy).await;
    let lost = copy.scratch.lock().unwrap().as_ref().unwrap().file();
    let mut others = Vec::new();
    for n in 1..PREPARED {
        others.push(setup.pool.prepare(flac(n as u8)).await.unwrap());
    }
    fs::remove_file(lost).unwrap();

    let (begin, mut begun) = tokio::sync::mpsc::unbounded_channel();
    let (finish, finished) = mpsc::channel::<()>();
    *context.before_copy.lock().unwrap() = Some(Box::new(move || {
        begin.send(()).unwrap();
        let _ = finished.recv_timeout(WAIT);
    }));
    let mut abandoned = Box::pin(copy.reader());
    tokio::time::timeout(WAIT, async {
        tokio::select! {
            _ = &mut abandoned => panic!("the copy was made while its worker was held"),
            begun = begun.recv() => begun.unwrap(),
        }
    })
    .await
    .unwrap();
    drop(abandoned);

    // The worker has the place, so one who asks again makes nothing yet: a
    // task given to the other worker after it comes first.
    let again = Arc::new(AtomicBool::new(false));
    let saw = again.clone();
    *context.before_copy.lock().unwrap() =
        Some(Box::new(move || saw.store(true, Ordering::Release)));
    let mut retry = Box::pin(copy.reader());
    assert!(retry.as_mut().now_or_never().is_none());
    tokio::time::timeout(
        WAIT,
        context.workers.run(None, Priority::Background, |_| Ok(())),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!again.load(Ordering::Acquire));
    assert_eq!(free(), 0);
    assert!(scratch_files(&setup) <= PREPARED);

    finish.send(()).unwrap();
    let mut reader = tokio::time::timeout(WAIT, retry).await.unwrap().unwrap();
    assert!(again.load(Ordering::Acquire));
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, first);
    assert_eq!((free(), scratch_files(&setup)), (0, PREPARED));
}

// What is open can be unlinked, and stays on the disk.
#[cfg(unix)]
#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn a_lost_copy_a_reader_has_open_counts_beside_the_one_made_again() {
    let setup = Setup::new(1, 0);
    let flac = |n| transfer(n, TransferAudio::PassThrough(Codec::Flac), titled("One"));
    let free = || setup.pool.context.prepared.available_permits();
    let lose = || {
        for entry in setup.dir.path().join("tmp").read_dir().unwrap() {
            let file = entry.unwrap().path().join("audio.part");
            fs::remove_file(file).unwrap();
        }
    };
    let copy = setup.pool.prepare(flac(0)).await.unwrap();
    let mut old = copy.reader().await.unwrap();
    assert_eq!(free(), PREPARED - 1);
    lose();
    let mut new = copy.reader().await.unwrap();
    assert!(!Arc::ptr_eq(&old.scratch, &new.scratch));
    assert_eq!(free(), PREPARED - 2);
    let (mut lost, mut made) = (Vec::new(), Vec::new());
    old.read_to_end(&mut lost).unwrap();
    new.read_to_end(&mut made).unwrap();
    assert_eq!(lost, made);
    drop(old);
    assert_eq!(free(), PREPARED - 1);
    drop(new);

    // With every other place taken it waits only for its own reader.
    let others: Vec<_> = futures_util::future::try_join_all(
        (1..PREPARED).map(|n| setup.pool.prepare(flac(n as u8))),
    )
    .await
    .unwrap();
    let held = copy.reader().await.unwrap();
    lose();
    let mut again = Box::pin(copy.reader());
    assert!(again.as_mut().now_or_never().is_none());
    drop(held);
    let reader = tokio::time::timeout(WAIT, again).await.unwrap().unwrap();
    drop(reader);
    // With none open it takes its own place, at capacity too.
    let copy_file = copy.scratch.lock().unwrap().as_ref().unwrap().file();
    fs::remove_file(copy_file).unwrap();
    assert_eq!(free(), 0);
    let _reader = tokio::time::timeout(WAIT, copy.reader())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(free(), 0);
    drop(others);
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn an_encode_is_held_until_its_own_transfer_ends_and_only_a_few_stand_at_once() {
    let setup = Setup::new(1, 0);
    let fast: Arc<dyn Encoder> = Arc::new(Copies);
    let encode = |n| {
        transfer(
            n,
            TransferAudio::Encode(encoding(fast.clone())),
            titled("One"),
        )
    };
    let mut standing = Vec::new();
    for n in 0..PREPARED {
        standing.push(setup.pool.prepare(encode(n as u8)).await.unwrap());
    }
    assert_eq!(encodes(&setup), PREPARED as i64);
    assert_eq!(scratch_files(&setup), PREPARED);
    let mut more = Box::pin(setup.pool.prepare(encode(90)));
    assert!(more.as_mut().now_or_never().is_none());
    assert_eq!(scratch_files(&setup), PREPARED);
    drop(standing.pop());
    standing.push(tokio::time::timeout(WAIT, more).await.unwrap().unwrap());
    tokio::time::timeout(WAIT, async {
        while encodes(&setup) != PREPARED as i64 {
            // sleep: the hold is let go, and the encode evicted, on a worker.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    drop(standing);
    assert_eq!(scratch_files(&setup), 0);
    let Setup { pool, store, .. } = setup;
    drop(pool);
    let left: i64 = store
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM transcode_entry WHERE present = 1",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(left, 0);
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn a_window_is_as_much_as_may_stand_now_and_never_waits_while_it_holds_any() {
    let setup = Setup::new(1, 0);
    let fast: Arc<dyn Encoder> = Arc::new(Copies);
    let item = |n| {
        transfer(
            n,
            TransferAudio::Encode(encoding(fast.clone())),
            titled("One"),
        )
    };
    let window = || (0..9).map(item).collect::<Vec<_>>();
    let first = setup.pool.prepare_window(window()).await;
    assert_eq!(first.len(), SYNC_WINDOW);
    // Another device's run has what is left, and neither waits for the other.
    let second = setup.pool.prepare_window(window()).await;
    assert_eq!(second.len(), PREPARED - SYNC_WINDOW);
    assert!(second.iter().all(Result::is_ok));
    assert!(setup.pool.prepare_ahead(item(9)).await.is_none());
    // One that holds nothing waits until any is let go.
    let mut third = Box::pin(setup.pool.prepare_window(window()));
    assert!(third.as_mut().now_or_never().is_none());
    drop(second);
    let third = tokio::time::timeout(WAIT, third).await.unwrap();
    assert_eq!(third.len(), PREPARED - SYNC_WINDOW);
    assert!(setup.pool.prepare_window(Vec::new()).await.is_empty());
}

/// An encoder whose encode is a file that can be tagged.
struct Copies;
impl Encoder for Copies {
    fn probe(&self) -> io::Result<Option<EncoderId>> {
        FakeEncoder.probe()
    }
    fn supports(&self, profile: Profile) -> bool {
        FakeEncoder.supports(profile)
    }
    fn encode(
        &self,
        _: Pcm,
        _: Profile,
        _: blake3::Hash,
        output: &Path,
        _: &AtomicBool,
        _: Priority,
    ) -> io::Result<()> {
        fs::copy(fixture("a.mp3"), output).map(|_| ())
    }
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn one_failed_track_says_nothing_of_the_others() {
    let setup = Setup::new(1, u64::MAX);
    let fast: Arc<dyn Encoder> = Arc::new(FakeEncoder);
    let job = setup.job(1);
    let mut absent = item(1, &fast);
    absent.master.path = setup.dir.path().join("offline.flac");
    let mut results = [None, None, None];
    setup
        .pool
        .encode_batch(
            vec![item(0, &fast), absent, item(2, &fast)],
            &job,
            |index, result| results[index] = Some(result.map(|e| e.entry().key())),
        )
        .await
        .unwrap();
    let ok: Vec<bool> = results
        .iter()
        .map(|result| result.as_ref().unwrap().is_ok())
        .collect();
    assert_eq!(ok, [true, false, true]);
}

#[cfg(unix)]
#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn the_last_waiter_cancels_and_reaps_the_cli_and_removes_all_staging() {
    use rustix::process::{Pid, WaitOptions, waitpid};
    use std::process::Command;
    struct SleepingCli(PathBuf);
    impl Encoder for SleepingCli {
        fn probe(&self) -> io::Result<Option<EncoderId>> {
            FakeEncoder.probe()
        }
        fn supports(&self, p: Profile) -> bool {
            FakeEncoder.supports(p)
        }
        fn encode(
            &self,
            pcm: Pcm,
            p: Profile,
            _: blake3::Hash,
            out: &Path,
            cancel: &AtomicBool,
            priority: Priority,
        ) -> io::Result<()> {
            use super::super::cli::{Feed, encode, from_stdin};
            encode(
                Command::new("sh")
                    .args(["-c", r#"echo $$ > "$0"; exec sleep 300"#])
                    .arg(&self.0),
                from_stdin,
                Feed {
                    pcm,
                    profile: p,
                    samples: super::super::quantise::Quantiser::wide(),
                },
                out,
                cancel,
                priority,
            )
        }
    }
    let setup = Setup::new(1, 0);
    let marker = setup.dir.path().join("pid");
    let encoder: Arc<dyn Encoder> = Arc::new(SleepingCli(marker.clone()));
    let job = setup.job(10);
    let items = vec![item(0, &encoder), item(1, &encoder)];
    let mut run = Box::pin(batch(&setup.pool, items, &job));
    let read_pid = async {
        loop {
            if let Ok(pid) = fs::read_to_string(&marker)
                && let Ok(pid) = pid.trim().parse::<i32>()
            {
                break pid;
            }
            // sleep: the child announces that it is running by writing its pid file.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let pid = tokio::time::timeout(WAIT, async {
        tokio::select! {
            _ = &mut run => panic!("encoder exited before announcing its pid"),
            pid = read_pid => pid,
        }
    })
    .await
    .unwrap();
    setup.store.mark_cancelled_for_test(10).unwrap();
    assert!(matches!(
        &*tokio::time::timeout(WAIT, run).await.unwrap().unwrap_err(),
        Error::JobStopped(JobStop::Cancelled)
    ));
    assert_eq!(setup.pool.cache().active_pins(), 0);
    drop(setup.pool);
    let child = Pid::from_raw(pid).unwrap();
    assert_eq!(
        waitpid(Some(child), WaitOptions::NOHANG).unwrap_err(),
        rustix::io::Errno::CHILD
    );
    assert_eq!(setup.dir.path().join("tmp").read_dir().unwrap().count(), 0);
    let entries: i64 = setup
        .store
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM transcode_entry WHERE present = 1",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(entries, 0);
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn dropping_an_incomplete_batch_releases_earlier_results_and_stops_the_last_encode() {
    let setup = Setup::new(1, 0);
    let job = setup.job(1);
    let (held, mut started) = held();
    let fast: Arc<dyn Encoder> = Arc::new(FakeEncoder);
    let mut progress = Vec::new();
    let mut held_results = Vec::new();
    let mut run = Box::pin(setup.pool.encode_batch(
        vec![item(0, &fast), item(1, &held)],
        &job,
        |index, result| {
            progress.push(index);
            held_results.push(result);
        },
    ));
    let _hold = tokio::time::timeout(WAIT, async {
        tokio::select! {
            result = &mut run => panic!("batch ended before the second encoder was released: {result:?}"),
            running = started.recv() => running.unwrap(),
        }
    })
    .await
    .unwrap();
    drop(run);
    assert_eq!(progress, [0]);
    drop(held_results);
    tokio::time::timeout(WAIT, async {
        loop {
            let count: i64 = setup
                .store
                .read(|db| {
                    Ok(db.query_row(
                        "SELECT count(*) FROM transcode_entry WHERE present = 1",
                        [],
                        |row| row.get(0),
                    )?)
                })
                .unwrap();
            if count == 0 && setup.dir.path().join("tmp").read_dir().unwrap().count() == 0 {
                break;
            }
            // sleep: the abandoned worker must unwind and drain its queued pin release.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn closing_the_pool_reports_a_failed_deferred_eviction() {
    let setup = Setup::new(1, 0);
    let fast: Arc<dyn Encoder> = Arc::new(FakeEncoder);
    let job = setup.job(1);
    let made = batch(&setup.pool, vec![item(0, &fast)], &job)
        .await
        .unwrap();
    let path = made[0].entry().path().to_owned();
    fs::remove_file(&path).unwrap();
    fs::create_dir(path).unwrap();
    drop(made);
    assert!(matches!(
        Arc::into_inner(setup.pool).unwrap().close(),
        Err(Error::Io(_))
    ));
    let indexed: i64 = setup
        .store
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM transcode_entry WHERE present = 1",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(indexed, 1, "an unsuccessful unlink must be retryable");
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn cached_audio_is_available_with_every_encoder_busy() {
    let setup = Setup::new(1, u64::MAX);
    let job = setup.job(1);
    let fast: Arc<dyn Encoder> = Arc::new(FakeEncoder);
    let cached = vec![item(0, &fast)];
    let first = batch(&setup.pool, cached.clone(), &job).await.unwrap();
    let (encoder, mut started) = held();
    let mut busy = Box::pin(batch(&setup.pool, vec![item(2, &encoder)], &job));
    let active = wait_for_encoder(&mut busy, &mut started).await;
    let hit = tokio::time::timeout(WAIT, batch(&setup.pool, cached, &job))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(hit[0].entry().key(), first[0].entry().key());
    active.finish.send(Ok(())).unwrap();
    busy.await.unwrap();
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn a_retry_waits_for_cleanup_while_another_track_can_be_copied() {
    struct Unwind {
        encoder: Held,
        unwinding: tokio::sync::mpsc::UnboundedSender<mpsc::Sender<()>>,
    }
    impl Encoder for Unwind {
        fn probe(&self) -> io::Result<Option<EncoderId>> {
            self.encoder.probe()
        }
        fn supports(&self, profile: Profile) -> bool {
            self.encoder.supports(profile)
        }
        fn encode(
            &self,
            pcm: Pcm,
            p: Profile,
            k: blake3::Hash,
            out: &Path,
            cancel: &AtomicBool,
            priority: Priority,
        ) -> io::Result<()> {
            let result = self.encoder.encode(pcm, p, k, out, cancel, priority);
            if cancel.load(Ordering::Acquire) {
                let (release, wait) = mpsc::channel();
                self.unwinding.send(release).unwrap();
                let _ = wait.recv_timeout(WAIT);
            }
            result
        }
    }
    let setup = Setup::new(2, 0);
    let job = setup.job(1);
    let (start, mut started) = tokio::sync::mpsc::unbounded_channel();
    let (unwinding, mut stopped) = tokio::sync::mpsc::unbounded_channel();
    let encoder: Arc<dyn Encoder> = Arc::new(Unwind {
        encoder: Held(start),
        unwinding,
    });
    let mut old = Box::pin(batch(&setup.pool, vec![item(0, &encoder)], &job));
    let _old = wait_for_encoder(&mut old, &mut started).await;
    drop(old);
    let release = tokio::time::timeout(WAIT, stopped.recv())
        .await
        .unwrap()
        .unwrap();
    let mut retry = Box::pin(batch(&setup.pool, vec![item(0, &encoder)], &job));
    assert!(retry.as_mut().now_or_never().is_none());
    let flac = |n| transfer(n, TransferAudio::PassThrough(Codec::Flac), titled("One"));
    let other = setup.pool.prepare(flac(1));
    tokio::time::timeout(WAIT, other).await.unwrap().unwrap();
    assert!(started.try_recv().is_err());
    release.send(()).unwrap();
    let active = wait_for_encoder(&mut retry, &mut started).await;
    // Tag a copy while the second encode is still consuming its worker.
    tokio::time::timeout(WAIT, setup.pool.prepare(flac(2)))
        .await
        .unwrap()
        .unwrap();
    active.finish.send(Ok(())).unwrap();
    retry.await.unwrap();
}

async fn wait_for_queued(workers: &Workers, interactive: usize, background: usize) {
    tokio::time::timeout(WAIT, async {
        while workers.queued() != (interactive, background) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[expect(clippy::disallowed_methods)]
fn spawn_encode(
    pool: &Arc<TranscodePool>,
    encode_item: EncodeItem,
    priority: Priority,
) -> tokio::task::JoinHandle<Result<blake3::Hash, Arc<Error>>> {
    let pool = pool.clone();
    tokio::spawn(async move {
        pool.encode(encode_item, priority)
            .await
            .map(|e| e.entry().key())
    })
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn interactive_encode_jumps_ahead_of_queued_background_work() {
    let setup = Setup::new(1, u64::MAX);
    let (encoder, mut started) = held();
    let key_of = |n| {
        let it = item(n, &encoder);
        it.encoding.derivative(&it.master).unwrap().key
    };

    // Occupy the single worker with track 0, then queue background tracks 1 and 2.
    let mut bg0 = Box::pin(setup.pool.encode(item(0, &encoder), Priority::Background));
    let active0 = wait_for_encoder(&mut bg0, &mut started).await;
    assert_eq!(active0.key, key_of(0));
    assert_eq!(active0.priority, Priority::Background);

    let bg1_task = spawn_encode(&setup.pool, item(1, &encoder), Priority::Background);
    let bg2_task = spawn_encode(&setup.pool, item(2, &encoder), Priority::Background);
    wait_for_queued(&setup.pool.context.workers, 0, 2).await;

    // Queue an interactive encode for track 3 while the worker is still busy.
    let fg_task = spawn_encode(&setup.pool, item(3, &encoder), Priority::Interactive);
    wait_for_queued(&setup.pool.context.workers, 1, 2).await;

    // Release track 0: interactive track 3 must run before queued background tracks 1 and 2.
    active0.finish.send(Ok(())).unwrap();
    bg0.await.unwrap();

    let active3 = tokio::time::timeout(WAIT, started.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active3.key, key_of(3));
    assert_eq!(active3.priority, Priority::Interactive);
    active3.finish.send(Ok(())).unwrap();
    assert_eq!(fg_task.await.unwrap().unwrap(), key_of(3));

    // Remaining background tracks then drain at Background priority.
    let active1 = tokio::time::timeout(WAIT, started.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active1.priority, Priority::Background);
    active1.finish.send(Ok(())).unwrap();
    let active2 = tokio::time::timeout(WAIT, started.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active2.priority, Priority::Background);
    active2.finish.send(Ok(())).unwrap();

    assert_eq!(bg1_task.await.unwrap().unwrap(), key_of(1));
    assert_eq!(bg2_task.await.unwrap().unwrap(), key_of(2));
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn interactive_caller_promotes_matching_queued_background_flight() {
    let setup = Setup::new(1, u64::MAX);
    let (encoder, mut started) = held();
    let key_of = |n| {
        let it = item(n, &encoder);
        it.encoding.derivative(&it.master).unwrap().key
    };

    let mut bg0 = Box::pin(setup.pool.encode(item(0, &encoder), Priority::Background));
    let active0 = wait_for_encoder(&mut bg0, &mut started).await;

    let bg1 = spawn_encode(&setup.pool, item(1, &encoder), Priority::Background);
    wait_for_queued(&setup.pool.context.workers, 0, 1).await;
    let bg2 = spawn_encode(&setup.pool, item(2, &encoder), Priority::Background);
    wait_for_queued(&setup.pool.context.workers, 0, 2).await;

    // Interactive caller asks for track 2, which is behind track 1 in the background queue.
    let fg2 = spawn_encode(&setup.pool, item(2, &encoder), Priority::Interactive);
    wait_for_queued(&setup.pool.context.workers, 1, 1).await;

    // Track 2 must jump ahead of track 1 and run once with Interactive priority.
    active0.finish.send(Ok(())).unwrap();
    bg0.await.unwrap();

    let next = tokio::time::timeout(WAIT, started.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.key, key_of(2));
    assert_eq!(next.priority, Priority::Interactive);
    next.finish.send(Ok(())).unwrap();

    assert_eq!(fg2.await.unwrap().unwrap(), key_of(2));
    assert_eq!(bg2.await.unwrap().unwrap(), key_of(2));

    let last = tokio::time::timeout(WAIT, started.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(last.key, key_of(1));
    assert_eq!(last.priority, Priority::Background);
    last.finish.send(Ok(())).unwrap();
    assert_eq!(bg1.await.unwrap().unwrap(), key_of(1));
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn cancelled_interactive_waiter_never_leaks_worker_permit() {
    let setup = Setup::new(1, u64::MAX);
    let (encoder, mut started) = held();

    let mut bg0 = Box::pin(setup.pool.encode(item(0, &encoder), Priority::Background));
    let active0 = wait_for_encoder(&mut bg0, &mut started).await;

    let fg = spawn_encode(&setup.pool, item(1, &encoder), Priority::Interactive);
    wait_for_queued(&setup.pool.context.workers, 1, 0).await;
    let bg2 = spawn_encode(&setup.pool, item(2, &encoder), Priority::Background);
    wait_for_queued(&setup.pool.context.workers, 1, 1).await;

    // Abort the queued interactive waiter before track 0 releases its permit.
    fg.abort();
    let _ = fg.await;

    active0.finish.send(Ok(())).unwrap();
    bg0.await.unwrap();

    // Background track 2 must still acquire the worker permit without hanging.
    let active2 = tokio::time::timeout(WAIT, started.recv())
        .await
        .unwrap()
        .unwrap();
    active2.finish.send(Ok(())).unwrap();
    bg2.await.unwrap().unwrap();
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn dropping_waiter_after_permit_handoff_passes_slot_to_next_waiter() {
    let setup = Setup::new(1, u64::MAX);
    let (encoder, mut started) = held();

    let mut bg0 = Box::pin(setup.pool.encode(item(0, &encoder), Priority::Background));
    let active0 = wait_for_encoder(&mut bg0, &mut started).await;

    // Pin un-spawned futures so poll timing stays deterministic.
    let mut fg = Box::pin(setup.pool.encode(item(1, &encoder), Priority::Interactive));
    let mut bg2 = Box::pin(setup.pool.encode(item(2, &encoder), Priority::Background));
    tokio::time::timeout(WAIT, async {
        loop {
            let _ = fg.as_mut().now_or_never();
            let _ = bg2.as_mut().now_or_never();
            if setup.pool.context.workers.queued() == (1, 1) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    // Release track 0 so its WorkerPermit is sent into `fg`'s oneshot channel,
    // then drop `fg` before polling it again.
    active0.finish.send(Ok(())).unwrap();
    bg0.await.unwrap();
    tokio::time::timeout(WAIT, async {
        while setup.pool.context.workers.queued().0 != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(fg);

    // Dropping `fg` must drop the buffered WorkerPermit and pass the slot to `bg2`.
    let active2 = wait_for_encoder(&mut bg2, &mut started).await;
    active2.finish.send(Ok(())).unwrap();
    bg2.await.unwrap();
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn background_retry_after_failed_interactive_flight_resets_priority() {
    let setup = Setup::new(1, u64::MAX);
    let (encoder, mut started) = held();

    let mut failed_fg = Box::pin(setup.pool.encode(item(0, &encoder), Priority::Interactive));
    let active = wait_for_encoder(&mut failed_fg, &mut started).await;
    assert_eq!(active.priority, Priority::Interactive);
    active
        .finish
        .send(Err(io::Error::other("transient encoder error")))
        .unwrap();
    assert!(failed_fg.await.is_err());

    // A subsequent Background retry on the same key must reset to Background priority.
    let mut retry_bg = Box::pin(setup.pool.encode(item(0, &encoder), Priority::Background));
    let next = wait_for_encoder(&mut retry_bg, &mut started).await;
    assert_eq!(next.priority, Priority::Background);
    next.finish.send(Ok(())).unwrap();
    retry_bg.await.unwrap();
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn interactive_join_during_per_key_unwind_elevates_replacement_flight() {
    struct Unwind {
        encoder: Held,
        unwinding: tokio::sync::mpsc::UnboundedSender<mpsc::Sender<()>>,
    }
    impl Encoder for Unwind {
        fn probe(&self) -> io::Result<Option<EncoderId>> {
            self.encoder.probe()
        }
        fn supports(&self, profile: Profile) -> bool {
            self.encoder.supports(profile)
        }
        fn encode(
            &self,
            pcm: Pcm,
            p: Profile,
            k: blake3::Hash,
            out: &Path,
            cancel: &AtomicBool,
            priority: Priority,
        ) -> io::Result<()> {
            let result = self.encoder.encode(pcm, p, k, out, cancel, priority);
            if cancel.load(Ordering::Acquire) {
                let (release, wait) = mpsc::channel();
                self.unwinding.send(release).unwrap();
                let _ = wait.recv_timeout(WAIT);
            }
            result
        }
    }

    let setup = Setup::new(2, u64::MAX);
    let (start, mut started) = tokio::sync::mpsc::unbounded_channel();
    let (unwinding, mut stopped) = tokio::sync::mpsc::unbounded_channel();
    let encoder: Arc<dyn Encoder> = Arc::new(Unwind {
        encoder: Held(start),
        unwinding,
    });

    let mut old = Box::pin(setup.pool.encode(item(0, &encoder), Priority::Background));
    let _old = wait_for_encoder(&mut old, &mut started).await;
    drop(old);
    let release = tokio::time::timeout(WAIT, stopped.recv())
        .await
        .unwrap()
        .unwrap();

    // Background retry blocks on `KeyWork.gate` while the cancelled flight unwinds;
    // polling each pinned future in order guarantees `bg_retry` creates the flight
    // and `fg_join` elevates it before the unwinding flight releases the gate.
    let mut bg_retry = Box::pin(setup.pool.encode(item(0, &encoder), Priority::Background));
    assert!(bg_retry.as_mut().now_or_never().is_none());
    let mut fg_join = Box::pin(setup.pool.encode(item(0, &encoder), Priority::Interactive));
    assert!(fg_join.as_mut().now_or_never().is_none());
    release.send(()).unwrap();

    let (active, (bg_res, fg_res)) = tokio::time::timeout(WAIT, async {
        let drive = async { tokio::join!(bg_retry, fg_join) };
        let control = async {
            let active = started.recv().await.unwrap();
            assert_eq!(active.priority, Priority::Interactive);
            active.finish.send(Ok(())).unwrap();
            active.priority
        };
        let (res, priority) = tokio::join!(drive, control);
        (priority, res)
    })
    .await
    .unwrap();
    assert_eq!(active, Priority::Interactive);
    bg_res.unwrap();
    fg_res.unwrap();
}

#[expect(clippy::disallowed_methods)]
#[tokio::test]
async fn transfer_and_promoted_lookup_jump_queued_background_index_work() {
    let setup = Setup::new(1, u64::MAX);
    let fast: Arc<dyn Encoder> = Arc::new(FakeEncoder);
    let key = setup
        .pool
        .encode(item(0, &fast), Priority::Background)
        .await
        .unwrap()
        .entry()
        .key();

    // Hold the single index thread busy so subsequent index tasks queue behind it.
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let blocker = tokio::spawn({
        let ctx = setup.pool.context.clone();
        async move {
            ctx.index
                .run(None, Priority::Background, move |_| {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv_timeout(WAIT);
                    Ok(())
                })
                .await
        }
    });
    tokio::time::timeout(WAIT, entered_rx)
        .await
        .unwrap()
        .unwrap();

    let order = Arc::new(Mutex::new(Vec::new()));
    let bg_index = tokio::spawn({
        let ctx = setup.pool.context.clone();
        let order = order.clone();
        async move {
            ctx.index
                .run(None, Priority::Background, move |_| {
                    order.lock().unwrap().push("bg");
                    Ok(())
                })
                .await
        }
    });
    wait_for_queued(&setup.pool.context.index, 0, 1).await;

    // Queue a background cache lookup for track 1, promote it via an Interactive
    // join, then queue an Interactive HTTP transfer and a trailing interactive
    // marker so both order pushes happen sequentially on the single index thread.
    let bg_lookup = spawn_encode(&setup.pool, item(1, &fast), Priority::Background);
    wait_for_queued(&setup.pool.context.index, 0, 2).await;
    let fg_promote = spawn_encode(&setup.pool, item(1, &fast), Priority::Interactive);
    wait_for_queued(&setup.pool.context.index, 1, 1).await;

    let transfer = tokio::spawn({
        let pool = setup.pool.clone();
        async move { pool.transfer(key).await.unwrap().unwrap().entry().key() }
    });
    wait_for_queued(&setup.pool.context.index, 2, 1).await;

    let marker = tokio::spawn({
        let ctx = setup.pool.context.clone();
        let order = order.clone();
        async move {
            ctx.index
                .run(None, Priority::Interactive, move |_| {
                    order.lock().unwrap().push("after_interactive");
                    Ok(())
                })
                .await
        }
    });
    wait_for_queued(&setup.pool.context.index, 3, 1).await;

    release_tx.send(()).unwrap();
    blocker.await.unwrap().unwrap();
    assert_eq!(transfer.await.unwrap(), key);
    marker.await.unwrap().unwrap();
    bg_lookup.await.unwrap().unwrap();
    fg_promote.await.unwrap().unwrap();
    bg_index.await.unwrap().unwrap();
    assert_eq!(*order.lock().unwrap(), vec!["after_interactive", "bg"]);
}
