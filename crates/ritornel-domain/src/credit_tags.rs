//! Pure parser for credit tags carried in a stored [`Payload`].
//!
//! Reads contributor credits already preserved verbatim in `source_item_revision`
//! payloads across FLAC/Vorbis comments, ID3v2 frames (including `TIPL`/`IPLS`/
//! `IPL` and `TMCL` alternating pairs), MP4 atoms, and APE tags.
//!
//! Every returned [`FileTagCredit`] is strictly track-scoped to the single source
//! item whose payload was parsed, carries no fabricated artist identifier, and
//! never guesses how to split artist strings on punctuation. Block precedence
//! matches [`crate::extract`]: container-native tags outrank ID3v2/APE, which
//! outrank ID3v1, with earlier blocks breaking ties per logical field.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::credits::{RoleCode, RoleGroup};
use crate::payload::{Payload, Tag};

/// One track-scoped printed credit parsed from a source item's stored tags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileTagCredit {
    /// Credited name as printed in the tag (trimmed of outer whitespace and NULs).
    pub printed_name: String,
    /// Stable normalized role code.
    pub role_code: RoleCode,
    /// Coarse display section for [`Self::role_code`].
    pub role_group: RoleGroup,
    /// Original role label supplied inside a paired tag (such as `TIPL`/`IPLS`),
    /// when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_role: Option<String>,
    /// Instrument or vocal part carried by a performer or musician-credits tag,
    /// when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instrument: Option<String>,
    /// Original stored tag field name (e.g. `COMPOSER`, `TCOM`, `TIPL`,
    /// `TXXX:PRODUCER`, `com.apple.iTunes:PRODUCER`).
    pub source_field: String,
    /// Tag block recorded by the reader (`flac`, `vorbis`, `id3v2`, `isomp4`,
    /// `apev2`, etc.), when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_block: Option<String>,
}

/// Logical field key used to pick one winning metadata block per field.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum FieldKey {
    Role(RoleCode),
    Performers,
    OtherRole(String),
}

struct Candidate<'a> {
    field: FieldKey,
    block: Option<&'a str>,
    rank: u8,
    pos: usize,
    credit: FileTagCredit,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DedupKey {
    printed_name: String,
    role_code: RoleCode,
    instrument_lower: Option<String>,
    other_role_lower: Option<String>,
}

/// Extracts track-scoped printed credit rows from one source item's stored
/// [`Payload`], in payload order.
#[must_use]
pub fn extract_credit_tags(payload: &Payload) -> Vec<FileTagCredit> {
    let mut candidates = Vec::new();
    for (pos, tag) in payload.tags.iter().enumerate() {
        if tag.binary_len.is_some() {
            continue;
        }
        collect_tag_candidates(tag, pos, &mut candidates);
    }

    // One best block per logical field, following `extract.rs` precedence:
    // higher block rank wins, then earliest tag position in the payload.
    let mut best_block: HashMap<FieldKey, (Option<&str>, u8, usize)> = HashMap::new();
    for cand in &candidates {
        let replace = match best_block.get(&cand.field) {
            None => true,
            Some(&(_, best_rank, best_pos)) => {
                (cand.rank, std::cmp::Reverse(cand.pos)) > (best_rank, std::cmp::Reverse(best_pos))
            }
        };
        if replace {
            best_block.insert(cand.field.clone(), (cand.block, cand.rank, cand.pos));
        }
    }

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for cand in candidates {
        if best_block
            .get(&cand.field)
            .is_some_and(|&(winner, _, _)| winner == cand.block)
        {
            let dedup = DedupKey {
                printed_name: cand.credit.printed_name.clone(),
                role_code: cand.credit.role_code,
                instrument_lower: cand
                    .credit
                    .instrument
                    .as_deref()
                    .map(str::to_ascii_lowercase),
                other_role_lower: (cand.credit.role_code == RoleCode::Other).then(|| {
                    cand.credit
                        .original_role
                        .as_deref()
                        .map(normalize_role_key)
                        .unwrap_or_default()
                }),
            };
            if seen.insert(dedup) {
                out.push(cand.credit);
            }
        }
    }
    out
}

struct TagCtx<'a> {
    tag: &'a Tag,
    pos: usize,
    source_field: String,
}

impl<'a> TagCtx<'a> {
    fn push(
        &self,
        out: &mut Vec<Candidate<'a>>,
        field: FieldKey,
        role_code: RoleCode,
        printed_name: &str,
        original_role: Option<&str>,
        instrument: Option<&str>,
    ) {
        let block = self.tag.block.as_deref();
        out.push(Candidate {
            field,
            block,
            rank: block_rank(block),
            pos: self.pos,
            credit: FileTagCredit {
                printed_name: printed_name.to_owned(),
                role_code,
                role_group: role_code.group(),
                original_role: original_role.map(str::to_owned),
                instrument: instrument.map(str::to_owned),
                source_field: self.source_field.clone(),
                source_block: self.tag.block.clone(),
            },
        });
    }
}

