//! Rockbox's `playback.log`: a line for each track played, as
//! `timestamp:elapsed_ms:total_ms:path`.

use ritornel_device::PlayLine;

/// The plays in `bytes`. A last line with no line end is not whole and is
/// left. A line that starts with `#` is a comment, wherever it is, and one
/// that is not of four parts is no play.
pub(crate) fn lines(bytes: &[u8]) -> Vec<PlayLine> {
    let mut found = Vec::new();
    let mut offset = 0;
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        let at = offset;
        offset += line.len() as u64;
        let Some(line) = line.strip_suffix(b"\n") else {
            break;
        };
        let text = String::from_utf8_lossy(line);
        if let Some(play) = play(at, text.strip_suffix('\r').unwrap_or(&text)) {
            found.push(play);
        }
    }
    found
}

fn play(offset: u64, line: &str) -> Option<PlayLine> {
    if line.starts_with('#') {
        return None;
    }
    let mut parts = line.splitn(4, ':');
    let (ended, position, length) = (parts.next()?, parts.next()?, parts.next()?);
    let path = parts.next()?;
    let path = under_root(path)?;
    let number = |text: &str| text.trim().parse::<i64>().ok();
    let millis = |text: &str| number(text).filter(|ms| *ms >= 0);
    Some(PlayLine {
        offset,
        text: line.to_owned(),
        ended_wall_s: number(ended),
        position_ms: millis(position),
        length_ms: millis(length),
        path: path.to_owned(),
    })
}

/// A logged path under the storage root: without the volume it is on
/// (`/<HDD0>/Music/…`), or as it is (`/Music/…`).
fn under_root(path: &str) -> Option<&str> {
    let path = path.trim_start_matches('/');
    let path = match path
        .strip_prefix('<')
        .and_then(|rest| rest.split_once(">/"))
    {
        Some((volume, rest)) if !volume.is_empty() && !volume.contains('/') => {
            rest.trim_start_matches('/')
        }
        _ => path,
    };
    (!path.is_empty()).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_is_read_by_its_rules() {
        let log = "# Started Ver. invented, Time 261127-142650\n\
                   1795790000:180000:200000:/<HDD0>/Music/Moss Arcade/01 Drift.mp3\n\
                   946685416:1000:200000:/Music/Moss Arcade/02 Kites: Two.mp3\r\n\
                   946685416:1000:200000:/Music/Moss Arcade/02 Kites: Two.mp3\n\
                   # a comment in the middle\n\
                   not a line\n\
                   0:-1:x:/<microSD1>/Music/a.mp3\n\
                   1:2:3:\n\
                   # at the end\n\
                   1795790300:5:200000:/Music/cut off.mp";
        let found = lines(log.as_bytes());
        let told: Vec<_> = found
            .iter()
            .map(|line| {
                (
                    line.ended_wall_s,
                    line.position_ms,
                    line.length_ms,
                    line.path.as_str(),
                )
            })
            .collect();
        let kites = (
            Some(946_685_416),
            Some(1000),
            Some(200_000),
            "Music/Moss Arcade/02 Kites: Two.mp3",
        );
        assert_eq!(
            told,
            [
                (
                    Some(1_795_790_000),
                    Some(180_000),
                    Some(200_000),
                    "Music/Moss Arcade/01 Drift.mp3"
                ),
                kites,
                // A tie, or a line that repeats, is a line of its own.
                kites,
                (Some(0), None, None, "Music/a.mp3"),
            ]
        );
        for line in &found {
            let at = usize::try_from(line.offset).unwrap();
            assert!(log[at..].starts_with(&line.text));
        }
        assert_ne!(found[1].offset, found[2].offset);
        assert!(lines(b"").is_empty());
        assert!(lines(b"1:2:3:/Music/a.mp3").is_empty());
    }

    #[test]
    fn only_a_volume_at_the_start_of_a_path_is_stripped() {
        for (logged, path) in [
            ("/<HDD0>/Music/a.mp3", "Music/a.mp3"),
            ("/Music/<a>/b.mp3", "Music/<a>/b.mp3"),
            ("/<not a volume.mp3", "<not a volume.mp3"),
            ("/<>/a.mp3", "<>/a.mp3"),
            ("Music/a.mp3", "Music/a.mp3"),
        ] {
            assert_eq!(under_root(logged), Some(path), "{logged}");
        }
        assert_eq!(under_root("/<HDD0>/"), None);
    }
}
