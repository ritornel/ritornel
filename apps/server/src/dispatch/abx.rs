//! Ephemeral A/B and blind ABX listening test controller.
//!
//! Coordinates lossless source selection, on-demand scratch lossy encoding via
//! `ritornel-transcode`, sample-aligned level-matched playback via
//! `ritornel-playback::abx`, and blinded trial state—never touching `library.db`,
//! `server.db`, play counts, Now Playing, or Last.fm scrobbling.

#[cfg(feature = "transcode")]
use std::collections::HashMap;
#[cfg(feature = "transcode")]
use std::path::PathBuf;
#[cfg(feature = "transcode")]
use std::sync::Arc;
#[cfg(feature = "transcode")]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ritornel_contract::{
    AbxAction, AbxBlindMode, AbxControlParams, AbxPhase, AbxPrepareParams, AbxProfileInfo, AbxSlot,
    AbxState, AbxSwitchMode, ErrorCode, RpcError,
};
#[cfg(feature = "transcode")]
use ritornel_contract::{
    AbxChoice, AbxDspStats, AbxReveal, AbxTrackInfo, AbxTrialRecord, Id, PlaybackCommandParams,
};
#[cfg(feature = "transcode")]
use ritornel_playback::abx::{
    AbxLossyRung, AbxMaster, AbxPlayer, AbxSwitchMode as EngineSwitchMode, binomial_p_value,
    coin_flip,
};
#[cfg(feature = "transcode")]
use ritornel_playback::{Catalog, FileFacts, Output, VolumeCurve, ranked_copies};
#[cfg(feature = "transcode")]
use ritornel_transcode::{
    Dsp, Encoder, LameEncoder, Mp3, OpusEncoder, Pcm, Profile, Target, Vbr, encode_f32_pcm,
};

use super::{Core, Stores, lock};

/// Default trial count when the client leaves `trialCount` unset.
const DEFAULT_TRIAL_COUNT: u32 = 16;

/// Allowed trial counts for blind ABX sessions.
#[cfg(feature = "transcode")]
const MIN_TRIALS: u32 = 4;
#[cfg(feature = "transcode")]
const MAX_TRIALS: u32 = 40;

/// Maximum aligned lossy rungs kept hot in RAM per active ABX session.
#[cfg(feature = "transcode")]
const MAX_CACHED_RUNGS: usize = 8;

/// High-value ladder rungs pre-warmed gently in the background once a track opens.
#[cfg(feature = "transcode")]
const PREWARM_ORDER: &[&str] = &["opus-64", "opus-32", "opus-16", "mp3-128", "mp3-64"];

#[cfg(feature = "transcode")]
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Built-in lossy ladder preset specification.
struct PresetSpec {
    profile: &'static str,
    label: &'static str,
    codec: &'static str,
    detail: &'static str,
    bitrate_kbps: u32,
    #[cfg(feature = "transcode")]
    extension: &'static str,
}

const PRESETS: &[PresetSpec] = &[
    PresetSpec {
        profile: "opus-16",
        label: "Opus 16",
        codec: "opus",
        detail: "16 kbps VBR",
        bitrate_kbps: 16,
        #[cfg(feature = "transcode")]
        extension: "opus",
    },
    PresetSpec {
        profile: "opus-32",
        label: "Opus 32",
        codec: "opus",
        detail: "32 kbps VBR",
        bitrate_kbps: 32,
        #[cfg(feature = "transcode")]
        extension: "opus",
    },
    PresetSpec {
        profile: "opus-64",
        label: "Opus 64",
        codec: "opus",
        detail: "64 kbps VBR",
        bitrate_kbps: 64,
        #[cfg(feature = "transcode")]
        extension: "opus",
    },
    PresetSpec {
        profile: "opus-96",
        label: "Opus 96",
        codec: "opus",
        detail: "96 kbps VBR",
        bitrate_kbps: 96,
        #[cfg(feature = "transcode")]
        extension: "opus",
    },
    PresetSpec {
        profile: "opus-128",
        label: "Opus 128",
        codec: "opus",
        detail: "128 kbps VBR",
        bitrate_kbps: 128,
        #[cfg(feature = "transcode")]
        extension: "opus",
    },
    PresetSpec {
        profile: "opus-160",
        label: "Opus 160",
        codec: "opus",
        detail: "160 kbps VBR",
        bitrate_kbps: 160,
        #[cfg(feature = "transcode")]
        extension: "opus",
    },
    PresetSpec {
        profile: "opus-192",
        label: "Opus 192",
        codec: "opus",
        detail: "192 kbps VBR",
        bitrate_kbps: 192,
        #[cfg(feature = "transcode")]
        extension: "opus",
    },
    PresetSpec {
        profile: "mp3-64",
        label: "MP3 64",
        codec: "mp3",
        detail: "64 kbps CBR",
        bitrate_kbps: 64,
        #[cfg(feature = "transcode")]
        extension: "mp3",
    },
    PresetSpec {
        profile: "mp3-96",
        label: "MP3 96",
        codec: "mp3",
        detail: "96 kbps CBR",
        bitrate_kbps: 96,
        #[cfg(feature = "transcode")]
        extension: "mp3",
    },
    PresetSpec {
        profile: "mp3-128",
        label: "MP3 128",
        codec: "mp3",
        detail: "128 kbps CBR",
        bitrate_kbps: 128,
        #[cfg(feature = "transcode")]
        extension: "mp3",
    },
    PresetSpec {
        profile: "mp3-192",
        label: "MP3 192",
        codec: "mp3",
        detail: "192 kbps CBR",
        bitrate_kbps: 192,
        #[cfg(feature = "transcode")]
        extension: "mp3",
    },
    PresetSpec {
        profile: "mp3-v2",
        label: "MP3 V2",
        codec: "mp3",
        detail: "~190 kbps VBR",
        bitrate_kbps: 190,
        #[cfg(feature = "transcode")]
        extension: "mp3",
    },
    PresetSpec {
        profile: "mp3-v0",
        label: "MP3 V0",
        codec: "mp3",
        detail: "~245 kbps VBR",
        bitrate_kbps: 245,
        #[cfg(feature = "transcode")]
        extension: "mp3",
    },
    PresetSpec {
        profile: "mp3-320",
        label: "MP3 320",
        codec: "mp3",
        detail: "320 kbps CBR",
        bitrate_kbps: 320,
        #[cfg(feature = "transcode")]
        extension: "mp3",
    },
];