fn collect_tag_candidates<'a>(tag: &'a Tag, pos: usize, out: &mut Vec<Candidate<'a>>) {
    let source_field = display_field(tag);
    let (bare, namespaced) = strip_namespace(&source_field);
    let bare_lower = bare.to_ascii_lowercase();
    let ctx = TagCtx {
        tag,
        pos,
        source_field,
    };

    if !namespaced && matches!(bare_lower.as_str(), "tipl" | "ipls" | "ipl") {
        for [raw_role, raw_name] in tag.values.as_chunks::<2>().0 {
            let role_text = trimmed(raw_role);
            let name = trimmed(raw_name);
            if role_text.is_empty() || name.is_empty() {
                continue;
            }
            let role_code = classify_involved_role(role_text);
            let field = match role_code {
                RoleCode::Performer | RoleCode::Vocal | RoleCode::Instrument => {
                    FieldKey::Performers
                }
                RoleCode::Other => FieldKey::OtherRole(normalize_role_key(role_text)),
                code => FieldKey::Role(code),
            };
            ctx.push(out, field, role_code, name, Some(role_text), None);
        }
        return;
    }

    if !namespaced && bare_lower == "tmcl" {
        for [raw_inst, raw_name] in tag.values.as_chunks::<2>().0 {
            let inst = trimmed(raw_inst);
            let name = trimmed(raw_name);
            if inst.is_empty() || name.is_empty() {
                continue;
            }
            let role_code = classify_musician_part(inst);
            ctx.push(out, FieldKey::Performers, role_code, name, None, Some(inst));
        }
        return;
    }

    if bare_lower == "performer" {
        for raw in &tag.values {
            let value = trimmed(raw);
            if value.is_empty() {
                continue;
            }
            let (name, instrument) = split_performer_instrument(value);
            let role_code = instrument
                .map(classify_musician_part)
                .unwrap_or(RoleCode::Performer);
            ctx.push(out, FieldKey::Performers, role_code, name, None, instrument);
        }
        return;
    }

    let (field, role_code) = if !namespaced && bare_lower == "\u{a9}sol" {
        (FieldKey::Performers, RoleCode::Performer)
    } else if let Some(role) = dedicated_role(&bare_lower, namespaced) {
        (FieldKey::Role(role), role)
    } else {
        return;
    };

    for raw in &tag.values {
        let name = trimmed(raw);
        if !name.is_empty() {
            ctx.push(out, field.clone(), role_code, name, None, None);
        }
    }
}

/// Maps a lowercased dedicated single-role tag name (across Vorbis/FLAC, ID3v2,
/// MP4, and APE) to its [`RoleCode`].
fn dedicated_role(lower: &str, namespaced: bool) -> Option<RoleCode> {
    let common = match lower {
        "composer" => Some(RoleCode::Composer),
        "lyricist" => Some(RoleCode::Lyricist),
        "writer" => Some(RoleCode::Writer),
        "arranger" => Some(RoleCode::Arranger),
        "conductor" => Some(RoleCode::Conductor),
        "producer" => Some(RoleCode::Producer),
        "mixer" => Some(RoleCode::Mix),
        "engineer" => Some(RoleCode::Engineer),
        "djmixer" | "dj-mixer" => Some(RoleCode::DjMixer),
        "remixer" => Some(RoleCode::Remixer),
        _ => None,
    };
    if common.is_some() || namespaced {
        return common;
    }
    match lower {
        "tcom" | "tcm" | "\u{a9}wrt" | "\u{a9}com" => Some(RoleCode::Composer),
        "text" | "txt" => Some(RoleCode::Lyricist),
        "\u{a9}arg" => Some(RoleCode::Arranger),
        "tpe3" | "tp3" | "\u{a9}con" => Some(RoleCode::Conductor),
        "\u{a9}prd" => Some(RoleCode::Producer),
        "mixartist" | "tpe4" | "tp4" => Some(RoleCode::Remixer),
        _ => None,
    }
}

