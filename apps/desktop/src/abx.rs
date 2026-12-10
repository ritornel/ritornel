//! Blind ABX / ABXY listening test studio modal.
//!
//! Opens immediately onto the decoded lossless master while encoding the first
//! lossy rung in the background, then offers instant hot-swapping across Opus,
//! CoreAudio AAC, and MP3 ladders (plus codec-vs-codec shootouts), a full-height
//! waveform scrubber with direct loop-handle drag, loop zoom, and symmetric
//! codec-error heatmap + "Hardest spot" locator, training/post-reveal `A − B`
//! residual monitor (`+12 dB` boost) and 48-band log-frequency spectrum,
//! Classic or Double-Blind ABX/ABXY trials with audition tracking and neutral
//! vote resets, in-session ladder scoreboard, and BLAKE3-signed reports—without
//! recording plays or scrobbling.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, Bounds, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, FontWeight,
    InteractiveElement, IntoElement, Keystroke, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ObjectFit, ParentElement, Pixels, Render, Rgba, Role as A11yRole, SharedString,
    StatefulInteractiveElement, Styled, StyledImage, Subscription, Task, Window, canvas, div, img,
    linear_color_stop, linear_gradient, point, prelude::FluentBuilder, px, size,
};
use ritornel_contract::methods::{AbxControl, AbxGet, AbxPrepare};
use ritornel_contract::{
    AbxAction, AbxBlindMode, AbxChoice, AbxControlParams, AbxDspStats, AbxPhase, AbxPrepareParams,
    AbxProfileInfo, AbxReveal, AbxRungSummary, AbxSlot, AbxSpectrumData, AbxState, AbxSwitchMode,
    AbxTrackInfo, Id, NoParams, TrackId,
};
use ritornel_ui::InteractiveExt as _;

use crate::bar::tabular;
use crate::button::{Button, Role, icon_button};
use crate::controls::{notice, segmented, toggle};
use crate::icons::icon;
use crate::link::{Link, LinkEvent};
use crate::marks::Mark;
use crate::net::Net;
use crate::theme::{self, Status};
use crate::words::{clock, thousands};

/// Polling cadence while the server encodes, aligns, and level-matches.
const PREPARE_POLL: Duration = Duration::from_millis(100);
/// Polling cadence while ABX audio is playing, for smooth waveform playhead motion.
const PLAY_POLL: Duration = Duration::from_millis(75);
/// Minimum interval between seek RPCs while dragging across the waveform.
const SEEK_DRAG_INTERVAL: Duration = Duration::from_millis(90);
/// Default loop length when setting `[` or `]` without the opposite bound.
const DEFAULT_LOOP_SPAN_MS: u64 = 6_000;
/// Loop length auto-carved around a codec-error hotspot (`H`).
const HOTSPOT_LOOP_SPAN_MS: u64 = 4_000;
/// Minimum valid loop length (ms).
const MIN_LOOP_SPAN_MS: u64 = 250;
/// Keyboard arrow seek nudge in milliseconds.
const NUDGE_MS: u64 = 3_000;
/// Hit radius in pixels for grabbing loop start/end handles on the waveform.
const LOOP_HANDLE_HIT_PX: f32 = 10.0;
/// Pointer travel in pixels before a waveform click becomes a drag scrub.
const SCRUB_DRAG_DEADZONE_PX: f32 = 4.0;

/// Trial count presets offered in the test bar.
const TRIAL_PRESETS: [u32; 4] = [8, 10, 16, 20];

/// Events emitted by [`AbxStudio`] to [`crate::shell::Shell`].
pub(crate) enum AbxEvent {
    Gone,
}

impl EventEmitter<AbxEvent> for AbxStudio {}

fn control_base(action: AbxAction) -> AbxControlParams {
    AbxControlParams {
        action,
        slot: None,
        position_ms: None,
        loop_from_position_ms: None,
        loop_to_position_ms: None,
        switch_mode: None,
        restart_on_switch: None,
        diff_boost: None,
        abxy_mode: None,
        reference_profile: None,
        volume: None,
        choice: None,
        blind_mode: None,
        trial_count: None,
        reveal_each_trial: None,
    }
}

/// Active pointer gesture on the waveform scrubber canvas.
#[derive(Debug, Clone, Copy)]
enum WaveDrag {
    Scrub {
        anchor_x: f32,
        ms: u64,
        dragged: bool,
    },
    LoopStart {
        start: u64,
        end: u64,
    },
    LoopEnd {
        start: u64,
        end: u64,
    },
    LoopCreate {
        anchor: u64,
        current: u64,
    },
}

/// Destructive mid-test action awaiting inline confirmation so unrevealed trials
/// are never discarded by accident.
#[derive(Debug, Clone)]
enum PendingDiscard {
    Close,
    Profile(String),
    Reference(Option<String>),
    Reset {
        blind_mode: Option<AbxBlindMode>,
        trial_count: Option<u32>,
        reveal_each_trial: Option<bool>,
    },
}

/// Interactive Blind ABX / ABXY Studio overlay.
pub(crate) struct AbxStudio {
    pub(crate) focus: FocusHandle,
    track_id: TrackId,
    link: Entity<Link>,
    net: Option<Arc<Net>>,
    state: Option<AbxState>,
    error: Option<String>,
    selected_profile: Option<String>,
    blind_mode: AbxBlindMode,
    abxy_mode: bool,
    trial_count: u32,
    reveal_each_trial: bool,
    /// Monotonic counter bumped on every local mutation so older in-flight
    /// polls never overwrite newer state.
    mutation_seq: u64,
    /// Last rendered bounds of the waveform scrubber and volume track.
    wave_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    vol_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Active drag interaction on the waveform (scrub, loop resize, Shift+drag).
    wave_drag: Option<WaveDrag>,
    last_drag_seek: Option<Instant>,
    last_seek_sent_ms: Option<u64>,
    /// Zoom waveform view tightly into the active loop region.
    loop_zoom: bool,
    /// Index for cycling through the top 3 codec-error hotspots (`H`).
    hotspot_cursor: usize,
    /// Expand the 48-band frequency spectrum analyzer drawer (`S`).
    show_spectrum: bool,
    /// Next clicked rung sets the Codec-vs-Codec shootout Reference (Stream A).
    picking_reference: bool,
    /// Active drag on the compact volume slider.
    vol_dragging: bool,
    /// Inline confirmation for closing or wiping unrevealed trials.
    pending_discard: Option<PendingDiscard>,
    /// Transient confirmation state after copying the verifiable ABX report.
    copied_report: bool,
    copy_reset: Option<Task<()>>,
    covers: crate::covers::ImageCache,
    poller: Option<Task<()>>,
    _link: Subscription,
}

impl AbxStudio {
    pub(crate) fn new(link: Entity<Link>, track_id: TrackId, cx: &mut Context<Self>) -> Self {
        let net = link.read(cx).net();
        let heard = cx.subscribe(
            &link,
            |abx: &mut Self, _, event: &LinkEvent, cx| match event {
                LinkEvent::Connected(net) | LinkEvent::Restated(net) => {
                    abx.net = Some(Arc::clone(net));
                    abx.covers.reset_session();
                    abx.poll_once(cx);
                }
                LinkEvent::Away => {
                    abx.net = None;
                    abx.poller = None;
                    cx.notify();
                }
                LinkEvent::Server(_) => {}
            },
        );
        cx.on_release(|abx, cx| {
            abx.covers.drain(None, cx);
            if let Some(net) = abx.net.clone() {
                let client = Arc::clone(&net.client);
                net.rt().spawn(async move {
                    let _ = client
                        .call::<AbxControl>(&control_base(AbxAction::Close))
                        .await;
                });
            }
        })
        .detach();
        let mut studio = Self {
            focus: cx.focus_handle(),
            track_id,
            link,
            net,
            state: None,
            error: None,
            selected_profile: None,
            blind_mode: AbxBlindMode::Classic,
            abxy_mode: false,
            trial_count: 16,
            reveal_each_trial: false,
            mutation_seq: 0,
            wave_bounds: Rc::default(),
            vol_bounds: Rc::default(),
            wave_drag: None,
            last_drag_seek: None,
            last_seek_sent_ms: None,
            loop_zoom: false,
            hotspot_cursor: 0,
            show_spectrum: false,
            picking_reference: false,
            vol_dragging: false,
            pending_discard: None,
            copied_report: false,
            copy_reset: None,
            covers: crate::covers::ImageCache::prune_over(1).reject_unkept(),
            poller: None,
            _link: heard,
        };
        studio.prepare(None, cx);
        studio
    }

    /// Closes the studio immediately and stops any active server ABX audio stream.
    pub(crate) fn close(&mut self, cx: &mut Context<Self>) {
        self.pending_discard = None;
        self.poller = None;
        if let Some(net) = self.net.take() {
            let client = Arc::clone(&net.client);
            net.rt().spawn(async move {
                let _ = client
                    .call::<AbxControl>(&control_base(AbxAction::Close))
                    .await;
            });
        }
        cx.emit(AbxEvent::Gone);
    }

    /// Asks for inline confirmation before closing if unrevealed trials are in
    /// progress; otherwise closes immediately.
    pub(crate) fn request_close(&mut self, cx: &mut Context<Self>) {
        self.guard_or_run(PendingDiscard::Close, cx);
    }

    fn has_unrevealed_trials(&self) -> bool {
        self.state.as_ref().is_some_and(|s| {
            s.phase == AbxPhase::Ready && !s.trials.is_empty() && s.reveal.is_none()
        })
    }

    fn guard_or_run(&mut self, action: PendingDiscard, cx: &mut Context<Self>) {
        if self.has_unrevealed_trials() {
            self.pending_discard = Some(action);
            cx.notify();
        } else {
            self.execute_discard_action(action, cx);
        }
    }

    fn execute_discard_action(&mut self, action: PendingDiscard, cx: &mut Context<Self>) {
        self.pending_discard = None;
        match action {
            PendingDiscard::Close => self.close(cx),
            PendingDiscard::Profile(id) => self.prepare(Some(id), cx),
            PendingDiscard::Reference(ref_id) => self.set_reference_now(ref_id, cx),
            PendingDiscard::Reset {
                blind_mode,
                trial_count,
                reveal_each_trial,
            } => self.reset_trials_now(blind_mode, trial_count, reveal_each_trial, cx),
        }
    }

    fn prepare(&mut self, profile: Option<String>, cx: &mut Context<Self>) {
        let Some(net) = self.net.clone() else {
            self.error = Some("Not connected to a server.".to_owned());
            cx.notify();
            return;
        };
        self.mutation_seq = self.mutation_seq.wrapping_add(1);
        let seq = self.mutation_seq;
        self.selected_profile = profile.clone();
        self.error = None;
        self.wave_drag = None;
        self.picking_reference = false;
        self.hotspot_cursor = 0;

        let params = AbxPrepareParams {
            track_id: self.track_id,
            profile,
            reference_profile: None,
            blind_mode: Some(self.blind_mode),
            abxy_mode: Some(self.abxy_mode),
            trial_count: Some(self.trial_count),
            reveal_each_trial: Some(self.reveal_each_trial),
        };
        let client = Arc::clone(&net.client);
        let call = net
            .rt()
            .spawn(async move { client.call::<AbxPrepare>(&params).await });

        cx.spawn(async move |this, cx| {
            let result = call.await;
            let _ = this.update(cx, |abx, cx| {
                if abx.mutation_seq != seq {
                    return;
                }
                match result {
                    Ok(Ok(state)) => abx.apply_state(state, cx),
                    Ok(Err(err)) => {
                        abx.error = Some(error_text(&err));
                        abx.poller = None;
                        cx.notify();
                    }
                    Err(_) => {
                        abx.error = Some("The ABX request was cancelled.".to_owned());
                        abx.poller = None;
                        cx.notify();
                    }
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn control(&mut self, params: AbxControlParams, cx: &mut Context<Self>) {
        let Some(net) = self.net.clone() else {
            return;
        };
        self.mutation_seq = self.mutation_seq.wrapping_add(1);
        let seq = self.mutation_seq;
        let client = Arc::clone(&net.client);
        let call = net
            .rt()
            .spawn(async move { client.call::<AbxControl>(&params).await });

        cx.spawn(async move |this, cx| {
            let result = call.await;
            let _ = this.update(cx, |abx, cx| {
                if abx.mutation_seq != seq {
                    return;
                }
                match result {
                    Ok(Ok(state)) => abx.apply_state(state, cx),
                    Ok(Err(err)) => {
                        abx.error = Some(error_text(&err));
                        cx.notify();
                    }
                    Err(_) => {}
                }
            });
        })
        .detach();
    }

    fn poll_cadence(state: &AbxState) -> Option<Duration> {
        match state.phase {
            AbxPhase::Preparing => Some(PREPARE_POLL),
            AbxPhase::Ready if state.playing => Some(PLAY_POLL),
            AbxPhase::Ready
                if !state.lossy_ready
                    || state.pending_profile.is_some()
                    || state.pending_reference_profile.is_some() =>
            {
                Some(PREPARE_POLL)
            }
            _ => None,
        }
    }

    fn apply_state(&mut self, state: AbxState, cx: &mut Context<Self>) {
        if let Some(profile) = &state.profile {
            self.selected_profile = Some(profile.clone());
        }
        self.blind_mode = state.blind_mode;
        self.abxy_mode = state.abxy_mode;
        self.trial_count = state.trial_count;
        self.reveal_each_trial = state.reveal_each_trial;
        self.error = state.error.clone();
        if state.loop_from_position_ms.is_none() || state.loop_to_position_ms.is_none() {
            self.loop_zoom = false;
        }
        if state.spectrum.is_none() {
            self.show_spectrum = false;
        }
        let cadence = Self::poll_cadence(&state);
        self.state = Some(state);
        self.sync_poller(cadence, cx);
        cx.notify();
    }

    fn sync_poller(&mut self, cadence: Option<Duration>, cx: &mut Context<Self>) {
        let Some(interval) = cadence else {
            self.poller = None;
            return;
        };
        self.poller = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(interval).await;
                let maybe = this
                    .update(cx, |abx, _| {
                        abx.net
                            .as_ref()
                            .map(|net| (Arc::clone(net), abx.mutation_seq))
                    })
                    .ok()
                    .flatten();
                let Some((net, seq)) = maybe else {
                    break;
                };
                let client = Arc::clone(&net.client);
                let res = net
                    .rt()
                    .spawn(async move { client.call::<AbxGet>(&NoParams {}).await })
                    .await;
                let keep_going = this
                    .update(cx, |abx, cx| {
                        if abx.mutation_seq != seq {
                            return abx.needs_poll();
                        }
                        if let Ok(Ok(state)) = res {
                            let next = Self::poll_cadence(&state);
                            abx.error = state.error.clone();
                            if let Some(p) = &state.profile {
                                abx.selected_profile = Some(p.clone());
                            }
                            abx.state = Some(state);
                            cx.notify();
                            if next != Some(interval) {
                                abx.sync_poller(next, cx);
                                return false;
                            }
                            return true;
                        }
                        false
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        }));
    }

    fn needs_poll(&self) -> bool {
        self.state.as_ref().and_then(Self::poll_cadence).is_some()
    }

    fn poll_once(&mut self, cx: &mut Context<Self>) {
        let Some(net) = self.net.clone() else { return };
        let seq = self.mutation_seq;
        let client = Arc::clone(&net.client);
        let call = net
            .rt()
            .spawn(async move { client.call::<AbxGet>(&NoParams {}).await });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(state)) = call.await {
                let _ = this.update(cx, |abx, cx| {
                    if abx.mutation_seq == seq {
                        abx.apply_state(state, cx);
                    }
                });
            }
        })
        .detach();
    }

    fn is_ready(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|s| s.phase == AbxPhase::Ready)
    }

    fn is_lossy_ready(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|s| s.phase == AbxPhase::Ready && s.lossy_ready)
    }

