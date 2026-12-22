//! What an answer of History's holds: whole rows, as many as fit one message
//! ("Answer size" in docs/internals/contract.md), and the plays of
//! one as the contract carries them.

use ritornel_contract::{
    self as contract, HeardAlbum, HeardAlbums, HeardArtist, HeardArtists, HeardSong, HeardSongs,
    HistoryPlay, HistoryPlays, HistorySession, HistorySessionPage, HistorySessionPlay,
    HistorySessions, MAX_MESSAGE_BYTES, NeighborSong, NeighborSongs, Play, PlayOutcome,
    PlayedCapture, PlayedTrack, RecentPlays,
};
use ritornel_store::ops::unsigned;
use serde::Serialize;

use crate::history_pages::date;
use crate::{
    Error, HistoryPlayEntry, HistoryPlaysPage, HistorySessionEntry, HistorySessionPlayEntry,
    HistorySessionResult, HistorySessionsResult, ListenRow, PlayCursor, PlayRow,
};

/// What an answer leaves for the ID of its request, which the frame round it
/// repeats and a read is not told, in bytes as JSON writes it.
const ID_BYTES: usize = 256;

/// What the frame round an answer takes, `{"jsonrpc":"2.0","id":…,"result":…}`.
const FRAME_BYTES: usize = r#"{"jsonrpc":"2.0","id":,"result":}"#.len() + ID_BYTES;

/// What an answer may take.
pub(crate) const ROOM: usize = MAX_MESSAGE_BYTES - FRAME_BYTES;

/// How many bytes `value` is on the wire.
pub(crate) fn wire_bytes(value: &impl Serialize) -> Result<usize, Error> {
    Ok(serde_json::to_string(value)?.len())
}

/// An answer that lists rows.
pub(crate) trait Listed: Serialize {
    type Row: Serialize;
    fn rows(&mut self) -> &mut Vec<Self::Row>;
}

macro_rules! listed {
    ($($answer:ident.$rows:ident: $row:ident),+ $(,)?) => {$(
        impl Listed for $answer {
            type Row = $row;
            fn rows(&mut self) -> &mut Vec<$row> {
                &mut self.$rows
            }
        }
    )+};
}

listed! {
    HeardArtists.artists: HeardArtist,
    HeardAlbums.albums: HeardAlbum,
    HeardSongs.songs: HeardSong,
    NeighborSongs.songs: NeighborSong,
    RecentPlays.plays: Play,
    HistoryPlays.plays: HistoryPlay,
    HistorySessions.sessions: HistorySession,
    HistorySessionPage.plays: HistorySessionPlay,
}

/// How many of `answer`'s rows fit it, taken in the order of `places`. A row is
/// never cut, and the first is always one of them.
fn rows_that_fit<A: Listed>(
    answer: &mut A,
    places: impl IntoIterator<Item = usize>,
) -> Result<usize, Error> {
    let rows = std::mem::take(answer.rows());
    let (mut count, mut bytes) = (0, wire_bytes(answer)?);
    for row in places.into_iter().filter_map(|at| rows.get(at)) {
        // A comma parts it from the one before.
        bytes += wire_bytes(row)? + usize::from(count > 0);
        if count > 0 && bytes > ROOM {
            break;
        }
        count += 1;
    }
    *answer.rows() = rows;
    Ok(count)
}

/// Leaves out the last of `answer`'s rows that do not fit it.
pub(crate) fn shorten(answer: &mut impl Listed) -> Result<(), Error> {
    let len = answer.rows().len();
    let fit = rows_that_fit(answer, 0..len)?;
    answer.rows().truncate(fit);
    Ok(())
}

/// Reads a page of at most `limit` rows, and a shorter one while its `answer`
/// is too large, so that all a page says of what is around it is said of the
/// rows it has. `places` gives a page's rows in the order they were added.
pub(crate) fn page_that_fits<P, A: Listed>(
    mut limit: usize,
    read: impl Fn(usize) -> Result<P, Error>,
    answer: impl Fn(&P) -> A,
    places: impl Fn(&P) -> Vec<usize>,
) -> Result<P, Error> {
    loop {
        let page = read(limit)?;
        let places = places(&page);
        let len = places.len();
        let fit = rows_that_fit(&mut answer(&page), places)?;
        if fit == len {
            return Ok(page);
        }
        limit = fit;
    }
}

