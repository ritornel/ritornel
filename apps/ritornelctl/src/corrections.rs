//! `ritornelctl curation discs`: the disc layouts the library's
//! sidecars give, and the disc ID each would be asked about by. See "Disc
//! layouts" in docs/internals/corrections.md.
//!
//! `ritornelctl curation lookup`: asking MusicBrainz about the discs of one
//! album or folder. See "MusicBrainz lookups" there.
//!
//! `ritornelctl curation list`, `show` and `preview`: what the replies
//! propose each disc is, and what a yes would change. See "Album
//! proposals" and "Edition proposals" there.
//!
//! `ritornelctl curation confirm`, `decline`, `stop-asking`, `keep-apart`,
//! `undo`, `answers` and `answer`: a yes, a no, two albums kept apart, the
//! undo of an answer, and the ledger. See "Answers" and "Saying no" there.

use std::io::Write;

use ritornel_client::contract::methods::{
    CurationAnswer, CurationAnswers, CurationApply, CurationDiscs, CurationGet, CurationListCall,
    CurationLookup, CurationPreview,
};
use ritornel_client::contract::{
    AlbumShape, Answer, AnswerGot, AnswerList, AnswerParams, AnswerVerb, Answered, AnswersParams,
    ArtistId, ArtistShape, Choice, CommandId, ConfirmParams, Confirmation, CurationApplyParams,
    CurationList, DecisionId, DeclineParams, Disc, DiscList, DiscsParams, ErrorCode, FileValue, Id,
    KeepApartParams, LayoutMethod, LookupDone, LookupOutcome, LookupParams, MergeParams, NoParams,
    PreviewParams, PreviewShown, Proposal, ProposalCandidate, ProposalChange, ProposalGetParams,
    ProposalGot, ProposalId, ReleaseId, RpcError, SplitParams, UndoParams,
};
use ritornel_client::local;

use crate::cli::{
    AnswerArgs, AnswersArgs, ApartArgs, ConfirmArgs, DeclineArgs, DiscsArgs, Error, LookupArgs,
    MergeArgs, PreviewArgs, ProposalArgs, ServerArgs, SplitArgs, UndoArgs,
};
use crate::server;

pub(crate) fn discs(
    args: &DiscsArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let params = DiscsParams {
        folder: args.folder.clone(),
    };
    let list = server::ask(&args.server, env, async |client| {
        client.call::<CurationDiscs>(&params).await
    })?;
    server::print(&args.server, out, &list, render)
}

pub(crate) fn lookup(
    args: &LookupArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let album = args
        .album
        .as_deref()
        .map(|text| {
            text.parse::<ReleaseId>()
                .map_err(|_| Error::Usage("--album needs a release ID"))
        })
        .transpose()?;
    if album.is_some() == args.folder.is_some() {
        return Err(Error::Usage("lookup needs a folder or --album, not both"));
    }
    let (folder, root, again) = (args.folder.clone(), args.root.clone(), args.again);
    let done = server::ask_for(&args.server, env, Some(LOOKUP_WAIT), async |client| {
        client
            .call::<CurationLookup>(&LookupParams {
                command_id: (ritornel_client::idempotency_key()?).into(),
                release_id: album,
                folder,
                root,
                again,
            })
            .await
    })?;
    server::print(&args.server, out, &done, render_lookup)
}

/// How long a lookup may take: a request a second, for each disc.
const LOOKUP_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

fn render_lookup(done: &LookupDone) -> String {
    let mut text = String::new();
    for disc in &done.discs {
        let said = match disc.outcome {
            LookupOutcome::Replied => "asked",
            LookupOutcome::NotFound => "asked: MusicBrainz does not know this disc",
            LookupOutcome::Kept => "asked before",
            LookupOutcome::Failed => "could not be asked",
        };
        text.push_str(&format!("{}  {said}\n", server::safe_text(&disc.disc_id)));
        if let Some(failure) = &disc.failure {
            text.push_str(&format!("    {}\n", server::safe_text(failure)));
        }
        for album in &disc.albums {
            let year = album
                .first_year
                .map_or_else(String::new, |year| format!(" ({year})"));
            let releases = if album.releases == 1 {
                "1 release".to_owned()
            } else {
                format!("{} releases", album.releases)
            };
            text.push_str(&format!(
                "    {} by {}{year}, {releases}\n",
                server::safe_text(&album.title),
                server::safe_text(&album.artist)
            ));
        }
    }
    text
}

pub(crate) fn list(
    args: &ServerArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let list = server::ask(args, env, async |client| {
        client.call::<CurationListCall>(&NoParams {}).await
    })?;
    server::print(args, out, &list, render_list)
}