    fn diff_allowed(&self) -> bool {
        self.state.as_ref().is_some_and(|s| {
            s.phase == AbxPhase::Ready
                && s.lossy_ready
                && (s.trials.is_empty() || s.reveal.is_some())
        })
    }

    fn can_vote_now(&self) -> bool {
        self.state.as_ref().is_some_and(|s| {
            s.phase == AbxPhase::Ready
                && s.lossy_ready
                && s.reveal.is_none()
                && (s.trial_heard_x || s.trial_heard_y)
        })
    }

    fn switch_slot(&mut self, slot: AbxSlot, cx: &mut Context<Self>) {
        if !self.is_ready() {
            return;
        }
        if slot != AbxSlot::A && !self.is_lossy_ready() {
            return;
        }
        if slot == AbxSlot::Y && !self.abxy_mode {
            return;
        }
        if slot == AbxSlot::Diff && !self.diff_allowed() {
            return;
        }
        if let Some(state) = &mut self.state {
            state.active_slot = slot;
            if state.playing && state.lossy_ready {
                match slot {
                    AbxSlot::A => state.trial_heard_a = true,
                    AbxSlot::B => state.trial_heard_b = true,
                    AbxSlot::X => state.trial_heard_x = true,
                    AbxSlot::Y => state.trial_heard_y = true,
                    AbxSlot::Diff => {}
                }
            }
        }
        self.control(
            AbxControlParams {
                slot: Some(slot),
                ..control_base(AbxAction::Switch)
            },
            cx,
        );
        cx.notify();
    }

    fn toggle_diff_monitor(&mut self, cx: &mut Context<Self>) {
        if !self.diff_allowed() {
            return;
        }
        let next = if self
            .state
            .as_ref()
            .is_some_and(|s| s.active_slot == AbxSlot::Diff)
        {
            AbxSlot::A
        } else {
            AbxSlot::Diff
        };
        self.switch_slot(next, cx);
    }

    fn toggle_diff_boost(&mut self, cx: &mut Context<Self>) {
        if !self.is_lossy_ready() {
            return;
        }
        let next = !self.state.as_ref().is_some_and(|s| s.diff_boost);
        if let Some(state) = &mut self.state {
            state.diff_boost = next;
        }
        self.control(
            AbxControlParams {
                diff_boost: Some(next),
                ..control_base(AbxAction::SetDiffBoost)
            },
            cx,
        );
        cx.notify();
    }

    fn toggle_play(&mut self, cx: &mut Context<Self>) {
        let Some(state) = &self.state else { return };
        if state.phase != AbxPhase::Ready {
            return;
        }
        if !state.lossy_ready && state.blind_mode == AbxBlindMode::DoubleBlind {
            return;
        }
        self.control(control_base(AbxAction::TogglePlay), cx);
    }

    fn seek_to(&mut self, position_ms: u64, cx: &mut Context<Self>) {
        if !self.is_ready() {
            return;
        }
        let clamped = self
            .state
            .as_ref()
            .map_or(position_ms, |s| position_ms.min(s.duration_ms));
        self.last_seek_sent_ms = Some(clamped);
        if let Some(state) = &mut self.state {
            state.position_ms = clamped;
        }
        self.control(
            AbxControlParams {
                position_ms: Some(clamped),
                ..control_base(AbxAction::Seek)
            },
            cx,
        );
        cx.notify();
    }

    fn nudge_seek(&mut self, delta_ms: i64, cx: &mut Context<Self>) {
        let Some(state) = &self.state else { return };
        if state.phase != AbxPhase::Ready {
            return;
        }
        let cur = self.displayed_pos_ms(state);
        let next = if delta_ms < 0 {
            cur.saturating_sub(delta_ms.unsigned_abs())
        } else {
            cur.saturating_add(delta_ms as u64).min(state.duration_ms)
        };
        self.seek_to(next, cx);
    }

    fn set_loop_in(&mut self, cx: &mut Context<Self>) {
        let Some(state) = &self.state else { return };
        if state.phase != AbxPhase::Ready || state.duration_ms == 0 {
            return;
        }
        let pos = self.displayed_pos_ms(state);
        let to = match state.loop_to_position_ms {
            Some(existing) if existing > pos + MIN_LOOP_SPAN_MS => existing,
            _ => pos
                .saturating_add(DEFAULT_LOOP_SPAN_MS)
                .min(state.duration_ms),
        };
        if to <= pos {
            return;
        }
        self.set_loop(Some(pos), Some(to), cx);
    }

    fn set_loop_out(&mut self, cx: &mut Context<Self>) {
        let Some(state) = &self.state else { return };
        if state.phase != AbxPhase::Ready || state.duration_ms == 0 {
            return;
        }
        let pos = self.displayed_pos_ms(state);
        let from = match state.loop_from_position_ms {
            Some(existing) if pos > existing + MIN_LOOP_SPAN_MS => existing,
            _ => pos.saturating_sub(DEFAULT_LOOP_SPAN_MS),
        };
        if pos <= from {
            return;
        }
        self.set_loop(Some(from), Some(pos), cx);
    }

    fn jump_next_hotspot(&mut self, cx: &mut Context<Self>) {
        let Some(state) = &self.state else { return };
        if state.phase != AbxPhase::Ready || state.hotspots_ms.is_empty() || state.duration_ms == 0
        {
            return;
        }
        let idx = self.hotspot_cursor % state.hotspots_ms.len();
        self.hotspot_cursor = idx.wrapping_add(1);
        let Some(&center) = state.hotspots_ms.get(idx) else {
            return;
        };
        let half = HOTSPOT_LOOP_SPAN_MS / 2;
        let from = center.saturating_sub(half);
        let to = from
            .saturating_add(HOTSPOT_LOOP_SPAN_MS)
            .min(state.duration_ms);
        let from = to.saturating_sub(HOTSPOT_LOOP_SPAN_MS);
        if to > from + MIN_LOOP_SPAN_MS {
            self.set_loop(Some(from), Some(to), cx);
        }
    }

    fn set_loop(&mut self, from: Option<u64>, to: Option<u64>, cx: &mut Context<Self>) {
        if let Some(state) = &mut self.state {
            state.loop_from_position_ms = from;
            state.loop_to_position_ms = to;
        }
        if from.is_none() || to.is_none() {
            self.loop_zoom = false;
        }
        self.control(
            AbxControlParams {
                loop_from_position_ms: from,
                loop_to_position_ms: to,
                ..control_base(AbxAction::SetLoop)
            },
            cx,
        );
        cx.notify();
    }

    fn toggle_loop_zoom(&mut self, cx: &mut Context<Self>) {
        let has_loop = self
            .state
            .as_ref()
            .is_some_and(|s| s.loop_from_position_ms.is_some() && s.loop_to_position_ms.is_some());
        if has_loop {
            self.loop_zoom = !self.loop_zoom;
            cx.notify();
        }
    }

    fn set_switch_mode(&mut self, mode: AbxSwitchMode, cx: &mut Context<Self>) {
        if !self.is_ready() {
            return;
        }
        if let Some(state) = &mut self.state {
            state.switch_mode = mode;
        }
        self.control(
            AbxControlParams {
                switch_mode: Some(mode),
                ..control_base(AbxAction::SetSwitchMode)
            },
            cx,
        );
        cx.notify();
    }

    fn toggle_switch_mode(&mut self, cx: &mut Context<Self>) {
        let next = match self.state.as_ref().map(|s| s.switch_mode) {
            Some(AbxSwitchMode::Seamless) => AbxSwitchMode::Gap,
            _ => AbxSwitchMode::Seamless,
        };
        self.set_switch_mode(next, cx);
    }

    fn toggle_restart_on_switch(&mut self, cx: &mut Context<Self>) {
        if !self.is_ready() {
            return;
        }
        let next = !self.state.as_ref().is_some_and(|s| s.restart_on_switch);
        if let Some(state) = &mut self.state {
            state.restart_on_switch = next;
        }
        self.control(
            AbxControlParams {
                restart_on_switch: Some(next),
                ..control_base(AbxAction::SetRestartOnSwitch)
            },
            cx,
        );
        cx.notify();
    }

    fn set_abxy_mode(&mut self, abxy: bool, cx: &mut Context<Self>) {
        self.abxy_mode = abxy;
        if !self.is_ready() {
            cx.notify();
            return;
        }
        if let Some(state) = &mut self.state {
            state.abxy_mode = abxy;
            if !abxy && state.active_slot == AbxSlot::Y {
                state.active_slot = AbxSlot::X;
            }
        }
        self.control(
            AbxControlParams {
                abxy_mode: Some(abxy),
                ..control_base(AbxAction::SetAbxy)
            },
            cx,
        );
        cx.notify();
    }

    fn set_reference_now(&mut self, ref_profile: Option<String>, cx: &mut Context<Self>) {
        self.picking_reference = false;
        if !self.is_ready() {
            cx.notify();
            return;
        }
        self.control(
            AbxControlParams {
                reference_profile: ref_profile,
                ..control_base(AbxAction::SetReference)
            },
            cx,
        );
        cx.notify();
    }

    fn set_volume(&mut self, vol: f64, cx: &mut Context<Self>) {
        if !self.is_ready() {
            return;
        }
        let vol = vol.clamp(0.0, 1.0);
        if let Some(state) = &mut self.state {
            state.volume = vol;
        }
        self.control(
            AbxControlParams {
                volume: Some(vol),
                ..control_base(AbxAction::SetVolume)
            },
            cx,
        );
        cx.notify();
    }

    fn vote(&mut self, choice: AbxChoice, cx: &mut Context<Self>) {
        if !self.can_vote_now() {
            return;
        }
        self.pending_discard = None;
        self.control(
            AbxControlParams {
                choice: Some(choice),
                ..control_base(AbxAction::Vote)
            },
            cx,
        );
    }

    fn set_preference(&mut self, choice: AbxChoice, cx: &mut Context<Self>) {
        if !self.is_lossy_ready() {
            return;
        }
        if let Some(state) = &mut self.state {
            state.preference = Some(choice);
        }
        self.control(
            AbxControlParams {
                choice: Some(choice),
                ..control_base(AbxAction::SetPreference)
            },
            cx,
        );
        cx.notify();
    }

    fn reveal(&mut self, cx: &mut Context<Self>) {
        if !self.is_lossy_ready() {
            return;
        }
        self.pending_discard = None;
        self.control(control_base(AbxAction::Reveal), cx);
    }

    fn reset_trials_now(
        &mut self,
        blind_mode: Option<AbxBlindMode>,
        trial_count: Option<u32>,
        reveal_each_trial: Option<bool>,
        cx: &mut Context<Self>,
    ) {
        if let Some(m) = blind_mode {
            self.blind_mode = m;
        }
        if let Some(c) = trial_count {
            self.trial_count = c;
        }
        if let Some(r) = reveal_each_trial {
            self.reveal_each_trial = r;
        }
        if !self.is_ready() {
            cx.notify();
            return;
        }
        self.control(
            AbxControlParams {
                blind_mode: Some(self.blind_mode),
                abxy_mode: Some(self.abxy_mode),
                trial_count: Some(self.trial_count),
                reveal_each_trial: Some(self.reveal_each_trial),
                ..control_base(AbxAction::ResetTrials)
            },
            cx,
        );
    }