#[cfg(feature = "transcode")]
fn transcode_profile(preset_id: &str) -> Option<Profile> {
    let target = match preset_id {
        "opus-16" => Target::Opus {
            bitrate_kbps: 16,
            complexity: 10,
            vbr: Vbr::Variable,
        },
        "opus-32" => Target::Opus {
            bitrate_kbps: 32,
            complexity: 10,
            vbr: Vbr::Variable,
        },
        "opus-64" => Target::Opus {
            bitrate_kbps: 64,
            complexity: 10,
            vbr: Vbr::Variable,
        },
        "opus-96" => Target::Opus {
            bitrate_kbps: 96,
            complexity: 10,
            vbr: Vbr::Variable,
        },
        "opus-128" => Target::Opus {
            bitrate_kbps: 128,
            complexity: 10,
            vbr: Vbr::Variable,
        },
        "opus-160" => Target::Opus {
            bitrate_kbps: 160,
            complexity: 10,
            vbr: Vbr::Variable,
        },
        "opus-192" => Target::Opus {
            bitrate_kbps: 192,
            complexity: 10,
            vbr: Vbr::Variable,
        },
        "mp3-64" => Target::Mp3 { mode: Mp3::Cbr(64) },
        "mp3-96" => Target::Mp3 { mode: Mp3::Cbr(96) },
        "mp3-128" => Target::Mp3 {
            mode: Mp3::Cbr(128),
        },
        "mp3-192" => Target::Mp3 {
            mode: Mp3::Cbr(192),
        },
        "mp3-v2" => Target::Mp3 { mode: Mp3::V2 },
        "mp3-v0" => Target::Mp3 { mode: Mp3::V0 },
        "mp3-320" => Target::Mp3 {
            mode: Mp3::Cbr(320),
        },
        _ => return None,
    };
    Some(Profile {
        target,
        dsp: Dsp::default(),
    })
}

#[cfg(feature = "transcode")]
#[derive(Debug, Clone, Copy)]
struct SecretTrial {
    choice: AbxChoice,
    x_was: AbxChoice,
}

#[cfg(feature = "transcode")]
#[derive(Debug, Clone)]
struct CachedRung {
    profile: String,
    rung: AbxLossyRung,
    dsp: AbxDspStats,
}

#[cfg(feature = "transcode")]
#[derive(Debug)]
struct ActiveSession {
    track: AbxTrackInfo,
    master: Arc<AbxMaster>,
    master_path: PathBuf,
    master_facts: FileFacts,
    profile: String,
    pending_profile: Option<String>,
    dsp: AbxDspStats,
    player: AbxPlayer,
    /// Hot-cached lossy rungs (most recently used at the end), bounded by `MAX_CACHED_RUNGS`.
    rung_cache: Vec<CachedRung>,
    switch_seq: u64,
    switch_cancel: Option<Arc<AtomicBool>>,
    prewarm_cancel: Arc<AtomicBool>,
    active_slot: AbxSlot,
    switch_mode: AbxSwitchMode,
    loop_from_position_ms: Option<u64>,
    loop_to_position_ms: Option<u64>,
    blind_mode: AbxBlindMode,
    trial_count: u32,
    reveal_each_trial: bool,
    /// Server-side secret: whether slot A holds the lossless master.
    a_is_lossless: bool,
    /// Server-side secret: whether mystery slot X currently matches A.
    current_x_is_a: bool,
    trials: Vec<SecretTrial>,
    preference: Option<AbxChoice>,
    revealed: bool,
}

#[cfg(feature = "transcode")]
impl ActiveSession {
    fn cancel_background(&mut self) {
        if let Some(cancel) = self.switch_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.pending_profile = None;
        self.prewarm_cancel.store(true, Ordering::Release);
    }

    fn cancel_pending_switch(&mut self) {
        self.switch_seq = self.switch_seq.wrapping_add(1);
        if let Some(cancel) = self.switch_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.pending_profile = None;
    }

    fn cache_get(&mut self, profile: &str) -> Option<CachedRung> {
        let idx = self.rung_cache.iter().position(|r| r.profile == profile)?;
        let item = self.rung_cache.remove(idx);
        let cloned = item.clone();
        self.rung_cache.push(item);
        Some(cloned)
    }

    fn cache_insert(&mut self, entry: CachedRung) {
        if let Some(idx) = self
            .rung_cache
            .iter()
            .position(|r| r.profile == entry.profile)
        {
            self.rung_cache.remove(idx);
        }
        self.rung_cache.push(entry);
        while self.rung_cache.len() > MAX_CACHED_RUNGS {
            // Never evict the currently active profile.
            if let Some(evict_idx) = self
                .rung_cache
                .iter()
                .position(|r| r.profile != self.profile)
            {
                self.rung_cache.remove(evict_idx);
            } else {
                break;
            }
        }
    }

