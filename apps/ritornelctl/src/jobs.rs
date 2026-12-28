//! `ritornelctl jobs`: the server's jobs, or one job in detail. A job is a
//! durable resource: it is here after the client that started it has gone,
//! and after it has ended. See "Commands, playback, and jobs" in
//! docs/internals/contract.md.

use std::io::Write;
use std::time::Duration;

use ritornel_client::Client;
use ritornel_client::contract::methods::{JobsCancel, JobsGet, JobsList as JobsListCall};
use ritornel_client::contract::{
    DevicesEvent, ErrorReason, Event, Id, Job, JobCancelParams, JobDetail, JobGetParams, JobId,
    JobsList, NoParams, ServerRole, Topic,
};
use ritornel_client::local;

use crate::cli::{Error, JobsArgs};
use crate::server::{self, size};

/// Print a progress line when it changes. JSON commands print only their final result.
pub(crate) fn progress<T>(
    out: &mut dyn Write,
    json: bool,
    render: impl Fn(&T) -> String,
) -> impl FnMut(&T) {
    let mut last = String::new();
    move |value| {
        if json {
            return;
        }
        let line = render(value);
        if line != last {
            let _ = out.write_all(line.as_bytes()).and_then(|()| out.flush());
            last = line;
        }
    }
}

/// How long [`wait`] goes without an update for the watched job before
/// polling `jobs.get` as a fallback (for example, after a satellite upstream
/// event stream drops and misses the final event).
const RECONCILE_EVERY: Duration = Duration::from_secs(5);

/// How long [`wait`] keeps retrying reconciliation polls while a satellite's
/// hub is transiently unreachable before surfacing the error.
const HUB_RECOVERY_WINDOW: Duration = Duration::from_secs(30);

/// Retry only reads while following a job the hub has already accepted.
pub(crate) fn hub_retry_delay(
    error: &ritornel_client::Error,
    unreachable_since: &mut Option<tokio::time::Instant>,
) -> Option<Duration> {
    if let ritornel_client::Error::Call(rpc) = error
        && rpc.reason() == Some(ErrorReason::HubUnreachable)
    {
        let now = tokio::time::Instant::now();
        let since = *unreachable_since.get_or_insert(now);
        return (now.duration_since(since) < HUB_RECOVERY_WINDOW).then_some(RECONCILE_EVERY);
    }
    None
}

/// Subscribe before reading the job so even a job that has already ended is observed.
pub(crate) async fn wait(
    client: &mut Client,
    id: Id,
    mut progress: impl FnMut(&Job),
    mut device_changed: impl FnMut(&DevicesEvent),
) -> Result<Job, ritornel_client::Error> {
    client.subscribe(&[Topic::Jobs, Topic::Servers]).await?;
    let params = JobGetParams { job_id: id.into() };
    let mut job = client.call::<JobsGet>(&params).await?.job;
    progress(&job);
    let mut reconcile_at = tokio::time::Instant::now() + RECONCILE_EVERY;
    let mut unreachable_since = None;
    while !job.state.ended() {
        let event = match tokio::time::timeout_at(reconcile_at, server::next_event(client)).await {
            Ok(next) => next?,
            Err(_) => None,
        };
        let should_poll = match event {
            Some(Event::Jobs(event)) if event.job.job_id == id.into() => {
                job = event.job;
                progress(&job);
                reconcile_at = tokio::time::Instant::now() + RECONCILE_EVERY;
                unreachable_since = None;
                false
            }
            Some(Event::Devices(event)) => {
                device_changed(&event);
                false
            }
            // A satellite can lose its uplink while our local connection stays
            // open. Reconcile when it reports a change in reachability or
            // restored upstream subscriptions.
            Some(Event::Servers(event))
                if event.server.is_this_server && event.server.role == ServerRole::Satellite =>
            {
                true
            }
            Some(_) => false,
            None => true,
        };
        if should_poll {
            match client.call::<JobsGet>(&params).await {
                Ok(detail) => {
                    job = detail.job;
                    progress(&job);
                    reconcile_at = tokio::time::Instant::now() + RECONCILE_EVERY;
                    unreachable_since = None;
                }
                Err(error) => {
                    let Some(delay) = hub_retry_delay(&error, &mut unreachable_since) else {
                        return Err(error);
                    };
                    reconcile_at = tokio::time::Instant::now() + delay;
                }
            }
        }
    }
    Ok(job)
}

