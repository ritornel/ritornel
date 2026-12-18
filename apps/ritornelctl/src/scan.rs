//! `ritornelctl scan <folder>`: scans a folder into the library, as a job
//! on the server. See "Jobs and outbox" in docs/internals/server.md.
//!
//! The folder is added as a source if it is not one, which makes it a named
//! root on the server. The server only ever reads it. The scan is the
//! server's, not this program's: it carries on if this program is stopped,
//! and `ritornelctl jobs` shows it.

use std::io::Write;
use std::path::Path;

use ritornel_client::Client;
use ritornel_client::contract::methods::{JobsGet, LibraryScan, SourcesAdd, SourcesList};
use ritornel_client::contract::{
    Id, Job, JobDetail, JobGetParams, JobState, NoParams, ScanStartParams, SourcesAddParams,
};
use ritornel_client::local;

use crate::cli::{Error, ScanArgs};
use crate::jobs;
use crate::server;

/// One line of progress, as a person reads it.
fn progress(job: &Job) -> String {
    let total = job
        .total
        .map_or_else(|| "?".to_owned(), |total| total.to_string());
    let label = job
        .label
        .as_deref()
        .map_or_else(String::new, server::safe_text);
    format!(
        "{}: {} of {total} files read, {}, {} unreadable  {label}\n",
        job.state.as_str(),
        job.done,
        crate::server::size(job.bytes),
        job.failed
    )
}

/// The CLI has already resolved the requested folder. A stored root can
/// still have its original spelling, or be unavailable on this machine.
fn same_folder(root: &str, folder: &Path) -> bool {
    Path::new(root)
        .canonicalize()
        .is_ok_and(|root| root == folder)
}

/// Finds the source whose root is this folder, or adds the folder as one,
/// and starts a scan of it.
async fn start(client: &Client, path: &str, name: &str) -> Result<Job, ritornel_client::Error> {
    let sources = client.call::<SourcesList>(&NoParams {}).await?;
    let folder = Path::new(path);
    let source_id: Id = match sources.sources.iter().find(|source| {
        source
            .path
            .as_deref()
            .is_some_and(|root| same_folder(root, folder))
    }) {
        Some(source) => source.source_id.into(),
        None => {
            let idempotency_key = ritornel_client::idempotency_key()?;
            (client
                .call::<SourcesAdd>(&SourcesAddParams {
                    command_id: idempotency_key.into(),
                    name: name.to_owned(),
                    path: path.to_owned(),
                })
                .await?
                .source
                .source_id)
                .into()
        }
    };
    let idempotency_key = ritornel_client::idempotency_key()?;
    Ok(client
        .call::<LibraryScan>(&ScanStartParams {
            command_id: idempotency_key.into(),
            source_id: source_id.into(),
        })
        .await?
        .job)
}

pub(crate) fn scan(args: &ScanArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    // The server is given the folder's real path, so that the same folder
    // is the same source however it was named on the command line.
    let folder = std::fs::canonicalize(&args.folder).map_err(Error::Folder)?;
    let (Some(path), true) = (folder.to_str(), folder.is_dir()) else {
        return Err(Error::Usage("scan needs a folder whose path is UTF-8"));
    };
    let name = match &args.name {
        Some(name) => name.clone(),
        None => folder
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("root")
            .to_owned(),
    };
    let detail = server::ask_for(
        &args.server,
        env,
        args.no_wait.then_some(server::ANSWER_WAIT),
        async |client| {
            let job = start(client, path, &name).await?;
            if args.no_wait {
                return Ok(JobDetail {
                    job,
                    failed_items: Vec::new(),
                    transcodes: Vec::new(),
                });
            }
            let show = jobs::progress(out, args.server.json, progress);
            jobs::wait(client, job.job_id.into(), show, |_| {}).await?;
            client
                .call::<JobsGet>(&JobGetParams { job_id: job.job_id })
                .await
        },
    )?;
    server::print(&args.server, out, &detail, jobs::render)?;
    match detail.job.state {
        JobState::Failed | JobState::Canceled => Err(Error::Job(detail.job.state.as_str())),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_root_matches_by_its_resolved_path() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let child = temp.path().join("child");
        std::fs::create_dir(&child).unwrap();
        assert!(same_folder(child.join("..").to_str().unwrap(), &folder));
        assert!(!same_folder(child.to_str().unwrap(), &folder));
        assert!(!same_folder(
            temp.path().join("gone").to_str().unwrap(),
            &folder
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_stored_root_matches_its_target_folder() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("music");
        let other = temp.path().join("other");
        std::fs::create_dir(&target).unwrap();
        std::fs::create_dir(&other).unwrap();
        let link = temp.path().join("music-link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let folder = target.canonicalize().unwrap();
        assert!(same_folder(link.to_str().unwrap(), &folder));
        assert!(!same_folder(
            link.to_str().unwrap(),
            &other.canonicalize().unwrap()
        ));
    }

    #[test]
    fn a_line_of_progress_says_how_far_the_scan_has_got() {
        let mut job = jobs::tests::job();
        job.state = JobState::Running;
        job.label = Some("Moss Arcade/Tin Weather/02.flac".to_owned());
        assert_eq!(
            progress(&job),
            "running: 1500 of 14000 files read, 29.0 GiB, \
             3 unreadable  Moss Arcade/Tin Weather/02.flac\n"
        );
        job.total = None;
        job.label = None;
        assert_eq!(
            progress(&job),
            "running: 1500 of ? files read, 29.0 GiB, 3 unreadable  \n"
        );
    }
}
