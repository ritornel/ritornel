//! `ritornelctl ops identity-review`: the bindings marked for review, with the
//! candidate each nearly matched and why it did not bind.

use std::io::Write;
use std::time::Duration;

use ritornel_client::contract::methods::OpsIdentityReview;
use ritornel_client::contract::{FileFacts, Nearest, NoParams, ReviewList};
use ritornel_client::local;

use crate::cli::{Error, ServerArgs};
use crate::server;

/// How long the review may take: seconds for a large library.
const REVIEW_WAIT: Duration = Duration::from_secs(300);

pub(crate) fn review(
    args: &ServerArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let list = server::ask_for(args, env, Some(REVIEW_WAIT), async |client| {
        client.call::<OpsIdentityReview>(&NoParams {}).await
    })?;
    server::print(args, out, &list, render_review)
}

/// A length as minutes and seconds.
fn length(ms: u64) -> String {
    let seconds = (ms + 500) / 1000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// A file's tags on one line.
fn tags(file: &FileFacts) -> String {
    let or = |text: &Option<String>| {
        text.as_deref()
            .map_or_else(|| "?".to_owned(), server::safe_text)
    };
    format!(
        "{} — {} — {} — {}",
        or(&file.title),
        or(&file.artist),
        or(&file.album),
        file.duration_ms.map_or_else(|| "?".to_owned(), length)
    )
}

fn nearest(nearest: &Nearest) -> String {
    let mut text = format!("distance {:.3}", nearest.distance);
    if let Some(penalties) = &nearest.penalties {
        let mut parts = Vec::new();
        for (name, value) in [
            ("title", penalties.title),
            ("artist", penalties.artist),
            ("length", penalties.duration),
            ("album", penalties.album),
        ] {
            if value > 0.0 {
                parts.push(format!("{name} {value:.2}"));
            }
        }
        if penalties.shared_identifier {
            parts.push("shared identifier, halved".to_owned());
        }
        if !parts.is_empty() {
            text.push_str(&format!(": {}", parts.join(", ")));
        }
    }
    text
}

/// The review listing as a person reads it.
fn render_review(list: &ReviewList) -> String {
    let total: u64 = list.causes.iter().map(|count| count.count).sum();
    let mut text = format!("{total} marked for review.\n");
    for count in &list.causes {
        text.push_str(&format!(
            "\n{}: {}\n",
            server::safe_text(&count.name),
            count.count
        ));
        for review in list
            .reviews
            .iter()
            .filter(|review| review.cause.as_str() == count.name)
        {
            text.push_str(&format!(
                "\n  {}\n    this     {}\n",
                server::safe_text(&review.file.path),
                tags(&review.file)
            ));
            if let Some(near) = &review.nearest {
                text.push_str(&format!(
                    "    nearest  {}\n             {}\n             {}",
                    server::safe_text(&near.file.path),
                    tags(&near.file),
                    nearest(near)
                ));
                if let Some(gap) = review.runner_up_gap {
                    text.push_str(&format!(", runner-up {gap:.3} behind"));
                }
                text.push('\n');
                if let Some(id) = near.recording_id {
                    text.push_str(&format!("             recording {id}\n"));
                }
            }
            for contradiction in &review.contradictions {
                text.push_str(&format!("    {contradiction}\n"));
            }
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use ritornel_client::contract::{Count, Id, Penalties, Review, ReviewCause};

    use super::*;

    fn file(byte: u8, path: &str, album: &str, ms: u64) -> FileFacts {
        FileFacts {
            source_item_id: Id::from_bytes([byte; 16]).into(),
            path: path.to_owned(),
            title: Some("Glass Pier".to_owned()),
            artist: Some("Ninefold".to_owned()),
            album: Some(album.to_owned()),
            disc: None,
            track: Some(1),
            duration_ms: Some(ms),
        }
    }

    fn nearest_to(byte: u8) -> Nearest {
        Nearest {
            file: file(byte, "Ninefold/Long Field/01.flac", "Long Field", 200_000),
            distance: 0.0645,
            penalties: Some(Penalties {
                title: 0.0,
                artist: 0.0,
                duration: 0.2,
                album: 0.0,
                shared_identifier: false,
            }),
            recording_id: None,
        }
    }

    #[test]
    fn the_review_listing_groups_by_cause_with_counts() {
        let list = ReviewList {
            library_revision: 9,
            causes: vec![
                Count {
                    name: "other_album".to_owned(),
                    count: 1,
                },
                Count {
                    name: "length_same_album".to_owned(),
                    count: 1,
                },
            ],
            reviews: vec![
                Review {
                    cause: ReviewCause::OtherAlbum,
                    file: file(3, "Various/Night Drives/07.flac", "Night Drives", 201_000),
                    nearest: Some(Nearest {
                        distance: 0.0323,
                        penalties: Some(Penalties {
                            title: 0.0,
                            artist: 0.0,
                            duration: 0.0,
                            album: 1.0,
                            shared_identifier: false,
                        }),
                        recording_id: Some((Id::from_bytes([0x44; 16])).into()),
                        ..nearest_to(1)
                    }),
                    runner_up_gap: None,
                    candidates: 1,
                    contradictions: Vec::new(),
                },
                Review {
                    cause: ReviewCause::LengthSameAlbum,
                    file: file(2, "Ninefold/Long Field (2)/01.flac", "Long Field", 206_000),
                    nearest: Some(nearest_to(1)),
                    runner_up_gap: None,
                    candidates: 1,
                    contradictions: Vec::new(),
                },
            ],
        };
        assert_eq!(
            render_review(&list),
            "\
2 marked for review.

other_album: 1

  Various/Night Drives/07.flac
    this     Glass Pier — Ninefold — Night Drives — 3:21
    nearest  Ninefold/Long Field/01.flac
             Glass Pier — Ninefold — Long Field — 3:20
             distance 0.032: album 1.00
             recording recording_44444444444444444444444444444444

length_same_album: 1

  Ninefold/Long Field (2)/01.flac
    this     Glass Pier — Ninefold — Long Field — 3:26
    nearest  Ninefold/Long Field/01.flac
             Glass Pier — Ninefold — Long Field — 3:20
             distance 0.065: length 0.20
"
        );
    }
}