/// The answer of `history.recent`, of the `plays` read for it, newest first, of
/// which there were at most `limit`.
pub fn recent_answer(
    plays: Vec<PlayRow>,
    limit: usize,
    undelivered: u64,
) -> Result<RecentPlays, Error> {
    let plays: Vec<Play> = plays.into_iter().map(Into::into).collect();
    let page = |len: usize| {
        let more = len < plays.len() || len == limit;
        let plays: Vec<Play> = plays.iter().take(len).cloned().collect();
        let next = plays
            .last()
            .filter(|_| more)
            .map(|last| contract::PlayCursor {
                played_at_ms: last.played_at_ms,
                play_id: last.play_id,
            });
        Ok(RecentPlays {
            plays,
            next,
            undelivered,
        })
    };
    page_that_fits(plays.len(), page, RecentPlays::clone, |page| {
        (0..page.plays.len()).collect()
    })
}

/// The places of `len` rows in the order a page round `center` takes them:
/// the row itself, then one from each side in turn while both have any.
pub(crate) fn outward(len: usize, center: usize, older_first: bool) -> Vec<usize> {
    let mut places = vec![center];
    for step in 1..len {
        let older = center.checked_sub(step);
        let newer = Some(center + step).filter(|&at| at < len);
        let sides = if older_first {
            [older, newer]
        } else {
            [newer, older]
        };
        places.extend(sides.into_iter().flatten());
    }
    places
}

impl From<ListenRow> for PlayedCapture {
    fn from(listen: ListenRow) -> Self {
        Self {
            observation_id: listen.listen_id.into(),
            started_at_ms: listen.started_at_ms,
            ended_at_ms: listen.ended_at_ms,
            start_reason: listen.start_reason,
            end_reason: listen.end_reason,
            start_position_ms: unsigned(listen.start_position_ms),
            end_position_ms: unsigned(listen.end_position_ms),
            played_ms: unsigned(listen.played_ms),
            continues_observation_id: listen.continues.map(Into::into),
            zone_name: listen.zone_name,
        }
    }
}

