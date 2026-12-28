//! Terminal output for discs. Only the final server answer goes to JSON.

use std::collections::BTreeMap;
use std::fmt::Display;

use ritornel_client::contract::{
    DiscDriveDetail, DiscDriveProfile, DiscDriveState, DiscDriveSummary, DiscDrives,
    DiscEffectiveOptions, DiscJobStarted, DiscLogIntegrity, DiscLogPage, DiscPhase,
    DiscTrackDetail, DiscTrackState, Job, RecoverableRipSummary,
};

use super::Choice;
use crate::server::{facts, safe_or, safe_text};

fn value<T: Display>(item: Option<T>) -> String {
    item.map_or_else(|| "–".to_owned(), |v| safe_text(&v.to_string()))
}

fn time(ms: u64) -> String {
    format!("{}:{:02}.{:03}", ms / 60_000, ms / 1000 % 60, ms % 1000)
}

fn album(artist: Option<&str>, title: Option<&str>) -> String {
    format!(
        "{} / {}",
        safe_or(artist, "Unknown artist"),
        safe_or(title, "Unknown album")
    )
}

fn uncertain(count: u32) -> String {
    if count == 1 {
        "1 uncertain track".to_owned()
    } else {
        format!("{count} uncertain tracks")
    }
}

fn progress(d: &DiscDriveSummary) -> String {
    let mut parts = Vec::new();
    if let Some(id) = d.active_job_id {
        parts.push(format!("Job {id}"));
    }
    if let Some(phase) = &d.phase {
        parts.push(safe_text(phase.as_str()));
    }
    if let Some(percent) = d.progress_percent {
        parts.push(format!("{percent}%"));
    }
    if let Some(speed) = d.speed_x100 {
        parts.push(format!("{}.{:02}×", speed / 100, speed % 100));
    }
    if let Some(ms) = d.remaining_duration_ms {
        parts.push(format!("ETA {}", time(ms)));
    }
    parts.join("  ")
}

fn drive(d: &DiscDriveSummary) -> String {
    let mut text = format!(
        "{} ({})  {}  {}",
        safe_text(&d.name),
        safe_text(&d.drive),
        safe_text(&d.drive_key),
        safe_text(d.state.as_str())
    );
    if d.calibrated {
        text.push_str("  calibrated");
    }
    if d.away {
        text.push_str("  disconnected");
    }
    text.push('\n');
    if d.loaded {
        text.push_str(&format!(
            "  {}  {}  {}\n",
            album(d.artist.as_deref(), d.title.as_deref()),
            value(d.disc_id.as_ref()),
            uncertain(d.uncertain_tracks)
        ));
    }
    if let Some(id) = &d.rip_id {
        text.push_str(&format!("  Rip {}\n", safe_text(id)));
    }
    let status = progress(d);
    if !status.is_empty() {
        text.push_str(&format!("  {status}\n"));
    }
    if let Some(problem) = &d.problem {
        text.push_str(&format!("  {}\n", safe_text(problem)));
    }
    text
}

fn workspace(r: &RecoverableRipSummary) -> String {
    let mut text = format!(
        "Rip {}  {}  {}  {}\n  {}  {}\n",
        safe_text(&r.rip_id),
        safe_text(r.state.as_str()),
        safe_text(&r.drive_key),
        uncertain(r.uncertain_tracks),
        album(r.artist.as_deref(), r.title.as_deref()),
        safe_text(&r.disc_id)
    );
    for line in [&r.destination_dir, &r.problem].into_iter().flatten() {
        text.push_str(&format!("  {}\n", safe_text(line)));
    }
    text
}

pub(super) fn list(seen: &DiscDrives) -> String {
    let mut text: String = seen.drives.iter().map(drive).collect();
    if seen.looking {
        text.push_str("Looking for CD drives.\n");
    } else if seen.drives.is_empty() {
        text.push_str("No CD drive is attached.\n");
    }
    if !seen.recoverable_rips.is_empty() {
        text.push_str("\nRecoverable rips\n");
        text.extend(seen.recoverable_rips.iter().map(workspace));
    }
    text
}