    fn copy_report(&mut self, report: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(report));
        self.copied_report = true;
        self.copy_reset = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = this.update(cx, |abx, cx| {
                abx.copied_report = false;
                abx.copy_reset = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Handles keyboard shortcuts while the ABX studio modal is open.
    pub(crate) fn key(&mut self, keys: &Keystroke, cx: &mut Context<Self>) -> bool {
        let mods = keys.modifiers;
        if mods.platform || mods.control || mods.alt || mods.function {
            return false;
        }
        let key = keys.key.as_str();
        if key == "escape" && !mods.shift {
            if self.pending_discard.is_some() {
                self.pending_discard = None;
                cx.notify();
            } else if self.picking_reference {
                self.picking_reference = false;
                cx.notify();
            } else {
                self.request_close(cx);
            }
            return true;
        }
        if !self.is_ready() {
            return false;
        }
        if mods.shift {
            match key {
                "a" | "A" => {
                    self.vote(AbxChoice::A, cx);
                    return true;
                }
                "b" | "B" => {
                    self.vote(AbxChoice::B, cx);
                    return true;
                }
                _ => return false,
            }
        }
        match key {
            "space" => {
                self.toggle_play(cx);
                true
            }
            "a" | "1" => {
                self.switch_slot(AbxSlot::A, cx);
                true
            }
            "b" | "2" => {
                self.switch_slot(AbxSlot::B, cx);
                true
            }
            "x" | "3" => {
                self.switch_slot(AbxSlot::X, cx);
                true
            }
            "y" | "4" => {
                if self.abxy_mode {
                    self.switch_slot(AbxSlot::Y, cx);
                }
                true
            }
            "d" => {
                self.toggle_diff_monitor(cx);
                true
            }
            "+" | "=" => {
                if self
                    .state
                    .as_ref()
                    .is_some_and(|s| s.active_slot == AbxSlot::Diff)
                {
                    self.toggle_diff_boost(cx);
                    return true;
                }
                false
            }
            "h" => {
                self.jump_next_hotspot(cx);
                true
            }
            "r" => {
                self.toggle_restart_on_switch(cx);
                true
            }
            "z" => {
                self.toggle_loop_zoom(cx);
                true
            }
            "s" => {
                if self.state.as_ref().is_some_and(|s| s.spectrum.is_some()) {
                    self.show_spectrum = !self.show_spectrum;
                    cx.notify();
                }
                true
            }
            "[" => {
                self.set_loop_in(cx);
                true
            }
            "]" => {
                self.set_loop_out(cx);
                true
            }
            "\\" => {
                self.set_loop(None, None, cx);
                true
            }
            "g" => {
                self.toggle_switch_mode(cx);
                true
            }
            "left" => {
                self.nudge_seek(-(NUDGE_MS as i64), cx);
                true
            }
            "right" => {
                self.nudge_seek(NUDGE_MS as i64, cx);
                true
            }
            _ => false,
        }
    }

    fn want_cover(&mut self, art: Option<Id>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(art) = art else {
            self.covers.drain(Some(window), cx);
            self.covers.clear_protected();
            return;
        };
        let side_px = (52. * window.scale_factor()).ceil() as u32;
        self.covers.set_sizes(&[side_px]);
        if !self.covers.is_protected(art) {
            self.covers.cancel();
            self.covers.set_protected([art].into_iter().collect(), cx);
        }
        let Some(net) = self.link.read(cx).net() else {
            return;
        };
        self.covers
            .fetch(&net, art, side_px, cx, |abx| &mut abx.covers);
    }

    fn view_window(&self, state: &AbxState) -> (u64, u64) {
        let dur = state.duration_ms.max(1);
        if self.loop_zoom
            && let (Some(ls), Some(le)) = (state.loop_from_position_ms, state.loop_to_position_ms)
            && le > ls
        {
            let span = le - ls;
            let pad = (span / 6).max(300);
            let start = ls.saturating_sub(pad);
            let end = le.saturating_add(pad).min(dur);
            if end > start {
                return (start, end);
            }
        }
        (0, dur)
    }

    fn displayed_pos_ms(&self, state: &AbxState) -> u64 {
        match self.wave_drag {
            Some(WaveDrag::Scrub { ms, .. }) => ms.min(state.duration_ms),
            _ => state.position_ms.min(state.duration_ms),
        }
    }

    fn displayed_loop_ms(&self, state: &AbxState) -> Option<(u64, u64)> {
        match self.wave_drag {
            Some(WaveDrag::LoopStart { start, end }) | Some(WaveDrag::LoopEnd { start, end }) => {
                (end > start).then_some((start, end))
            }
            Some(WaveDrag::LoopCreate { anchor, current }) => {
                let (lo, hi) = if current >= anchor {
                    (anchor, current)
                } else {
                    (current, anchor)
                };
                (hi > lo).then_some((lo, hi))
            }
            _ => match (state.loop_from_position_ms, state.loop_to_position_ms) {
                (Some(s), Some(e)) if e > s => Some((s, e)),
                _ => None,
            },
        }
    }

    fn wave_ms_at(&self, x: Pixels) -> Option<u64> {
        let bounds = self.wave_bounds.get()?;
        let state = self.state.as_ref()?;
        let width = f32::from(bounds.size.width);
        if width <= 0. || state.duration_ms == 0 {
            return None;
        }
        let (v0, v1) = self.view_window(state);
        let frac = (f32::from(x - bounds.origin.x) / width).clamp(0., 1.);
        let span = v1.saturating_sub(v0) as f64;
        Some(v0.saturating_add((f64::from(frac) * span).round() as u64))
    }

    fn wave_x_of(&self, ms: u64) -> Option<f32> {
        let bounds = self.wave_bounds.get()?;
        let state = self.state.as_ref()?;
        let (v0, v1) = self.view_window(state);
        let span = v1.saturating_sub(v0).max(1) as f64;
        let frac = ((ms as f64 - v0 as f64) / span) as f32;
        Some(f32::from(bounds.origin.x) + frac * f32::from(bounds.size.width))
    }

    fn vol_at(&self, x: Pixels) -> Option<f64> {
        let bounds = self.vol_bounds.get()?;
        let width = f32::from(bounds.size.width);
        (width > 0.).then(|| f64::from((f32::from(x - bounds.origin.x) / width).clamp(0., 1.)))
    }

    fn render_header(&self, track: Option<&AbxTrackInfo>, cx: &mut Context<Self>) -> AnyElement {
        let art_id = track.and_then(|t| t.image_id.map(Id::from));
        let cover_img = art_id.and_then(|id| self.covers.get_any(id));
        let title_str = track.map_or("Blind ABX", |t| t.title.as_str());
        let soft = theme::soft(title_str);

        let cover = div()
            .size(px(52.))
            .flex_none()
            .rounded(px(8.))
            .overflow_hidden()
            .border_1()
            .border_color(theme::line())
            .bg(linear_gradient(
                180.,
                linear_color_stop(soft.0, 0.),
                linear_color_stop(soft.1, 1.),
            ))
            .children(cover_img.map(|image| img(image).size(px(52.)).object_fit(ObjectFit::Cover)));

        let subtitle = track.map(|t| match &t.album {
            Some(album) if !album.is_empty() => format!("{} · {album}", t.artist),
            _ => t.artist.clone(),
        });

        let spec_line = track.map(|t| {
            let mut parts = vec![t.master_codec.clone()];
            let khz = format_khz(t.master_sample_rate_hz);
            match t.master_bits {
                Some(bits) => parts.push(format!("{bits}-bit / {khz}")),
                None => parts.push(khz),
            }
            if let Some(kbps) = t.master_bitrate_kbps {
                parts.push(format!("{} kbps", thousands(u64::from(kbps))));
            }
            if t.master_size_bytes > 0 {
                parts.push(format_bytes(t.master_size_bytes));
            }
            let base = parts.join(" · ");
            if let Some(state) = &self.state {
                let ref_side = state
                    .reference_profile
                    .as_deref()
                    .and_then(|id| profile_label(state, id))
                    .unwrap_or(base);
                if let Some(dsp) = &state.dsp
                    && let Some(label) = active_profile_label(state)
                {
                    let ratio = if state.reference_profile.is_none()
                        && dsp.lossy_size_bytes > 0
                        && t.master_size_bytes > dsp.lossy_size_bytes
                    {
                        let factor = t.master_size_bytes as f64 / dsp.lossy_size_bytes as f64;
                        if factor >= 1.05 {
                            format!(" · {factor:.1}× smaller")
                        } else {
                            String::new()
                        }
                    } else {
                        String::new()
                    };
                    format!(
                        "{ref_side}  →  {label} ({} kbps · {}{ratio})",
                        dsp.lossy_bitrate_kbps,
                        format_bytes(dsp.lossy_size_bytes)
                    )
                } else if let Some(pending) = state
                    .pending_profile
                    .as_deref()
                    .and_then(|id| profile_label(state, id))
                {
                    format!("{ref_side}  →  Encoding {pending}…")
                } else {
                    ref_side
                }
            } else {
                base
            }
        });

        let badge_label = if self.abxy_mode {
            "Blind ABXY"
        } else {
            "Blind ABX"
        };

        div()
            .flex()
            .items_center()
            .gap(px(14.))
            .child(cover)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(px(8.))
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(16.5))
                                    .font_weight(FontWeight(650.))
                                    .text_color(theme::ink())
                                    .truncate()
                                    .child(title_str.to_owned()),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .px(px(7.))
                                    .py(px(1.5))
                                    .rounded_full()
                                    .bg(theme::fill())
                                    .text_size(px(11.))
                                    .font_weight(FontWeight(600.))
                                    .text_color(theme::dim())
                                    .child(badge_label),
                            ),
                    )
                    .when_some(subtitle, |col, sub| {
                        col.child(
                            div()
                                .text_size(px(13.))
                                .text_color(theme::dim())
                                .truncate()
                                .child(sub),
                        )
                    })
                    .when_some(spec_line, |col, line| {
                        col.child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme::faint())
                                .font_features(tabular())
                                .truncate()
                                .child(line),
                        )
                    }),
            )
            .child(if let Some(pending) = &self.pending_discard {
                let count = self.state.as_ref().map_or(0, |s| s.trials.len());
                let noun = if count == 1 { "trial" } else { "trials" };
                let confirm_label = match pending {
                    PendingDiscard::Close => "Close",
                    _ => "Discard",
                };
                let pending_clone = pending.clone();
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight(600.))
                            .font_features(tabular())
                            .text_color(theme::need_text())
                            .whitespace_nowrap()
                            .child(format!("Discard {count} {noun}?")),
                    )
                    .child(
                        Button::new("abx-keep", "Keep", Role::Secondary)
                            .compact()
                            .on_click(cx.listener(|abx, _, _, cx| {
                                abx.pending_discard = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("abx-confirm-discard", confirm_label, Role::Destructive)
                            .compact()
                            .on_click(cx.listener(move |abx, _, _, cx| {
                                abx.execute_discard_action(pending_clone.clone(), cx);
                            })),
                    )
            } else {
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .px(px(9.))
                            .py(px(4.))
                            .rounded_full()
                            .border_1()
                            .border_color(theme::line())
                            .text_size(px(11.5))
                            .text_color(theme::dim())
                            .whitespace_nowrap()
                            .child("No listens recorded"),
                    )
                    .child(
                        icon_button("abx-close", "close", "Close Blind ABX")
                            .size(30.)
                            .on_click(cx.listener(|abx, _, _, cx| abx.request_close(cx))),
                    )
            })
            .into_any_element()
    }

    fn render_ladder(&self, profiles: &[AbxProfileInfo], cx: &mut Context<Self>) -> AnyElement {
        let state = self.state.as_ref();
        let active_id = state
            .and_then(|s| s.profile.as_deref())
            .or(self.selected_profile.as_deref());
        let pending_id = state.and_then(|s| s.pending_profile.as_deref());
        let ref_id = state.and_then(|s| s.reference_profile.as_deref());
        let pending_ref_id = state.and_then(|s| s.pending_reference_profile.as_deref());
        let cached_ids: &[String] = state.map_or(&[], |s| s.cached_profiles.as_slice());
        let results: &[AbxRungSummary] = state.map_or(&[], |s| s.session_results.as_slice());
        let picking_ref = self.picking_reference;

        let opus: Vec<&AbxProfileInfo> = profiles.iter().filter(|p| p.codec == "opus").collect();
        let aac: Vec<&AbxProfileInfo> = profiles.iter().filter(|p| p.codec == "aac").collect();
        let mp3: Vec<&AbxProfileInfo> = profiles.iter().filter(|p| p.codec == "mp3").collect();
        let has_aac = aac.iter().any(|p| p.available);

        let render_group = |codec_label: &'static str, rungs: Vec<&AbxProfileInfo>| {
            let pills = rungs.into_iter().map(|p| {
                let id_str = p.profile.clone();
                let short = short_rung_label(p);
                let active = active_id == Some(p.profile.as_str());
                let pending = pending_id == Some(p.profile.as_str());
                let is_ref = ref_id == Some(p.profile.as_str());
                let pending_ref = pending_ref_id == Some(p.profile.as_str());
                let cached =
                    !active && !pending && !is_ref && cached_ids.iter().any(|c| c == &p.profile);
                let avail = p.available;
                // Find revealed outcome for this rung under the current reference.
                let outcome = results
                    .iter()
                    .find(|r| r.profile == p.profile && r.reference_profile.as_deref() == ref_id);
                let pill_id: SharedString = format!("abx-rung-{}", p.profile).into();
                let clickable = avail && !(picking_ref && active);
                div()
                    .id(pill_id)
                    .h(px(25.))
                    .px(px(7.5))
                    .rounded(px(6.5))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(3.5))
                    .text_size(px(12.))
                    .font_features(tabular())
                    .whitespace_nowrap()
                    .role(A11yRole::Button)
                    .aria_label(p.label.clone())
                    .when(active, |el| {
                        el.bg(theme::acc())
                            .text_color(theme::on_accent())
                            .font_weight(FontWeight(650.))
                    })
                    .when(!active && is_ref, |el| {
                        el.bg(theme::ok_tint())
                            .border_1()
                            .border_color(theme::ok())
                            .text_color(theme::ok_text())
                            .font_weight(FontWeight(650.))
                    })
                    .when(!active && !is_ref && (pending || pending_ref), |el| {
                        el.bg(theme::lit())
                            .border_1()
                            .border_color(theme::acc())
                            .text_color(theme::lit_words())
                            .font_weight(FontWeight(600.))
                    })
                    .when(
                        !active && !is_ref && !pending && !pending_ref && clickable,
                        |el| {
                            el.bg(theme::fill())
                                .when(picking_ref, |el| el.border_1().border_color(theme::ok()))
                                .text_color(theme::ink())
                                .font_weight(FontWeight(500.))
                                .keyboard_focus(theme::focus_ring())
                                .hover(theme::hovered_on_fill)
                                .active(theme::pressed)
                        },
                    )
                    .when(clickable && !active, |el| {
                        el.on_click(cx.listener(move |abx, _, _, cx| {
                            if abx.picking_reference {
                                abx.guard_or_run(
                                    PendingDiscard::Reference(Some(id_str.clone())),
                                    cx,
                                );
                            } else {
                                abx.guard_or_run(PendingDiscard::Profile(id_str.clone()), cx);
                            }
                        }))
                    })
                    .when(!avail, |el| {
                        el.bg(theme::fill())
                            .text_color(theme::faint())
                            .opacity(theme::DISABLED)
                    })
                    .when(pending || pending_ref, |el| {
                        el.child(Mark::here(Status::Working).draw_in(10., theme::working()))
                    })
                    .child(short)
                    .when(is_ref, |el| el.child(div().text_size(px(9.5)).child("REF")))
                    .when_some(outcome, |el, res| {
                        let audible = res.p_value < 0.05;
                        let (mark, col) = if audible {
                            (
                                "✓",
                                if active {
                                    theme::on_accent()
                                } else {
                                    theme::ok_text()
                                },
                            )
                        } else {
                            (
                                "≈",
                                if active {
                                    theme::on_accent()
                                } else {
                                    theme::dim()
                                },
                            )
                        };
                        el.child(
                            div()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(col)
                                .child(mark),
                        )
                    })
                    .when(cached && outcome.is_none(), |el| {
                        el.child(div().size(px(3.5)).rounded_full().bg(theme::faint()))
                    })
            });

            div()
                .flex()
                .items_center()
                .gap(px(4.))
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_weight(FontWeight(650.))
                        .text_color(theme::faint())
                        .mr(px(2.))
                        .child(codec_label),
                )
                .children(pills)
        };

        let master_codec = state
            .and_then(|s| s.track.as_ref())
            .map_or("Lossless", |t| t.master_codec.as_str());
        let ref_label = ref_id
            .and_then(|id| state.and_then(|s| profile_label(s, id)))
            .unwrap_or_else(|| format!("Lossless ({master_codec})"));

        let shootout_row = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .pt(px(6.))
            .border_t_1()
            .border_color(theme::line())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(11.5))
                    .child(div().text_color(theme::faint()).child("Reference A:"))
                    .child(
                        div()
                            .font_weight(FontWeight(600.))
                            .text_color(if ref_id.is_some() {
                                theme::ok_text()
                            } else {
                                theme::ink()
                            })
                            .child(ref_label),
                    )
                    .when(picking_ref, |row| {
                        row.child(
                            div()
                                .text_color(theme::ok_text())
                                .child("· Click any rung above to pit codec vs. codec"),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .when(ref_id.is_some(), |row| {
                        row.child(
                            Button::new("abx-ref-lossless", "Back to Lossless", Role::Quiet)
                                .compact()
                                .on_click(cx.listener(|abx, _, _, cx| {
                                    abx.guard_or_run(PendingDiscard::Reference(None), cx);
                                })),
                        )
                    })
                    .child(
                        Button::new(
                            "abx-pick-ref",
                            if picking_ref {
                                "Cancel"
                            } else {
                                "Codec shootout…"
                            },
                            Role::Quiet,
                        )
                        .compact()
                        .on_click(cx.listener(|abx, _, _, cx| {
                            abx.picking_reference = !abx.picking_reference;
                            cx.notify();
                        })),
                    ),
            );

        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .px(px(12.))
            .py(px(8.))
            .rounded(px(10.))
            .bg(theme::surf())
            .border_1()
            .border_color(if picking_ref {
                theme::ok()
            } else {
                theme::line()
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(10.))
                    .child(render_group("OPUS", opus))
                    .when(has_aac, |row| {
                        row.child(div().w(px(1.)).h(px(16.)).bg(theme::line()))
                            .child(render_group("AAC", aac))
                    })
                    .child(div().w(px(1.)).h(px(16.)).bg(theme::line()))
                    .child(render_group("MP3", mp3)),
            )
            .child(shootout_row)
            .into_any_element()
    }

    fn render_waveform_deck(&self, state: &AbxState, cx: &mut Context<Self>) -> AnyElement {
        let waveform = state.waveform.clone();
        let heatmap = state.diff_heatmap.clone();
        let hotspots = state.hotspots_ms.clone();
        let duration = state.duration_ms.max(1);
        let (view_start, view_end) = self.view_window(state);
        let view_span = view_end.saturating_sub(view_start).max(1) as f64;
        let pos_ms = self.displayed_pos_ms(state);
        let progress = ((pos_ms as f64 - view_start as f64) / view_span).clamp(0., 1.) as f32;
        let loop_ms = self.displayed_loop_ms(state);
        let loop_frac = loop_ms.map(|(s, e)| {
            (
                ((s as f64 - view_start as f64) / view_span).clamp(0., 1.) as f32,
                ((e as f64 - view_start as f64) / view_span).clamp(0., 1.) as f32,
            )
        });
        let bounds_slot = Rc::clone(&self.wave_bounds);

        let wave_canvas = canvas(
            move |bounds, _, _| {
                bounds_slot.set(Some(bounds));
                bounds
            },
            move |bounds, _, window, _| {
                let w = f32::from(bounds.size.width);
                let h = f32::from(bounds.size.height);
                if w <= 2. || h <= 2. {
                    return;
                }
                let acc = theme::acc();
                let played_color = Rgba { a: 0.90, ..acc };
                let unplayed_color = theme::fill2();
                let loop_fill = Rgba { a: 0.14, ..acc };
                let loop_edge = Rgba { a: 0.92, ..acc };
                let heat_base = theme::need();
                let heat_peak = theme::fail();

                // Shaded loop region behind the bars + grabbable handle caps.
                if let Some((ls, le)) = loop_frac {
                    let x0 = w * ls;
                    let x1 = w * le;
                    window.paint_quad(gpui::fill(
                        Bounds::new(
                            point(bounds.origin.x + px(x0), bounds.origin.y),
                            size(px((x1 - x0).max(2.)), bounds.size.height),
                        ),
                        loop_fill,
                    ));
                    for edge_x in [x0, x1] {
                        window.paint_quad(gpui::fill(
                            Bounds::new(
                                point(bounds.origin.x + px(edge_x - 1.), bounds.origin.y),
                                size(px(2.), bounds.size.height),
                            ),
                            loop_edge,
                        ));
                        // Handle grab tab at top of loop edge.
                        window.paint_quad(
                            gpui::fill(
                                Bounds::new(
                                    point(bounds.origin.x + px(edge_x - 3.5), bounds.origin.y),
                                    size(px(7.), px(6.)),
                                ),
                                loop_edge,
                            )
                            .corner_radii(gpui::Corners::all(px(1.5))),
                        );
                    }
                }

                // Draw amplitude bars mapped over the active view window (supports loop zoom).
                let total_bins = waveform.len().max(1);
                let draw_bars = 200_usize;
                let step = w / draw_bars as f32;
                let bar_w = (step * 0.68).clamp(1.2, 4.0);
                let heat_h = 5.0_f32;
                let wave_area_h = (h - heat_h - 4.).max(8.);
                let mid_y = f32::from(bounds.origin.y) + wave_area_h / 2. + 1.;
                let max_bar_h = (wave_area_h - 4.).max(4.);
                let play_x = w * progress;

                for i in 0..draw_bars {
                    let bar_frac = (i as f64 + 0.5) / draw_bars as f64;
                    let ms = view_start as f64 + bar_frac * view_span;
                    let src_idx = ((ms / duration as f64) * total_bins as f64)
                        .floor()
                        .clamp(0., (total_bins - 1) as f64)
                        as usize;
                    let amp = waveform.get(src_idx).copied().unwrap_or(0);
                    let heat = heatmap.get(src_idx).copied().unwrap_or(0);

                    let cx_pos = (i as f32 + 0.5) * step;
                    // Amplitude bins are normalized 0..=100.
                    let norm = (f32::from(amp) / 100.).clamp(0., 1.);
                    let bar_h = (norm.powf(0.85) * max_bar_h).max(2.5);
                    let in_loop = loop_frac.is_some_and(|(ls, le)| {
                        let f = (i as f32 + 0.5) / draw_bars as f32;
                        f >= ls && f <= le
                    });
                    let color = if cx_pos <= play_x {
                        played_color
                    } else if in_loop {
                        Rgba { a: 0.45, ..acc }
                    } else {
                        unplayed_color
                    };
                    window.paint_quad(
                        gpui::fill(
                            Bounds::new(
                                point(
                                    bounds.origin.x + px(cx_pos - bar_w / 2.),
                                    px(mid_y - bar_h / 2.),
                                ),
                                size(px(bar_w), px(bar_h)),
                            ),
                            color,
                        )
                        .corner_radii(gpui::Corners::all(px(1.))),
                    );

                    // Symmetric codec-error heatmap strip along the bottom edge.
                    if heat >= 18 {
                        let h_norm = ((f32::from(heat) - 15.) / 85.).clamp(0., 1.);
                        let base = if h_norm > 0.72 { heat_peak } else { heat_base };
                        let heat_col = Rgba {
                            a: 0.22 + h_norm * 0.72,
                            ..base
                        };
                        let strip_h = 2.0 + h_norm * (heat_h - 1.5);
                        window.paint_quad(gpui::fill(
                            Bounds::new(
                                point(
                                    bounds.origin.x + px(cx_pos - step * 0.5),
                                    bounds.origin.y + px(h - strip_h),
                                ),
                                size(px(step.max(1.5)), px(strip_h)),
                            ),
                            heat_col,
                        ));
                    }
                }

                // Crisp peak hotspot ticks along the bottom edge.
                for &hm in &hotspots {
                    if hm >= view_start && hm <= view_end {
                        let hx =
                            (((hm - view_start) as f64 / view_span) as f32 * w).clamp(2., w - 2.);
                        window.paint_quad(
                            gpui::fill(
                                Bounds::new(
                                    point(
                                        bounds.origin.x + px(hx - 2.),
                                        bounds.origin.y + px(h - 6.),
                                    ),
                                    size(px(4.), px(6.)),
                                ),
                                heat_peak,
                            )
                            .corner_radii(gpui::Corners::all(px(1.))),
                        );
                    }
                }

                // Crisp 2pt playhead needle.
                window.paint_quad(
                    gpui::fill(
                        Bounds::new(
                            point(bounds.origin.x + px(play_x - 1.), bounds.origin.y),
                            size(px(2.), bounds.size.height),
                        ),
                        theme::ink(),
                    )
                    .corner_radii(gpui::Corners::all(px(1.))),
                );
            },
        )
        .size_full();

        let waveform_interactive = div()
            .id("abx-waveform")
            .h(px(64.))
            .w_full()
            .rounded(px(8.))
            .overflow_hidden()
            .bg(theme::bg())
            .border_1()
            .border_color(theme::line())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|abx, event: &MouseDownEvent, _, cx| {
                    let Some(ms) = abx.wave_ms_at(event.position.x) else {
                        return;
                    };
                    if event.modifiers.shift {
                        abx.wave_drag = Some(WaveDrag::LoopCreate {
                            anchor: ms,
                            current: ms,
                        });
                        cx.notify();
                        return;
                    }
                    // Check if grabbing an existing loop start/end edge handle.
                    if let Some(st) = &abx.state
                        && let (Some(ls), Some(le)) =
                            (st.loop_from_position_ms, st.loop_to_position_ms)
                        && le > ls
                    {
                        let click_x = f32::from(event.position.x);
                        let near_start = abx
                            .wave_x_of(ls)
                            .is_some_and(|lx| (click_x - lx).abs() <= LOOP_HANDLE_HIT_PX);
                        let near_end = abx
                            .wave_x_of(le)
                            .is_some_and(|lx| (click_x - lx).abs() <= LOOP_HANDLE_HIT_PX);
                        if near_start {
                            abx.wave_drag = Some(WaveDrag::LoopStart { start: ls, end: le });
                            cx.notify();
                            return;
                        }
                        if near_end {
                            abx.wave_drag = Some(WaveDrag::LoopEnd { start: ls, end: le });
                            cx.notify();
                            return;
                        }
                    }
                    abx.wave_drag = Some(WaveDrag::Scrub {
                        anchor_x: f32::from(event.position.x),
                        ms,
                        dragged: false,
                    });
                    abx.last_drag_seek = Some(Instant::now());
                    abx.seek_to(ms, cx);
                }),
            )
            .on_mouse_move(cx.listener(|abx, event: &MouseMoveEvent, _, cx| {
                let Some(drag) = abx.wave_drag else {
                    return;
                };
                if !event.dragging() {
                    abx.wave_drag = None;
                    cx.notify();
                    return;
                }
                let Some(ms) = abx.wave_ms_at(event.position.x) else {
                    return;
                };
                match drag {
                    WaveDrag::Scrub {
                        anchor_x,
                        ms: prev,
                        dragged,
                    } => {
                        let dragged = dragged
                            || (f32::from(event.position.x) - anchor_x).abs()
                                >= SCRUB_DRAG_DEADZONE_PX;
                        if !dragged {
                            return;
                        }
                        if ms == prev {
                            return;
                        }
                        abx.wave_drag = Some(WaveDrag::Scrub {
                            anchor_x,
                            ms,
                            dragged: true,
                        });
                        let far_enough = abx
                            .last_seek_sent_ms
                            .is_none_or(|sent| sent.abs_diff(ms) >= 120);
                        let should_send = far_enough
                            && abx
                                .last_drag_seek
                                .is_none_or(|t| t.elapsed() >= SEEK_DRAG_INTERVAL);
                        if should_send {
                            abx.last_drag_seek = Some(Instant::now());
                            abx.seek_to(ms, cx);
                        } else {
                            cx.notify();
                        }
                    }
                    WaveDrag::LoopStart { end, .. } => {
                        let start = ms.min(end.saturating_sub(MIN_LOOP_SPAN_MS));
                        abx.wave_drag = Some(WaveDrag::LoopStart { start, end });
                        cx.notify();
                    }
                    WaveDrag::LoopEnd { start, .. } => {
                        let end = ms.max(start.saturating_add(MIN_LOOP_SPAN_MS));
                        abx.wave_drag = Some(WaveDrag::LoopEnd { start, end });
                        cx.notify();
                    }
                    WaveDrag::LoopCreate { anchor, .. } => {
                        abx.wave_drag = Some(WaveDrag::LoopCreate {
                            anchor,
                            current: ms,
                        });
                        cx.notify();
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|abx, event: &MouseUpEvent, _, cx| {
                    let Some(drag) = abx.wave_drag.take() else {
                        return;
                    };
                    let ms = abx.wave_ms_at(event.position.x);
                    match drag {
                        WaveDrag::Scrub {
                            ms: last, dragged, ..
                        } => {
                            // Single click (even with tiny pointer jitter) already sent
                            // its one seek on mouse_down; only commit on mouse_up after
                            // an intentional drag.
                            if dragged {
                                let target = ms.unwrap_or(last);
                                if abx.last_seek_sent_ms != Some(target) {
                                    abx.seek_to(target, cx);
                                }
                            }
                        }
                        WaveDrag::LoopStart { start, end } => {
                            let s = ms
                                .unwrap_or(start)
                                .min(end.saturating_sub(MIN_LOOP_SPAN_MS));
                            if end > s + MIN_LOOP_SPAN_MS {
                                abx.set_loop(Some(s), Some(end), cx);
                            }
                        }
                        WaveDrag::LoopEnd { start, end } => {
                            let e = ms
                                .unwrap_or(end)
                                .max(start.saturating_add(MIN_LOOP_SPAN_MS));
                            if e > start + MIN_LOOP_SPAN_MS {
                                abx.set_loop(Some(start), Some(e), cx);
                            }
                        }
                        WaveDrag::LoopCreate { anchor, current } => {
                            let cur = ms.unwrap_or(current);
                            let (lo, hi) = if cur >= anchor {
                                (anchor, cur)
                            } else {
                                (cur, anchor)
                            };
                            if hi >= lo + MIN_LOOP_SPAN_MS {
                                abx.set_loop(Some(lo), Some(hi), cx);
                            } else {
                                cx.notify();
                            }
                        }
                    }
                }),
            )
            .child(wave_canvas);

        let play_icon = if state.playing { "pause" } else { "play" };
        let play_label = if state.playing { "Pause" } else { "Play" };
        let play_blocked = !state.lossy_ready && state.blind_mode == AbxBlindMode::DoubleBlind;
        let play_btn = div()
            .id("abx-play")
            .size(px(32.))
            .flex_none()
            .rounded_full()
            .bg(if play_blocked {
                theme::fill2()
            } else {
                theme::acc()
            })
            .flex()
            .items_center()
            .justify_center()
            .role(A11yRole::Button)
            .aria_label(play_label)
            .when(!play_blocked, |el| {
                el.keyboard_focus(theme::on_accent())
                    .hover(|s| s.bg(theme::primary_hover()))
                    .active(theme::pressed)
                    .on_click(cx.listener(|abx, _, _, cx| abx.toggle_play(cx)))
            })
            .child(icon(
                play_icon,
                14.,
                if play_blocked {
                    theme::faint()
                } else {
                    theme::on_accent()
                },
            ));

        let has_loop = loop_ms.is_some();
        let loop_readout = loop_ms.map(|(s, e)| format!("Loop {}–{}", clock(s), clock(e)));

        let chip = |id: &'static str, label: &'static str, tip: &'static str, active: bool| {
            div()
                .id(id)
                .h(px(25.))
                .px(px(8.5))
                .rounded(px(6.5))
                .flex()
                .items_center()
                .text_size(px(11.5))
                .font_weight(FontWeight(600.))
                .whitespace_nowrap()
                .role(A11yRole::Button)
                .aria_label(tip)
                .keyboard_focus(theme::focus_ring())
                .when(active, |el| {
                    el.bg(theme::lit())
                        .border_1()
                        .border_color(theme::acc())
                        .text_color(theme::lit_words())
                })
                .when(!active, |el| {
                    el.bg(theme::fill())
                        .text_color(theme::ink())
                        .hover(theme::hovered_on_fill)
                })
                .active(theme::pressed)
                .child(label)
        };

        let switch_choices = [
            ("Seamless", state.switch_mode == AbxSwitchMode::Seamless),
            ("Switch gap", state.switch_mode == AbxSwitchMode::Gap),
        ];
        let switch_picker = segmented("abx-switch-mode", &switch_choices, cx, |abx, idx, cx| {
            let mode = if idx == 0 {
                AbxSwitchMode::Seamless
            } else {
                AbxSwitchMode::Gap
            };
            abx.set_switch_mode(mode, cx);
        });

        let vol = state.volume.clamp(0.0, 1.0) as f32;
        let vol_icon = if vol < 0.01 {
            "volume0"
        } else if vol < 0.45 {
            "volume1"
        } else {
            "volume2"
        };
        let vol_slot = Rc::clone(&self.vol_bounds);
        let vol_track = div()
            .id("abx-vol-track")
            .w(px(62.))
            .h(px(22.))
            .flex()
            .items_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|abx, event: &MouseDownEvent, _, cx| {
                    abx.vol_dragging = true;
                    if let Some(v) = abx.vol_at(event.position.x) {
                        abx.set_volume(v, cx);
                    }
                }),
            )
            .on_mouse_move(cx.listener(|abx, event: &MouseMoveEvent, _, cx| {
                if !abx.vol_dragging {
                    return;
                }
                if !event.dragging() {
                    abx.vol_dragging = false;
                    return;
                }
                if let Some(v) = abx.vol_at(event.position.x) {
                    abx.set_volume(v, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|abx, _, _, _| {
                    abx.vol_dragging = false;
                }),
            )
            .child(
                canvas(
                    move |bounds, _, _| {
                        vol_slot.set(Some(bounds));
                        bounds
                    },
                    move |bounds, _, window, _| {
                        let w = f32::from(bounds.size.width);
                        let cy = f32::from(bounds.origin.y) + f32::from(bounds.size.height) / 2.;
                        let track_h = 4.;
                        window.paint_quad(
                            gpui::fill(
                                Bounds::new(
                                    point(bounds.origin.x, px(cy - track_h / 2.)),
                                    size(px(w), px(track_h)),
                                ),
                                theme::fill2(),
                            )
                            .corner_radii(gpui::Corners::all(px(2.))),
                        );
                        let fill_w = (w * vol).max(0.);
                        if fill_w > 0. {
                            window.paint_quad(
                                gpui::fill(
                                    Bounds::new(
                                        point(bounds.origin.x, px(cy - track_h / 2.)),
                                        size(px(fill_w), px(track_h)),
                                    ),
                                    theme::acc(),
                                )
                                .corner_radii(gpui::Corners::all(px(2.))),
                            );
                        }
                        let knob = 10.;
                        let kx = (w * vol).clamp(knob / 2., (w - knob / 2.).max(knob / 2.));
                        window.paint_quad(
                            gpui::fill(
                                Bounds::new(
                                    point(bounds.origin.x + px(kx - knob / 2.), px(cy - knob / 2.)),
                                    size(px(knob), px(knob)),
                                ),
                                theme::ink(),
                            )
                            .corner_radii(gpui::Corners::all(px(knob / 2.))),
                        );
                    },
                )
                .size_full(),
            );

        let has_hotspots = !state.hotspots_ms.is_empty();
        let hotspot_label = if state.hotspots_ms.len() > 1 {
            let idx = (self.hotspot_cursor % state.hotspots_ms.len()) + 1;
            format!("Hardest {idx}/{} H", state.hotspots_ms.len())
        } else {
            "Hardest spot H".to_owned()
        };

        div()
            .flex()
            .flex_col()
            .gap(px(9.))
            .p(px(12.))
            .rounded(px(12.))
            .bg(theme::surf())
            .border_1()
            .border_color(theme::line())
            .child(waveform_interactive)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .child(play_btn)
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_features(tabular())
                                    .text_color(theme::ink())
                                    .whitespace_nowrap()
                                    .child(format!(
                                        "{} / {}",
                                        clock(pos_ms),
                                        clock(state.duration_ms)
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .child(
                                        chip("abx-loop-in", "In [", "Set loop start", false)
                                            .on_click(
                                                cx.listener(|abx, _, _, cx| abx.set_loop_in(cx)),
                                            ),
                                    )
                                    .child(
                                        chip("abx-loop-out", "Out ]", "Set loop end", false)
                                            .on_click(
                                                cx.listener(|abx, _, _, cx| abx.set_loop_out(cx)),
                                            ),
                                    )
                                    .when(has_loop, |row| {
                                        row.child(
                                            chip(
                                                "abx-loop-zoom",
                                                "Zoom Z",
                                                "Zoom into loop",
                                                self.loop_zoom,
                                            )
                                            .on_click(
                                                cx.listener(|abx, _, _, cx| {
                                                    abx.toggle_loop_zoom(cx);
                                                }),
                                            ),
                                        )
                                        .child(
                                            chip("abx-loop-clear", "Clear", "Clear loop", false)
                                                .on_click(cx.listener(|abx, _, _, cx| {
                                                    abx.set_loop(None, None, cx);
                                                })),
                                        )
                                    })
                                    .when(has_hotspots, |row| {
                                        row.child(
                                            div()
                                                .id("abx-hotspot")
                                                .h(px(25.))
                                                .px(px(8.5))
                                                .rounded(px(6.5))
                                                .bg(theme::need_tint())
                                                .flex()
                                                .items_center()
                                                .text_size(px(11.5))
                                                .font_weight(FontWeight(600.))
                                                .font_features(tabular())
                                                .text_color(theme::need_text())
                                                .whitespace_nowrap()
                                                .role(A11yRole::Button)
                                                .aria_label("Loop hardest codec divergence spot")
                                                .keyboard_focus(theme::focus_ring())
                                                .hover(theme::hovered_on_fill)
                                                .active(theme::pressed)
                                                .on_click(cx.listener(|abx, _, _, cx| {
                                                    abx.jump_next_hotspot(cx);
                                                }))
                                                .child(hotspot_label),
                                        )
                                    }),
                            )
                            .when_some(loop_readout, |row, text| {
                                row.child(
                                    div()
                                        .text_size(px(11.5))
                                        .font_features(tabular())
                                        .text_color(theme::acc())
                                        .whitespace_nowrap()
                                        .child(text),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(switch_picker)
                            .child(
                                chip(
                                    "abx-restart-switch",
                                    "Restart R",
                                    "Restart loop on every A/B/X/Y switch",
                                    state.restart_on_switch,
                                )
                                .on_click(cx.listener(
                                    |abx, _, _, cx| {
                                        abx.toggle_restart_on_switch(cx);
                                    },
                                )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(5.))
                                    .child(icon(vol_icon, 14., theme::dim()))
                                    .child(vol_track),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_switch_pads(&self, state: &AbxState, cx: &mut Context<Self>) -> AnyElement {
        let preset_name = active_profile_label(state)
            .or_else(|| {
                state
                    .pending_profile
                    .as_deref()
                    .and_then(|id| profile_label(state, id))
            })
            .unwrap_or_else(|| "Lossy".to_owned());
        let master_codec = state
            .track
            .as_ref()
            .map_or("Lossless", |t| t.master_codec.as_str());
        let (ref_title, ref_sub) = match state
            .reference_profile
            .as_deref()
            .and_then(|id| profile_label(state, id))
        {
            Some(label) => (label, "Reference".to_owned()),
            None => ("Lossless".to_owned(), master_codec.to_owned()),
        };

        let (a_title, a_sub, b_title, b_sub) = match (state.blind_mode, &state.reveal) {
            (AbxBlindMode::Classic, _) => (
                ref_title,
                ref_sub,
                preset_name.clone(),
                if state.lossy_ready {
                    "Target".to_owned()
                } else {
                    "Encoding…".to_owned()
                },
            ),
            (AbxBlindMode::DoubleBlind, None) => (
                "Sample A".to_owned(),
                if state.lossy_ready {
                    "Hidden until reveal".to_owned()
                } else {
                    "Encoding…".to_owned()
                },
                "Sample B".to_owned(),
                if state.lossy_ready {
                    "Hidden until reveal".to_owned()
                } else {
                    "Encoding…".to_owned()
                },
            ),
            (AbxBlindMode::DoubleBlind, Some(rev)) => {
                if rev.a_is_lossless {
                    (ref_title, ref_sub, preset_name.clone(), "Target".to_owned())
                } else {
                    (preset_name.clone(), "Target".to_owned(), ref_title, ref_sub)
                }
            }
        };

        let x_sub = if !state.lossy_ready {
            "Preparing…".to_owned()
        } else if state.reveal.is_some() {
            "Session revealed".to_owned()
        } else {
            "Matches A or B".to_owned()
        };

        let mut pads = vec![
            (
                AbxSlot::A,
                "A",
                "1 / A",
                a_title,
                a_sub,
                state.trial_heard_a,
                true,
            ),
            (
                AbxSlot::B,
                "B",
                "2 / B",
                b_title,
                b_sub,
                state.trial_heard_b,
                state.lossy_ready,
            ),
            (
                AbxSlot::X,
                "X",
                "3 / X",
                "Mystery".to_owned(),
                x_sub,
                state.trial_heard_x,
                state.lossy_ready,
            ),
        ];
        if state.abxy_mode {
            pads.push((
                AbxSlot::Y,
                "Y",
                "4 / Y",
                "Inverse".to_owned(),
                if state.lossy_ready {
                    "Opposite of X".to_owned()
                } else {
                    "Preparing…".to_owned()
                },
                state.trial_heard_y,
                state.lossy_ready,
            ));
        }

        let show_heard = state.lossy_ready && state.reveal.is_none();

        let pad_row = div().flex().gap(px(10.)).children(pads.into_iter().map(
            |(slot, letter, shortcut, title, sub, heard, enabled)| {
                let active = state.active_slot == slot;
                let pad_id: SharedString = format!("abx-pad-{letter}").into();
                div()
                    .id(pad_id)
                    .flex_1()
                    .min_w_0()
                    .h(px(80.))
                    .px(px(14.))
                    .py(px(11.))
                    .rounded(px(12.))
                    .flex()
                    .flex_col()
                    .justify_between()
                    .role(A11yRole::Button)
                    .aria_label(format!("Listen to {letter}: {title}"))
                    .when(active, |el| {
                        el.bg(theme::lit()).border_2().border_color(theme::acc())
                    })
                    .when(!active && enabled, |el| {
                        el.bg(theme::surf())
                            .border_1()
                            .border_color(theme::line())
                            .keyboard_focus(theme::focus_ring())
                            .hover(theme::hovered_on_fill)
                            .active(theme::pressed)
                    })
                    .when(!enabled, |el| {
                        el.bg(theme::surf())
                            .border_1()
                            .border_color(theme::line())
                            .opacity(0.6)
                    })
                    .when(enabled, |el| {
                        el.on_click(cx.listener(move |abx, _, _, cx| abx.switch_slot(slot, cx)))
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(7.))
                                    .child(
                                        div()
                                            .text_size(px(23.))
                                            .line_height(px(25.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(if active {
                                                theme::lit_words()
                                            } else {
                                                theme::ink()
                                            })
                                            .child(letter),
                                    )
                                    .when(active && state.playing, |row| {
                                        row.child(
                                            div().size(px(7.)).rounded_full().bg(theme::acc()),
                                        )
                                    })
                                    .when(!enabled, |row| {
                                        row.child(
                                            Mark::here(Status::Working)
                                                .draw_in(11., theme::working()),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(5.))
                                    .when(show_heard && heard, |row| {
                                        row.child(
                                            div()
                                                .text_size(px(11.))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(theme::ok_text())
                                                .child("✓"),
                                        )
                                    })
                                    .child(
                                        div()
                                            .px(px(6.))
                                            .py(px(1.5))
                                            .rounded(px(5.))
                                            .bg(theme::fill())
                                            .text_size(px(10.5))
                                            .font_features(tabular())
                                            .text_color(theme::dim())
                                            .child(shortcut),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .justify_between()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight(600.))
                                    .text_color(theme::ink())
                                    .truncate()
                                    .child(title),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme::dim())
                                    .truncate()
                                    .child(sub),
                            ),
                    )
            },
        ));

        // Compact ear-training & forensic analysis strip directly below the pads.
        let diff_active = state.active_slot == AbxSlot::Diff;
        let diff_ok = self.diff_allowed();
        let has_spec = state.spectrum.is_some();
        let residual_text = state
            .dsp
            .as_ref()
            .map(|d| format!("Residual {:.1} dB", d.residual_rms_db));

        let tools_strip = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .id("abx-diff-pad")
                            .h(px(26.))
                            .px(px(10.))
                            .rounded(px(7.))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(12.))
                            .font_weight(FontWeight(600.))
                            .role(A11yRole::Button)
                            .aria_label("Listen to codec residual A minus B")
                            .when(diff_active, |el| {
                                el.bg(theme::need_tint())
                                    .border_1()
                                    .border_color(theme::need())
                                    .text_color(theme::need_text())
                            })
                            .when(!diff_active && diff_ok, |el| {
                                el.bg(theme::fill())
                                    .text_color(theme::ink())
                                    .keyboard_focus(theme::focus_ring())
                                    .hover(theme::hovered_on_fill)
                                    .active(theme::pressed)
                            })
                            .when(!diff_ok, |el| {
                                el.bg(theme::fill())
                                    .text_color(theme::faint())
                                    .opacity(theme::DISABLED)
                            })
                            .when(diff_ok, |el| {
                                el.on_click(cx.listener(|abx, _, _, cx| {
                                    abx.toggle_diff_monitor(cx);
                                }))
                            })
                            .child(if diff_ok {
                                "Hear Δ (A − B)  D"
                            } else if !state.lossy_ready {
                                "Hear Δ (preparing…)"
                            } else {
                                "Δ locked during trials"
                            }),
                    )
                    .when(diff_active, |row| {
                        row.child(
                            div()
                                .id("abx-diff-boost")
                                .h(px(26.))
                                .px(px(9.))
                                .rounded(px(7.))
                                .flex()
                                .items_center()
                                .text_size(px(11.5))
                                .font_weight(FontWeight(650.))
                                .font_features(tabular())
                                .role(A11yRole::Button)
                                .aria_label("Boost residual by 12 dB")
                                .keyboard_focus(theme::focus_ring())
                                .when(state.diff_boost, |el| {
                                    el.bg(theme::need()).text_color(theme::bg())
                                })
                                .when(!state.diff_boost, |el| {
                                    el.bg(theme::fill())
                                        .text_color(theme::ink())
                                        .hover(theme::hovered_on_fill)
                                })
                                .active(theme::pressed)
                                .on_click(cx.listener(|abx, _, _, cx| {
                                    abx.toggle_diff_boost(cx);
                                }))
                                .child("+12 dB"),
                        )
                    })
                    .when(has_spec, |row| {
                        row.child(
                            div()
                                .id("abx-spectrum-toggle")
                                .h(px(26.))
                                .px(px(10.))
                                .rounded(px(7.))
                                .flex()
                                .items_center()
                                .text_size(px(12.))
                                .font_weight(FontWeight(600.))
                                .role(A11yRole::Button)
                                .aria_label("Toggle frequency spectrum comparison")
                                .keyboard_focus(theme::focus_ring())
                                .when(self.show_spectrum, |el| {
                                    el.bg(theme::lit())
                                        .border_1()
                                        .border_color(theme::acc())
                                        .text_color(theme::lit_words())
                                })
                                .when(!self.show_spectrum, |el| {
                                    el.bg(theme::fill())
                                        .text_color(theme::ink())
                                        .hover(theme::hovered_on_fill)
                                })
                                .active(theme::pressed)
                                .on_click(cx.listener(|abx, _, _, cx| {
                                    abx.show_spectrum = !abx.show_spectrum;
                                    cx.notify();
                                }))
                                .child("Spectrum  S"),
                        )
                    }),
            )
            .when_some(residual_text, |row, text| {
                row.child(
                    div()
                        .text_size(px(11.5))
                        .font_features(tabular())
                        .text_color(theme::faint())
                        .child(text),
                )
            });

        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(pad_row)
            .child(tools_strip)
            .when_some(
                (self.show_spectrum)
                    .then_some(())
                    .and(state.spectrum.as_ref()),
                |col, spec| col.child(self.render_spectrum_card(spec, state)),
            )
            .into_any_element()
    }

    fn render_spectrum_card(&self, spec: &AbxSpectrumData, state: &AbxState) -> AnyElement {
        let ref_db = spec.reference_db.clone();
        let tgt_db = spec.target_db.clone();
        let dif_db = spec.diff_db.clone();
        let min_hz = f64::from(spec.min_hz.max(20));
        let max_hz = f64::from(spec.max_hz.max(spec.min_hz + 100));

        let target_label = active_profile_label(state).unwrap_or_else(|| "Target".to_owned());
        let ref_label = state
            .reference_profile
            .as_deref()
            .and_then(|id| profile_label(state, id))
            .unwrap_or_else(|| "Lossless".to_owned());

        let plot = canvas(
            |bounds, _, _| bounds,
            move |bounds, _, window, _| {
                let w = f32::from(bounds.size.width);
                let h = f32::from(bounds.size.height);
                if w <= 4. || h <= 4. {
                    return;
                }
                let bands = ref_db.len().max(1);
                let step = w / bands as f32;
                let ref_col = Rgba {
                    a: 0.28,
                    ..theme::ink()
                };
                let ref_cap = theme::ink();
                let tgt_col = Rgba {
                    a: 0.34,
                    ..theme::acc()
                };
                let tgt_cap = theme::acc();
                let diff_col = Rgba {
                    a: 0.65,
                    ..theme::need()
                };
                let grid_col = theme::line();

                // Vertical log-frequency grid lines (100, 1k, 5k, 10k, 16k, 20k Hz).
                let log_min = min_hz.ln();
                let log_max = max_hz.ln();
                for &hz in &[100.0_f64, 1_000.0, 5_000.0, 10_000.0, 16_000.0, 20_000.0] {
                    if hz > min_hz && hz < max_hz {
                        let frac = ((hz.ln() - log_min) / (log_max - log_min)) as f32;
                        let gx = w * frac;
                        window.paint_quad(gpui::fill(
                            Bounds::new(
                                point(bounds.origin.x + px(gx), bounds.origin.y),
                                size(px(1.), bounds.size.height),
                            ),
                            grid_col,
                        ));
                    }
                }

                for i in 0..bands {
                    let x = i as f32 * step;
                    let bw = (step - 1.5).max(1.5);
                    let r_h =
                        (f32::from(ref_db.get(i).copied().unwrap_or(0)) / 100. * (h - 4.)).max(1.);
                    let t_h =
                        (f32::from(tgt_db.get(i).copied().unwrap_or(0)) / 100. * (h - 4.)).max(1.);
                    let d_h =
                        (f32::from(dif_db.get(i).copied().unwrap_or(0)) / 100. * (h - 4.)).max(0.);

                    // Reference band fill + top crest.
                    window.paint_quad(gpui::fill(
                        Bounds::new(
                            point(bounds.origin.x + px(x), bounds.origin.y + px(h - r_h)),
                            size(px(bw), px(r_h)),
                        ),
                        ref_col,
                    ));
                    window.paint_quad(gpui::fill(
                        Bounds::new(
                            point(bounds.origin.x + px(x), bounds.origin.y + px(h - r_h)),
                            size(px(bw), px(2.)),
                        ),
                        ref_cap,
                    ));

                    // Target band overlay + accent crest.
                    window.paint_quad(gpui::fill(
                        Bounds::new(
                            point(bounds.origin.x + px(x), bounds.origin.y + px(h - t_h)),
                            size(px(bw), px(t_h)),
                        ),
                        tgt_col,
                    ));
                    window.paint_quad(gpui::fill(
                        Bounds::new(
                            point(bounds.origin.x + px(x), bounds.origin.y + px(h - t_h)),
                            size(px(bw), px(2.)),
                        ),
                        tgt_cap,
                    ));

                    // Residual (A - B) floor bar showing where codec error lives.
                    if d_h > 1.5 {
                        window.paint_quad(gpui::fill(
                            Bounds::new(
                                point(
                                    bounds.origin.x + px(x + bw * 0.25),
                                    bounds.origin.y + px(h - d_h),
                                ),
                                size(px((bw * 0.5).max(1.2)), px(d_h)),
                            ),
                            diff_col,
                        ));
                    }
                }
            },
        )
        .h(px(86.))
        .w_full();

        let legend_item = |dot: Rgba, label: String| {
            div()
                .flex()
                .items_center()
                .gap(px(5.))
                .child(div().size(px(7.)).rounded_full().bg(dot))
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::dim())
                        .child(label),
                )
        };

        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .p(px(10.))
            .rounded(px(10.))
            .bg(theme::bg())
            .border_1()
            .border_color(theme::line())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight(600.))
                            .text_color(theme::dim())
                            .child("Averaged Spectrum (40 Hz – 20 kHz, −96..0 dB)"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .child(legend_item(theme::ink(), ref_label))
                            .child(legend_item(theme::acc(), target_label))
                            .child(legend_item(theme::need(), "Δ Residual".to_owned())),
                    ),
            )
            .child(plot)
            .child(
                div()
                    .flex()
                    .justify_between()
                    .text_size(px(10.))
                    .font_features(tabular())
                    .text_color(theme::faint())
                    .child("40 Hz")
                    .child("250 Hz")
                    .child("1 kHz")
                    .child("4 kHz")
                    .child("10 kHz")
                    .child("16 kHz")
                    .child("20 kHz"),
            )
            .into_any_element()
    }

    fn render_trial_section(&self, state: &AbxState, cx: &mut Context<Self>) -> AnyElement {
        let mode_choices = [
            ("Classic", state.blind_mode == AbxBlindMode::Classic),
            (
                "Double-Blind",
                state.blind_mode == AbxBlindMode::DoubleBlind,
            ),
        ];
        let mode_picker = segmented("abx-blind-mode", &mode_choices, cx, |abx, idx, cx| {
            let mode = if idx == 0 {
                AbxBlindMode::Classic
            } else {
                AbxBlindMode::DoubleBlind
            };
            if mode != abx.blind_mode {
                abx.guard_or_run(
                    PendingDiscard::Reset {
                        blind_mode: Some(mode),
                        trial_count: None,
                        reveal_each_trial: None,
                    },
                    cx,
                );
            }
        });

        let proto_choices = [("ABX", !state.abxy_mode), ("ABXY", state.abxy_mode)];
        let proto_picker = segmented("abx-proto-mode", &proto_choices, cx, |abx, idx, cx| {
            abx.set_abxy_mode(idx == 1, cx);
        });

        let count_choices: [(&'static str, bool); 4] = [
            ("8", state.trial_count == TRIAL_PRESETS[0]),
            ("10", state.trial_count == TRIAL_PRESETS[1]),
            ("16", state.trial_count == TRIAL_PRESETS[2]),
            ("20", state.trial_count == TRIAL_PRESETS[3]),
        ];
        let count_picker = segmented("abx-trial-count", &count_choices, cx, |abx, idx, cx| {
            if let Some(&count) = TRIAL_PRESETS.get(idx)
                && count != abx.trial_count
            {
                abx.guard_or_run(
                    PendingDiscard::Reset {
                        blind_mode: None,
                        trial_count: Some(count),
                        reveal_each_trial: None,
                    },
                    cx,
                );
            }
        });

        let reveal_toggle = toggle(
            "abx-reveal-each",
            "Reveal each trial",
            state.reveal_each_trial,
            true,
            cx.listener(|abx, _, _, cx| {
                let next = !abx.reveal_each_trial;
                abx.guard_or_run(
                    PendingDiscard::Reset {
                        blind_mode: None,
                        trial_count: None,
                        reveal_each_trial: Some(next),
                    },
                    cx,
                );
            }),
        );

        let config_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .child(mode_picker)
                    .child(proto_picker)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(theme::dim())
                                    .child("Trials"),
                            )
                            .child(count_picker),
                    ),
            )
            .child(reveal_toggle);

        let body = if let Some(reveal) = &state.reveal {
            self.render_results_card(state, reveal, cx)
        } else {
            self.render_voting_card(state, cx)
        };

        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(config_row)
            .child(body)
            .into_any_element()
    }

    fn render_voting_card(&self, state: &AbxState, cx: &mut Context<Self>) -> AnyElement {
        let answered = state.trials.len() as u32;
        let total = state.trial_count.max(1);
        let current = answered.saturating_add(1).min(total);
        let can_vote = self.can_vote_now();

        let dots = (0..total).map(|idx| {
            let record = state.trials.get(idx as usize);
            let is_current = idx == answered;
            let (bg, border, label) = match record {
                Some(rec) => match rec.correct {
                    Some(true) => (theme::ok(), theme::ok(), Some("✓")),
                    Some(false) => (theme::fail(), theme::fail(), Some("×")),
                    None => (theme::dim(), theme::dim(), None),
                },
                None if is_current => (theme::lit(), theme::acc(), None),
                None => (theme::fill(), theme::line(), None),
            };
            div()
                .size(px(18.))
                .rounded_full()
                .bg(bg)
                .border_1()
                .border_color(border)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(10.))
                .font_weight(FontWeight::BOLD)
                .text_color(theme::on_accent())
                .children(label)
        });

        let running_score = (state.reveal_each_trial && answered > 0).then(|| {
            let right = state
                .trials
                .iter()
                .filter(|t| t.correct == Some(true))
                .count();
            format!("{right} / {answered} correct")
        });

        let (vote_a_label, vote_b_label) = if state.abxy_mode {
            ("X is A · Y is B", "X is B · Y is A")
        } else {
            ("X is A", "X is B")
        };

        let vote_btn =
            |id: &'static str, label: &'static str, hint: &'static str, choice: AbxChoice| {
                div()
                    .id(id)
                    .flex_1()
                    .h(px(40.))
                    .px(px(16.))
                    .rounded(px(10.))
                    .bg(theme::raised())
                    .border_1()
                    .border_color(theme::line())
                    .flex()
                    .items_center()
                    .justify_between()
                    .role(A11yRole::Button)
                    .aria_label(label)
                    .when(can_vote, |el| {
                        el.keyboard_focus(theme::focus_ring())
                            .hover(theme::hovered_on_fill)
                            .active(theme::pressed)
                            .on_click(cx.listener(move |abx, _, _, cx| abx.vote(choice, cx)))
                    })
                    .when(!can_vote, |el| el.opacity(0.5))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight(650.))
                            .text_color(theme::ink())
                            .child(label),
                    )
                    .child(
                        div()
                            .px(px(6.))
                            .py(px(1.5))
                            .rounded(px(5.))
                            .bg(theme::fill())
                            .text_size(px(11.))
                            .text_color(theme::dim())
                            .child(hint),
                    )
            };

        let gate_hint = if !state.lossy_ready {
            Some("Lossless is live — voting unlocks as soon as the first lossy rung finishes.")
        } else if !can_vote {
            Some(if state.abxy_mode {
                "Play X or Y on this trial to unlock voting."
            } else {
                "Play X on this trial to unlock voting."
            })
        } else {
            None
        };

        let pref_row = (state.blind_mode == AbxBlindMode::DoubleBlind).then(|| {
            let pref_pill = |id: &'static str, label: &'static str, choice: AbxChoice| {
                let on = state.preference == Some(choice);
                div()
                    .id(id)
                    .h(px(26.))
                    .px(px(11.))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .text_size(px(12.))
                    .font_weight(FontWeight(if on { 600. } else { 500. }))
                    .role(A11yRole::Button)
                    .aria_label(label)
                    .keyboard_focus(theme::focus_ring())
                    .when(on, |el| {
                        el.bg(theme::lit())
                            .border_1()
                            .border_color(theme::acc())
                            .text_color(theme::lit_words())
                    })
                    .when(!on, |el| {
                        el.bg(theme::fill())
                            .text_color(theme::dim())
                            .hover(theme::hovered_on_fill)
                    })
                    .active(theme::pressed)
                    .on_click(cx.listener(move |abx, _, _, cx| abx.set_preference(choice, cx)))
                    .child(label)
            };
            let guess_prompt = if state.reference_profile.is_some() {
                "Guess which is the reference before reveal (optional):"
            } else {
                "Guess which is lossless before reveal (optional):"
            };
            div()
                .flex()
                .items_center()
                .justify_between()
                .pt(px(4.))
                .border_t_1()
                .border_color(theme::line())
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::dim())
                        .child(guess_prompt),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(pref_pill("abx-pref-a", "Sample A", AbxChoice::A))
                        .child(pref_pill("abx-pref-b", "Sample B", AbxChoice::B)),
                )
        });

        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .p(px(14.))
            .rounded(px(12.))
            .bg(theme::surf())
            .border_1()
            .border_color(theme::line())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(px(10.))
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight(650.))
                                    .font_features(tabular())
                                    .text_color(theme::ink())
                                    .child(format!("Trial {current} of {total}")),
                            )
                            .when_some(running_score, |row, score| {
                                row.child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_features(tabular())
                                        .text_color(theme::dim())
                                        .child(score),
                                )
                            })
                            .when_some(gate_hint, |row, hint| {
                                row.child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(theme::faint())
                                        .child(hint),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                Button::new("abx-reveal-early", "Reveal", Role::Quiet)
                                    .compact()
                                    .disabled(answered == 0)
                                    .on_click(cx.listener(|abx, _, _, cx| abx.reveal(cx))),
                            )
                            .child(
                                Button::new("abx-reset-trials", "Reset", Role::Secondary)
                                    .compact()
                                    .disabled(answered == 0)
                                    .on_click(cx.listener(|abx, _, _, cx| {
                                        abx.guard_or_run(
                                            PendingDiscard::Reset {
                                                blind_mode: None,
                                                trial_count: None,
                                                reveal_each_trial: None,
                                            },
                                            cx,
                                        );
                                    })),
                            ),
                    ),
            )
            .child(div().flex().flex_wrap().gap(px(6.)).children(dots))
            .child(
                div()
                    .flex()
                    .gap(px(10.))
                    .child(vote_btn("abx-vote-a", vote_a_label, "⇧A", AbxChoice::A))
                    .child(vote_btn("abx-vote-b", vote_b_label, "⇧B", AbxChoice::B)),
            )
            .children(pref_row)
            .into_any_element()
    }

    fn render_results_card(
        &self,
        state: &AbxState,
        reveal: &AbxReveal,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pct = if reveal.total_count > 0 {
            (f64::from(reveal.correct_count) * 100.0 / f64::from(reveal.total_count)).round() as u32
        } else {
            0
        };
        let (verdict_status, verdict_text) =
            statistical_verdict(reveal.total_count, reveal.p_value);
        let (pill_bg, pill_fg) = verdict_status.pill();

        let preset_name = active_profile_label(state).unwrap_or_else(|| "Target".to_owned());
        let master_codec = state
            .track
            .as_ref()
            .map_or("Lossless", |t| t.master_codec.as_str());
        let ref_name = state
            .reference_profile
            .as_deref()
            .and_then(|id| profile_label(state, id))
            .unwrap_or_else(|| format!("Lossless ({master_codec})"));

        let unmask_banner = (state.blind_mode == AbxBlindMode::DoubleBlind).then(|| {
            let mapping = if reveal.a_is_lossless {
                format!("A was {ref_name} · B was {preset_name}")
            } else {
                format!("A was {preset_name} · B was {ref_name}")
            };
            let pref_note = state.preference.map(|pref| {
                let picked_ref = (pref == AbxChoice::A) == reveal.a_is_lossless;
                let sample = if pref == AbxChoice::A { "A" } else { "B" };
                if picked_ref {
                    (
                        format!("Your guess ({sample}) picked {ref_name}"),
                        theme::ok_text(),
                    )
                } else {
                    (
                        format!("Your guess ({sample}) picked {preset_name}"),
                        theme::dim(),
                    )
                }
            });
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .px(px(12.))
                .py(px(8.))
                .rounded(px(8.))
                .bg(theme::bg())
                .border_1()
                .border_color(theme::line())
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight(600.))
                        .text_color(theme::ink())
                        .child(mapping),
                )
                .when_some(pref_note, |row, (text, color)| {
                    row.child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight(600.))
                            .text_color(color)
                            .child(text),
                    )
                })
        });

        let session_summary = (state.session_results.len() >= 2).then(|| {
            let items: Vec<String> = state
                .session_results
                .iter()
                .map(|r| {
                    let lbl = profile_label(state, &r.profile).unwrap_or_else(|| r.profile.clone());
                    let mark = if r.p_value < 0.05 { "✓" } else { "≈" };
                    format!("{lbl} {}/{} {mark}", r.correct_count, r.total_count)
                })
                .collect();
            div()
                .text_size(px(11.5))
                .font_features(tabular())
                .text_color(theme::dim())
                .child(format!("Session ladder: {}", items.join("  ·  ")))
        });

        let trial_chips = state.trials.iter().map(|rec| {
            let ok = rec.correct == Some(true);
            let (bg, fg) = if ok {
                (theme::ok_tint(), theme::ok_text())
            } else {
                (theme::fail_tint(), theme::fail_text())
            };
            let mark = if ok { "✓" } else { "×" };
            let chosen = match rec.choice {
                AbxChoice::A => "A",
                AbxChoice::B => "B",
            };
            div()
                .px(px(7.))
                .py(px(3.))
                .rounded(px(6.))
                .bg(bg)
                .text_size(px(11.5))
                .font_features(tabular())
                .font_weight(FontWeight(600.))
                .text_color(fg)
                .child(format!("#{} {chosen} {mark}", rec.trial))
        });

        let next_step = suggested_next_profile(state, reveal.p_value);
        let report_for_copy = reveal.report_text.clone();
        let copy_label = if self.copied_report {
            "Copied ✓"
        } else {
            "Copy Report"
        };

        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .p(px(14.))
            .rounded(px(12.))
            .bg(theme::surf())
            .border_1()
            .border_color(theme::line())
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(px(10.))
                            .child(
                                div()
                                    .text_size(px(26.))
                                    .line_height(px(28.))
                                    .font_weight(FontWeight::BOLD)
                                    .font_features(tabular())
                                    .text_color(theme::ink())
                                    .child(format!(
                                        "{} / {}",
                                        reveal.correct_count, reveal.total_count
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight(600.))
                                    .font_features(tabular())
                                    .text_color(theme::dim())
                                    .child(format!(
                                        "{pct}%  ·  {}",
                                        format_p_value(reveal.p_value)
                                    )),
                            )
                            .child(
                                div()
                                    .px(px(10.))
                                    .py(px(3.))
                                    .rounded_full()
                                    .bg(pill_bg)
                                    .text_size(px(12.))
                                    .font_weight(FontWeight(600.))
                                    .text_color(pill_fg)
                                    .child(verdict_text),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                Button::new("abx-copy-report", copy_label, Role::Quiet)
                                    .compact()
                                    .on_click(cx.listener(move |abx, _, _, cx| {
                                        abx.copy_report(report_for_copy.clone(), cx);
                                    })),
                            )
                            .when_some(next_step, |row, (next_id, next_label)| {
                                row.child(
                                    Button::new("abx-next-rung", next_label, Role::Primary)
                                        .compact()
                                        .on_click(cx.listener(move |abx, _, _, cx| {
                                            abx.prepare(Some(next_id.clone()), cx);
                                        })),
                                )
                            })
                            .child(
                                Button::new("abx-run-again", "Run again", Role::Secondary)
                                    .compact()
                                    .on_click(cx.listener(|abx, _, _, cx| {
                                        abx.reset_trials_now(None, None, None, cx);
                                    })),
                            ),
                    ),
            )
            .children(unmask_banner)
            .children(session_summary)
            .child(div().flex().flex_wrap().gap(px(5.)).children(trial_chips))
            .into_any_element()
    }

    fn render_footer(&self, dsp: Option<&AbxDspStats>) -> AnyElement {
        let telemetry = dsp.map(|d| {
            let lag_sign = if d.alignment_lag_samples >= 0.0 {
                "+"
            } else {
                "−"
            };
            let lag_abs = d.alignment_lag_samples.abs();
            let rate = format_khz(d.output_sample_rate_hz);
            let ch = d.output_channels;
            let corr = d.alignment_correlation;
            let delta = d.loudness_delta_db;
            let enc = &d.encoder_label;
            format!(
                "{rate} · {ch} ch · Sub-smp aligned \
                 ({lag_sign}{lag_abs:.1} smp · r = {corr:.4}) \
                 · K-weighted LUFS (Δ {delta:+.2} dB) · {enc}"
            )
        });

        div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .pt(px(8.))
            .border_t_1()
            .border_color(theme::line())
            .text_size(px(11.))
            .text_color(theme::faint())
            .font_features(tabular())
            .children(telemetry.map(|text| div().truncate().child(text)))
            .child(div().whitespace_nowrap().child(
                "A/B/X/Y switch · D diff · H hotspot · R restart · \
                 Z zoom · Shift+drag loop · ⇧A/⇧B vote · G gap · Esc close",
            ))
            .into_any_element()
    }
}