pub(crate) fn jobs(args: &JobsArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let job_id = match &args.job {
        Some(text) => Some(
            text.parse::<JobId>()
                .map_err(|_| Error::Usage("that is not a job's ID"))?,
        ),
        None if args.cancel => return Err(Error::Usage("--cancel needs a job's ID")),
        None => None,
    };
    match job_id {
        None => {
            let list = server::ask(&args.server, env, async |client| {
                client.call::<JobsListCall>(&NoParams {}).await
            })?;
            server::print(&args.server, out, &list, render_list)
        }
        Some(job_id) => {
            let cancel = args.cancel;
            let detail = server::ask(&args.server, env, async |client| {
                if cancel {
                    client
                        .call::<JobsCancel>(&JobCancelParams {
                            command_id: (ritornel_client::idempotency_key()?).into(),
                            job_id,
                        })
                        .await?;
                }
                client.call::<JobsGet>(&JobGetParams { job_id }).await
            })?;
            server::print(&args.server, out, &detail, render)
        }
    }
}

fn counted(job: &Job) -> String {
    match job.total {
        Some(total) => format!("{} of {total}", job.done),
        None => job.done.to_string(),
    }
}

/// How far a job got, in words for its kind. Imports, prunes, and disc jobs
/// keep no item counts here, so nothing is said of them.
fn summary(job: &Job) -> String {
    let (done, failed) = match job.kind.as_str() {
        "scan" => ("read", "unreadable"),
        "lastfm.sync" => return format!("{} scrobbles read", counted(job)),
        "identify" => ("albums looked up", "failed"),
        "credits" => ("credits looked up", "failed"),
        "devices.sync" => ("changes made", "failed"),
        "transcode.encode" => ("tracks processed", "failed"),
        "transcode.prune" | "imports.dryRun" | "imports.apply" | "imports.undo" | "discs.rip"
        | "discs.keep" | "discs.lookup" | "discs.calibrate" | "discs.verify" => {
            return String::new();
        }
        _ => ("done", "failed"),
    };
    format!("{} {done}, {} {failed}", counted(job), job.failed)
}

/// The jobs, newest first, one a line.
fn render_list(list: &JobsList) -> String {
    if list.jobs.is_empty() {
        return "No jobs.\n".to_owned();
    }
    list.jobs
        .iter()
        .map(|job| {
            let kind = server::safe_text(&job.kind);
            let line = format!(
                "{}  {}  {:<11}{}",
                job.job_id,
                server::pad_right(&kind, 4),
                job.state.as_str(),
                summary(job)
            );
            format!("{}\n", line.trim_end())
        })
        .collect()
}

/// One job as a person reads it: what it is, how far it got, what a scan
/// found, and the first of what failed.
pub(crate) fn render(detail: &JobDetail) -> String {
    let job = &detail.job;
    let mut lines = vec![
        ("Job", job.job_id.to_string()),
        ("Kind", server::safe_text(&job.kind)),
        ("State", job.state.as_str().to_owned()),
    ];
    if let Some(error) = &job.error {
        lines.push(("Error", server::safe_text(error)));
    }
    if let (Some(started), Some(finished)) = (job.started_at_ms, job.finished_at_ms) {
        let tenths = (finished - started).max(0) / 100;
        lines.push(("Took", format!("{}.{} s", tenths / 10, tenths % 10)));
    }
    match job.kind.as_str() {
        "scan" => {
            lines.push(("Files read", counted(job)));
            lines.push(("Bytes read", size(job.bytes)));
        }
        "lastfm.sync" if job.sync.is_none() => lines.push(("Scrobbles read", counted(job))),
        "lastfm.sync" => {}
        _ => {
            let summary = summary(job);
            if !summary.is_empty() {
                lines.push(("Progress", summary));
            }
            if job.bytes > 0 {
                lines.push(("Bytes written", size(job.bytes)));
            }
        }
    }
    if let Some(scan) = &job.scan {
        lines.extend([
            ("Files found", scan.files.to_string()),
            ("Unchanged", scan.unchanged.to_string()),
            ("New", scan.new.to_string()),
            ("Changed", scan.changed.to_string()),
            ("Moved", scan.moved.to_string()),
            ("Returned", scan.returned.to_string()),
            ("Retired", scan.retired.to_string()),
            ("Missing", scan.missing.to_string()),
            ("Unreadable", scan.unreadable.to_string()),
            ("Bindings written", scan.assignments.to_string()),
            ("Recordings made", scan.recordings.to_string()),
            ("Releases made", scan.releases.to_string()),
        ]);
    }
    let mut text = server::facts(&lines);
    if let Some(summary) = &job.sync {
        text.push_str(&crate::lastfm::render_summary(summary));
    }
    if !detail.failed_items.is_empty() {
        text.push_str(match job.kind.as_str() {
            "credits" | "identify" => "\nCould not be looked up:\n",
            _ => "\nCould not be read:\n",
        });
        for item in &detail.failed_items {
            text.push_str(&format!(
                "  {}  {}\n",
                server::safe_text(&item.item),
                server::safe_text(&item.detail)
            ));
        }
    }
    text
}

