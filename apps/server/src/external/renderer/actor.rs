//! Serialize SOAP requests and reconcile polling with newer player commands.

use super::*;

impl DirectAction {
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
        if matches!(command.action, Action::Volume) {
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
        self.serial = command.serial;
        let device = self.connection();
        let direct = match command.action {
            Action::Volume => unreachable!("Volume handled before command dispatch"),
            Action::Guarded { kind, guard } => {
                self.guarded(command.epoch, command.serial, device, kind, guard)
                    .await;
                return;
            }
            Action::Direct(direct) => direct,
        };
        {
            let mut s = lock(&self.shared);
            if !matches!(direct, DirectAction::StopExternal) && s.epoch != command.epoch {
                return;
            }
            if let DirectAction::Uri { next, uri, .. } = &direct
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
            Some(upnp) => direct.send(&upnp).await,
            None => Err(upnp::Error::Unreachable),
        };
        let mut s = lock(&self.shared);
        if s.epoch != command.epoch {
            return;
        }
        match &direct {
            DirectAction::Play | DirectAction::Pause => {
                let want = matches!(direct, DirectAction::Play);
                finish_transport(&mut s, command.serial, want, result.is_ok());
            }
            DirectAction::Seek { .. } => {
                s.finish_seek(Some(command.serial), result.is_ok(), Instant::now());
            }
            DirectAction::Uri {
                next: true, uri, ..
            } if result.is_err()
                && s.loaded()
                    .and_then(|session| session.next.as_ref())
                    .is_some_and(|n| &n.track.uri == uri) =>
            {
                s.discard_next();
            }
            DirectAction::Uri { next: false, .. } => {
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

    async fn guarded(
        &self,
        epoch: u64,
        serial: u64,
        device: Option<Upnp>,
        kind: Guarded,
        guard: TransportGuard,
    ) {
        let is_close = kind == Guarded::Close;
        let is_current = |s: &mut State| -> bool {
            if s.epoch != epoch {
                return false;
            }
            if s.serial != serial {
                if is_close
                    && let Some(session) = s.loaded_mut()
                    && session.close == CloseState::Checking
                {
                    session.close = CloseState::None;
                    s.notify();
                }
                return false;
            }
            true
        };
        if kind != Guarded::Stop && !is_current(&mut lock(&self.shared)) {
            return;
        }
        let observed = match &device {
            Some(upnp) => upnp.transport_info().await,
            None => Err(upnp::Error::Unreachable),
        };
        let (Ok(info), Some(upnp)) = (observed, device) else {
            if is_close {
                let mut s = lock(&self.shared);
                if is_current(&mut s)
                    && let Some(session) = s.loaded_mut()
                {
                    session.close = CloseState::Ready;
                    s.notify();
                }
            }
            return;
        };
        if !guard.still_ours(&info) {
            let mut s = lock(&self.shared);
            if !is_current(&mut s) {
                return;
            }
            match kind {
                Guarded::Stop => {
                    if let Some(error) = guard.takeover(&info) {
                        s.fail(error);
                    }
                }
                Guarded::Close | Guarded::Pause => {
                    let _ = s.observe(&info, Instant::now());
                    if is_close && let Some(session) = s.loaded_mut() {
                        session.close = CloseState::Ready;
                        s.notify();
                    }
                }
            }
            return;
        }
        if kind != Guarded::Stop && !is_current(&mut lock(&self.shared)) {
            return;
        }
        let result = match kind {
            Guarded::Stop | Guarded::Close => upnp.stop().await,
            Guarded::Pause => upnp.pause().await,
        };
        if let Err(error) = &result {
            tracing::debug!(%error, "renderer control request failed");
        }
        match kind {
            Guarded::Stop => {}
            Guarded::Close => {
                let mut s = lock(&self.shared);
                if s.epoch == epoch
                    && let Some(session) = s.loaded_mut()
                    && session.close == CloseState::Checking
                {
                    session.close = CloseState::Ready;
                    s.notify();
                }
            }
            Guarded::Pause => {
                let mut s = lock(&self.shared);
                if s.epoch == epoch {
                    finish_transport(&mut s, serial, false, result.is_ok());
                }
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
                    session.current.file.allowed_audio_ip != ip && session.current.uri == info.uri
                }) && info.external_source().is_none()
                {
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
                    self.control(Command {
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
            if s.loaded()
                .is_none_or(|session| session.close == CloseState::Ready)
            {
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
            self.control(Command {
                epoch,
                serial: self.serial,
                action,
            })
            .await;
        }
    }
}

fn finish_transport(s: &mut State, serial: u64, want: bool, ok: bool) {
    let settle = s.timing.control_settle;
    let buffering = s.timing.buffering;
    let now = Instant::now();
    let current_command = s.serial == serial;
    if let Some(session) = s.loaded_mut() {
        if ok && session.transport.value == Some(want) {
            session.transport.command(want, now + settle);
        }
        if let LoadedStage::Starting {
            activated,
            deadline,
            pause_retry,
            ..
        } = &mut session.stage
        {
            if want {
                *activated = true;
                if session.transport.value != Some(false) {
                    deadline.get_or_insert(now);
                }
            } else if !ok && *activated && current_command && session.transport.value == Some(false)
            {
                *pause_retry = Some(PendingPause {
                    remaining: state::MAX_PAUSE_RETRIES,
                    until: now + buffering,
                });
            }
        }
    }
}