pub(super) fn profile(p: &DiscDriveProfile) -> String {
    let mut text = facts(&[
        ("Drive key", safe_text(&p.drive_key)),
        (
            "Hardware",
            format!(
                "{} {} {}",
                safe_text(&p.vendor),
                safe_text(&p.product),
                safe_text(&p.revision)
            ),
        ),
        ("Measured offset", value(p.measured_offset)),
        ("Offset source", value(p.offset_source.as_ref())),
        ("Confidence", value(p.offset_confidence)),
        ("Key discs", p.key_discs_verified.to_string()),
        ("Cache sectors", value(p.cache_sectors)),
        ("Accurate stream", value(p.accurate_stream)),
        ("C2 support", value(p.c2_supported)),
        ("C2 verified", value(p.c2_empirically_verified)),
        ("Overread lead-in", value(p.overread_lead_in)),
        ("Overread lead-out", value(p.overread_lead_out)),
        ("Maximum speed", value(p.max_speed)),
    ]);
    let overrides = [
        ("Read offset", p.override_read_offset.map(|v| v.to_string())),
        ("C2", p.override_c2_mode.map(|v| v.name().to_owned())),
        (
            "Defeat cache",
            p.override_defeat_cache.map(|v| v.to_string()),
        ),
        (
            "Overread lead-in",
            p.override_overread_lead_in.map(|v| v.to_string()),
        ),
        (
            "Overread lead-out",
            p.override_overread_lead_out.map(|v| v.to_string()),
        ),
        ("Speed limit", p.override_speed_limit.map(|v| v.to_string())),
        ("Gaps", p.override_gap_mode.map(|v| v.name().to_owned())),
        ("Rip mode", p.override_rip_mode.map(|v| v.name().to_owned())),
    ];
    let set: Vec<_> = overrides
        .into_iter()
        .filter_map(|(k, v)| Some((k, v?)))
        .collect();
    if !set.is_empty() {
        text.push_str("Overrides\n");
        text.push_str(&facts(&set));
    }
    text
}

fn effective(o: &DiscEffectiveOptions) -> String {
    facts(&[
        (
            "Read offset",
            format!("{} ({})", o.read_offset, safe_text(&o.offset_source)),
        ),
        ("Rip mode", o.rip_mode.name().to_owned()),
        ("Format", o.output_format.name().to_owned()),
        ("FLAC compression", o.flac_compression.name().to_owned()),
        ("Gaps", o.gap_mode.name().to_owned()),
        ("C2", o.c2_mode.name().to_owned()),
        ("Defeat cache", o.defeat_cache.to_string()),
        ("Overread lead-in", o.overread_lead_in.to_string()),
        ("Overread lead-out", o.overread_lead_out.to_string()),
        ("Speed limit", value(o.speed_limit)),
        ("ReplayGain", o.compute_replaygain.to_string()),
        ("De-emphasis", o.deemphasize.to_string()),
        ("Cue sheet", o.write_cue.to_string()),
        ("Rip log", o.write_log.to_string()),
        ("Strict edges", o.strict_edges.to_string()),
        ("Eject after rip", o.eject_after_rip.to_string()),
    ])
}

pub(super) fn hardware(detail: &DiscDriveDetail) -> String {
    let mut text = detail.summary.as_ref().map(drive).unwrap_or_default();
    if let Some(p) = &detail.profile {
        text.push_str(&profile(p));
    } else if let Some(d) = &detail.summary {
        text.push_str(&format!(
            "{} {} {}  No saved profile.\n",
            safe_text(&d.vendor),
            safe_text(&d.product),
            safe_text(&d.revision)
        ));
    }
    text.push_str("Effective options\n");
    text.push_str(&effective(&detail.effective_options));
    text
}