#[cfg(test)]
pub(crate) mod tests {
    use ritornel_client::contract::{JobId, ServerId};
    use ritornel_client::contract::{JobItem, JobState, JobTarget, ScanSummary};

    use super::*;

    use serde_json::{Value, json};
    use tokio::sync::mpsc;

    /// The responses and notifications a wait receives after subscribing.
    pub(crate) enum Frame {
        Snapshot(JobState),
        SnapshotError(ritornel_client::contract::RpcError),
        Event(Value),
        AfterEvent(Duration, Value),
    }

    pub(crate) async fn scripted_wait(
        frames: Vec<Frame>,
        device_changed: impl FnMut(&DevicesEvent),
    ) -> (Result<Job, ritornel_client::Error>, Vec<JobState>) {
        let id = job().job_id;
        let (outgoing, mut requests) = mpsc::channel::<String>(4);
        let (replies, incoming) = mpsc::channel(4);
        let mut client = Client::over_memory(outgoing, incoming);
        let serve = async move {
            let mut answer_raw = async |method: &str, params: Value, reply_body: Value| {
                let call: Value = serde_json::from_str(&requests.recv().await.unwrap()).unwrap();
                assert_eq!(call["method"], method);
                assert_eq!(call["params"], params);
                let mut reply = reply_body;
                reply["jsonrpc"] = json!("2.0");
                reply["id"] = call["id"].clone();
                replies.send(reply.to_string()).await.unwrap();
            };
            let topics = json!({"topics": ["jobs", "servers"]});
            answer_raw(
                "events.subscribe",
                topics.clone(),
                json!({"result": topics}),
            )
            .await;
            for frame in frames {
                match frame {
                    Frame::Snapshot(state) => {
                        let result = json!({"job": Job { state, ..job() }, "failedItems": []});
                        answer_raw(
                            "jobs.get",
                            json!({"jobId": JobId::from(id)}),
                            json!({"result": result}),
                        )
                        .await;
                    }
                    Frame::SnapshotError(error) => {
                        answer_raw(
                            "jobs.get",
                            json!({"jobId": JobId::from(id)}),
                            json!({"error": error}),
                        )
                        .await;
                    }
                    Frame::Event(params) => {
                        let frame = json!({"jsonrpc": "2.0", "method": "event", "params": params});
                        replies.send(frame.to_string()).await.unwrap();
                    }
                    Frame::AfterEvent(delay, params) => {
                        // sleep: advances the paused tokio clock between scripted events.
                        tokio::time::sleep(delay).await;
                        let frame = json!({"jsonrpc": "2.0", "method": "event", "params": params});
                        let _ = replies.send(frame.to_string()).await;
                    }
                }
            }
        };
        let mut states = Vec::new();
        let observe = |job: &Job| {
            assert_eq!(job.job_id, id);
            states.push(job.state);
        };
        let (result, ()) = tokio::time::timeout(HUB_RECOVERY_WINDOW + RECONCILE_EVERY * 2, async {
            tokio::join!(wait(&mut client, id.into(), observe, device_changed), serve)
        })
        .await
        .expect("job wait did not finish");
        (result, states)
    }

    pub(crate) fn completion() -> Frame {
        Frame::Event(json!({"topic": "jobs", "job": job()}))
    }

