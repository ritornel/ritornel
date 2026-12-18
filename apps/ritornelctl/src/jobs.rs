//! `ritornelctl jobs`: the server's jobs, or one job in detail. A job is a
//! durable resource: it is here after the client that started it has gone,
//! and after it has ended. See "Commands, playback, and jobs" in
//! docs/internals/contract.md.

use std::io::Write;
use std::time::Duration;

use ritornel_client::Client;
use ritornel_client::contract::methods::{JobsCancel, JobsGet, JobsList as JobsListCall};
use ritornel_client::contract::{
    DevicesEvent, Event, Id, Job, JobCancelParams, JobDetail, JobGetParams, JobId, JobsList,
    NoParams, ServerRole, Topic,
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

/// Subscribe before reading the job so even a job that has already ended is observed.
pub(crate) async fn wait(
    client: &mut Client,
    id: Id,
    mut progress: impl FnMut(&Job),
    mut device_changed: impl FnMut(&DevicesEvent),
) -> Result<Job, ritornel_client::Error> {
    client.subscribe(&[Topic::Jobs, Topic::Servers]).await?;
    let mut job = client
        .call::<JobsGet>(&JobGetParams { job_id: id.into() })
        .await?
        .job;
    progress(&job);
    let mut reconcile_at = tokio::time::Instant::now() + RECONCILE_EVERY;
    while !job.state.ended() {
        let next = tokio::time::timeout_at(reconcile_at, server::next_event(client)).await;
        let refreshed = match next {
            Ok(Ok(Some(Event::Jobs(event)))) if event.job.job_id == id.into() => Some(event.job),
            // A satellite can lose its uplink while our local connection
            // stays open. Reconcile when it reports a change in reachability
            // or restored upstream subscriptions.
            Ok(Ok(Some(Event::Servers(event))))
                if event.server.is_this_server && event.server.role == ServerRole::Satellite =>
            {
                Some(
                    client
                        .call::<JobsGet>(&JobGetParams { job_id: id.into() })
                        .await?
                        .job,
                )
            }
            Ok(Ok(Some(Event::Devices(event)))) => {
                device_changed(&event);
                None
            }
            Ok(Ok(Some(_))) => None,
            Ok(Ok(None)) | Err(_) => Some(
                client
                    .call::<JobsGet>(&JobGetParams { job_id: id.into() })
                    .await?
                    .job,
            ),
            Ok(Err(error)) => return Err(error),
        };
        if let Some(updated) = refreshed {
            job = updated;
            progress(&job);
            reconcile_at = tokio::time::Instant::now() + RECONCILE_EVERY;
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

/// The jobs, newest first, one a line.
fn render_list(list: &JobsList) -> String {
    if list.jobs.is_empty() {
        return "No jobs.\n".to_owned();
    }
    list.jobs
        .iter()
        .map(|job| {
            format!(
                "{}  {:<6}{:<11}{} read, {} unreadable\n",
                job.job_id,
                job.kind,
                job.state.as_str(),
                counted(job),
                job.failed
            )
        })
        .collect()
}

/// One job as a person reads it: what it is, how far it got, what a scan
/// found, and the first of what failed.
pub(crate) fn render(detail: &JobDetail) -> String {
    let job = &detail.job;
    let mut lines = vec![
        ("Job", job.job_id.to_string()),
        ("Kind", job.kind.clone()),
        ("State", job.state.as_str().to_owned()),
    ];
    if let Some(error) = &job.error {
        lines.push(("Error", error.clone()));
    }
    if let (Some(started), Some(finished)) = (job.started_at_ms, job.finished_at_ms) {
        let tenths = (finished - started).max(0) / 100;
        lines.push(("Took", format!("{}.{} s", tenths / 10, tenths % 10)));
    }
    if job.kind == "lastfm.sync" {
        if job.sync.is_none() {
            lines.push(("Scrobbles read", counted(job)));
        }
    } else {
        lines.push(("Files read", counted(job)));
        lines.push(("Bytes read", size(job.bytes)));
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
        text.push_str("\nCould not be read:\n");
        for item in &detail.failed_items {
            text.push_str(&format!("  {}  {}\n", item.item, item.detail));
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
        Event(Value),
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
            let mut answer = async |method: &str, params: Value, result: Value| {
                let call: Value = serde_json::from_str(&requests.recv().await.unwrap()).unwrap();
                assert_eq!(call["method"], method);
                assert_eq!(call["params"], params);
                let reply = json!({"jsonrpc": "2.0", "id": call["id"], "result": result});
                replies.send(reply.to_string()).await.unwrap();
            };
            let topics = json!({"topics": ["jobs", "servers"]});
            answer("events.subscribe", topics.clone(), topics).await;
            for frame in frames {
                match frame {
                    Frame::Snapshot(state) => {
                        let result = json!({"job": Job { state, ..job() }, "failedItems": []});
                        answer("jobs.get", json!({"jobId": JobId::from(id)}), result).await;
                    }
                    Frame::Event(params) => {
                        let frame = json!({"jsonrpc": "2.0", "method": "event", "params": params});
                        replies.send(frame.to_string()).await.unwrap();
                    }
                }
            }
        };
        let mut states = Vec::new();
        let observe = |job: &Job| {
            assert_eq!(job.job_id, id);
            states.push(job.state);
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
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
        let id = job().job_id;
        let unrelated = Job {
            job_id: Id::from_bytes([42; 16]).into(),
            ..job()
        };
        let (outgoing, mut requests) = mpsc::channel::<String>(4);
        let (replies, incoming) = mpsc::channel(4);
        let mut client = Client::over_memory(outgoing, incoming);
        let serve = async move {
            let mut answer = async |method: &str, params: Value, result: Value| {
                let call: Value = serde_json::from_str(&requests.recv().await.unwrap()).unwrap();
                assert_eq!(call["method"], method);
                assert_eq!(call["params"], params);
                let reply = json!({"jsonrpc": "2.0", "id": call["id"], "result": result});
                replies.send(reply.to_string()).await.unwrap();
            };
            let topics = json!({"topics": ["jobs", "servers"]});
            answer("events.subscribe", topics.clone(), topics).await;
            let running =
                json!({"job": Job { state: JobState::Running, ..job() }, "failedItems": []});
            answer("jobs.get", json!({"jobId": JobId::from(id)}), running).await;
            // Stream unrelated job events faster than `RECONCILE_EVERY` under the
            // paused clock; the deadline must still fire and poll `jobs.get`.
            for _ in 0..3 {
                // sleep: advances the paused tokio clock to emit events inside `RECONCILE_EVERY`.
                tokio::time::sleep(Duration::from_secs(2)).await;
                let frame = json!({
                    "jsonrpc": "2.0",
                    "method": "event",
                    "params": {"topic": "jobs", "job": unrelated},
                });
                if replies.send(frame.to_string()).await.is_err() {
                    break;
                }
            }
            let done = json!({"job": job(), "failedItems": []});
            answer("jobs.get", json!({"jobId": JobId::from(id)}), done).await;
        };
        let mut states = Vec::new();
        let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                wait(&mut client, id.into(), |j| states.push(j.state), |_| {}),
                serve
            )
        })
        .await
        .expect("unrelated events must not starve job reconciliation");
        assert_eq!(result.unwrap(), job());
        assert_eq!(states, [JobState::Running, JobState::Succeeded]);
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