impl From<PlayRow> for Play {
    fn from(row: PlayRow) -> Self {
        Self {
            play_id: row.play_id.into(),
            played_at_ms: row.at_ms,
            local_date: row.local_date.map(date),
            local_hour: row.local_hour.and_then(|hour| u32::try_from(hour).ok()),
            zone_name: row.zone_name,
            utc_offset_minutes: row
                .offset_minutes
                .and_then(|minutes| i32::try_from(minutes).ok()),
            clock_basis: row.clock_basis,
            track: PlayedTrack {
                track_id: row.appearance.map(Into::into),
                recording_id: row.recording.map(Into::into),
                title: row.title,
                artist: row.artist,
                album: row.album,
                song_subject: row.song_subject,
                artist_subject: row.artist_subject,
                album_subject: row.album_subject,
                image_id: row.image_id,
                dominant_color: row.dominant_color,
            },
            played_ms: row.played_ms.map(unsigned),
            duration_ms: row.track_duration_ms.map(unsigned),
            outcome: match row.outcome.as_str() {
                "listened" => PlayOutcome::Listened,
                "skipped" => PlayOutcome::Skipped,
                "partial" => PlayOutcome::Partial,
                _ => PlayOutcome::Unknown,
            },
            counts: row.counts,
            excluded: row.excluded,
            captures: row.listens.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<HistoryPlayEntry> for HistoryPlay {
    fn from(entry: HistoryPlayEntry) -> Self {
        Self {
            play: entry.play.into(),
            session_start: entry.session_start,
            session_start_play_id: entry.session_start_play_id.map(Into::into),
            first_song_play: entry.first_song_play,
            first_artist_play: entry.first_artist_play,
        }
    }
}

impl From<HistorySessionPlayEntry> for HistorySessionPlay {
    fn from(entry: HistorySessionPlayEntry) -> Self {
        Self {
            play: entry.play.into(),
            position: entry.position,
            omitted_before: entry.omitted_before,
            matched: entry.matched,
        }
    }
}

impl From<HistorySessionEntry> for HistorySession {
    fn from(session: HistorySessionEntry) -> Self {
        Self {
            session_start_play_id: session.session_start_play_id.map(Into::into),
            play_count: session.play_count,
            matched_count: session.matched_count,
            started_at_ms: session.started_at_ms,
            started_date: session.started_date,
            started_utc_offset_minutes: session.started_utc_offset_minutes,
            ended_at_ms: session.ended_at_ms,
            omitted_before: session.omitted_before,
            omitted_after: session.omitted_after,
            plays: session.plays.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<PlayCursor> for contract::PlayCursor {
    fn from(cursor: PlayCursor) -> Self {
        Self {
            played_at_ms: cursor.at_ms,
            play_id: cursor.play_id.into(),
        }
    }
}

impl From<HistoryPlaysPage> for HistoryPlays {
    fn from(page: HistoryPlaysPage) -> Self {
        Self {
            plays: page.plays.into_iter().map(Into::into).collect(),
            older: page.older.map(Into::into),
            newer: page.newer.map(Into::into),
            library_revision: page.library_revision,
        }
    }
}

impl From<HistorySessionsResult> for HistorySessions {
    fn from(page: HistorySessionsResult) -> Self {
        Self {
            sessions: page.sessions.into_iter().map(Into::into).collect(),
            older: page.older.map(Into::into),
            newer: page.newer.map(Into::into),
            library_revision: page.library_revision,
        }
    }
}

impl From<HistorySessionResult> for HistorySessionPage {
    fn from(page: HistorySessionResult) -> Self {
        Self {
            session_start_play_id: page.session_start_play_id.map(Into::into),
            play_count: page.play_count,
            matched_count: page.matched_count,
            started_at_ms: page.started_at_ms,
            started_date: page.started_date,
            started_utc_offset_minutes: page.started_utc_offset_minutes,
            ended_at_ms: page.ended_at_ms,
            omitted_before: page.omitted_before,
            omitted_after: page.omitted_after,
            plays: page.plays.into_iter().map(Into::into).collect(),
            older_play_id: page.older_play_id.map(Into::into),
            newer_play_id: page.newer_play_id.map(Into::into),
            library_revision: page.library_revision,
        }
    }
}

#[cfg(test)]
mod tests {
    use ritornel_contract::{Frame, RequestId, Response};

    use super::*;

    /// Artists whose rows are these many bytes, in an answer.
    fn artists(rows: &[usize]) -> HeardArtists {
        let named = |len: usize| {
            let mut artist = HeardArtist {
                key: String::new(),
                name: String::new(),
                artist_id: None,
                subject: None,
                image_id: None,
                portrait: None,
                dominant_color: None,
                heard: ritornel_contract::Heard::default(),
            };
            let bare = wire_bytes(&artist).unwrap();
            artist.name = "x".repeat(len - bare);
            artist
        };
        HeardArtists {
            artists: rows.iter().copied().map(named).collect(),
            total: 9,
            library_revision: 1,
        }
    }

    /// The whole message that carries `answer` to a request whose ID takes
    /// all that is left for one.
    fn message(answer: &impl Serialize) -> usize {
        let id = RequestId::Text("x".repeat(ID_BYTES - 2));
        Frame::Response(Response {
            id: Some(id),
            outcome: Ok(serde_json::to_value(answer).unwrap()),
        })
        .encode()
        .len()
    }

    #[test]
    fn rows_fill_a_message_to_its_last_byte() {
        const ROW: usize = 100_000;
        let ten = [ROW; 10];
        // An eleventh row, with its comma, takes what is left, or a byte more.
        let left = MAX_MESSAGE_BYTES - message(&artists(&ten)) - 1;
        for (last, fit) in [(left, 11), (left + 1, 10)] {
            let mut answer = artists(&[&ten[..], &[last]].concat());
            shorten(&mut answer).unwrap();
            assert_eq!(answer.artists.len(), fit);
            assert_eq!(message(&answer) == MAX_MESSAGE_BYTES, fit == 11);
        }

        // The first row is there, however large.
        let mut answer = artists(&[2 * MAX_MESSAGE_BYTES, ROW]);
        shorten(&mut answer).unwrap();
        assert_eq!(answer.artists.len(), 1);
        answer = artists(&[]);
        shorten(&mut answer).unwrap();
        assert!(answer.artists.is_empty());
    }

    #[test]
    fn page_shrinks_to_what_fits_and_says_so_of_itself() {
        // Rows of a hundred thousand bytes, of which ten fit.
        let read = |limit: usize| Ok((artists(&vec![100_000; limit.min(50)]), limit < 50));
        let places = |page: &(HeardArtists, bool)| (0..page.0.artists.len()).collect();
        let (page, more) = page_that_fits(500, read, |(page, _)| page.clone(), places).unwrap();
        assert_eq!((page.artists.len(), more), (10, true));
    }

    #[test]
    fn page_round_a_row_takes_from_each_side_in_turn() {
        assert_eq!(outward(5, 1, false), [1, 2, 0, 3, 4]);
        assert_eq!(outward(5, 3, true), [3, 2, 4, 1, 0]);
        assert_eq!(outward(1, 0, true), [0]);
    }
}