    /// Hot-swaps the active lossy bitrate in place, preserving playback,
    /// playhead position, loop region, active slot, switch mode, and volume.
    fn apply_hot_swap(
        &mut self,
        entry: CachedRung,
        entropy: &dyn ritornel_engine::Entropy,
    ) -> Result<(), RpcError> {
        self.player.swap_lossy(&entry.rung);
        self.profile = entry.profile;
        self.dsp = entry.dsp;
        self.pending_profile = None;
        self.switch_cancel = None;

        // Only clear trials if a blind test was already underway or revealed;
        // casual A/B listening keeps playing completely undisturbed.
        if !self.trials.is_empty() || self.revealed {
            self.a_is_lossless = match self.blind_mode {
                AbxBlindMode::Classic => true,
                AbxBlindMode::DoubleBlind => {
                    coin_flip(entropy).map_err(|e| RpcError::new(ErrorCode::Internal, e.message))?
                }
            };
            self.current_x_is_a =
                coin_flip(entropy).map_err(|e| RpcError::new(ErrorCode::Internal, e.message))?;
            self.trials.clear();
            self.preference = None;
            self.revealed = false;
            self.player
                .switch_stream(self.slot_is_lossless(self.active_slot));
        }
        Ok(())
    }

    fn slot_is_lossless(&self, slot: AbxSlot) -> bool {
        match slot {
            AbxSlot::A => self.a_is_lossless,
            AbxSlot::B => !self.a_is_lossless,
            AbxSlot::X => {
                if self.current_x_is_a {
                    self.a_is_lossless
                } else {
                    !self.a_is_lossless
                }
            }
        }
    }

    fn snapshot(&self, available_profiles: Vec<AbxProfileInfo>) -> AbxState {
        let trials = self
            .trials
            .iter()
            .enumerate()
            .map(|(idx, t)| {
                let show = self.revealed || self.reveal_each_trial;
                AbxTrialRecord {
                    trial: u32::try_from(idx + 1).unwrap_or(u32::MAX),
                    choice: t.choice,
                    x_was: show.then_some(t.x_was),
                    correct: show.then_some(t.choice == t.x_was),
                }
            })
            .collect();

        let reveal = self.revealed.then(|| {
            let total = u32::try_from(self.trials.len()).unwrap_or(0);
            let correct = u32::try_from(self.trials.iter().filter(|t| t.choice == t.x_was).count())
                .unwrap_or(0);
            AbxReveal {
                a_is_lossless: self.a_is_lossless,
                correct_count: correct,
                total_count: total,
                p_value: binomial_p_value(correct, total),
            }
        });

        let cached_profiles = self.rung_cache.iter().map(|r| r.profile.clone()).collect();

        AbxState {
            phase: AbxPhase::Ready,
            error: None,
            track: Some(self.track.clone()),
            profile: Some(self.profile.clone()),
            pending_profile: self.pending_profile.clone(),
            cached_profiles,
            available_profiles,
            dsp: Some(self.dsp.clone()),
            waveform: self.player.waveform().to_vec(),
            playing: self.player.is_playing(),
            position_ms: self.player.position_ms(),
            duration_ms: self.player.duration_ms(),
            active_slot: self.active_slot,
            switch_mode: self.switch_mode,
            loop_from_position_ms: self.loop_from_position_ms,
            loop_to_position_ms: self.loop_to_position_ms,
            volume: f64::from(self.player.volume()),
            blind_mode: self.blind_mode,
            trial_count: self.trial_count,
            reveal_each_trial: self.reveal_each_trial,
            trials,
            preference: self.preference,
            reveal,
        }
    }
}

#[derive(Debug)]
enum Stage {
    Idle,
    #[cfg(feature = "transcode")]
    Preparing {
        track: AbxTrackInfo,
        profile: String,
        blind_mode: AbxBlindMode,
        trial_count: u32,
        reveal_each_trial: bool,
        cancel: Arc<AtomicBool>,
    },
    #[cfg(feature = "transcode")]
    Ready(Box<ActiveSession>),
    #[cfg(feature = "transcode")]
    Failed {
        track: Option<AbxTrackInfo>,
        profile: Option<String>,
        message: String,
        blind_mode: AbxBlindMode,
        trial_count: u32,
        reveal_each_trial: bool,
    },
}

/// Server-wide ephemeral ABX session slot (at most one active test at a time).
#[derive(Debug)]
pub(crate) struct AbxManager {
    generation: u64,
    stage: Stage,
}

impl Default for AbxManager {
    fn default() -> Self {
        Self {
            generation: 0,
            stage: Stage::Idle,
        }
    }
}

impl AbxManager {
    fn cancel_and_clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        #[cfg(feature = "transcode")]
        match &mut self.stage {
            Stage::Preparing { cancel, .. } => cancel.store(true, Ordering::Release),
            Stage::Ready(session) => session.cancel_background(),
            Stage::Idle | Stage::Failed { .. } => {}
        }
        self.stage = Stage::Idle;
    }

    fn snapshot(&self, available_profiles: Vec<AbxProfileInfo>) -> AbxState {
        match &self.stage {
            Stage::Idle => AbxState {
                phase: AbxPhase::Idle,
                error: None,
                track: None,
                profile: None,
                pending_profile: None,
                cached_profiles: Vec::new(),
                available_profiles,
                dsp: None,
                waveform: Vec::new(),
                playing: false,
                position_ms: 0,
                duration_ms: 0,
                active_slot: AbxSlot::A,
                switch_mode: AbxSwitchMode::Seamless,
                loop_from_position_ms: None,
                loop_to_position_ms: None,
                volume: 1.0,
                blind_mode: AbxBlindMode::Classic,
                trial_count: DEFAULT_TRIAL_COUNT,
                reveal_each_trial: false,
                trials: Vec::new(),
                preference: None,
                reveal: None,
            },
            #[cfg(feature = "transcode")]
            Stage::Preparing {
                track,
                profile,
                blind_mode,
                trial_count,
                reveal_each_trial,
                ..
            } => AbxState {
                phase: AbxPhase::Preparing,
                error: None,
                track: Some(track.clone()),
                profile: Some(profile.clone()),
                pending_profile: None,
                cached_profiles: Vec::new(),
                available_profiles,
                dsp: None,
                waveform: Vec::new(),
                playing: false,
                position_ms: 0,
                duration_ms: 0,
                active_slot: AbxSlot::A,
                switch_mode: AbxSwitchMode::Seamless,
                loop_from_position_ms: None,
                loop_to_position_ms: None,
                volume: 1.0,
                blind_mode: *blind_mode,
                trial_count: *trial_count,
                reveal_each_trial: *reveal_each_trial,
                trials: Vec::new(),
                preference: None,
                reveal: None,
            },
            #[cfg(feature = "transcode")]
            Stage::Ready(session) => session.snapshot(available_profiles),
            #[cfg(feature = "transcode")]
            Stage::Failed {
                track,
                profile,
                message,
                blind_mode,
                trial_count,
                reveal_each_trial,
            } => AbxState {
                phase: AbxPhase::Failed,
                error: Some(message.clone()),
                track: track.clone(),
                profile: profile.clone(),
                pending_profile: None,
                cached_profiles: Vec::new(),
                available_profiles,
                dsp: None,
                waveform: Vec::new(),
                playing: false,
                position_ms: 0,
                duration_ms: 0,
                active_slot: AbxSlot::A,
                switch_mode: AbxSwitchMode::Seamless,
                loop_from_position_ms: None,
                loop_to_position_ms: None,
                volume: 1.0,
                blind_mode: *blind_mode,
                trial_count: *trial_count,
                reveal_each_trial: *reveal_each_trial,
                trials: Vec::new(),
                preference: None,
                reveal: None,
            },
        }
    }
}