impl Render for AbxStudio {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let art = self
            .state
            .as_ref()
            .and_then(|s| s.track.as_ref())
            .and_then(|t| t.image_id)
            .map(Id::from);
        self.want_cover(art, window, cx);

        let scrim = if theme::dark() {
            gpui::rgba(0x0b0c0fd6)
        } else {
            gpui::rgba(0xdde1e9d6)
        };
        let viewport_h = f32::from(window.viewport_size().height);
        let outer_pad_y = if viewport_h < 680. { 12. } else { 22. };

        let state = self.state.as_ref();
        let track = state.and_then(|s| s.track.as_ref());
        let profiles: &[AbxProfileInfo] = state.map_or(&[], |s| s.available_profiles.as_slice());

        let main_body: AnyElement = if let Some(err) = &self.error {
            let retry_profile = self.selected_profile.clone();
            div()
                .py(px(18.))
                .child(notice(
                    Status::Fail,
                    "Could not prepare blind ABX test",
                    err.clone(),
                    Some(
                        Button::new("abx-retry", "Try again", Role::Secondary).on_click(
                            cx.listener(move |abx, _, _, cx| {
                                abx.prepare(retry_profile.clone(), cx);
                            }),
                        ),
                    ),
                ))
                .into_any_element()
        } else {
            match state.map(|s| s.phase) {
                Some(AbxPhase::Ready) => {
                    if let Some(ready) = state {
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(12.))
                            .child(self.render_waveform_deck(ready, cx))
                            .child(self.render_switch_pads(ready, cx))
                            .child(self.render_trial_section(ready, cx))
                            .into_any_element()
                    } else {
                        div().into_any_element()
                    }
                }
                _ => div()
                    .py(px(40.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(10.))
                    .child(Mark::here(Status::Working).draw_in(20., theme::working()))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight(600.))
                            .text_color(theme::ink())
                            .child("Decoding lossless master…"),
                    )
                    .into_any_element(),
            }
        };

        let sheet = div()
            .id("abx-sheet")
            .w_full()
            .max_w(px(900.))
            .max_h_full()
            .overflow_y_scroll()
            .rounded(px(16.))
            .bg(theme::bg())
            .border_1()
            .border_color(theme::line())
            .shadow(vec![theme::css_shadow(16., 48., gpui::rgba(0x00000058))])
            .p(px(18.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(self.render_header(track, cx))
            .when(!profiles.is_empty(), |sheet| {
                sheet.child(self.render_ladder(profiles, cx))
            })
            .child(main_body)
            .child(self.render_footer(state.and_then(|s| s.dsp.as_ref())));

        div()
            .id("abx-modal")
            .track_focus(&self.focus)
            .role(A11yRole::Dialog)
            .aria_label("Blind ABX Listening Test")
            .absolute()
            .inset_0()
            .bg(scrim)
            .flex()
            .items_center()
            .justify_center()
            .px(px(22.))
            .py(px(outer_pad_y))
            // Swallow clicks outside the sheet without closing—use × or Esc to close.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .child(sheet)
    }
}

