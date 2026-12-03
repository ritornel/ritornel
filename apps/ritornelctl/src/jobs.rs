//! `ritornelctl jobs`: the server's jobs, or one job in detail. A job is a
//! durable resource: it is here after the client that started it has gone,
//! and after it has ended. See "Commands, playback, and jobs" in
//! docs/internals/contract.md.

use std::io::Write;

use ritornel_client::Client;
use ritornel_client::contract::{Event, Id, Job, JobDetail, JobsList, ServerRole, Topic};
use ritornel_client::local;

use crate::cli::{Error, JobsArgs};
use crate::server;
use crate::status::size;

/// Subscribe before reading the job so even a job that has already ended is observed.
pub(crate) async fn wait(
    client: &mut Client,
    id: Id,
    mut progress: impl AsyncFnMut(&Client, &Job) -> Result<(), ritornel_client::Error>,
) -> Result<Job, ritornel_client::Error> {
    client.subscribe(&[Topic::Jobs, Topic::Servers]).await?;
    let mut job = client.job(id).await?.job;
    progress(client, &job).await?;
    while !job.state.ended() {
        job = match server::next_event(client).await? {
            Event::Jobs(event) if event.job.job_id == id => event.job,
            // A satellite can lose its uplink while our local connection
            // stays open. Reconcile when it reports a change in reachability.
            Event::Servers(event) if event.server.role == ServerRole::Satellite => {
                client.job(id).await?.job
            }
            _ => continue,
        };
        progress(client, &job).await?;
    }
    Ok(job)
}

pub(crate) fn jobs(args: &JobsArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let job_id = match &args.job {
        Some(text) => Some(
            text.parse::<Id>()
                .map_err(|_| Error::Usage("that is not a job's ID"))?,
        ),
        None if args.cancel => return Err(Error::Usage("--cancel needs a job's ID")),
        None => None,
    };
    match job_id {
        None => {
            let list = server::ask(&args.server, env, async |client| client.jobs().await)?;
            server::print(
                &args.server,
                out,
                &list,
                serde_json::to_string_pretty,
                render_list,
            )
        }
        Some(job_id) => {
            let cancel = args.cancel;
            let detail = server::ask(&args.server, env, async |client| {
                if cancel {
                    client
                        .cancel_job(ritornel_client::idempotency_key()?, job_id)
                        .await?;
                }
                client.job(job_id).await
            })?;
            server::print(
                &args.server,
                out,
                &detail,
                serde_json::to_string_pretty,
                render,
            )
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
    if let (Some(started), Some(finished)) = (job.started_at, job.finished_at) {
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
    use ritornel_client::contract::{JobItem, JobState, JobTarget, ScanSummary};

    use super::*;

    #[tokio::test]
    async fn wait_handles_completion_before_the_read_or_before_its_reply_and_a_closed_stream() {
        use serde_json::{Value, json};
        use tokio::sync::mpsc;

        for (initial, sends_completion) in [
            (JobState::Succeeded, false),
            (JobState::Running, true),
            (JobState::Running, false),
        ] {
            let finished = job();
            let id = finished.job_id;
            let (outgoing, mut requests) = mpsc::channel::<String>(4);
            let (replies, incoming) = mpsc::channel(4);
            let mut client = Client::over_memory(outgoing, incoming);
            let serve = async move {
                for method in ["events.subscribe", "jobs.get"] {
                    let call: Value =
                        serde_json::from_str(&requests.recv().await.unwrap()).unwrap();
                    assert_eq!(call["method"], method);
                    let result = if method == "events.subscribe" {
                        assert!(
                            call["params"]["topics"]
                                .as_array()
                                .unwrap()
                                .contains(&json!("jobs"))
                        );
                        call["params"].clone()
                    } else {
                        assert_eq!(call["params"]["jobId"], json!(id));
                        let other = Job {
                            job_id: Id::from_bytes([42; 16]),
                            ..finished.clone()
                        };
                        for update in
                            std::iter::once(other).chain(sends_completion.then(|| finished.clone()))
                        {
                            replies.send(json!({"jsonrpc":"2.0","method":"event","params":{"topic":"jobs","job":update}}).to_string()).await.unwrap();
                        }
                        json!({"job": Job { state: initial, ..finished.clone() }, "failedItems":[]})
                    };
                    replies
                        .send(json!({"jsonrpc":"2.0","id":call["id"],"result":result}).to_string())
                        .await
                        .unwrap();
                }
            };
            let mut states = Vec::new();
            let (result, ()) = tokio::join!(
                wait(&mut client, id, async |_, job| {
                    assert_eq!(job.job_id, id);
                    states.push(job.state);
                    Ok(())
                }),
                serve
            );
            if initial.ended() || sends_completion {
                assert_eq!(result.unwrap().state, JobState::Succeeded);
            } else {
                assert!(matches!(result, Err(ritornel_client::Error::Transport(_))));
            }
            let expected: Vec<_> = std::iter::once(initial)
                .chain(sends_completion.then_some(JobState::Succeeded))
                .collect();
            assert_eq!(states, expected);
        }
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

    /// A scan that has ended, as the server reports it.
    pub(crate) fn job() -> Job {
        Job {
            job_id: Id::from_bytes([0x10; 16]),
            kind: "scan".to_owned(),
            target: Some(JobTarget::Source {
                id: Id::from_bytes([0x50; 16]),
            }),
            state: JobState::Succeeded,
            done: 1500,
            total: Some(14_000),
            bytes: 31_234_000_000,
            failed: 3,
            skipped: 12_500,
            label: None,
            error: None,
            created_at: 1_000,
            started_at: Some(2_000),
            finished_at: Some(14_340),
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
Job               10101010-1010-1010-1010-101010101010
Kind              scan
State             succeeded
Took              12.3 s
Files read        1500 of 14000
Bytes read        31.2 GB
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
10101010-1010-1010-1010-101010101010  scan  succeeded  1500 of 14000 read, 3 unreadable
10101010-1010-1010-1010-101010101010  scan  failed     1500 read, 3 unreadable
"
        );
        assert_eq!(render_list(&JobsList { jobs: Vec::new() }), "No jobs.\n");
    }
}