/// Classifies an involved-people role label (`TIPL`/`IPLS`/`IPL`).
/// Unknown labels stay [`RoleCode::Other`] and are never guessed as performers.
fn classify_involved_role(raw: &str) -> RoleCode {
    match normalize_role_key(raw).as_str() {
        "producer" => RoleCode::Producer,
        "co producer" | "coproducer" => RoleCode::CoProducer,
        "executive producer" => RoleCode::ExecutiveProducer,
        "additional producer" => RoleCode::AdditionalProducer,
        "assistant producer" => RoleCode::AssistantProducer,
        "associate producer" => RoleCode::AssociateProducer,
        "mix" | "mixer" | "mixing" | "mix engineer" | "mixing engineer" => RoleCode::Mix,
        "dj mix" | "mix dj" | "dj mixer" | "djmixer" => RoleCode::DjMixer,
        "engineer" => RoleCode::Engineer,
        "recording" | "recording engineer" | "recordist" => RoleCode::Recording,
        "mastering" | "mastering engineer" => RoleCode::Mastering,
        "audio" | "audio engineer" | "sound" | "sound engineer" | "balance"
        | "balance engineer" => RoleCode::Audio,
        "programming" | "programmer" => RoleCode::Programming,
        "editor" | "editing" => RoleCode::Editor,
        "remixer" | "remix" => RoleCode::Remixer,
        "composer" => RoleCode::Composer,
        "lyricist" => RoleCode::Lyricist,
        "writer" | "songwriter" => RoleCode::Writer,
        "arranger" | "instrument arranger" | "vocal arranger" => RoleCode::Arranger,
        "orchestrator" => RoleCode::Orchestrator,
        "librettist" => RoleCode::Librettist,
        "translator" => RoleCode::Translator,
        "conductor" => RoleCode::Conductor,
        "chorus master" => RoleCode::ChorusMaster,
        "concertmaster" => RoleCode::Concertmaster,
        "performer" => RoleCode::Performer,
        "vocal" | "vocals" => RoleCode::Vocal,
        "art direction" => RoleCode::ArtDirection,
        "design" | "graphic design" => RoleCode::Design,
        "illustration" | "illustrator" => RoleCode::Illustration,
        "photography" | "photographer" => RoleCode::Photography,
        "liner notes" => RoleCode::LinerNotes,
        "packaging" => RoleCode::Packaging,
        _ => RoleCode::Other,
    }
}

/// Classifies a musician part (`TMCL` instrument or `PERFORMER` parenthetical)
/// as [`RoleCode::Vocal`] when it names a vocal part, otherwise [`RoleCode::Instrument`].
fn classify_musician_part(part: &str) -> RoleCode {
    let is_vocal = part
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| word.eq_ignore_ascii_case("vocal") || word.eq_ignore_ascii_case("vocals"));
    if is_vocal {
        RoleCode::Vocal
    } else {
        RoleCode::Instrument
    }
}

