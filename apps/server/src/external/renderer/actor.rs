//! Serialize SOAP requests and reconcile polling with newer player commands.

use super::*;

impl Action {
    async fn send(&self, upnp: &Upnp) -> Result<(), upnp::Error> {
        match self {
            Self::Uri {
                next,
                uri,
                metadata,
            } => upnp.set_uri(*next, uri, metadata).await,
            Self::Play => upnp.play().await,
            Self::Pause => upnp.pause().await,
            Self::StopExternal => upnp.stop().await,
            Self::Seek { ms, clear_next } => {
                if *clear_next && let Err(error) = upnp.set_uri(true, "", "").await {
                    tracing::debug!(%error, "renderer did not clear the queued URI");
                }
                upnp.seek(*ms).await
            }
        }
    }
}

impl Actor {
    pub(super) async fn run(mut self) {
        let mut last_poll = None;
        loop {
            let delay = lock(&self.shared).poll_interval();
            let due = last_poll.map_or_else(Instant::now, |at: Instant| at + delay);
            tokio::select! {
                // A command, or the end, goes before a poll that is due.
                biased;
                command = self.commands.recv() => match command {
                    Some(command) => self.control(command).await,
                    None => break,
                },
                _ = tokio::time::sleep_until(due) => {
                    self.poll(Instant::now).await;
                    last_poll = Some(Instant::now());
                }
            }
        }
    }
    fn connection(&self) -> Option<Upnp> {
        self.devices
            .borrow()
            .get(&self.id)
            .map(|d| d.control.clone())
    }
    pub(super) async fn control(&mut self, command: Command) {
        if matches!(command, Command::Volume) {
            let Some(device) = self.connection() else {
                lock(&self.shared).forget_volume();
                return;
            };
            let requested = lock(&self.shared).pending_volume.take();
            if let Some((volume, muted)) = requested {
                if let Some(volume) = volume
                    && let Err(error) = device.set_volume(volume).await
                {
                    tracing::debug!(%error, "renderer declined volume");
                }
                if let Some(muted) = muted
                    && let Err(error) = device.set_mute(muted).await
                {
                    tracing::debug!(%error, "renderer declined mute");
                }
            }
            return;
        }
        let (epoch, serial, action) = match command {
            Command::Guarded {
                epoch,
                serial,
                kind,
            } => {
                self.serial = serial;
                self.guarded(epoch, serial, kind).await;
                return;
            }
            Command::Direct {
                epoch,
                serial,
                action,
            } => {
                self.serial = serial;
                (epoch, serial, action)
            }
            Command::Volume => return,
        };
        let device = self.connection();
        {
            let mut s = lock(&self.shared);
            if !matches!(action, Action::StopExternal) && s.epoch != epoch {
                return;
            }
            if let Action::Uri { next, uri, .. } = &action
                && !uri.is_empty()
            {
                let track = s.loaded().and_then(|s| {
                    if *next {
                        s.next.as_ref().map(|n| n.track.as_ref())
                    } else {
                        Some(&s.current)
                    }
                });
                let Some(track) = track.filter(|t| &t.uri == uri) else {
                    return;
                };
                if device.is_some()
                    && let Err(e) = track.lease.publish(track.file.clone())
                {
                    s.fail(unreachable(e.to_string()));
                    return;
                }
            }
        }
        let result = match device {
            Some(upnp) => action.send(&upnp).await,
            None => Err(upnp::Error::Unreachable),
        };
        let mut s = lock(&self.shared);
        if s.epoch != epoch {
            return;
        }
        match &action {
            Action::Play | Action::Pause => {
                let want = matches!(action, Action::Play);
                finish_transport(&mut s, serial, want, result.is_ok(), false);
            }
            Action::Seek { .. } => {
                s.finish_seek(Some(serial), result.is_ok(), Instant::now());
            }
            Action::Uri {
                next: true, uri, ..
            } if result.is_err()
                && s.loaded()
                    .and_then(|session| session.next.as_ref())
                    .is_some_and(|n| &n.track.uri == uri) =>
            {
                s.discard_next();
            }
            Action::Uri { next: false, .. } => {
                if let Err(e) = result {
                    s.fail(control_error(e));
                }
            }
            _ => {}
        }
        if let Err(error) = result {
            tracing::debug!(%error, "renderer control request failed");
        }
    }

