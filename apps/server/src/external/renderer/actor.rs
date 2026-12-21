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
            Self::GuardedPause(_) | Self::GuardedStop(_) | Self::CloseCheck(_) => Ok(()),
            Self::Seek { ms, clear_next } => {
                if *clear_next && let Err(error) = upnp.set_uri(true, "", "").await {
                    tracing::debug!(%error, "renderer did not clear the queued URI");
                }
                upnp.seek(*ms).await
            }
            Self::Volume => Ok(()), // The actor takes the latest requested value.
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
        match command.action {
            Action::GuardedStop(guard) => {
                self.guarded_stop(command.epoch, command.serial, device, guard)
                    .await;
                return;
            }
            Action::CloseCheck(guard) => {
                self.close_check(command.epoch, command.serial, device, guard)
                    .await;
                return;
            }
            Action::GuardedPause(guard) => {
                self.guarded_pause(command.epoch, command.serial, device, guard)
                    .await;
                return;
            }
            _ => {}
        }
        {
            let mut s = lock(&self.shared);
            if !matches!(command.action, Action::StopExternal) && s.epoch != command.epoch {
                return;
            }
            if let Action::Uri { next, uri, .. } = &command.action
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
            Some(upnp) => command.action.send(&upnp).await,
            None => Err(upnp::Error::Unreachable),
        };
        let mut s = lock(&self.shared);
        if s.epoch != command.epoch {
            return;
        }
        match &command.action {
            Action::Play | Action::Pause => {
                let want = matches!(command.action, Action::Play);
                finish_transport(&mut s, command.serial, want, result.is_ok());
            }
            Action::Seek { .. } => {
                s.finish_seek(Some(command.serial), result.is_ok(), Instant::now());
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

    async fn guarded_stop(&self, epoch: u64, serial: u64, device: Option<Upnp>, guard: StopGuard) {
        let Some(upnp) = device else {
            return;
        };
        let Ok(info) = upnp.info().await else {
            return;
        };
        if guard.matches(&info) {
            if let Err(error) = upnp.stop().await {
                tracing::debug!(%error, "renderer control request failed");
            }
            return;
        }
        if let Some(error) = guard.takeover_error(&info) {
            let mut s = lock(&self.shared);
            if s.epoch == epoch && s.serial == serial {
                s.fail(error);
            }
        }
    }

    async fn close_check(&self, epoch: u64, serial: u64, device: Option<Upnp>, guard: StopGuard) {
        {
            let s = lock(&self.shared);
            if s.epoch != epoch || s.serial != serial {
                return;
            }
        }
        let observed = match &device {
            Some(upnp) => upnp.info().await,
            None => Err(upnp::Error::Unreachable),
        };
        match (observed, device) {
            (Ok(info), Some(upnp)) if guard.matches(&info) => {
                {
                    let s = lock(&self.shared);
                    if s.epoch != epoch || s.serial != serial {
                        return;
                    }
                }
                if let Err(error) = upnp.stop().await {
                    tracing::debug!(%error, "renderer control request failed");
                }
                let mut s = lock(&self.shared);
                if s.epoch == epoch
                    && s.serial == serial
                    && let Some(session) = s.loaded_mut()
                {
                    session.close = CloseState::Ready;
                    s.wake.notify_one();
                }
            }
            (Ok(info), _) => {
                let mut s = lock(&self.shared);
                if s.epoch != epoch || s.serial != serial {
                    return;
                }
                let before = s.events.len();
                let _ = s.observe(&info, Instant::now());
                let resumed = s
                    .events
                    .get(before..)
                    .is_some_and(|events| events.iter().any(|e| matches!(e, Event::RemoteResumed)));
                if let Some(session) = s.loaded_mut() {
                    session.close = if resumed {
                        CloseState::None
                    } else {
                        CloseState::Ready
                    };
                    s.wake.notify_one();
                }
            }
            (Err(_), _) => {
                let mut s = lock(&self.shared);
                if s.epoch == epoch
                    && s.serial == serial
                    && let Some(session) = s.loaded_mut()
                {
                    session.close = CloseState::Ready;
                    s.wake.notify_one();
                }
            }
        }
    }

    async fn guarded_pause(&self, epoch: u64, serial: u64, device: Option<Upnp>, guard: StopGuard) {
        {
            let s = lock(&self.shared);
            if s.epoch != epoch || s.serial != serial {
                return;
            }
        }
        let Some(upnp) = device else {
            return;
        };
        let Ok(info) = upnp.info().await else {
            return;
        };
        if !guard.matches(&info) {
            let mut s = lock(&self.shared);
            if s.epoch == epoch && s.serial == serial {
                let _ = s.observe(&info, Instant::now());
            }
            return;
        }
        {
            let s = lock(&self.shared);
            if s.epoch != epoch || s.serial != serial {
                return;
            }
        }
        let result = upnp.pause().await;
        let mut s = lock(&self.shared);
        if s.epoch == epoch {
            finish_transport(&mut s, serial, false, result.is_ok());
        }
        if let Err(error) = result {
            tracing::debug!(%error, "renderer control request failed");
        }
    }

    #[cfg(test)]
    pub(crate) async fn flush(&mut self) {
        while let Ok(cmd) = self.commands.try_recv() {
            self.control(cmd).await;
        }
    }

    pub(crate) async fn poll(&mut self, now: impl Fn() -> Instant) {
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