impl Core {
    /// Stops any active ABX audio stream or in-flight encode on server shutdown.
    pub(crate) fn close_abx(&self) {
        lock(&self.abx).cancel_and_clear();
    }

    /// Returns the built-in ABX ladder presets annotated with encoder availability.
    fn abx_profiles(&self) -> Vec<AbxProfileInfo> {
        #[cfg(feature = "transcode")]
        let (has_opus, has_mp3) = self.transcodes().map_or((false, false), |t| {
            let opus = t.encoders.iter().any(|e| e.family == "opusenc");
            let mp3 = t.encoders.iter().any(|e| e.family == "lame");
            (opus, mp3)
        });
        #[cfg(not(feature = "transcode"))]
        let (has_opus, has_mp3) = (false, false);

        PRESETS
            .iter()
            .map(|p| AbxProfileInfo {
                profile: p.profile.to_owned(),
                label: p.label.to_owned(),
                codec: p.codec.to_owned(),
                detail: p.detail.to_owned(),
                bitrate_kbps: p.bitrate_kbps,
                available: match p.codec {
                    "opus" => has_opus,
                    "mp3" => has_mp3,
                    _ => false,
                },
            })
            .collect()
    }

    pub(super) fn abx_get(&self) -> AbxState {
        let profiles = self.abx_profiles();
        lock(&self.abx).snapshot(profiles)
    }

