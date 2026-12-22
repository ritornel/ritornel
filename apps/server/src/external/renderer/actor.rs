//! Serialize SOAP requests and reconcile polling with newer player commands.

use super::*;

impl Action {
    async fn send(&self, upnp: &Upnp, control_timeout: Duration) -> Result<(), upnp::Error> {
        match self {
            Self::Uri {
                next,
                uri,
                metadata,
            } => upnp.set_uri(*next, uri, metadata).await,
            Self::Play => upnp.play().await,
            Self::Pause => upnp.pause(control_timeout).await,
            Self::Stop => upnp.stop().await,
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
        self.control_at(command, Instant::now).await;
    }

    pub(super) async fn control_at(&mut self, command: Command, now: impl Fn() -> Instant) {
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
        let control_timeout = {
            let mut s = lock(&self.shared);
            if !matches!(command.action, Action::Stop) && s.epoch != command.epoch {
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
            s.timing.control_timeout
        };
        let result = match device {
            Some(upnp) => command.action.send(&upnp, control_timeout).await,
            None => Err(upnp::Error::Unreachable),
        };
        let mut s = lock(&self.shared);
        if s.epoch != command.epoch {
            return;
        }
        match &command.action {
            Action::Play | Action::Pause => {
                let settle = s.timing.control_settle;
                let buffering = s.timing.buffering;
                let want = matches!(command.action, Action::Play);
                let at = now();
                let current_command = s.serial == command.serial;
                if let Some(session) = s.loaded_mut() {
                    if result.is_ok() && session.transport.value == Some(want) {
                        session.transport.command(want, at + settle);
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
                                deadline.get_or_insert(at);
                            }
                        } else if result.is_err()
                            && *activated
                            && current_command
                            && session.transport.value == Some(false)
                        {
                            *pause_retry = Some(PendingPause {
                                remaining: state::MAX_PAUSE_RETRIES,
                                until: at + buffering,
                            });
                        }
                    }
                }
            }
            Action::Seek { .. } => {
                s.finish_seek(Some(command.serial), result.is_ok(), now());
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
            if s.loaded().is_none() {
                s.observe_volume(&info, instant);
                return;
            }
            let extended_capable = device.as_ref().is_some_and(Upnp::uses_extended);
            let follow_up = s.observe(&info, instant, extended_capable);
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
            (Some(ObserveAction::RetryPause), Some(device)) => {
                let timeout = lock(&self.shared).timing.control_timeout;
                match device.pause(timeout).await {
                    Ok(()) => {
                        let mut s = lock(&self.shared);
                        if s.serial == self.serial {
                            s.pause_retry_accepted(now());
                        }
                    }
                    Err(error) => {
                        tracing::debug!(%error, "renderer declined retried startup pause");
                    }
                }
            }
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