    #[tokio::test]
    async fn already_finished_job_needs_only_the_snapshot() {
        let (result, states) =
            scripted_wait(vec![Frame::Snapshot(JobState::Succeeded)], |_| {}).await;
        assert_eq!(result.unwrap(), job());
        assert_eq!(states, [JobState::Succeeded]);
    }

    #[tokio::test]
    async fn completion_queued_before_the_snapshot_reply_is_observed() {
        let unrelated = Job {
            job_id: (Id::from_bytes([42; 16])).into(),
            ..job()
        };
        let (result, states) = scripted_wait(
            vec![
                Frame::Event(json!({"topic": "jobs", "job": unrelated})),
                completion(),
                Frame::Snapshot(JobState::Running),
            ],
            |_| {},
        )
        .await;
        assert_eq!(result.unwrap(), job());
        assert_eq!(states, [JobState::Running, JobState::Succeeded]);
    }

    #[tokio::test]
    async fn closed_stream_ends_a_running_wait() {
        let (result, states) =
            scripted_wait(vec![Frame::Snapshot(JobState::Running)], |_| {}).await;
        assert!(matches!(result, Err(ritornel_client::Error::Transport(_))));
        assert_eq!(states, [JobState::Running]);
    }

    fn satellite(is_this_server: bool) -> Frame {
        Frame::Event(json!({"topic": "servers", "server": {
            "serverId": ServerId::from(Id::from_bytes([23; 16])), "name": "Desk",
            "role": "satellite",
            "isThisServer": is_this_server, "reachable": true, "revision": 2
        }}))
    }

    #[tokio::test]
    async fn local_satellite_status_reconciles_the_job() {
        let (result, states) = scripted_wait(
            vec![
                Frame::Snapshot(JobState::Running),
                satellite(true),
                Frame::Snapshot(JobState::Succeeded),
            ],
            |_| {},
        )
        .await;
        assert_eq!(result.unwrap(), job());
        assert_eq!(states, [JobState::Running, JobState::Succeeded]);
    }