    pub(super) fn abx_prepare(
        &self,
        stores: &Stores,
        params: &AbxPrepareParams,
    ) -> Result<AbxState, RpcError> {
        let Some(output) = self.services.abx_output else {
            return Err(RpcError::new(
                ErrorCode::Unsupported,
                "this server has no audio output for ABX playback",
            ));
        };
        let curve = self.services.abx_curve;
        let profiles = self.abx_profiles();

        #[cfg(not(feature = "transcode"))]
        {
            let _ = (stores, params, output, curve, profiles);
            Err(RpcError::new(
                ErrorCode::Unsupported,
                "this server was built without transcoding",
            ))
        }

        #[cfg(feature = "transcode")]
        {
            let chosen_profile = match params.profile.as_deref() {
                Some(id) => {
                    let info = profiles.iter().find(|p| p.profile == id).ok_or_else(|| {
                        RpcError::new(ErrorCode::Invalid, format!("unknown ABX profile `{id}`"))
                    })?;
                    if !info.available {
                        return Err(RpcError::new(
                            ErrorCode::Unavailable,
                            format!("encoder for {} is not installed on this server", info.label),
                        ));
                    }
                    info.profile.clone()
                }
                None => profiles
                    .iter()
                    .find(|p| p.profile == "opus-128" && p.available)
                    .or_else(|| {
                        profiles
                            .iter()
                            .find(|p| p.profile == "mp3-192" && p.available)
                    })
                    .or_else(|| profiles.iter().find(|p| p.available))
                    .map(|p| p.profile.clone())
                    .ok_or_else(|| {
                        RpcError::new(
                            ErrorCode::Unavailable,
                            "install `opusenc` or `lame` on this machine to run blind ABX tests",
                        )
                    })?,
            };

            let preset_spec = PRESETS
                .iter()
                .find(|p| p.profile == chosen_profile)
                .ok_or_else(|| RpcError::new(ErrorCode::Invalid, "unknown ABX profile"))?;
            let transcode_prof = transcode_profile(&chosen_profile)
                .ok_or_else(|| RpcError::new(ErrorCode::Invalid, "unknown ABX profile"))?;
            let encoder_label = self
                .transcodes()
                .and_then(|t| {
                    t.encoder(transcode_prof.target)
                        .map(|(_, id)| format!("{} {}", id.family, id.version))
                })
                .unwrap_or_else(|| preset_spec.codec.to_owned());
            let extension = preset_spec.extension;
            let temp_dir = self
                .dir
                .cache()
                .map(|c| c.join("tmp"))
                .unwrap_or_else(|_| std::env::temp_dir());

            // Fast path: switching bitrates on the SAME already-prepared track.
            // Keeps playback, playhead, loop region, active slot, and switch mode
            // completely uninterrupted—instant on cache hit, background hot-swap on miss.
            {
                let mut mgr = lock(&self.abx);
                let gen_id = mgr.generation;
                if let Stage::Ready(session) = &mut mgr.stage
                    && session.track.track_id == params.track_id
                {
                    if let Some(mode) = params.blind_mode {
                        session.blind_mode = mode;
                    }
                    if let Some(count) = params.trial_count {
                        session.trial_count = count.clamp(MIN_TRIALS, MAX_TRIALS);
                    }
                    if let Some(reveal_each) = params.reveal_each_trial {
                        session.reveal_each_trial = reveal_each;
                    }

                    if session.profile == chosen_profile {
                        session.cancel_pending_switch();
                        return Ok(mgr.snapshot(profiles));
                    }

                    if let Some(cached) = session.cache_get(&chosen_profile) {
                        session.cancel_pending_switch();
                        session.apply_hot_swap(cached, &*self.entropy)?;
                        return Ok(mgr.snapshot(profiles));
                    }

                    // Cache miss: pause pre-warmer, keep live audio playing, encode
                    // from our already-decoded RAM master at foreground priority.
                    session.cancel_pending_switch();
                    session.prewarm_cancel.store(true, Ordering::Release);
                    let switch_seq = session.switch_seq;
                    let cancel = Arc::new(AtomicBool::new(false));
                    session.switch_cancel = Some(Arc::clone(&cancel));
                    session.pending_profile = Some(chosen_profile.clone());

                    let master = Arc::clone(&session.master);
                    let master_path = session.master_path.clone();
                    let master_facts = session.master_facts;
                    let snapshot = mgr.snapshot(profiles);
                    drop(mgr);

                    if let Some(core) = self.me.upgrade() {
                        let _ = std::thread::Builder::new()
                            .name("ritornel-abx-switch".to_owned())
                            .spawn(move || {
                                let res = encode_rung_from_master(RungEncodeJob {
                                    master: &master,
                                    master_path: &master_path,
                                    master_facts,
                                    profile: transcode_prof,
                                    extension,
                                    temp_dir: &temp_dir,
                                    cancel: &cancel,
                                    encoder_label,
                                    foreground: true,
                                });
                                let mut mgr = lock(&core.abx);
                                if mgr.generation != gen_id || cancel.load(Ordering::Acquire) {
                                    return;
                                }
                                if let Stage::Ready(session) = &mut mgr.stage
                                    && session.switch_seq == switch_seq
                                {
                                    match res {
                                        Ok((rung, dsp)) => {
                                            let entry = CachedRung {
                                                profile: chosen_profile,
                                                rung,
                                                dsp,
                                            };
                                            session.cache_insert(entry.clone());
                                            let _ = session.apply_hot_swap(entry, &*core.entropy);
                                        }
                                        Err(_) => {
                                            session.pending_profile = None;
                                            session.switch_cancel = None;
                                        }
                                    }
                                }
                            });
                    }
                    return Ok(snapshot);
                }
            }

            let (track_info, master_path, master_facts) =
                self.resolve_abx_master(stores, params.track_id)?;

            // Pause normal local playback if running so the two streams do not overlap.
            self.pause_own_for_abx(stores);
            let initial_volume = self.own_volume_for_abx();

            let blind_mode = params.blind_mode.unwrap_or(AbxBlindMode::Classic);
            let trial_count = params
                .trial_count
                .unwrap_or(DEFAULT_TRIAL_COUNT)
                .clamp(MIN_TRIALS, MAX_TRIALS);
            let reveal_each_trial = params.reveal_each_trial.unwrap_or(false);

            let cancel = Arc::new(AtomicBool::new(false));
            let gen_id = {
                let mut mgr = lock(&self.abx);
                mgr.cancel_and_clear();
                let gen_id = mgr.generation;
                mgr.stage = Stage::Preparing {
                    track: track_info.clone(),
                    profile: chosen_profile.clone(),
                    blind_mode,
                    trial_count,
                    reveal_each_trial,
                    cancel: Arc::clone(&cancel),
                };
                gen_id
            };

            let snapshot = lock(&self.abx).snapshot(profiles.clone());

            // Spawn initial master decode + encode + alignment + stream open worker.
            let Some(core) = self.me.upgrade() else {
                return Ok(snapshot);
            };

            let _ = std::thread::Builder::new()
                .name("ritornel-abx-prep".to_owned())
                .spawn(move || {
                    let result = prepare_abx_worker(PrepJob {
                        core: &core,
                        master_path: &master_path,
                        master_facts,
                        profile: transcode_prof,
                        extension,
                        temp_dir: &temp_dir,
                        output: &output,
                        curve,
                        initial_volume,
                        blind_mode,
                        cancel: &cancel,
                        encoder_label,
                    });
                    let prewarm = {
                        let mut mgr = lock(&core.abx);
                        if mgr.generation != gen_id || cancel.load(Ordering::Acquire) {
                            return;
                        }
                        match result {
                            Ok((master, rung, player, dsp, a_is_lossless, current_x_is_a)) => {
                                let prewarm_cancel = Arc::new(AtomicBool::new(false));
                                let cached = CachedRung {
                                    profile: chosen_profile.clone(),
                                    rung,
                                    dsp: dsp.clone(),
                                };
                                mgr.stage = Stage::Ready(Box::new(ActiveSession {
                                    track: track_info,
                                    master: Arc::clone(&master),
                                    master_path: master_path.clone(),
                                    master_facts,
                                    profile: chosen_profile,
                                    pending_profile: None,
                                    dsp,
                                    player,
                                    rung_cache: vec![cached],
                                    switch_seq: 0,
                                    switch_cancel: None,
                                    prewarm_cancel: Arc::clone(&prewarm_cancel),
                                    active_slot: AbxSlot::A,
                                    switch_mode: AbxSwitchMode::Seamless,
                                    loop_from_position_ms: None,
                                    loop_to_position_ms: None,
                                    blind_mode,
                                    trial_count,
                                    reveal_each_trial,
                                    a_is_lossless,
                                    current_x_is_a,
                                    trials: Vec::new(),
                                    preference: None,
                                    revealed: false,
                                }));
                                Some((master, prewarm_cancel))
                            }
                            Err(message) => {
                                mgr.stage = Stage::Failed {
                                    track: Some(track_info),
                                    profile: Some(chosen_profile),
                                    message,
                                    blind_mode,
                                    trial_count,
                                    reveal_each_trial,
                                };
                                None
                            }
                        }
                    };

                    // Politely pre-warm high-value ladder rungs in the background
                    // so clicking down the ladder swaps in 0 ms.
                    if let Some((master, prewarm_cancel)) = prewarm {
                        spawn_prewarm(PrewarmJob {
                            core,
                            gen_id,
                            master,
                            master_path,
                            master_facts,
                            temp_dir,
                            profiles,
                            cancel: prewarm_cancel,
                        });
                    }
                });

            Ok(snapshot)
        }
    }