fn error_text(err: &ritornel_client::Error) -> String {
    match err {
        ritornel_client::Error::Call(rpc) => rpc.message.clone(),
        other => other.to_string(),
    }
}

fn profile_label(state: &AbxState, id: &str) -> Option<String> {
    state
        .available_profiles
        .iter()
        .find(|p| p.profile == id)
        .map(|p| p.label.clone())
}

fn active_profile_label(state: &AbxState) -> Option<String> {
    profile_label(state, state.profile.as_deref()?)
}

fn short_rung_label(profile: &AbxProfileInfo) -> String {
    profile
        .label
        .strip_prefix("Opus ")
        .or_else(|| profile.label.strip_prefix("AAC "))
        .or_else(|| profile.label.strip_prefix("MP3 "))
        .unwrap_or(&profile.label)
        .to_owned()
}

fn format_khz(hz: u32) -> String {
    if hz.is_multiple_of(1000) {
        format!("{} kHz", hz / 1000)
    } else {
        format!("{:.1} kHz", f64::from(hz) / 1000.0)
    }
}

fn format_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    if bytes as f64 >= MIB {
        format!("{:.1} MB", bytes as f64 / MIB)
    } else {
        format!("{:.0} KB", bytes as f64 / KIB)
    }
}

fn format_p_value(p: f64) -> String {
    if p < 0.0001 {
        "p < 0.0001".to_owned()
    } else {
        format!("p = {p:.4}")
    }
}

