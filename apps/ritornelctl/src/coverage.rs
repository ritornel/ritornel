//! `ritornelctl coverage`: how much of the library the hub has found what it
//! looks for, and the albums and artists behind each count. See "Coverage" in
//! docs/internals/contract.md.

use std::fmt::Write as _;
use std::io::Write;

use ritornel_client::contract::methods::{LibraryCoverage, LibraryCoverageSubjects};
use ritornel_client::contract::{
    Coverage, CoverageCount, CoverageMeasure, CoverageOf, CoverageParams, CoverageState,
    CoverageSubject, CoverageSubjects, CoverageSubjectsParams, CoverageUnit, LibrarySubject,
};
use ritornel_client::local;

use crate::cli::{CoverageArgs, Error};
use crate::corrections::plural;
use crate::devices::said;
use crate::providers::minutes;
use crate::server::{self, now_ms, safe_text};

pub(crate) fn coverage(
    args: &CoverageArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let scope = scope(args)?;
    let Some(params) = subjects(args, scope)? else {
        let coverage = server::ask(&args.server, env, async |client| {
            client
                .call::<LibraryCoverage>(&CoverageParams { scope })
                .await
        })?;
        return server::print(&args.server, out, &coverage, |of| render(of, now_ms()));
    };
    let page = server::ask(&args.server, env, async |client| {
        client.call::<LibraryCoverageSubjects>(&params).await
    })?;
    server::print(&args.server, out, &page, |page| {
        render_subjects(page, now_ms())
    })
}

fn scope(args: &CoverageArgs) -> Result<Option<LibrarySubject>, Error> {
    let scope = match (&args.album, &args.artist, &args.release) {
        (Some(id), _, _) => id.parse().map(|id| LibrarySubject::Album { id }),
        (_, Some(id), _) => id.parse().map(|id| LibrarySubject::Artist { id }),
        (_, _, Some(id)) => id.parse().map(|id| LibrarySubject::Release { id }),
        (None, None, None) => return Ok(None),
    };
    scope
        .map(Some)
        .map_err(|_| Error::Usage("--album, --artist and --release each need an ID"))
}

/// Which subjects are asked for, or `None` for the counts.
fn subjects(
    args: &CoverageArgs,
    scope: Option<LibrarySubject>,
) -> Result<Option<CoverageSubjectsParams>, Error> {
    let (Some(measure), Some(state)) = (&args.measure, &args.state) else {
        return Ok(None);
    };
    let measure = CoverageMeasure::parse(measure);
    if !measure.is_known() {
        return Err(Error::Usage(
            "--measure is `identification`, `credits`, `covers`, `portraits` or `headers`",
        ));
    }
    let state = CoverageState::parse(state);
    if !state.is_known() {
        return Err(Error::Usage("--state is a word that `coverage` shows"));
    }
    Ok(Some(CoverageSubjectsParams {
        scope,
        measure,
        state,
        provider: args.provider.clone(),
        cursor: args.cursor.clone(),
        limit: args.limit,
    }))
}

fn render(coverage: &Coverage, now_ms: u64) -> String {
    let mut text = String::new();
    if coverage.provisional {
        text.push_str("A scan is running or queued, so these counts will change.\n\n");
    }
    for (index, of) in coverage.measures.iter().enumerate() {
        if index > 0 {
            text.push('\n');
        }
        text.push_str(&measure(of, now_ms));
    }
    text
}

fn measure(of: &CoverageOf, now_ms: u64) -> String {
    let total = match &of.unit {
        CoverageUnit::Release => plural(of.total, "release", "releases"),
        CoverageUnit::Artist => plural(of.total, "artist", "artists"),
        unit => format!("{} {}", of.total, said(unit)),
    };
    let mut text = format!("{}: {} of {total}", said(&of.measure), of.covered);
    if of.outstanding > 0 {
        let _ = write!(text, ", {} to ask about", of.outstanding);
    }
    if let Some(at) = of.earliest_retry_at_ms {
        let _ = write!(text, ", tried again in {}", minutes(at, now_ms));
    }
    text.push('\n');
    if !of.states.is_empty() {
        let _ = writeln!(text, "    {}", states(&of.states));
    }
    for of in &of.providers {
        let _ = writeln!(text, "    {}: {}", safe_text(&of.key), states(&of.states));
    }
    text
}