    pub(super) fn abx_control(&self, params: &AbxControlParams) -> Result<AbxState, RpcError> {
        let profiles = self.abx_profiles();
        let mut mgr = lock(&self.abx);

        if params.action == AbxAction::Close {
            mgr.cancel_and_clear();
            return Ok(mgr.snapshot(profiles));
        }

        #[cfg(not(feature = "transcode"))]
        {
            Err(RpcError::new(
                ErrorCode::Unsupported,
                "this server was built without transcoding",
            ))
        }

        #[cfg(feature = "transcode")]
        {
            let Stage::Ready(session) = &mut mgr.stage else {
                return Err(RpcError::new(
                    ErrorCode::Invalid,
                    "no prepared ABX session is active",
                ));
            };

            match params.action {
                AbxAction::Play => session.player.set_playing(true),
                AbxAction::Pause => session.player.set_playing(false),
                AbxAction::TogglePlay => {
                    let next = !session.player.is_playing();
                    session.player.set_playing(next);
                }
                AbxAction::Switch => {
                    let slot = params.slot.ok_or_else(|| {
                        RpcError::new(ErrorCode::Invalid, "switch requires `slot` (a, b, or x)")
                    })?;
                    session.active_slot = slot;
                    session.player.switch_stream(session.slot_is_lossless(slot));
                }
                AbxAction::Seek => {
                    let pos = params.position_ms.ok_or_else(|| {
                        RpcError::new(ErrorCode::Invalid, "seek requires `positionMs`")
                    })?;
                    session.player.seek_ms(pos);
                }
                AbxAction::SetLoop => {
                    let from = params.loop_from_position_ms;
                    let to = params.loop_to_position_ms;
                    match (from, to) {
                        (Some(s), Some(e)) if e > s => {
                            let dur = session.player.duration_ms();
                            let s = s.min(dur);
                            let e = e.min(dur);
                            if e > s {
                                session.loop_from_position_ms = Some(s);
                                session.loop_to_position_ms = Some(e);
                                session.player.set_loop_ms(Some(s), Some(e));
                            } else {
                                session.loop_from_position_ms = None;
                                session.loop_to_position_ms = None;
                                session.player.set_loop_ms(None, None);
                            }
                        }
                        _ => {
                            session.loop_from_position_ms = None;
                            session.loop_to_position_ms = None;
                            session.player.set_loop_ms(None, None);
                        }
                    }
                }
                AbxAction::SetSwitchMode => {
                    let mode = params.switch_mode.ok_or_else(|| {
                        RpcError::new(ErrorCode::Invalid, "set_switch_mode requires `switchMode`")
                    })?;
                    session.switch_mode = mode;
                    session.player.set_switch_mode(match mode {
                        AbxSwitchMode::Seamless => EngineSwitchMode::Seamless,
                        AbxSwitchMode::Gap => EngineSwitchMode::Gap,
                    });
                }
                AbxAction::SetVolume => {
                    let vol = params.volume.ok_or_else(|| {
                        RpcError::new(ErrorCode::Invalid, "set_volume requires `volume`")
                    })?;
                    session.player.set_volume(vol as f32);
                }
                AbxAction::Vote => {
                    if session.revealed {
                        return Err(RpcError::new(
                            ErrorCode::Conflict,
                            "trials are already finished; reset to run another test",
                        ));
                    }
                    let choice = params.choice.ok_or_else(|| {
                        RpcError::new(ErrorCode::Invalid, "vote requires `choice` (a or b)")
                    })?;
                    let x_was = if session.current_x_is_a {
                        AbxChoice::A
                    } else {
                        AbxChoice::B
                    };
                    session.trials.push(SecretTrial { choice, x_was });
                    if u32::try_from(session.trials.len()).unwrap_or(u32::MAX)
                        >= session.trial_count
                    {
                        session.revealed = true;
                    } else {
                        session.current_x_is_a = coin_flip(&*self.entropy)
                            .map_err(|e| RpcError::new(ErrorCode::Internal, e.message))?;
                        if session.active_slot == AbxSlot::X {
                            session
                                .player
                                .switch_stream(session.slot_is_lossless(AbxSlot::X));
                        }
                    }
                }
                AbxAction::SetPreference => {
                    let choice = params.choice.ok_or_else(|| {
                        RpcError::new(
                            ErrorCode::Invalid,
                            "set_preference requires `choice` (a or b)",
                        )
                    })?;
                    session.preference = Some(choice);
                }
                AbxAction::Reveal => {
                    session.revealed = true;
                }
                AbxAction::ResetTrials => {
                    if let Some(mode) = params.blind_mode {
                        session.blind_mode = mode;
                    }
                    if let Some(count) = params.trial_count {
                        session.trial_count = count.clamp(MIN_TRIALS, MAX_TRIALS);
                    }
                    if let Some(reveal_each) = params.reveal_each_trial {
                        session.reveal_each_trial = reveal_each;
                    }
                    session.a_is_lossless = match session.blind_mode {
                        AbxBlindMode::Classic => true,
                        AbxBlindMode::DoubleBlind => coin_flip(&*self.entropy)
                            .map_err(|e| RpcError::new(ErrorCode::Internal, e.message))?,
                    };
                    session.current_x_is_a = coin_flip(&*self.entropy)
                        .map_err(|e| RpcError::new(ErrorCode::Internal, e.message))?;
                    session.trials.clear();
                    session.preference = None;
                    session.revealed = false;
                    session
                        .player
                        .switch_stream(session.slot_is_lossless(session.active_slot));
                }
                AbxAction::Close => {}
            }

            Ok(mgr.snapshot(profiles))
        }
    }