pub(crate) fn show(
    args: &ProposalArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let proposal_id = args
        .proposal
        .parse::<ProposalId>()
        .map_err(|_| Error::Usage("show needs a proposal ID"))?;
    let got = server::ask(&args.server, env, async |client| {
        client
            .call::<CurationGet>(&ProposalGetParams { proposal_id })
            .await
    })?;
    server::print(&args.server, out, &got, |got: &ProposalGot| {
        render_proposal(&got.proposal)
    })
}

pub(crate) fn preview(
    args: &PreviewArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    if (args.candidate.is_some() || args.release.is_some()) && args.proposals.len() != 1 {
        return Err(Error::Usage(
            "--candidate and --release are for one proposal",
        ));
    }
    if args.undo {
        if args.candidate.is_some() || args.release.is_some() {
            return Err(Error::Usage(
                "--candidate and --release are not for an undo",
            ));
        }
        let undo = answer_ids(&args.proposals)?;
        let shown = server::ask_for(&args.server, env, Some(LOOKUP_WAIT), async |client| {
            client
                .call::<CurationPreview>(&PreviewParams {
                    undo_decision_ids: undo,
                    ..PreviewParams::default()
                })
                .await
        })?;
        return server::print(&args.server, out, &shown, render_preview);
    }
    let choices = args
        .proposals
        .iter()
        .map(|text| {
            Ok(Choice {
                proposal_id: (text
                    .parse::<ProposalId>()
                    .map_err(|_| Error::Usage("preview needs proposal IDs"))?),
                mb_release_group_id: args.candidate.clone(),
                mb_release_id: args.release.clone(),
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let shown = server::ask_for(&args.server, env, Some(LOOKUP_WAIT), async |client| {
        client
            .call::<CurationPreview>(&PreviewParams {
                choices,
                ..PreviewParams::default()
            })
            .await
    })?;
    server::print(&args.server, out, &shown, render_preview)
}

/// A count of things, in words.
pub(crate) fn plural(count: u32, one: &str, many: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {many}")
    }
}

/// A folder under its root, or the root itself.
fn place(root: &str, folder: &str) -> String {
    if folder.is_empty() {
        server::safe_text(root)
    } else {
        format!("{}/{}", server::safe_text(root), server::safe_text(folder))
    }
}

pub(crate) fn confirm(
    args: &ConfirmArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    if (args.candidate.is_some() || args.release.is_some()) && args.proposals.len() != 1 {
        return Err(Error::Usage(
            "--candidate and --release are for one proposal",
        ));
    }
    if args.fingerprint.is_some() && args.proposals.len() != 1 {
        return Err(Error::Usage("--fingerprint is for one proposal"));
    }
    let ids = args
        .proposals
        .iter()
        .map(|text| {
            text.parse::<ProposalId>()
                .map_err(|_| Error::Usage("confirm needs proposal IDs"))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let (candidate, release, fingerprint) = (
        args.candidate.clone(),
        args.release.clone(),
        args.fingerprint.clone(),
    );
    let done = server::ask_for(&args.server, env, Some(LOOKUP_WAIT), async |client| {
        // Each proposal as it is now: its fingerprint, and its candidate.
        let mut answers = Vec::new();
        for proposal_id in ids {
            let got = client
                .call::<CurationGet>(&ProposalGetParams { proposal_id })
                .await?;
            // The one named, or the likeliest: for an edition, a release.
            let chosen = got.proposal.candidates.iter().find(|one| {
                candidate
                    .as_ref()
                    .is_none_or(|group| *group == one.mb_release_group_id)
                    && release
                        .as_ref()
                        .is_none_or(|release| one.mb_release_id.as_ref() == Some(release))
            });
            answers.push(Confirmation {
                proposal_id,
                mb_release_group_id: chosen
                    .map(|one| one.mb_release_group_id.clone())
                    .or_else(|| candidate.clone())
                    .ok_or_else(|| no_matching_candidate(proposal_id.into()))?,
                mb_release_id: chosen
                    .and_then(|one| one.mb_release_id.clone())
                    .or_else(|| release.clone()),
                fingerprint: fingerprint.clone().unwrap_or(got.proposal.fingerprint),
            });
        }
        client
            .call::<CurationApply>(&CurationApplyParams::Confirm(ConfirmParams {
                command_id: (ritornel_client::idempotency_key()?).into(),
                answers,
            }))
            .await
    })?;
    server::print(&args.server, out, &done, render_answered)
}

fn no_matching_candidate(proposal: Id) -> ritornel_client::Error {
    ritornel_client::Error::Call(Box::new(RpcError::new(
        ErrorCode::Invalid,
        format!(
            "proposal {proposal} has no matching candidate; confirm it alone with --candidate <release group>"
        ),
    )))
}

/// Answer IDs, as typed.
fn answer_ids(texts: &[String]) -> Result<Vec<DecisionId>, Error> {
    texts
        .iter()
        .map(|text| {
            text.parse::<DecisionId>()
                .map_err(|_| Error::Usage("undo needs answer IDs"))
        })
        .collect()
}

/// Undoes answers. The answers resting on them, which went with them, are
/// listed first.
pub(crate) fn undo(args: &UndoArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let answers = answer_ids(&args.answers)?;
    let asked = answers.clone();
    let done = server::ask_for(&args.server, env, Some(LOOKUP_WAIT), async |client| {
        client
            .call::<CurationApply>(&CurationApplyParams::Undo(UndoParams {
                command_id: (ritornel_client::idempotency_key()?).into(),
                decision_ids: answers,
            }))
            .await
    })?;
    let resting: Vec<DecisionId> = done
        .answers
        .iter()
        .filter_map(|written| written.undoes_decision_id)
        .filter(|answer| !asked.contains(answer))
        .collect();
    if !args.server.json && !resting.is_empty() {
        let mut text = String::from("These rested on it, and are undone with it:\n");
        for answer in resting {
            text.push_str(&format!("  {answer}\n"));
        }
        text.push('\n');
        out.write_all(text.as_bytes()).map_err(Error::Output)?;
    }
    server::print(&args.server, out, &done, render_answered)
}

/// Says no to a proposal's candidate, as it is shown now.
pub(crate) fn decline(
    args: &DeclineArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let proposal_id = args
        .proposal
        .parse::<ProposalId>()
        .map_err(|_| Error::Usage("decline needs a proposal ID"))?;
    let (candidate, release) = (args.candidate.clone(), args.release.clone());
    let done = server::ask_for(&args.server, env, Some(LOOKUP_WAIT), async |client| {
        let got = client
            .call::<CurationGet>(&ProposalGetParams { proposal_id })
            .await?;
        let chosen = got.proposal.candidates.iter().find(|one| {
            candidate
                .as_ref()
                .is_none_or(|group| *group == one.mb_release_group_id)
                && release
                    .as_ref()
                    .is_none_or(|release| one.mb_release_id.as_ref() == Some(release))
        });
        client
            .call::<CurationApply>(&CurationApplyParams::Decline(DeclineParams {
                command_id: (ritornel_client::idempotency_key()?).into(),
                proposal_id,
                fingerprint: got.proposal.fingerprint,
                mb_release_group_id: chosen
                    .map(|one| one.mb_release_group_id.clone())
                    .or_else(|| candidate.clone()),
                mb_release_id: chosen
                    .and_then(|one| one.mb_release_id.clone())
                    .or_else(|| release.clone()),
                stop_asking: false,
            }))
            .await
    })?;
    server::print(&args.server, out, &done, |done: &Answered| {
        render_no(done, "no to this candidate for these files")
    })
}

/// Asks no more about a proposal's files.
pub(crate) fn stop(
    args: &ProposalArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let proposal_id = args
        .proposal
        .parse::<ProposalId>()
        .map_err(|_| Error::Usage("stop-asking needs a proposal ID"))?;
    let done = server::ask_for(&args.server, env, Some(LOOKUP_WAIT), async |client| {
        let got = client
            .call::<CurationGet>(&ProposalGetParams { proposal_id })
            .await?;
        client
            .call::<CurationApply>(&CurationApplyParams::Decline(DeclineParams {
                command_id: (ritornel_client::idempotency_key()?).into(),
                proposal_id,
                fingerprint: got.proposal.fingerprint,
                mb_release_group_id: None,
                mb_release_id: None,
                stop_asking: true,
            }))
            .await
    })?;
    server::print(&args.server, out, &done, |done: &Answered| {
        render_no(done, "ask no more about these files")
    })
}

/// Two artists or two releases, by the kind that their IDs are of.
struct Both {
    artists: Vec<ArtistId>,
    releases: Vec<ReleaseId>,
}

impl Both {
    fn of(ids: &[&str]) -> Result<Self, Error> {
        let (artists, releases) = (
            ids.iter().filter_map(|text| text.parse().ok()).collect(),
            ids.iter().filter_map(|text| text.parse().ok()).collect(),
        );
        let both = Self { artists, releases };
        if both.artists.len() == ids.len() || both.releases.len() == ids.len() {
            Ok(both)
        } else {
            Err(Error::Usage(
                "name two artists, or two releases, by their IDs",
            ))
        }
    }

    fn are(&self) -> &'static str {
        if self.artists.is_empty() {
            "albums"
        } else {
            "artists"
        }
    }
}

/// Keeps two albums, or two artists, apart.
pub(crate) fn apart(
    args: &ApartArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let ids: Vec<&str> = args.ids.iter().map(String::as_str).collect();
    let both = Both::of(&ids)?;
    let said = format!("keep these two {} apart", both.are());
    let apply = |command_id| {
        CurationApplyParams::KeepApart(KeepApartParams {
            command_id,
            release_ids: both.releases,
            artist_ids: both.artists,
        })
    };
    answer_about(&args.server, apply, &said, env, out)
}

/// Merges two artists or two releases.
pub(crate) fn merge(
    args: &MergeArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let both = Both::of(&[&args.from, &args.into])?;
    if args.dry_run {
        let shown = server::ask_for(&args.server, env, Some(LOOKUP_WAIT), async |client| {
            client
                .call::<CurationPreview>(&PreviewParams {
                    merge_artist_ids: both.artists,
                    merge_release_ids: both.releases,
                    ..PreviewParams::default()
                })
                .await
        })?;
        return server::print(&args.server, out, &shown, render_preview);
    }
    let said = format!("merge these two {}", both.are());
    let apply = |command_id| {
        CurationApplyParams::Merge(MergeParams {
            command_id,
            artist_ids: both.artists,
            release_ids: both.releases,
        })
    };
    answer_about(&args.server, apply, &said, env, out)
}

/// Splits a joined multi-disc release.
pub(crate) fn split(
    args: &SplitArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let release_id = args.release.parse();
    let release_id = release_id.map_err(|_| Error::Usage("name the release by its ID"))?;
    let apply = |command_id| {
        CurationApplyParams::Split(SplitParams {
            command_id,
            release_id,
        })
    };
    answer_about(&args.server, apply, "keep its discs apart", env, out)
}

fn answer_about(
    args: &ServerArgs,
    apply: impl FnOnce(CommandId) -> CurationApplyParams,
    said: &str,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let done = server::ask_for(args, env, Some(LOOKUP_WAIT), async |client| {
        let command_id = ritornel_client::idempotency_key()?.into();
        client.call::<CurationApply>(&apply(command_id)).await
    })?;
    server::print(args, out, &done, |done: &Answered| render_no(done, said))
}

pub(crate) fn answers(
    args: &AnswersArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let before = args
        .before
        .as_deref()
        .map(|text| {
            text.parse::<DecisionId>()
                .map_err(|_| Error::Usage("--before needs an answer ID"))
        })
        .transpose()?;
    let params = AnswersParams {
        before_decision_id: before,
        limit: args.limit,
    };
    let list = server::ask(&args.server, env, async |client| {
        client.call::<CurationAnswers>(&params).await
    })?;
    server::print(&args.server, out, &list, render_answers)
}

pub(crate) fn answer(
    args: &AnswerArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let answer_id = args
        .answer
        .parse::<DecisionId>()
        .map_err(|_| Error::Usage("answer needs an answer ID"))?;
    let got = server::ask(&args.server, env, async |client| {
        client
            .call::<CurationAnswer>(&AnswerParams {
                decision_id: answer_id,
            })
            .await
    })?;
    server::print(&args.server, out, &got, render_answer)
}

/// A no's result: each answer it wrote, which `undo` takes back.
fn render_no(done: &Answered, said: &str) -> String {
    let mut text = String::new();
    for answer in &done.answers {
        text.push_str(&format!("{}  {said}\n", answer.decision_id));
    }
    text.push_str(if done.moved {
        "The library changed.\n"
    } else {
        "Nothing shown changed.\n"
    });
    text
}

fn render_answered(done: &Answered) -> String {
    let mut text = String::new();
    for answer in &done.answers {
        match (answer.proposal_id, answer.undoes_decision_id) {
            (Some(proposal), _) => {
                text.push_str(&format!("{}  yes to {proposal}\n", answer.decision_id))
            }
            (_, Some(undone)) => {
                text.push_str(&format!("{}  undid {undone}\n", answer.decision_id))
            }
            _ => {}
        }
    }
    text.push_str(if done.moved {
        "The library changed.\n"
    } else {
        "Nothing shown changed.\n"
    });
    text
}

fn render_answers(list: &AnswerList) -> String {
    if list.answers.is_empty() {
        return "No answers yet.\n".to_owned();
    }
    let mut text = String::new();
    for answer in &list.answers {
        text.push_str(&answer_line(answer));
    }
    if let Some(next) = list.next_decision_id {
        text.push_str(&format!("\nMore with --before {next}\n"));
    }
    text
}

fn render_answer(got: &AnswerGot) -> String {
    let mut text = answer_line(&got.answer);
    let evidence = &got.evidence;
    if let Some(candidate) = &evidence.candidate {
        let said = if got.answer.verb == AnswerVerb::Decline {
            "no"
        } else {
            "yes"
        };
        text.push_str(&format!(
            "\nSaid {said} to: {} by {} ({})\n",
            server::safe_or(candidate.title.as_deref(), "an untitled album"),
            server::safe_or(candidate.artist.as_deref(), "?"),
            server::safe_text(
                candidate
                    .mb_release_id
                    .as_deref()
                    .unwrap_or(&candidate.mb_release_group_id)
            )
        ));
    }
    if evidence.candidates.len() > 1 {
        text.push_str("Chosen among:\n");
        for shown in &evidence.candidates {
            text.push_str(&format!(
                "  {} ({})\n",
                server::safe_or(shown.title.as_deref(), "an untitled album"),
                server::safe_text(
                    shown
                        .mb_release_id
                        .as_deref()
                        .unwrap_or(&shown.mb_release_group_id)
                )
            ));
        }
    }
    if !evidence.replies.is_empty() {
        text.push_str("Rested on:\n");
        for reply in &evidence.replies {
            let found: Vec<String> = evidence
                .layouts
                .iter()
                .filter(|layout| layout.disc_id == reply.disc_id)
                .map(|layout| {
                    let ways: Vec<String> = layout.methods.iter().map(method).collect();
                    format!(
                        "{} ({})",
                        server::safe_text(&layout.folder),
                        ways.join(", ")
                    )
                })
                .collect();
            text.push_str(&format!(
                "  disc {}: {}\n",
                server::safe_text(&reply.disc_id),
                found.join("; ")
            ));
        }
    }
    if !evidence.values.is_empty() {
        text.push_str("On the files:\n");
        for value in &evidence.values {
            text.push_str(&format!(
                "  {}  {}\n",
                place(&value.root, &value.path),
                change_of(value)
            ));
        }
    }
    if !evidence.rests_on_decision_ids.is_empty() {
        text.push_str("Undone with:\n");
        for answer in &evidence.rests_on_decision_ids {
            text.push_str(&format!("  {answer}\n"));
        }
    }
    text
}

fn answer_line(answer: &Answer) -> String {
    let said = match &answer.verb {
        AnswerVerb::Confirm => match &answer.mb_release_id {
            Some(release) => format!(
                "yes: edition {} (release {}), {}",
                server::safe_or(answer.title.as_deref(), "an untitled release"),
                server::safe_text(release),
                plural(answer.files, "file", "files")
            ),
            None => format!(
                "yes: {} ({}), {}",
                server::safe_or(answer.title.as_deref(), "an album"),
                server::safe_or(answer.mb_release_group_id.as_deref(), "?"),
                plural(answer.files, "file", "files")
            ),
        },
        AnswerVerb::Decline => format!(
            "no: not {} ({}), {}",
            server::safe_or(answer.title.as_deref(), "that album"),
            server::safe_or(
                answer
                    .mb_release_id
                    .as_deref()
                    .or(answer.mb_release_group_id.as_deref()),
                "?"
            ),
            plural(answer.files, "file", "files")
        ),
        AnswerVerb::StopAsking => "no: ask no more about these files".to_owned(),
        AnswerVerb::KeepApart => format!(
            "no: keep apart {}",
            server::safe_or(answer.title.as_deref(), "two albums")
        ),
        AnswerVerb::Merge => format!(
            "yes: merge {}",
            server::safe_or(answer.title.as_deref(), "two")
        ),
        AnswerVerb::Undo => format!(
            "undid {}",
            answer
                .undoes_decision_id
                .map(|id| id.to_string())
                .unwrap_or_default()
        ),
        AnswerVerb::Unrecognized(word) => server::safe_text(word),
    };
    let undone = answer
        .undone_by_decision_id
        .map_or_else(String::new, |by| format!(", undone by {by}"));
    format!("{}  {said}{undone}\n", answer.decision_id)
}

fn change(change: ProposalChange) -> &'static str {
    match change {
        ProposalChange::Knows => "adds an ID",
        ProposalChange::Gains => "adds a kind or a first year",
        ProposalChange::Moves => "moves files",
    }
}

fn candidate(candidate: &ProposalCandidate) -> String {
    if let Some(release) = &candidate.mb_release_id {
        let title = candidate
            .title
            .as_deref()
            .map_or_else(|| "an untitled release".to_owned(), server::safe_text);
        let mut about = vec![format!("release {}", server::safe_text(release))];
        about.extend(candidate.country.as_deref().map(server::safe_text));
        about.extend(candidate.first_year.map(|year| year.to_string()));
        if let Some(media) = candidate.media {
            about.push(plural(media, "disc", "discs"));
        }
        return format!(
            "{title} by {} ({}): {}",
            server::safe_text(&candidate.artist),
            about.join(", "),
            change(candidate.change)
        );
    }
    let year = candidate
        .first_year
        .map_or_else(String::new, |year| format!(" ({year})"));
    let title = candidate
        .title
        .as_deref()
        .map_or_else(|| "an untitled album".to_owned(), server::safe_text);
    let releases = if candidate.releases == 1 {
        "1 release".to_owned()
    } else {
        format!("{} releases", candidate.releases)
    };
    format!(
        "{title} by {}{year}, {releases}: {}",
        server::safe_text(&candidate.artist),
        change(candidate.change)
    )
}

fn render_list(list: &CurationList) -> String {
    if list.proposals.is_empty() {
        return "Nothing is proposed.\n".to_owned();
    }
    let mut text = String::new();
    let mut group = None;
    for proposal in &list.proposals {
        if group != Some(proposal.group_id) {
            if group.is_some() {
                text.push('\n');
            }
            group = Some(proposal.group_id);
        }
        let files = if proposal.file_count == 1 {
            "1 file".to_owned()
        } else {
            format!("{} files", proposal.file_count)
        };
        let edition = if proposal.kind == "edition" {
            "edition of "
        } else {
            ""
        };
        text.push_str(&format!(
            "{}  {edition}{}, {files}\n",
            proposal.proposal_id,
            place(&proposal.root, &proposal.folder)
        ));
        if let Some(first) = proposal.candidates.first() {
            text.push_str(&format!("    {}\n", candidate(first)));
        }
    }
    text
}

fn render_proposal(proposal: &Proposal) -> String {
    let mut text = format!(
        "{}  {}\nFingerprint {}\n\nRests on:\n",
        proposal.proposal_id,
        place(&proposal.root, &proposal.folder),
        proposal.fingerprint
    );
    for evidence in &proposal.rests_on {
        let methods: Vec<String> = evidence.methods.iter().map(method).collect();
        text.push_str(&format!(
            "  disc {}, from {}; MusicBrainz names {}\n",
            server::safe_text(&evidence.disc_id),
            methods.join("; "),
            plural(evidence.releases, "release", "releases")
        ));
    }
    text.push_str("\nFiles:\n");
    for file in &proposal.files {
        text.push_str(&format!("  {}\n", server::safe_text(file)));
    }
    for (number, option) in (1..).zip(&proposal.candidates) {
        text.push_str(&format!(
            "\nCandidate {number}: {}\n  {}\n",
            server::safe_text(&option.mb_release_group_id),
            candidate(option)
        ));
        for value in &option.values {
            text.push_str(&format!(
                "  {}  {}\n",
                server::safe_text(&value.path),
                change_of(value)
            ));
        }
    }
    text
}

fn shape(album: &AlbumShape) -> String {
    let title = album
        .title
        .as_deref()
        .map_or_else(|| "an untitled album".to_owned(), server::safe_text);
    let artist = album.artist.as_deref().map_or_else(String::new, |artist| {
        format!(" by {}", server::safe_text(artist))
    });
    let year = album
        .first_year
        .map_or_else(String::new, |year| format!(" ({year})"));
    let editions = if album.releases > 1 {
        format!(" in {} editions", album.releases)
    } else {
        String::new()
    };
    format!(
        "  {title}{artist}{year}: {}, {}{editions}\n",
        plural(album.discs, "disc", "discs"),
        plural(album.tracks, "song", "songs")
    )
}

/// One value as it would change: the field, what it says now if known, and
/// what it would say.
fn change_of(value: &FileValue) -> String {
    let field = server::safe_text(&value.field);
    let after = value.value.as_deref().map_or_else(
        || "nothing".to_owned(),
        |value| format!("\"{}\"", server::safe_text(value)),
    );
    match &value.now {
        Some(now) => format!("{field}: \"{}\" -> {after}", server::safe_text(now)),
        None => format!("{field} = {after}"),
    }
}

fn artist_shape(artist: &ArtistShape) -> String {
    format!(
        "  {}: {}, {}\n",
        server::safe_text(&artist.name),
        plural(artist.albums, "album", "albums"),
        plural(artist.tracks, "song", "songs")
    )
}

fn render_preview(shown: &PreviewShown) -> String {
    let mut text = String::new();
    if !shown.undoes_decision_ids.is_empty() {
        text.push_str("Undoes:\n");
        for answer in &shown.undoes_decision_ids {
            text.push_str(&format!("  {answer}\n"));
        }
        text.push('\n');
    }
    text.push_str("Now:\n");
    text.extend(shown.artists_now.iter().map(artist_shape));
    text.extend(shown.now.iter().map(shape));
    text.push_str("\nAfter:\n");
    text.extend(shown.artists_after.iter().map(artist_shape));
    text.extend(shown.after.iter().map(shape));
    // Songs that would be joined or parted are said first, as they move
    // what a song's plays and ratings are counted on.
    if shown.recordings_joined > 0 {
        text.push_str(&format!(
            "\nJoins {} into others, as one song each.\n",
            plural(shown.recordings_joined, "song", "songs")
        ));
    }
    if shown.recordings_parted > 0 {
        text.push_str(&format!(
            "\nParts {} from the one each is now.\n",
            plural(shown.recordings_parted, "song", "songs")
        ));
    }
    // What would change on each file, leaving out what it says already.
    let changing: Vec<&FileValue> = shown
        .values
        .iter()
        .filter(|value| value.now != value.value)
        .collect();
    if !changing.is_empty() {
        text.push_str("\nOn the files:\n");
        for value in changing {
            text.push_str(&format!(
                "  {}  {}\n",
                place(&value.root, &value.path),
                change_of(value)
            ));
        }
    }
    text
}

fn method(method: &LayoutMethod) -> String {
    server::safe_text(match method {
        LayoutMethod::Log => "rip log",
        LayoutMethod::Cue => "CUE sheet",
        LayoutMethod::RenamedCue => "CUE sheet of renamed files",
        LayoutMethod::AccurateRip => "lengths and AccurateRip ID",
        LayoutMethod::Cddb => "lengths and CDDB ID",
        LayoutMethod::Unrecognized(word) => word,
    })
}

fn disc(disc: &Disc) -> String {
    let place = place(&disc.root, &disc.folder);
    let methods: Vec<String> = disc.methods.iter().map(method).collect();
    let tracks = if disc.tracks == 1 {
        "1 track".to_owned()
    } else {
        format!("{} tracks", disc.tracks)
    };
    let mut notes = vec![tracks, format!("from {}", methods.join("; "))];
    if disc.whole_file {
        notes.push("one file".to_owned());
    } else if !disc.matched {
        notes.push("files not matched".to_owned());
    }
    if disc.provisional {
        notes.push("provisional: its CDDB ID disagrees".to_owned());
    }
    let mut text = format!(
        "{}  {place}\n    {}\n",
        server::safe_text(&disc.disc_id),
        notes.join(", ")
    );
    for file in &disc.files {
        let position = if file.position == 0 {
            "all".to_owned()
        } else {
            file.position.to_string()
        };
        text.push_str(&format!(
            "    {position:>3}  {}\n",
            server::safe_text(&file.path)
        ));
    }
    text
}

fn render(list: &DiscList) -> String {
    let layouts = if list.discs.len() == 1 {
        "1 layout".to_owned()
    } else {
        format!("{} layouts", list.discs.len())
    };
    let mut text = format!(
        "{} of {} folders of audio have a disc layout. {layouts}.\n",
        list.with_layout, list.folders
    );
    for found in &list.discs {
        text.push('\n');
        text.push_str(&disc(found));
    }
    text
}

#[cfg(test)]
mod tests {
    use ritornel_client::contract::DiscFile;

    use super::*;

    #[test]
    fn unknown_verb_and_method_are_shown_escaped() {
        let answer: Answer = serde_json::from_value(serde_json::json!({
            "decisionId": DecisionId::from(ritornel_client::contract::Id::from_bytes([1; 16])),
            "verb": "may\u{7}be", "files": 1, "answeredAtMs": 0,
        }))
        .unwrap();
        // Escaped for a terminal, as it came for a program.
        let said = answer_line(&answer);
        assert!(said.ends_with("  may\\u{7}be\n"), "{said}");
        assert_eq!(serde_json::to_value(&answer).unwrap()["verb"], "may\u{7}be");
        assert_eq!(method(&LayoutMethod::parse("hd\ncd")), "hd\\ncd");
    }

    #[test]
    fn a_disc_is_shown_with_how_it_was_found_and_its_files() {
        let list = DiscList {
            library_revision: 3,
            folders: 2,
            with_layout: 1,
            discs: vec![Disc {
                root: "Music".to_owned(),
                folder: "Someone/An Album".to_owned(),
                disc_id: "49HHV7Eb8UKF3aQiNmu1GR8vKTY-".to_owned(),
                tracks: 2,
                sectors: 95_312,
                methods: vec![LayoutMethod::Log, LayoutMethod::Cue],
                provisional: false,
                whole_file: false,
                matched: true,
                files: vec![
                    DiscFile {
                        position: 1,
                        path: "Someone/An Album/01.flac".to_owned(),
                    },
                    DiscFile {
                        position: 2,
                        path: "Someone/An Album/02.flac".to_owned(),
                    },
                ],
            }],
        };
        assert_eq!(
            render(&list),
            "1 of 2 folders of audio have a disc layout. 1 layout.\n\n\
             49HHV7Eb8UKF3aQiNmu1GR8vKTY-  Music/Someone/An Album\n    \
             2 tracks, from rip log; CUE sheet\n      \
             1  Someone/An Album/01.flac\n      \
             2  Someone/An Album/02.flac\n"
        );
    }

    #[test]
    fn merge_is_told_in_the_ledger() {
        let answer: Answer = serde_json::from_value(serde_json::json!({
            "decisionId": DecisionId::from(Id::from_bytes([3; 16])), "verb": "merge",
            "title": "Iris Vane / Moss Trio", "files": 0, "answeredAtMs": 1,
        }))
        .unwrap();
        let line = answer_line(&answer);
        assert!(
            line.ends_with("  yes: merge Iris Vane / Moss Trio\n"),
            "{line}"
        );
    }

    #[test]
    fn two_ids_of_one_kind_are_named() {
        let artist = |byte| ArtistId::from(Id::from_bytes([byte; 16])).to_string();
        let release = |byte| ReleaseId::from(Id::from_bytes([byte; 16])).to_string();
        let artists = Both::of(&[&artist(1), &artist(2)]).unwrap();
        assert_eq!((artists.artists.len(), artists.are()), (2, "artists"));
        let releases = Both::of(&[&release(1), &release(2)]).unwrap();
        assert_eq!((releases.releases.len(), releases.are()), (2, "albums"));
        for mixed in [[artist(1), release(2)], [release(1), "b".to_owned()]] {
            let ids = mixed.each_ref().map(String::as_str);
            assert!(Both::of(&ids).is_err(), "{mixed:?}");
        }
    }

    #[test]
    fn preview_of_a_merge_shows_the_artists() {
        let shown: PreviewShown = serde_json::from_value(serde_json::json!({
            "libraryRevision": 1, "now": [], "after": [], "undoesDecisionIds": [],
            "recordingsJoined": 0, "recordingsParted": 0, "values": [],
            "artistsNow": [
                {"name": "Iris Vane", "albums": 1, "tracks": 9},
                {"name": "Moss Trio", "albums": 1, "tracks": 1},
            ],
            "artistsAfter": [{"name": "Moss Trio", "albums": 2, "tracks": 10}],
        }))
        .unwrap();
        let text = render_preview(&shown);
        assert!(text.starts_with(
            "Now:\n  Iris Vane: 1 album, 9 songs\n  Moss Trio: 1 album, 1 song\n\n\
             After:\n  Moss Trio: 2 albums, 10 songs\n"
        ));
    }

    #[test]
    fn disc_escapes_control_and_bidi_characters_in_paths() {
        let d = Disc {
            root: "Music\x1b[31m".to_owned(),
            folder: "Dir\u{202e}\nSub".to_owned(),
            disc_id: "id".to_owned(),
            tracks: 1,
            sectors: 100,
            methods: vec![LayoutMethod::Log],
            provisional: false,
            whole_file: false,
            matched: true,
            files: vec![DiscFile {
                position: 1,
                path: "Dir/01\x1b[2J\n.flac".to_owned(),
            }],
        };
        let rendered = disc(&d);
        assert!(!rendered.contains('\x1b'), "{rendered}");
        assert!(!rendered.contains('\u{202e}'), "{rendered}");
        assert!(
            rendered.contains("Music\\u{1b}[31m/Dir\\u{202e}\\nSub"),
            "{rendered}"
        );
        assert!(rendered.contains("Dir/01\\u{1b}[2J\\n.flac"), "{rendered}");
    }

    #[test]
    fn lookup_escapes_musicbrainz_title_artist_and_failure() {
        let done: LookupDone = serde_json::from_value(serde_json::json!({
            "commandId": ritornel_client::contract::CommandId::from(
                ritornel_client::contract::Id::from_bytes([2; 16])
            ),
            "status": "done",
            "discs": [{
                "discId": "disc\x1b[31m",
                "outcome": "replied",
                "failure": "err\nline\u{202e}",
                "albums": [{
                    "mbReleaseGroupId": "00000000-0000-0000-0000-000000000001",
                    "title": "Album\x1b]0;pwn\x07\u{202e}",
                    "artist": "Artist\nInjected",
                    "releases": 1
                }]
            }]
        }))
        .unwrap();
        let rendered = render_lookup(&done);
        assert!(!rendered.contains('\x1b'), "{rendered}");
        assert!(!rendered.contains('\u{202e}'), "{rendered}");
        assert!(rendered.contains("disc\\u{1b}[31m  asked\n"), "{rendered}");
        assert!(rendered.contains("    err\\nline\\u{202e}\n"), "{rendered}");
        assert!(
            rendered.contains(
                "    Album\\u{1b}]0;pwn\\u{7}\\u{202e} by Artist\\nInjected, 1 release\n"
            ),
            "{rendered}"
        );
    }
}
