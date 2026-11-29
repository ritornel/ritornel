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
        {
            let mut s = lock(&self.shared);
            if !matches!(command.action, Action::Stop) && s.epoch != command.epoch {
                return;
            }
            if let Action::Uri { next, uri, .. } = &command.action
                && !uri.is_empty()
            {
                let track = if *next { &s.next } else { &s.current };
                let Some(track) = track.as_ref().filter(|t| &t.uri == uri) else {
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
            Action::Play => {
                s.activated = true;
                if result.is_ok() && s.transport.value == Some(true) {
                    let until = Instant::now() + s.timing.control_settle;
                    s.transport.command(true, until);
                }
                if s.transport.value != Some(false)
                    && (s.restart_at.is_some() || s.current.as_ref().is_some_and(|t| !t.began))
                {
                    s.loading.get_or_insert_with(Instant::now);
                }
            }
            Action::Pause => {
                if result.is_ok() && s.transport.value == Some(false) {
                    let until = Instant::now() + s.timing.control_settle;
                    s.transport.command(false, until);
                }
            }
            Action::Seek { .. } => {
                let now = Instant::now();
                s.settling = result.is_ok().then_some(now + s.timing.seek_settle);
                if let Some(track) = &mut s.current {
                    track.sampled = Some(now);
                }
            }
            Action::Uri {
                next: true, uri, ..
            } if result.is_err() && s.next.as_ref().is_some_and(|t| &t.uri == uri) => {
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
                if s.current
                    .as_ref()
                    .is_some_and(|t| t.file.allowed_audio_ip != ip && t.uri == info.uri)
                    && info.external_source().is_none()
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
        let (seek, next, epoch) = {
            let mut s = lock(&self.shared);
            if s.serial != self.serial {
                return;
            }
            let instant = now();
            let info = match observed {
                Ok(info) => {
                    s.poll_failed = None;
                    info
                }
                Err(error) => {
                    if s.current.is_some() && !s.startup_failed(instant) && s.loading.is_none() {
                        let since = *s.poll_failed.get_or_insert(instant);
                        if instant.saturating_duration_since(since) >= s.timing.poll_grace {
                            s.fail(control_error(error));
                        }
                    }
                    return;
                }
            };
            if s.current.is_none() {
                s.observe_volume(&info, instant);
                return;
            }
            let seek = s.observe(&info, instant);
            let next = if s.playing {
                s.deferred_next.take()
            } else {
                None
            };
            (seek, next, s.epoch)
        };
        if let (Some(ms), Some(device)) = (seek, device) {
            let result = device.seek(ms).await;
            let mut s = lock(&self.shared);
            if s.serial == self.serial {
                match result {
                    Ok(()) => {
                        let at = now();
                        s.settling = Some(at + s.timing.seek_settle);
                        if let Some(track) = &mut s.current {
                            track.sampled = Some(at);
                        }
                    }
                    Err(error) => {
                        s.settling = None;
                        s.seek_from_rel = None;
                        tracing::debug!(%error, "renderer declined the initial seek");
                    }
                }
            }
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