    async fn guarded(&self, epoch: u64, serial: u64, kind: Guarded) {
        let is_pause = matches!(kind, Guarded::Pause);
        let (probe_timeout, retry_delay) = {
            let s = lock(&self.shared);
            if is_pause && (s.epoch != epoch || s.serial != serial) {
                return;
            }
            (s.timing.guard_probe_timeout, s.timing.guard_retry)
        };
        let mark_handoff_withheld = || {
            if is_pause {
                let mut s = lock(&self.shared);
                if s.epoch == epoch
                    && s.serial == serial
                    && let Some(session) = s.loaded_mut()
                {
                    session.handoff_pause_withheld = true;
                }
            }
        };
        let Some(upnp) = self.connection() else {
            mark_handoff_withheld();
            return;
        };
        let Ok(info) = probe_for_guard(&upnp, probe_timeout, retry_delay).await else {
            mark_handoff_withheld();
            return;
        };
        {
            let mut s = lock(&self.shared);
            let now = Instant::now();
            let send = match &kind {
                Guarded::Stop(uris) => uris.allows_guarded_send(&info),
                Guarded::Pause => {
                    if s.epoch != epoch || s.serial != serial {
                        return;
                    }
                    let Some(session) = s.loaded() else {
                        return;
                    };
                    let uris = session.our_uris();
                    if uris.allows_guarded_send(&info) {
                        true
                    } else {
                        let defer_connecting = matches!(
                            session.stage,
                            LoadedStage::Starting {
                                activated: true,
                                ..
                            }
                        ) && info.is_dlna_medium()
                            && !uris.is_foreign(&info)
                            && matches!(info.state.as_str(), "STOPPED" | "NO_MEDIA_PRESENT");
                        if defer_connecting {
                            arm_pause_retry(&mut s, serial, now, true);
                        } else {
                            if info.state != "PAUSED_PLAYBACK"
                                && let Some(session) = s.loaded_mut()
                            {
                                session.handoff_pause_withheld = true;
                            }
                            let _ = s.observe(&info, now);
                        }
                        false
                    }
                }
            };
            if !send {
                return;
            }
        }
        let result = if is_pause {
            upnp.pause().await
        } else {
            upnp.stop().await
        };
        if let Err(error) = &result {
            tracing::debug!(%error, "renderer control request failed");
        }
        if is_pause {
            let mut s = lock(&self.shared);
            if s.epoch == epoch {
                finish_transport(&mut s, serial, false, result.is_ok(), true);
            }
        }
    }