pub(super) fn editions(detail: &DiscDriveDetail) -> String {
    let Some(d) = &detail.disc else {
        return "No disc.\n".to_owned();
    };
    let mut text = format!("Editions ({} of {})\n", d.editions.len(), d.editions_total);
    for e in &d.editions {
        let mark = if Some(&e.edition_id) == d.selected_edition.as_ref() {
            "*"
        } else {
            " "
        };
        let mut fields = vec![safe_text(e.source.as_str())];
        if e.approximate {
            fields.push("approximate".to_owned());
        }
        fields.extend(
            [
                &e.date,
                &e.country,
                &e.label,
                &e.catalog_number,
                &e.barcode,
                &e.media_format,
            ]
            .into_iter()
            .flatten()
            .map(|s| safe_text(s)),
        );
        fields.push(format!("disc {} of {}", e.disc_number, e.disc_total));
        if let Some(title) = &e.disc_subtitle {
            fields.push(safe_text(title));
        }
        text.push_str(&format!(
            "{mark} {}  {}  {}\n",
            safe_text(&e.edition_id),
            album(Some(&e.artist), Some(&e.title)),
            fields.join(", ")
        ));
    }
    if let Some(url) = &d.submit_url {
        text.push_str(&format!("Submit to MusicBrainz  {}\n", safe_text(url)));
    }
    text
}

fn track(t: &DiscTrackDetail, number: &str) -> String {
    let kind = if t.is_data { "data " } else { "audio" };
    let flags: Vec<_> = [
        (t.pre_emphasis, "PRE"),
        (t.copy_permitted, "DCP"),
        (t.four_channel, "4CH"),
        (t.hdcd, "HDCD"),
    ]
    .into_iter()
    .filter_map(|(set, name)| set.then_some(name))
    .collect();
    let mut text = format!(
        "{number:>4}  {kind}  {:>10}  {:>10}  {}  {}\n",
        time(t.duration_ms),
        time(t.pregap_duration_ms),
        safe_text(t.state.as_str()),
        flags.join(" ")
    );
    if !t.is_data {
        let test = match (t.test_copy_inconclusive, t.test_copy_verified) {
            (true, _) => "inconclusive",
            (_, Some(true)) => "matched",
            (_, Some(false)) => "differed",
            _ => "–",
        };
        text.push_str(&format!(
            "      AR v1 {}  v2 {}  total {}  shift {}  CTDB {}/{}  Test & Copy {test}\n",
            value(t.accurate_rip_v1),
            value(t.accurate_rip_v2),
            t.accurate_rip_total,
            value(t.accurate_rip_shift),
            t.ctdb,
            t.ctdb_total
        ));
        text.push_str(&format!(
            "      Rereads {}  voted {} sectors  repaired {} samples  missing edges {} samples\n",
            t.reread_sectors, t.voted_sectors, t.repaired_samples, t.missing_edge_samples
        ));
    }
    if t.suspicious_ranges_total > 0 {
        let ranges: Vec<_> = t
            .suspicious_ranges
            .iter()
            .map(|r| format!("{} (+{} ms)", time(r.position_ms), r.duration_ms))
            .collect();
        text.push_str(&format!(
            "      Suspicious ({} of {})  {}\n",
            ranges.len(),
            t.suspicious_ranges_total,
            ranges.join(", ")
        ));
    }
    text
}

pub(super) fn info(detail: &DiscDriveDetail) -> String {
    let mut text = hardware(detail);
    if let Some(r) = &detail.workspace {
        text.push_str(&workspace(r));
    }
    let Some(d) = &detail.disc else { return text };
    text.push_str(&facts(&[
        ("Disc ID", safe_text(&d.disc_id)),
        ("AccurateRip ID", safe_text(&d.accurate_rip_id)),
        ("CDDB ID", safe_text(&d.cddb_id)),
        ("CTDB TOCID", value(d.ctdb_tocid.as_ref())),
        ("Barcode", value(d.barcode.as_ref())),
        ("AccurateRip", safe_text(d.accuraterip_status.as_str())),
        ("CTDB", safe_text(d.ctdb_status.as_str())),
        ("Metadata", safe_text(d.metadata_status.as_str())),
        ("Known rips", d.known_rips.to_string()),
        ("In library", d.in_library.to_string()),
    ]));
    text.push_str(&editions(detail));
    text.push_str("  No  Kind     Duration      Pregap  State  Flags\n");
    if let Some(t) = &d.htoa {
        text.push_str(&track(t, "HTOA"));
    }
    for t in &d.tracks {
        text.push_str(&track(t, &t.number.to_string()));
    }
    if let Some(path) = &d.destination_dir {
        text.push_str(&format!("Destination       {}\n", safe_text(path)));
    }
    text.push_str(&facts(&[
        ("Log available", d.log_available.to_string()),
        ("Log BLAKE3", value(d.log_blake3.as_ref())),
        ("Last verified OK", value(d.last_verify_ok)),
    ]));
    text
}