fn statistical_verdict(total: u32, p_value: f64) -> (Status, &'static str) {
    if total < 4 {
        (Status::Quiet, "Too few trials")
    } else if p_value < 0.01 {
        (Status::Ok, "Clear difference heard")
    } else if p_value < 0.05 {
        (Status::Working, "Likely audible (p < 0.05)")
    } else if p_value < 0.15 {
        (Status::Need, "Borderline — run more trials")
    } else {
        (Status::Quiet, "Indistinguishable from chance")
    }
}

/// Suggests the next bitrate rung on the same codec ladder based on whether
/// the listener passed (`p < 0.05` → step up harder) or couldn't tell (`p >= 0.05` → step down).
fn suggested_next_profile(state: &AbxState, p_value: f64) -> Option<(String, String)> {
    let active = state.profile.as_deref()?;
    let current = state
        .available_profiles
        .iter()
        .find(|p| p.profile == active)?;
    let same_codec: Vec<&AbxProfileInfo> = state
        .available_profiles
        .iter()
        .filter(|p| p.codec == current.codec && p.available)
        .collect();
    let idx = same_codec.iter().position(|p| p.profile == active)?;
    if p_value < 0.05 {
        let harder = same_codec.get(idx + 1)?;
        Some((
            harder.profile.clone(),
            format!("Try harder: {} →", harder.label),
        ))
    } else if idx > 0 {
        let easier = same_codec.get(idx - 1)?;
        Some((
            easier.profile.clone(),
            format!("← Try easier: {}", easier.label),
        ))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_profiles() -> Vec<AbxProfileInfo> {
        vec![
            AbxProfileInfo {
                profile: "opus-64".to_owned(),
                label: "Opus 64".to_owned(),
                codec: "opus".to_owned(),
                detail: "64 kbps VBR".to_owned(),
                bitrate_kbps: 64,
                available: true,
            },
            AbxProfileInfo {
                profile: "opus-128".to_owned(),
                label: "Opus 128".to_owned(),
                codec: "opus".to_owned(),
                detail: "128 kbps VBR".to_owned(),
                bitrate_kbps: 128,
                available: true,
            },
            AbxProfileInfo {
                profile: "opus-192".to_owned(),
                label: "Opus 192".to_owned(),
                codec: "opus".to_owned(),
                detail: "192 kbps VBR".to_owned(),
                bitrate_kbps: 192,
                available: true,
            },
        ]
    }

    fn dummy_state(profile: &str) -> AbxState {
        AbxState {
            phase: AbxPhase::Ready,
            error: None,
            track: None,
            profile: Some(profile.to_owned()),
            lossy_ready: true,
            reference_profile: None,
            pending_profile: None,
            pending_reference_profile: None,
            cached_profiles: Vec::new(),
            available_profiles: sample_profiles(),
            dsp: None,
            waveform: Vec::new(),
            diff_heatmap: Vec::new(),
            hotspots_ms: Vec::new(),
            spectrum: None,
            playing: false,
            position_ms: 0,
            duration_ms: 1000,
            active_slot: AbxSlot::A,
            switch_mode: AbxSwitchMode::Seamless,
            restart_on_switch: false,
            abxy_mode: false,
            diff_boost: false,
            trial_heard_a: false,
            trial_heard_b: false,
            trial_heard_x: false,
            trial_heard_y: false,
            loop_from_position_ms: None,
            loop_to_position_ms: None,
            volume: 1.0,
            blind_mode: AbxBlindMode::Classic,
            trial_count: 16,
            reveal_each_trial: false,
            trials: Vec::new(),
            preference: None,
            reveal: None,
            session_results: Vec::new(),
        }
    }

    #[test]
    fn statistical_verdicts_and_ladder_suggestions_match_thresholds() {
        assert_eq!(statistical_verdict(3, 0.125).0, Status::Quiet);
        assert_eq!(statistical_verdict(16, 0.0021).0, Status::Ok);
        assert_eq!(statistical_verdict(16, 0.038).0, Status::Working);
        assert_eq!(statistical_verdict(16, 0.105).0, Status::Need);
        assert_eq!(statistical_verdict(16, 0.5).0, Status::Quiet);

        let mid = dummy_state("opus-128");
        assert_eq!(
            suggested_next_profile(&mid, 0.01).map(|(id, _)| id),
            Some("opus-192".to_owned())
        );
        assert_eq!(
            suggested_next_profile(&mid, 0.45).map(|(id, _)| id),
            Some("opus-64".to_owned())
        );
        let top = dummy_state("opus-192");
        assert_eq!(suggested_next_profile(&top, 0.01), None);
    }

    #[test]
    fn formatting_helpers_handle_common_audio_units() {
        assert_eq!(format_khz(48_000), "48 kHz");
        assert_eq!(format_khz(44_100), "44.1 kHz");
        assert_eq!(format_bytes(512 * 1024), "512 KB");
        assert_eq!(format_bytes(3 * 1024 * 1024), "3.0 MB");
        assert_eq!(format_p_value(0.00001), "p < 0.0001");
        assert_eq!(format_p_value(0.0106), "p = 0.0106");
    }
}