    pub(super) async fn poll(&mut self, now: impl Fn() -> Instant) {
        if lock(&self.shared).serial != self.serial {
            return;
        }
        let device = self.connection();
        let observed = match &device {
            Some(upnp) => upnp.info().await,
            None => Err(upnp::Error::Unreachable),
        };
        if let (Some(device), Ok(info)) = (&device, &observed) {
            let ip = device.device.renderer_ip;
            let relocation = {
                let mut s = lock(&self.shared);
                if s.serial != self.serial {
                    return;
                }
                if s.loaded().is_some_and(|session| {
                    session.current.file.allowed_audio_ip != ip
                        && session.current.uri == info.uri
                        && session.our_uris().allows_guarded_send(info)
                }) {
                    match stream_endpoint(self.listener, ip)
                        .and_then(|endpoint| s.relocate(&self.tokens, endpoint, ip))
                    {
                        Ok(actions) => Some((s.epoch, actions)),
                        Err(error) => {
                            s.fail(error);
                            return;
                        }
                    }
                } else {
                    None
                }
            };
            if let Some((epoch, actions)) = relocation {
                for action in actions {
                    self.control(Command::Direct {
                        epoch,
                        serial: self.serial,
                        action,
                    })
                    .await;
                }
                return;
            }
        }
        let (follow_up, next, epoch) = {
            let mut s = lock(&self.shared);
            if s.serial != self.serial {
                return;
            }
            let instant = now();
            let info = match observed {
                Ok(info) => {
                    if let Some(session) = s.loaded_mut() {
                        session.poll_failed = None;
                    }
                    info
                }
                Err(error) => {
                    if s.startup_failed(instant) {
                        return;
                    }
                    let grace = s.timing.poll_grace;
                    if let Some(session) = s.loaded_mut()
                        && session.stage.startup_deadline().is_none()
                        && instant
                            .saturating_duration_since(*session.poll_failed.get_or_insert(instant))
                            >= grace
                    {
                        s.fail(control_error(error));
                    }
                    return;
                }
            };
            if s.loaded().is_none() {
                s.observe_volume(&info, instant);
                return;
            }
            let follow_up = s.observe(&info, instant);
            let next = s.take_deferred_next();
            (follow_up, next, s.epoch)
        };
        match (follow_up, device) {
            (Some(ObserveAction::InitialSeek(ms)), Some(device)) => {
                let result = device.seek(ms).await;
                let mut s = lock(&self.shared);
                if s.serial == self.serial {
                    s.finish_seek(None, result.is_ok(), now());
                }
                if let Err(error) = result {
                    tracing::debug!(%error, "renderer declined the initial seek");
                }
            }
            (Some(ObserveAction::RetryPause), Some(device)) => match device.pause().await {
                Ok(()) => {
                    let mut s = lock(&self.shared);
                    if s.serial == self.serial {
                        s.pause_retry_accepted(now());
                    }
                }
                Err(error) => {
                    tracing::debug!(%error, "renderer declined retried startup pause");
                }
            },
            _ => {}
        }
        if let Some(action) = next {
            self.control(Command::Direct {
                epoch,
                serial: self.serial,
                action,
            })
            .await;
        }
    }
}

async fn probe_for_guard(
    upnp: &Upnp,
    probe_timeout: Duration,
    retry_delay: Duration,
) -> Result<upnp::Info, upnp::Error> {
    let attempt = || async {
        tokio::time::timeout(probe_timeout, upnp.info())
            .await
            .unwrap_or(Err(upnp::Error::Unreachable))
    };
    match attempt().await {
        Ok(info) => Ok(info),
        Err(_) => {
            if !retry_delay.is_zero() {
                tokio::time::sleep(retry_delay).await;
            }
            attempt().await
        }
    }
}

fn arm_pause_retry(s: &mut State, serial: u64, now: Instant, from_handoff: bool) {
    let buffering = s.timing.buffering;
    let current_command = s.serial == serial;
    if let Some(session) = s.loaded_mut()
        && current_command
        && session.transport.value == Some(false)
        && matches!(
            session.stage,
            LoadedStage::Starting {
                activated: true,
                ..
            } | LoadedStage::Active {
                clock: PlaybackClock::Settling { .. },
                ..
            }
        )
    {
        session.pause_retry = Some(PendingPause {
            remaining: MAX_PAUSE_RETRIES,
            until: now + buffering,
            from_handoff,
        });
    }
}

fn finish_transport(s: &mut State, serial: u64, want: bool, ok: bool, from_handoff: bool) {
    let settle = s.timing.control_settle;
    let now = Instant::now();
    if let Some(session) = s.loaded_mut() {
        if ok && session.transport.value == Some(want) {
            session.transport.command(want, now + settle);
        }
        if let LoadedStage::Starting {
            activated,
            deadline,
            ..
        } = &mut session.stage
            && want
        {
            *activated = true;
            if session.transport.value != Some(false) {
                deadline.get_or_insert(now);
            }
        }
    }
    if !want && !ok {
        arm_pause_retry(s, serial, now, from_handoff);
    }
}