pub(super) fn log(page: &DiscLogPage) -> String {
    let mut text = page
        .text
        .split('\n')
        .map(|line| safe_text(line.strip_suffix('\r').unwrap_or(line)))
        .collect::<Vec<_>>()
        .join("\n");
    if page.integrity == DiscLogIntegrity::MissingChecksum {
        text.push_str("\nThis log has no checksum.\n");
    }
    text
}

pub(super) fn job(job: &Job) -> String {
    let mut text = format!("Job {}  {}\n", job.job_id, job.state.as_str());
    if let Some(reason) = &job.error {
        text.push_str(&format!("{}\n", safe_text(reason)));
    }
    text
}

pub(super) fn outcome(
    finished: &Job,
    detail: Option<&DiscDriveDetail>,
    state: Option<&DiscDriveState>,
    id: &str,
) -> String {
    let mut text = job(finished);
    if let Some(problem) = detail.and_then(|d| {
        d.workspace
            .as_ref()
            .filter(|r| r.rip_id == id)
            .and_then(|r| r.problem.as_ref())
            .or_else(|| {
                d.summary
                    .as_ref()
                    .filter(|s| s.rip_id.as_deref() == Some(id))
                    .and_then(|s| s.problem.as_ref())
            })
    }) {
        text.push_str(&format!("{}\n", safe_text(problem)));
    }
    let id = safe_text(id);
    match state {
        Some(DiscDriveState::Added)
            if finished.state == ritornel_client::contract::JobState::Succeeded =>
        {
            text.push_str("The album is in the library.\n");
        }
        Some(DiscDriveState::Held) => text.push_str(&format!(
            "Clean the disc and run ritornelctl discs rip --rip {id} to retry uncertain tracks.\n\
             To keep it as it is, run ritornelctl discs keep --rip {id}.\n"
        )),
        Some(DiscDriveState::SavedUnimported) => text.push_str(&format!(
            "Audio was saved. To retry the library import, run ritornelctl discs keep --rip {id}.\n"
        )),
        Some(other) => text.push_str(&format!("Rip {id}  {}\n", safe_text(other.as_str()))),
        None => text.push_str(&format!("No final state for rip {id}.\n")),
    }
    text
}

#[derive(Default)]
pub(super) struct Progress {
    phase: Option<DiscPhase>,
    tracks: BTreeMap<u32, DiscTrackState>,
    away: bool,
}

impl Progress {
    pub(super) fn update(&mut self, detail: &DiscDriveDetail, started: &DiscJobStarted) -> String {
        let mut text = String::new();
        if let Some(d) = &detail.summary
            && d.rip_id == started.rip_id
            && d.active_job_id == Some(started.job_id)
        {
            if self.away != d.away {
                text.push_str(if d.away {
                    "Waiting for the drive to reconnect.\n"
                } else {
                    "The drive is back.\n"
                });
                self.away = d.away;
            }
            if self.phase != d.phase {
                if d.phase.is_some() {
                    text.push_str(&format!("{}\n", progress(d)));
                }
                self.phase.clone_from(&d.phase);
            }
        }
        if let Some(disc) = &detail.disc {
            for t in disc.htoa.iter().chain(&disc.tracks) {
                if self.tracks.get(&t.number) != Some(&t.state)
                    && t.state != DiscTrackState::Waiting
                {
                    let label = if t.number == 0 {
                        "HTOA".to_owned()
                    } else {
                        format!("Track {:>2}", t.number)
                    };
                    text.push_str(&format!("{label}  {}\n", safe_text(t.state.as_str())));
                    self.tracks.insert(t.number, t.state.clone());
                }
            }
        }
        text
    }
}