/// Each state in the word that `--state` takes.
fn states(states: &[CoverageCount]) -> String {
    let states = states
        .iter()
        .map(|of| format!("{} {}", of.count, safe_text(of.state.as_str())));
    states.collect::<Vec<_>>().join(", ")
}

fn render_subjects(page: &CoverageSubjects, now_ms: u64) -> String {
    if page.subjects.is_empty() {
        return "There are none.\n".to_owned();
    }
    let mut text: String = page.subjects.iter().map(|of| subject(of, now_ms)).collect();
    if let Some(cursor) = &page.next_cursor {
        let _ = write!(text, "\nMore: --cursor {}\n", safe_text(cursor));
    }
    text
}

fn subject(of: &CoverageSubject, now_ms: u64) -> String {
    let id = match of.subject {
        LibrarySubject::Album { id } => id.to_string(),
        LibrarySubject::Artist { id } => id.to_string(),
        LibrarySubject::Release { id } => id.to_string(),
    };
    let mut text = format!("{id}  {}", safe_text(&of.title));
    if let Some(artist) = &of.artist {
        let _ = write!(text, " by {}", safe_text(artist));
    }
    text.push('\n');
    if let Some(failure) = &of.failure {
        let _ = write!(text, "    {} failed", safe_text(&failure.provider));
        if let Some(reason) = &failure.reason {
            let _ = write!(text, ": {}", safe_text(reason));
        }
        let retry = minutes(failure.retry_at_ms, now_ms);
        let _ = writeln!(text, "; tried again in {retry}");
    }
    text
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn counts_are_shown_by_measure_and_provider() {
        let coverage = json!({
            "provisional": true,
            "measures": [
                {"measure": "credits", "unit": "release", "total": 12, "covered": 7,
                    "outstanding": 4, "earliestRetryAtMs": 180_000,
                    "states": [{"state": "fetched", "count": 7},
                        {"state": "no_credential", "count": 1}, {"state": "failed", "count": 4}],
                    "providers": [{"key": "discogs", "covered": 0, "outstanding": 0,
                        "states": [{"state": "no_credential", "count": 12}]}]},
                {"measure": "portraits", "unit": "artist", "total": 1, "covered": 1,
                    "outstanding": 0, "states": [{"state": "local", "count": 1}],
                    "providers": []},
            ],
        });
        let expected = "\
A scan is running or queued, so these counts will change.

credits: 7 of 12 releases, 4 to ask about, tried again in 3 minutes
    7 fetched, 1 no_credential, 4 failed
    discogs: 12 no_credential

portraits: 1 of 1 artist
    1 local
";
        assert_eq!(
            render(&serde_json::from_value(coverage).unwrap(), 0),
            expected
        );
    }

    #[test]
    fn subjects_say_why_and_where_the_next_page_starts() {
        let id = "release_00000000000070008000000000000001";
        let page = json!({
            "subjects": [{"subject": {"type": "release", "id": id}, "title": "Tin\u{1b} Weather",
                "artist": "The Wrens", "state": "failed", "failure": {
                    "provider": "discogs", "reason": "timed out", "failedAtMs": 0,
                    "retryAtMs": 120_000}}],
            "nextCursor": "41",
        });
        let page: CoverageSubjects = serde_json::from_value(page).unwrap();
        let expected = format!(
            "{id}  Tin\\u{{1b}} Weather by The Wrens\n    \
             discogs failed: timed out; tried again in 2 minutes\n\nMore: --cursor 41\n"
        );
        assert_eq!(render_subjects(&page, 0), expected);
    }

    #[test]
    fn words_and_ids_are_checked_before_the_server_is_asked() {
        let args = |measure: &str, state: &str| CoverageArgs {
            measure: Some(measure.to_owned()),
            state: Some(state.to_owned()),
            ..Default::default()
        };
        assert!(
            subjects(&args("covers", "no_credential"), None)
                .unwrap()
                .is_some()
        );
        assert!(subjects(&CoverageArgs::default(), None).unwrap().is_none());
        for wrong in [args("sleeves", "failed"), args("covers", "lost")] {
            assert!(matches!(subjects(&wrong, None), Err(Error::Usage(_))));
        }
        let unnamed = CoverageArgs {
            album: Some("Tin Weather".to_owned()),
            ..Default::default()
        };
        assert!(matches!(scope(&unnamed), Err(Error::Usage(_))));
    }
}