    #[cfg(feature = "transcode")]
    fn resolve_abx_master(
        &self,
        stores: &Stores,
        track_id: ritornel_contract::TrackId,
    ) -> Result<(AbxTrackInfo, PathBuf, FileFacts), RpcError> {
        let appearance: Id = track_id.into();
        let roots_raw = stores
            .server()
            .roots()
            .map_err(|e| super::failed(crate::Error::Store(e)))?;
        let roots: HashMap<String, PathBuf> = roots_raw
            .into_iter()
            .map(|(n, p)| (n, PathBuf::from(p)))
            .collect();

        Self::library(stores, |library| {
            let display = library
                .store()
                .track(appearance)
                .map_err(|e| super::failed(crate::Error::Store(e)))?
                .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "track not found"))?;
            let copies = ranked_copies(library, appearance, self.server_id)
                .map_err(|e| super::failed(crate::Error::Store(e)))?;

            let mut best = None;
            for (cand, copy) in copies {
                if !cand.lossless {
                    continue;
                }
                let Some(path) = copy.path(&roots).filter(|p| p.is_file()) else {
                    continue;
                };
                best = Some((cand, copy, path));
                break;
            }

            let Some((cand, copy, path)) = best else {
                return Err(RpcError::new(
                    ErrorCode::Invalid,
                    "blind ABX requires a local lossless master file (FLAC, ALAC, WAV, or AIFF)",
                ));
            };

            let codec = path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_uppercase)
                .unwrap_or_else(|| "LOSSLESS".to_owned());
            let size_bytes = std::fs::metadata(&path)
                .map(|m| m.len())
                .unwrap_or(copy.facts().size_bytes);

            let info = AbxTrackInfo {
                track_id,
                title: display.title.unwrap_or_else(|| "Untitled".to_owned()),
                artist: display
                    .artist
                    .unwrap_or_else(|| "Unknown Artist".to_owned()),
                album: display.album,
                image_id: display.art.map(Into::into),
                master_codec: codec,
                master_sample_rate_hz: u32::try_from(cand.sample_rate_hz.max(0)).unwrap_or(44_100),
                master_bits: cand.bit_depth.and_then(|b| u32::try_from(b).ok()),
                master_bitrate_kbps: cand.bitrate_kbps.and_then(|b| u32::try_from(b).ok()),
                master_size_bytes: size_bytes,
            };

            Ok((info, path, copy.facts()))
        })
    }

    #[cfg(feature = "transcode")]
    fn pause_own_for_abx(&self, stores: &Stores) {
        if !self.has_player() {
            return;
        }
        let Ok(cmd_id) = ritornel_engine::new_id(self.clock.now_ms(), &*self.entropy) else {
            return;
        };
        let params = PlaybackCommandParams {
            player_id: None,
            command_id: cmd_id.into(),
        };
        let handles = stores.handles();
        let _ = self.playback_pause(&handles, &self.own, &params);
    }

    #[cfg(feature = "transcode")]
    fn own_volume_for_abx(&self) -> f32 {
        self.own
            .try_lock_player()
            .ok()
            .flatten()
            .and_then(|guard| {
                guard
                    .as_ref()
                    .map(|p| p.state().volume.clamp(0.0, 1.0) as f32)
            })
            .unwrap_or(1.0)
    }
}

#[cfg(feature = "transcode")]
struct RungEncodeJob<'a> {
    master: &'a AbxMaster,
    master_path: &'a std::path::Path,
    master_facts: FileFacts,
    profile: Profile,
    extension: &'a str,
    temp_dir: &'a std::path::Path,
    cancel: &'a Arc<AtomicBool>,
    encoder_label: String,
    foreground: bool,
}

#[cfg(feature = "transcode")]
fn encode_rung_from_master(job: RungEncodeJob<'_>) -> Result<(AbxLossyRung, AbxDspStats), String> {
    let RungEncodeJob {
        master,
        master_path,
        master_facts,
        profile,
        extension,
        temp_dir,
        cancel,
        encoder_label,
        foreground,
    } = job;
    std::fs::create_dir_all(temp_dir).map_err(|e| format!("could not create temp dir: {e}"))?;
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp_lossy = temp_dir.join(format!("abx-{seq}.{extension}"));
    struct RemoveOnDrop(PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _cleanup = RemoveOnDrop(temp_lossy.clone());

    let key = blake3::hash(&seq.to_le_bytes());
    let spec = master.spec();
    let can_direct_pcm = matches!(profile.target, Target::Opus { .. })
        || matches!(
            spec.rate,
            8000 | 11025 | 12000 | 16000 | 22050 | 24000 | 32000 | 44100 | 48000
        );

    let encode_result = if can_direct_pcm {
        encode_f32_pcm(
            master.pcm(),
            spec,
            profile,
            key,
            &temp_lossy,
            cancel,
            foreground,
        )
    } else {
        let pcm = Pcm::open(master_path, Some(master_facts))
            .map_err(|e| format!("could not decode master: {e}"))?;
        match profile.target {
            Target::Opus { .. } => OpusEncoder.encode(pcm, profile, key, &temp_lossy, cancel),
            Target::Mp3 { .. } => LameEncoder.encode(pcm, profile, key, &temp_lossy, cancel),
            Target::Flac {} => Err(std::io::Error::other("ABX requires a lossy target profile")),
        }
    };
    encode_result.map_err(|e| format!("encoding failed: {e}"))?;

    if cancel.load(Ordering::Acquire) {
        return Err("cancelled".to_owned());
    }

    let lossy_size_bytes = std::fs::metadata(&temp_lossy).map_or(0, |m| m.len());
    let rung = master
        .align_lossy(&temp_lossy)
        .map_err(|e| format!("ABX alignment failed: {}", e.message))?;

    let report = rung.dsp_report();
    let lossy_bitrate_kbps = lossy_size_bytes
        .saturating_mul(8)
        .checked_div(report.duration_ms)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);

    let dsp = AbxDspStats {
        output_sample_rate_hz: report.sample_rate_hz,
        output_channels: report.channels,
        alignment_lag_samples: report.alignment_lag_samples,
        alignment_correlation: report.alignment_correlation,
        loudness_delta_db: report.loudness_delta_db,
        headroom_scale_db: report.headroom_scale_db,
        lossy_size_bytes,
        lossy_bitrate_kbps,
        encoder_label,
    };

    Ok((rung, dsp))
}