    #[tokio::test]
    async fn another_satellites_status_needs_no_new_snapshot() {
        let (result, _) = scripted_wait(
            vec![
                Frame::Snapshot(JobState::Running),
                satellite(false),
                completion(),
            ],
            |_| {},
        )
        .await;
        assert_eq!(result.unwrap(), job());
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_reconciles_completion_with_no_events() {
        let (result, states) = scripted_wait(
            vec![
                Frame::Snapshot(JobState::Running),
                Frame::Snapshot(JobState::Succeeded),
            ],
            |_| {},
        )
        .await;
        assert_eq!(result.unwrap(), job());
        assert_eq!(states, [JobState::Running, JobState::Succeeded]);
    }

    #[tokio::test(start_paused = true)]
    async fn unrelated_events_do_not_starve_timeout_reconcile() {
        let unrelated = Job {
            job_id: Id::from_bytes([42; 16]).into(),
            ..job()
        };
        let noise = json!({"topic": "jobs", "job": unrelated});
        let (result, states) = scripted_wait(
            vec![
                Frame::Snapshot(JobState::Running),
                Frame::AfterEvent(Duration::from_secs(2), noise.clone()),
                Frame::AfterEvent(Duration::from_secs(2), noise.clone()),
                Frame::AfterEvent(Duration::from_secs(2), noise),
                Frame::Snapshot(JobState::Succeeded),
            ],
            |_| {},
        )
        .await;
        assert_eq!(result.unwrap(), job());
        assert_eq!(states, [JobState::Running, JobState::Succeeded]);
    }

    fn hub_unreachable() -> ritornel_client::contract::RpcError {
        ritornel_client::contract::RpcError::new(
            ritornel_client::contract::ErrorCode::Unavailable,
            "hub is temporarily away",
        )
        .with_reason(ErrorReason::HubUnreachable)
    }

    #[tokio::test(start_paused = true)]
    async fn transient_hub_unreachable_during_reconcile_recovers() {
        let (result, states) = scripted_wait(
            vec![
                Frame::Snapshot(JobState::Running),
                Frame::SnapshotError(hub_unreachable()),
                Frame::SnapshotError(hub_unreachable()),
                Frame::Snapshot(JobState::Succeeded),
            ],
            |_| {},
        )
        .await;
        assert_eq!(result.unwrap(), job());
        assert_eq!(states, [JobState::Running, JobState::Succeeded]);
    }

    #[tokio::test(start_paused = true)]
    async fn prolonged_hub_unreachable_fails_after_recovery_window() {
        // 1 initial Running + 7 retries at 5s intervals (0s..=30s unreachable window).
        let mut frames = vec![Frame::Snapshot(JobState::Running)];
        for _ in 0..7 {
            frames.push(Frame::SnapshotError(hub_unreachable()));
        }
        let (result, states) = scripted_wait(frames, |_| {}).await;
        assert!(matches!(
            result,
            Err(ritornel_client::Error::Call(rpc))
                if rpc.reason() == Some(ErrorReason::HubUnreachable)
        ));
        assert_eq!(states, [JobState::Running]);
    }

    #[tokio::test(start_paused = true)]
    async fn permanent_rpc_error_during_reconcile_fails_immediately() {
        let missing = ritornel_client::contract::RpcError::new(
            ritornel_client::contract::ErrorCode::NotFound,
            "no such job",
        );
        let (result, states) = scripted_wait(
            vec![
                Frame::Snapshot(JobState::Running),
                Frame::SnapshotError(missing),
            ],
            |_| {},
        )
        .await;
        assert!(matches!(
            result,
            Err(ritornel_client::Error::Call(rpc))
                if rpc.kind() == ritornel_client::contract::ErrorCode::NotFound
        ));
        assert_eq!(states, [JobState::Running]);
    }

    #[test]
    fn a_sync_job_reports_its_scrobbles() {
        let mut job = job();
        job.kind = "lastfm.sync".into();
        job.scan = None;
        let running = render(&JobDetail {
            transcodes: Vec::new(),
            job: Job {
                state: JobState::Running,
                ..job.clone()
            },
            failed_items: vec![],
        });
        assert!(
            running.contains("Scrobbles read") && running.contains("1500 of 14000"),
            "{running}"
        );
        job.sync = Some(ritornel_client::contract::SyncSummary {
            read: 12,
            new: 3,
            ..Default::default()
        });
        let text = render(&JobDetail {
            transcodes: Vec::new(),
            job,
            failed_items: vec![],
        });
        assert!(
            !text.contains("Scrobbles read") && !text.contains("Bytes read"),
            "{text}"
        );
        assert!(
            text.contains("12") && text.contains("New") && !text.contains("Files read"),
            "{text}"
        );
    }

    #[test]
    fn job_of_newer_target_listed_and_passed_on_whole() {
        let mut later = serde_json::to_value(job()).unwrap();
        later["target"] = serde_json::json!({ "type": "playlist", "playlistId": "playlist_1" });
        let list: JobsList =
            serde_json::from_value(serde_json::json!({ "jobs": [later] })).unwrap();
        assert!(render_list(&list).contains("scan  succeeded"));
        // `--json` passes it on as it came.
        assert_eq!(serde_json::to_value(&list.jobs[0]).unwrap(), later);
    }

    /// A scan that has ended, as the server reports it.
    pub(crate) fn job() -> Job {
        Job {
            job_id: (Id::from_bytes([0x10; 16])).into(),
            kind: "scan".to_owned(),
            target: Some(
                JobTarget::Source {
                    source_id: Id::from_bytes([0x50; 16]).into(),
                }
                .into(),
            ),
            state: JobState::Succeeded,
            done: 1500,
            total: Some(14_000),
            bytes: 31_234_000_000,
            failed: 3,
            skipped: 12_500,
            label: None,
            error: None,
            created_at_ms: 1_000,
            started_at_ms: Some(2_000),
            finished_at_ms: Some(14_340),
            scan: Some(ScanSummary {
                files: 14_000,
                unchanged: 12_500,
                new: 1_490,
                changed: 10,
                unreadable: 3,
                bytes_read: 31_234_000_000,
                assignments: 1_497,
                recordings: 1_400,
                releases: 120,
                ..ScanSummary::default()
            }),
            sync: None,
        }
    }

    #[test]
    fn releases_that_were_not_looked_up_are_not_called_unreadable() {
        let detail = JobDetail {
            transcodes: Vec::new(),
            job: Job {
                kind: "identify".to_owned(),
                scan: None,
                ..job()
            },
            failed_items: vec![JobItem {
                item: "release_1".to_owned(),
                detail: "Tin Weather: no reply (disc_id)".to_owned(),
            }],
        };
        let end = "\nCould not be looked up:\n  release_1  Tin Weather: no reply (disc_id)\n";
        assert!(render(&detail).ends_with(end), "{}", render(&detail));
    }

    #[test]
    fn each_kind_is_listed_in_its_own_words() {
        for (kind, said) in [
            ("scan", "4 of 9 read, 2 unreadable"),
            ("lastfm.sync", "4 of 9 scrobbles read"),
            ("identify", "4 of 9 albums looked up, 2 failed"),
            ("credits", "4 of 9 credits looked up, 2 failed"),
            ("devices.sync", "4 of 9 changes made, 2 failed"),
            ("transcode.encode", "4 of 9 tracks processed, 2 failed"),
            ("a.newer.kind", "4 of 9 done, 2 failed"),
        ] {
            let job = Job {
                kind: kind.to_owned(),
                state: JobState::Running,
                done: 4,
                total: Some(9),
                failed: 2,
                ..job()
            };
            let id = job.job_id;
            assert_eq!(
                render_list(&JobsList { jobs: vec![job] }),
                format!("{id}  {kind}  running    {said}\n")
            );
        }
    }

    #[test]
    fn kinds_without_counts_claim_none() {
        for kind in [
            "transcode.prune",
            "imports.dryRun",
            "imports.apply",
            "imports.undo",
        ] {
            let job = Job {
                kind: kind.to_owned(),
                done: 0,
                total: None,
                bytes: 0,
                failed: 0,
                scan: None,
                ..job()
            };
            let id = job.job_id;
            assert_eq!(
                render_list(&JobsList {
                    jobs: vec![job.clone()]
                }),
                format!("{id}  {kind}  succeeded\n")
            );
            let detail = JobDetail {
                transcodes: Vec::new(),
                job,
                failed_items: Vec::new(),
            };
            let shown = render(&detail);
            assert!(shown.ends_with("Took              12.3 s\n"), "{shown}");
        }
    }

    #[test]
    fn device_sync_shows_changes_and_bytes_written() {
        let detail = JobDetail {
            transcodes: Vec::new(),
            job: Job {
                kind: "devices.sync".to_owned(),
                done: 4,
                total: Some(9),
                bytes: 3 << 20,
                failed: 2,
                scan: None,
                ..job()
            },
            failed_items: Vec::new(),
        };
        let shown = render(&detail);
        assert!(
            shown.ends_with(
                "Progress          4 of 9 changes made, 2 failed\nBytes written     3.0 MiB\n"
            ),
            "{shown}"
        );
    }

    #[test]
    fn a_job_is_shown_with_what_its_scan_found_and_what_failed() {
        let detail = JobDetail {
            transcodes: Vec::new(),
            job: job(),
            failed_items: vec![JobItem {
                item: "Elsewhere/broken.m4a".to_owned(),
                detail: "{\"kind\":\"malformed\"}".to_owned(),
            }],
        };
        assert_eq!(
            render(&detail),
            "\
Job               job_10101010101010101010101010101010
Kind              scan
State             succeeded
Took              12.3 s
Files read        1500 of 14000
Bytes read        29.0 GiB
Files found       14000
Unchanged         12500
New               1490
Changed           10
Moved             0
Returned          0
Retired           0
Missing           0
Unreadable        3
Bindings written  1497
Recordings made   1400
Releases made     120

Could not be read:
  Elsewhere/broken.m4a  {\"kind\":\"malformed\"}
"
        );
    }

    #[test]
    fn the_jobs_are_listed_one_a_line_and_no_jobs_says_so() {
        let mut failed = job();
        failed.state = JobState::Failed;
        failed.total = None;
        let list = JobsList {
            jobs: vec![job(), failed],
        };
        assert_eq!(
            render_list(&list),
            "\
job_10101010101010101010101010101010  scan  succeeded  1500 of 14000 read, 3 unreadable
job_10101010101010101010101010101010  scan  failed     1500 read, 3 unreadable
"
        );
        assert_eq!(render_list(&JobsList { jobs: Vec::new() }), "No jobs.\n");
    }
}