/// Splits Picard's `Name (instrument)` convention on `PERFORMER` tags when a
/// non-empty balanced trailing `(...)` is separated from a non-empty name by
/// whitespace. Everything else stays intact as the printed name.
fn split_performer_instrument(value: &str) -> (&str, Option<&str>) {
    if !value.ends_with(')') {
        return (value, None);
    }
    let mut depth = 0u32;
    let mut open_idx = None;
    for (idx, ch) in value.char_indices().rev() {
        match ch {
            ')' => depth += 1,
            '(' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    open_idx = Some(idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(open) = open_idx else {
        return (value, None);
    };
    let (Some(before), Some(inside)) = (
        value.get(..open),
        value.get(open + 1..value.len().saturating_sub(1)),
    ) else {
        return (value, None);
    };
    let name = trimmed(before);
    let inst = trimmed(inside);
    if !before.ends_with(char::is_whitespace) || name.is_empty() || inst.is_empty() {
        return (value, None);
    }
    (name, Some(inst))
}

fn strip_namespace(name: &str) -> (&str, bool) {
    for prefix in ["TXXX:", "TXX:", "com.apple.iTunes:"] {
        if let Some(head) = name.get(..prefix.len())
            && head.eq_ignore_ascii_case(prefix)
            && let Some(rest) = name.get(prefix.len()..)
        {
            return (rest, true);
        }
    }
    (name, false)
}

fn display_field(tag: &Tag) -> String {
    match (tag.key.as_str(), tag.sub.as_deref()) {
        ("----", Some(sub)) => sub.to_owned(),
        (key, Some(sub)) => format!("{key}:{sub}"),
        (key, None) => key.to_owned(),
    }
}

fn block_rank(block: Option<&str>) -> u8 {
    match block {
        Some("id3v1") => 0,
        Some(block) if block.starts_with("id3v2") || block.starts_with("ape") => 1,
        _ => 2,
    }
}

fn trimmed(value: &str) -> &str {
    value.trim_matches(|c: char| c.is_whitespace() || c == '\0')
}

fn normalize_role_key(raw: &str) -> String {
    trimmed(raw)
        .split(|c: char| c == '-' || c == '_' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credits::RoleFilter;
    use crate::payload::PAYLOAD_VERSION;

    fn payload(tags: Vec<Tag>) -> Payload {
        Payload {
            v: PAYLOAD_VERSION,
            path: "Invented Artist/Invented Record/01 Track.flac".to_owned(),
            size: 1,
            mtime_ms: 1,
            container: None,
            audio: None,
            tags,
            pictures: Vec::new(),
            folder_images: Vec::new(),
            error: None,
        }
    }

    fn tag(block: Option<&str>, key: &str, values: &[&str]) -> Tag {
        let (key, sub) = match key.split_once('|') {
            Some((k, s)) => (k, Some(s.to_owned())),
            None => (key, None),
        };
        Tag {
            key: key.to_owned(),
            block: block.map(str::to_owned),
            sub,
            values: values.iter().map(|s| (*s).to_owned()).collect(),
            binary_len: None,
        }
    }

    #[test]
    fn vorbis_credit_tags_preserve_roles_instruments_and_order() {
        let p = payload(vec![
            tag(Some("flac"), "COMPOSER", &["Ada Wren"]),
            tag(Some("flac"), "COMPOSER", &["Bram Sol"]),
            tag(Some("flac"), "LYRICIST", &["Cora Lin"]),
            tag(Some("flac"), "WRITER", &["Devon Park"]),
            tag(Some("flac"), "ARRANGER", &["Elin Frost"]),
            tag(Some("flac"), "CONDUCTOR", &["Farah Osei"]),
            tag(Some("flac"), "PERFORMER", &["River Vale (cello)"]),
            tag(Some("flac"), "PERFORMER", &["Maya Lin (lead vocals)"]),
            tag(Some("flac"), "PERFORMER", &["Jules Park"]),
            tag(Some("flac"), "PRODUCER", &["Dawn Mercer"]),
            tag(Some("flac"), "ENGINEER", &["Ash Vale"]),
            tag(Some("flac"), "MIXER", &["Casey Reed"]),
            tag(Some("flac"), "DJMIXER", &["Noel Vance"]),
            tag(Some("flac"), "REMIXER", &["Tessa Grey"]),
        ]);
        let credits = extract_credit_tags(&p);
        let summary: Vec<_> = credits
            .iter()
            .map(|c| {
                (
                    c.printed_name.as_str(),
                    c.role_code,
                    c.role_group,
                    c.original_role.as_deref(),
                    c.instrument.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    "Ada Wren",
                    RoleCode::Composer,
                    RoleGroup::Writing,
                    None,
                    None
                ),
                (
                    "Bram Sol",
                    RoleCode::Composer,
                    RoleGroup::Writing,
                    None,
                    None
                ),
                (
                    "Cora Lin",
                    RoleCode::Lyricist,
                    RoleGroup::Writing,
                    None,
                    None
                ),
                (
                    "Devon Park",
                    RoleCode::Writer,
                    RoleGroup::Writing,
                    None,
                    None
                ),
                (
                    "Elin Frost",
                    RoleCode::Arranger,
                    RoleGroup::Writing,
                    None,
                    None
                ),
                (
                    "Farah Osei",
                    RoleCode::Conductor,
                    RoleGroup::Performers,
                    None,
                    None,
                ),
                (
                    "River Vale",
                    RoleCode::Instrument,
                    RoleGroup::Performers,
                    None,
                    Some("cello"),
                ),
                (
                    "Maya Lin",
                    RoleCode::Vocal,
                    RoleGroup::Performers,
                    None,
                    Some("lead vocals"),
                ),
                (
                    "Jules Park",
                    RoleCode::Performer,
                    RoleGroup::Performers,
                    None,
                    None,
                ),
                (
                    "Dawn Mercer",
                    RoleCode::Producer,
                    RoleGroup::ProductionAndSound,
                    None,
                    None,
                ),
                (
                    "Ash Vale",
                    RoleCode::Engineer,
                    RoleGroup::ProductionAndSound,
                    None,
                    None,
                ),
                (
                    "Casey Reed",
                    RoleCode::Mix,
                    RoleGroup::ProductionAndSound,
                    None,
                    None,
                ),
                (
                    "Noel Vance",
                    RoleCode::DjMixer,
                    RoleGroup::ProductionAndSound,
                    None,
                    None,
                ),
                (
                    "Tessa Grey",
                    RoleCode::Remixer,
                    RoleGroup::ProductionAndSound,
                    None,
                    None,
                ),
            ]
        );
        assert!(
            credits
                .iter()
                .all(|c| c.source_block.as_deref() == Some("flac"))
        );
    }

    #[test]
    fn id3v2_frames_tipl_ipls_tmcl_and_legacy_v22_parse_cleanly() {
        let p = payload(vec![
            tag(Some("id3v2"), "TCOM", &["Ada Wren", "Bram Sol"]),
            tag(Some("id3v2"), "TEXT", &["Cora Lin"]),
            tag(Some("id3v2"), "TPE3", &["Farah Osei"]),
            tag(Some("id3v2"), "TPE4", &["Tessa Grey"]),
            tag(
                Some("id3v2"),
                "TIPL",
                &[
                    "producer",
                    "Dawn Mercer",
                    "co-producer",
                    "Eli North",
                    "executive producer",
                    "Morgan Lee",
                    "additional producer",
                    "Sora Cho",
                    "reissue producer",
                    "Quinn Park",
                    "engineer",
                    "Ash Vale",
                    "mix",
                    "Casey Reed",
                    "DJ-mix",
                    "Noel Vance",
                    "mastering",
                    "Pia Lind",
                    "tape op",
                    "Samira Roy",
                ],
            ),
            tag(
                Some("id3v2"),
                "TMCL",
                &["cello", "River Vale", "background vocals", "Maya Lin"],
            ),
        ]);
        let credits = extract_credit_tags(&p);
        let pairs: Vec<_> = credits
            .iter()
            .map(|c| {
                (
                    c.printed_name.as_str(),
                    c.role_code,
                    c.original_role.as_deref(),
                    c.instrument.as_deref(),
                    c.source_field.as_str(),
                )
            })
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("Ada Wren", RoleCode::Composer, None, None, "TCOM"),
                ("Bram Sol", RoleCode::Composer, None, None, "TCOM"),
                ("Cora Lin", RoleCode::Lyricist, None, None, "TEXT"),
                ("Farah Osei", RoleCode::Conductor, None, None, "TPE3"),
                ("Tessa Grey", RoleCode::Remixer, None, None, "TPE4"),
                (
                    "Dawn Mercer",
                    RoleCode::Producer,
                    Some("producer"),
                    None,
                    "TIPL",
                ),
                (
                    "Eli North",
                    RoleCode::CoProducer,
                    Some("co-producer"),
                    None,
                    "TIPL",
                ),
                (
                    "Morgan Lee",
                    RoleCode::ExecutiveProducer,
                    Some("executive producer"),
                    None,
                    "TIPL",
                ),
                (
                    "Sora Cho",
                    RoleCode::AdditionalProducer,
                    Some("additional producer"),
                    None,
                    "TIPL",
                ),
                (
                    "Quinn Park",
                    RoleCode::Other,
                    Some("reissue producer"),
                    None,
                    "TIPL",
                ),
                (
                    "Ash Vale",
                    RoleCode::Engineer,
                    Some("engineer"),
                    None,
                    "TIPL",
                ),
                ("Casey Reed", RoleCode::Mix, Some("mix"), None, "TIPL"),
                (
                    "Noel Vance",
                    RoleCode::DjMixer,
                    Some("DJ-mix"),
                    None,
                    "TIPL",
                ),
                (
                    "Pia Lind",
                    RoleCode::Mastering,
                    Some("mastering"),
                    None,
                    "TIPL",
                ),
                ("Samira Roy", RoleCode::Other, Some("tape op"), None, "TIPL",),
                (
                    "River Vale",
                    RoleCode::Instrument,
                    None,
                    Some("cello"),
                    "TMCL",
                ),
                (
                    "Maya Lin",
                    RoleCode::Vocal,
                    None,
                    Some("background vocals"),
                    "TMCL",
                ),
            ]
        );

        // Strict production filter includes only producer and co-producer.
        let strict_producers: Vec<&str> = credits
            .iter()
            .filter(|c| RoleFilter::Production.matches(c.role_code, c.role_group))
            .map(|c| c.printed_name.as_str())
            .collect();
        assert_eq!(strict_producers, vec!["Dawn Mercer", "Eli North"]);

        // Legacy ID3v2.2 frames and ID3v2.3 IPLS preserve original field names.
        let legacy = extract_credit_tags(&payload(vec![
            tag(Some("id3v2"), "TCM", &["Ada Wren"]),
            tag(Some("id3v2"), "TXT", &["Cora Lin"]),
            tag(Some("id3v2"), "TP3", &["Farah Osei"]),
            tag(Some("id3v2"), "TP4", &["Tessa Grey"]),
            tag(Some("id3v2"), "IPL", &["producer", "Dawn Mercer"]),
            tag(Some("id3v2"), "TXX|Writer", &["Devon Park"]),
        ]));
        assert_eq!(
            legacy
                .iter()
                .map(|c| (
                    c.source_field.as_str(),
                    c.role_code,
                    c.printed_name.as_str()
                ))
                .collect::<Vec<_>>(),
            vec![
                ("TCM", RoleCode::Composer, "Ada Wren"),
                ("TXT", RoleCode::Lyricist, "Cora Lin"),
                ("TP3", RoleCode::Conductor, "Farah Osei"),
                ("TP4", RoleCode::Remixer, "Tessa Grey"),
                ("IPL", RoleCode::Producer, "Dawn Mercer"),
                ("TXX:Writer", RoleCode::Writer, "Devon Park"),
            ]
        );
    }

    #[test]
    fn mp4_and_apev2_shapes_match_reader_output() {
        let mp4 = extract_credit_tags(&payload(vec![
            tag(Some("isomp4"), "\u{a9}wrt", &["Ada Wren"]),
            tag(Some("isomp4"), "\u{a9}arg", &["Elin Frost"]),
            tag(Some("isomp4"), "\u{a9}con", &["Farah Osei"]),
            tag(Some("isomp4"), "\u{a9}prd", &["Dawn Mercer"]),
            tag(Some("isomp4"), "\u{a9}sol", &["Jules Park"]),
            tag(Some("isomp4"), "com.apple.iTunes:LYRICIST", &["Cora Lin"]),
            tag(Some("isomp4"), "com.apple.iTunes:ENGINEER", &["Ash Vale"]),
            tag(Some("isomp4"), "com.apple.iTunes:MIXER", &["Casey Reed"]),
            tag(Some("isomp4"), "com.apple.iTunes:DJMIXER", &["Noel Vance"]),
            tag(Some("isomp4"), "com.apple.iTunes:REMIXER", &["Tessa Grey"]),
            tag(
                Some("isomp4"),
                "com.apple.iTunes:PERFORMER",
                &["River Vale (upright bass)"],
            ),
            tag(
                Some("isomp4"),
                "----|com.apple.iTunes:WRITER",
                &["Devon Park"],
            ),
        ]));
        assert_eq!(
            mp4.iter()
                .map(|c| (
                    c.role_code,
                    c.printed_name.as_str(),
                    c.instrument.as_deref(),
                    c.source_field.as_str(),
                ))
                .collect::<Vec<_>>(),
            vec![
                (RoleCode::Composer, "Ada Wren", None, "\u{a9}wrt"),
                (RoleCode::Arranger, "Elin Frost", None, "\u{a9}arg"),
                (RoleCode::Conductor, "Farah Osei", None, "\u{a9}con"),
                (RoleCode::Producer, "Dawn Mercer", None, "\u{a9}prd"),
                (RoleCode::Performer, "Jules Park", None, "\u{a9}sol"),
                (
                    RoleCode::Lyricist,
                    "Cora Lin",
                    None,
                    "com.apple.iTunes:LYRICIST",
                ),
                (
                    RoleCode::Engineer,
                    "Ash Vale",
                    None,
                    "com.apple.iTunes:ENGINEER",
                ),
                (RoleCode::Mix, "Casey Reed", None, "com.apple.iTunes:MIXER"),
                (
                    RoleCode::DjMixer,
                    "Noel Vance",
                    None,
                    "com.apple.iTunes:DJMIXER",
                ),
                (
                    RoleCode::Remixer,
                    "Tessa Grey",
                    None,
                    "com.apple.iTunes:REMIXER",
                ),
                (
                    RoleCode::Instrument,
                    "River Vale",
                    Some("upright bass"),
                    "com.apple.iTunes:PERFORMER",
                ),
                (
                    RoleCode::Writer,
                    "Devon Park",
                    None,
                    "com.apple.iTunes:WRITER",
                ),
            ]
        );

        let ape = extract_credit_tags(&payload(vec![
            tag(Some("apev2"), "Composer", &["Ada Wren", "Bram Sol"]),
            tag(Some("apev2"), "Producer", &["Dawn Mercer"]),
            tag(Some("apev2"), "MixArtist", &["Tessa Grey"]),
            tag(Some("apev2"), "DJMixer", &["Noel Vance"]),
            tag(Some("apev2"), "Performer", &["River Vale (viola)"]),
        ]));
        assert_eq!(
            ape.iter()
                .map(|c| (
                    c.role_code,
                    c.printed_name.as_str(),
                    c.instrument.as_deref()
                ))
                .collect::<Vec<_>>(),
            vec![
                (RoleCode::Composer, "Ada Wren", None),
                (RoleCode::Composer, "Bram Sol", None),
                (RoleCode::Producer, "Dawn Mercer", None),
                (RoleCode::Remixer, "Tessa Grey", None),
                (RoleCode::DjMixer, "Noel Vance", None),
                (RoleCode::Instrument, "River Vale", Some("viola")),
            ]
        );
    }

    #[test]
    fn mixed_blocks_follow_extract_precedence_per_field() {
        // ID3v2 precedes FLAC in the file, and APEv2 follows:
        // - FLAC wins Composer, Producer, and Performers despite appearing later.
        // - ID3v2 still supplies Lyricist, Engineer, and Conductor missing in FLAC.
        // - ID3v2 beats APEv2 on equal-rank tie because ID3v2 appeared earlier.
        // - Empty FLAC Lyricist does not suppress ID3v2 Lyricist.
        let p = payload(vec![
            tag(Some("id3v2"), "TCOM", &["Stale Composer"]),
            tag(Some("id3v2"), "TEXT", &["Cora Lin"]),
            tag(Some("id3v2"), "TPE3", &["Farah Osei"]),
            tag(
                Some("id3v2"),
                "TIPL",
                &["producer", "Stale Producer", "engineer", "Ash Vale"],
            ),
            tag(Some("id3v2"), "TMCL", &["bass", "Stale Bassist"]),
            tag(Some("flac"), "COMPOSER", &["Ada Wren"]),
            tag(Some("flac"), "LYRICIST", &["  \0  "]),
            tag(Some("flac"), "PRODUCER", &["Dawn Mercer"]),
            tag(Some("flac"), "PERFORMER", &["River Vale (cello)"]),
            tag(Some("apev2"), "Lyricist", &["Late Ape Lyricist"]),
            tag(Some("apev2"), "Mixer", &["Casey Reed"]),
        ]);
        let credits = extract_credit_tags(&p);
        assert_eq!(
            credits
                .iter()
                .map(|c| (
                    c.source_block.as_deref(),
                    c.role_code,
                    c.printed_name.as_str(),
                ))
                .collect::<Vec<_>>(),
            vec![
                (Some("id3v2"), RoleCode::Lyricist, "Cora Lin"),
                (Some("id3v2"), RoleCode::Conductor, "Farah Osei"),
                (Some("id3v2"), RoleCode::Engineer, "Ash Vale"),
                (Some("flac"), RoleCode::Composer, "Ada Wren"),
                (Some("flac"), RoleCode::Producer, "Dawn Mercer"),
                (Some("flac"), RoleCode::Instrument, "River Vale"),
                (Some("apev2"), RoleCode::Mix, "Casey Reed"),
            ]
        );
    }

    #[test]
    fn repeated_values_collapse_only_exact_duplicates() {
        let p = payload(vec![
            tag(Some("id3v2"), "TCOM", &["Ada Wren", "Bram Sol", "Ada Wren"]),
            tag(Some("id3v2"), "TIPL", &["producer", "Dawn Mercer"]),
            tag(Some("id3v2"), "IPLS", &["Producer", "Dawn Mercer"]),
            tag(Some("id3v2"), "TXXX|PRODUCER", &["Dawn Mercer"]),
            tag(Some("id3v2"), "TXXX|PRODUCER", &["D. Mercer"]),
            tag(
                Some("id3v2"),
                "TMCL",
                &[
                    "cello",
                    "River Vale",
                    "piano",
                    "River Vale",
                    "Cello",
                    "River Vale",
                ],
            ),
        ]);
        let credits = extract_credit_tags(&p);
        assert_eq!(
            credits
                .iter()
                .map(|c| (
                    c.role_code,
                    c.printed_name.as_str(),
                    c.instrument.as_deref()
                ))
                .collect::<Vec<_>>(),
            vec![
                (RoleCode::Composer, "Ada Wren", None),
                (RoleCode::Composer, "Bram Sol", None),
                (RoleCode::Producer, "Dawn Mercer", None),
                (RoleCode::Producer, "D. Mercer", None),
                (RoleCode::Instrument, "River Vale", Some("cello")),
                (RoleCode::Instrument, "River Vale", Some("piano")),
            ]
        );
    }

    #[test]
    fn malformed_pairs_and_binary_tags_are_handled_safely() {
        let mut binary_producer = tag(Some("apev2"), "Producer", &["6461776e"]);
        binary_producer.binary_len = Some(4);
        let p = payload(vec![
            binary_producer,
            // Single element, trailing odd element, empty role, empty name, trailing NULs.
            tag(Some("id3v2"), "TIPL", &["lone"]),
            tag(
                Some("id3v2"),
                "TIPL",
                &[
                    "producer",
                    "Dawn Mercer",
                    "",
                    "Shifted Name",
                    "engineer",
                    " \0 ",
                    "mix",
                    "Casey Reed",
                    "orphan-role",
                ],
            ),
            // Separate frame after odd frame pairs independently.
            tag(Some("id3v2"), "IPLS", &["arranger", "Elin Frost", "", ""]),
            tag(
                Some("id3v2"),
                "TMCL",
                &[
                    "",
                    "Missing Inst",
                    "cello",
                    "",
                    "violin",
                    "River Vale",
                    "odd",
                ],
            ),
        ]);
        let credits = extract_credit_tags(&p);
        assert_eq!(
            credits
                .iter()
                .map(|c| (
                    c.role_code,
                    c.printed_name.as_str(),
                    c.instrument.as_deref()
                ))
                .collect::<Vec<_>>(),
            vec![
                (RoleCode::Producer, "Dawn Mercer", None),
                (RoleCode::Mix, "Casey Reed", None),
                (RoleCode::Arranger, "Elin Frost", None),
                (RoleCode::Instrument, "River Vale", Some("violin")),
            ]
        );
    }

    #[test]
    fn names_with_punctuation_are_never_split() {
        let p = payload(vec![
            tag(Some("flac"), "COMPOSER", &["O'Connor, Jr.; A. B. & Co."]),
            tag(Some("flac"), "PRODUCER", &["North / South, Inc."]),
            tag(
                Some("flac"),
                "PERFORMER",
                &["Harbour Ensemble (North) (acoustic guitar (steel))"],
            ),
            tag(Some("flac"), "PERFORMER", &["Vane, Jr. (unclosed"]),
            tag(Some("flac"), "PERFORMER", &["(soloist)"]),
            tag(Some("flac"), "PERFORMER", &["Echo ()"]),
            tag(Some("flac"), "PERFORMER", &["Band(UK)"]),
            tag(Some("id3v2"), "TMCL", &["drums", "Smith, Alex; Jones, Pat"]),
        ]);
        let credits = extract_credit_tags(&p);
        assert_eq!(
            credits
                .iter()
                .map(|c| (
                    c.role_code,
                    c.printed_name.as_str(),
                    c.instrument.as_deref()
                ))
                .collect::<Vec<_>>(),
            vec![
                (RoleCode::Composer, "O'Connor, Jr.; A. B. & Co.", None),
                (RoleCode::Producer, "North / South, Inc.", None),
                (
                    RoleCode::Instrument,
                    "Harbour Ensemble (North)",
                    Some("acoustic guitar (steel)"),
                ),
                (RoleCode::Performer, "Vane, Jr. (unclosed", None),
                (RoleCode::Performer, "(soloist)", None),
                (RoleCode::Performer, "Echo ()", None),
                (RoleCode::Performer, "Band(UK)", None),
            ]
        );

        // Verify TMCL also never splits comma/semicolon names when it wins its block.
        let tmcl_only = extract_credit_tags(&payload(vec![tag(
            Some("id3v2"),
            "TMCL",
            &["drums", "Smith, Alex; Jones, Pat"],
        )]));
        assert_eq!(
            tmcl_only
                .iter()
                .map(|c| (c.printed_name.as_str(), c.instrument.as_deref()))
                .collect::<Vec<_>>(),
            vec![("Smith, Alex; Jones, Pat", Some("drums"))]
        );
    }

    #[test]
    fn empty_or_unrelated_payloads_and_dj_mixer_role_behave_cleanly() {
        assert!(extract_credit_tags(&payload(Vec::new())).is_empty());
        assert!(
            extract_credit_tags(&payload(vec![
                tag(Some("flac"), "TITLE", &["Paper Kites"]),
                tag(Some("flac"), "ARTIST", &["Moss Arcade"]),
                tag(Some("isomp4"), "\u{a9}lyr", &["Verse one lyrics"]),
            ]))
            .is_empty()
        );

        assert_eq!(RoleCode::DjMixer.as_str(), "dj_mixer");
        assert_eq!(RoleCode::DjMixer.group(), RoleGroup::ProductionAndSound);
        assert_eq!(
            RoleFilter::parse("dj_mixer"),
            Some(RoleFilter::Code(RoleCode::DjMixer))
        );
        assert_eq!(
            crate::credits::classify_mb_role("mix-dj", &[]),
            (RoleCode::DjMixer, RoleGroup::ProductionAndSound)
        );
    }

    #[test]
    fn unknown_tipl_roles_stay_distinct_and_id3v1_ranks_lowest() {
        let p = payload(vec![
            tag(Some("id3v1"), "COMPOSER", &["Truncated Name"]),
            tag(Some("apev2"), "Composer", &["Ada Wren"]),
            tag(
                Some("id3v2"),
                "TIPL",
                &[
                    "tape op",
                    "Samira Roy",
                    "foley",
                    "Samira Roy",
                    "Tape-Op",
                    "Samira Roy",
                ],
            ),
        ]);
        let credits = extract_credit_tags(&p);
        assert_eq!(
            credits
                .iter()
                .map(|c| (
                    c.role_code,
                    c.original_role.as_deref(),
                    c.printed_name.as_str(),
                ))
                .collect::<Vec<_>>(),
            vec![
                (RoleCode::Composer, None, "Ada Wren"),
                (RoleCode::Other, Some("tape op"), "Samira Roy"),
                (RoleCode::Other, Some("foley"), "Samira Roy"),
            ]
        );
    }
}