#[cfg(feature = "transcode")]
struct PrepJob<'a> {
    core: &'a Arc<Core>,
    master_path: &'a std::path::Path,
    master_facts: FileFacts,
    profile: Profile,
    extension: &'a str,
    temp_dir: &'a std::path::Path,
    output: &'a Output,
    curve: VolumeCurve,
    initial_volume: f32,
    blind_mode: AbxBlindMode,
    cancel: &'a Arc<AtomicBool>,
    encoder_label: String,
}

#[cfg(feature = "transcode")]
type PreparedInit = (
    Arc<AbxMaster>,
    AbxLossyRung,
    AbxPlayer,
    AbxDspStats,
    bool,
    bool,
);

#[cfg(feature = "transcode")]
fn prepare_abx_worker(job: PrepJob<'_>) -> Result<PreparedInit, String> {
    let PrepJob {
        core,
        master_path,
        master_facts,
        profile,
        extension,
        temp_dir,
        output,
        curve,
        initial_volume,
        blind_mode,
        cancel,
        encoder_label,
    } = job;

    let master = Arc::new(
        AbxMaster::decode(master_path, Some(master_facts), output)
            .map_err(|e| format!("could not decode master: {}", e.message))?,
    );
    if cancel.load(Ordering::Acquire) {
        return Err("cancelled".to_owned());
    }

    let (rung, dsp) = encode_rung_from_master(RungEncodeJob {
        master: &master,
        master_path,
        master_facts,
        profile,
        extension,
        temp_dir,
        cancel,
        encoder_label,
        foreground: true,
    })?;

    let a_is_lossless = match blind_mode {
        AbxBlindMode::Classic => true,
        AbxBlindMode::DoubleBlind => coin_flip(&*core.entropy).map_err(|e| e.message)?,
    };
    let current_x_is_a = coin_flip(&*core.entropy).map_err(|e| e.message)?;

    let player = AbxPlayer::start(&master, &rung, output, curve, initial_volume, a_is_lossless)
        .map_err(|e| format!("ABX output failed: {}", e.message))?;

    Ok((master, rung, player, dsp, a_is_lossless, current_x_is_a))
}

#[cfg(feature = "transcode")]
struct PrewarmJob {
    core: Arc<Core>,
    gen_id: u64,
    master: Arc<AbxMaster>,
    master_path: PathBuf,
    master_facts: FileFacts,
    temp_dir: PathBuf,
    profiles: Vec<AbxProfileInfo>,
    cancel: Arc<AtomicBool>,
}

#[cfg(feature = "transcode")]
fn spawn_prewarm(job: PrewarmJob) {
    let PrewarmJob {
        core,
        gen_id,
        master,
        master_path,
        master_facts,
        temp_dir,
        profiles,
        cancel,
    } = job;
    let _ = std::thread::Builder::new()
        .name("ritornel-abx-prewarm".to_owned())
        .spawn(move || {
            for &id in PREWARM_ORDER {
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                let Some(info) = profiles.iter().find(|p| p.profile == id && p.available) else {
                    continue;
                };
                let already_cached = {
                    let mgr = lock(&core.abx);
                    if mgr.generation != gen_id {
                        return;
                    }
                    match &mgr.stage {
                        Stage::Ready(s) => {
                            s.profile == id || s.rung_cache.iter().any(|r| r.profile == id)
                        }
                        _ => return,
                    }
                };
                if already_cached {
                    continue;
                }
                let Some(spec) = PRESETS.iter().find(|p| p.profile == id) else {
                    continue;
                };
                let Some(prof) = transcode_profile(id) else {
                    continue;
                };
                let encoder_label = core
                    .transcodes()
                    .and_then(|t| {
                        t.encoder(prof.target)
                            .map(|(_, eid)| format!("{} {}", eid.family, eid.version))
                    })
                    .unwrap_or_else(|| info.codec.clone());

                let Ok((rung, dsp)) = encode_rung_from_master(RungEncodeJob {
                    master: &master,
                    master_path: &master_path,
                    master_facts,
                    profile: prof,
                    extension: spec.extension,
                    temp_dir: &temp_dir,
                    cancel: &cancel,
                    encoder_label,
                    foreground: false,
                }) else {
                    if cancel.load(Ordering::Acquire) {
                        return;
                    }
                    continue;
                };

                let mut mgr = lock(&core.abx);
                if mgr.generation != gen_id || cancel.load(Ordering::Acquire) {
                    return;
                }
                if let Stage::Ready(session) = &mut mgr.stage {
                    session.cache_insert(CachedRung {
                        profile: id.to_owned(),
                        rung,
                        dsp,
                    });
                } else {
                    return;
                }
            }
        });
}
