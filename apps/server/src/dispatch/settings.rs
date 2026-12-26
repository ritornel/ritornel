//! `server.settings` and `server.setSettings`: this server's settings,
//! each with what gave it. See "Settings" in docs/internals/server.md.

#[cfg(feature = "discs")]
use std::path::Path;

use ritornel_contract::methods::{Method, ServerSetSettings};
use ritornel_contract::{
    Awake, ErrorCode, ErrorReason, LogLevel, OptionalSetting, Receipt, RippingSettings, RpcError,
    ServerSettings, ServerSettingsSet, SetBy, SetServerSettingsParams, Setting,
};
#[cfg(feature = "discs")]
use ritornel_contract::{
    DiscFlacCompression, DiscGapMode, DiscOutputFormat, DiscRipMode, Patch,
    SetRippingSettingsParams,
};
use ritornel_engine::{Command, SettingChange};
use tracing::Level;

use super::{Core, Stores, lock};
use crate::config::{Listen, Origin, Origins};
#[cfg(feature = "discs")]
use crate::config::{RippingConfig, validate_naming_template};

/// What a run was given as it started that the server reports and keeps
/// nowhere else.
#[derive(Debug, Clone)]
pub(crate) struct StartUp {
    pub(crate) listen: Listen,
    pub(crate) log_level: Level,
    pub(crate) origins: Origins,
    #[cfg(feature = "discs")]
    pub(crate) ripping: RippingConfig,
}

impl Default for StartUp {
    fn default() -> Self {
        Self {
            listen: Listen::DEFAULT,
            log_level: Level::INFO,
            origins: Origins::default(),
            #[cfg(feature = "discs")]
            ripping: RippingConfig::default(),
        }
    }
}

/// What gave a setting given as the server started: the default when
/// nothing did.
pub(super) fn set_by(origin: Option<Origin>) -> SetBy {
    match origin {
        None => SetBy::Default,
        Some(Origin::Flag) => SetBy::Flag,
        Some(Origin::Environment) => SetBy::Environment,
        Some(Origin::File) => SetBy::File,
    }
}

fn log_level(level: Level) -> LogLevel {
    match level {
        Level::ERROR => LogLevel::Error,
        Level::WARN => LogLevel::Warn,
        Level::DEBUG => LogLevel::Debug,
        Level::TRACE => LogLevel::Trace,
        _ => LogLevel::Info,
    }
}

#[cfg(feature = "discs")]
fn resolve_setting<T: Clone>(
    startup: &Option<(T, Origin)>,
    stored: Option<T>,
    default: T,
) -> Setting<T> {
    if let Some((value, origin)) = startup {
        Setting {
            value: value.clone(),
            set_by: set_by(Some(*origin)),
        }
    } else if let Some(value) = stored {
        Setting {
            value,
            set_by: SetBy::Call,
        }
    } else {
        Setting {
            value: default,
            set_by: SetBy::Default,
        }
    }
}

#[cfg(feature = "discs")]
fn is_empty_ripping_patch(r: &SetRippingSettingsParams) -> bool {
    r.output_dir.is_omit()
        && r.rip_mode.is_none()
        && r.output_format.is_none()
        && r.flac_compression.is_none()
        && r.gap_mode.is_none()
        && r.compute_replaygain.is_none()
        && r.deemphasize.is_none()
        && r.write_cue.is_none()
        && r.write_log.is_none()
        && r.strict_edges.is_none()
        && r.auto_lookup.is_none()
        && r.eject_after_rip.is_none()
        && r.naming_template.is_none()
}

#[cfg(feature = "discs")]
fn validate_ripping_patch(r: &SetRippingSettingsParams, show_paths: bool) -> Result<(), RpcError> {
    if !r.output_dir.is_omit() && !show_paths {
        return Err(RpcError::new(
            ErrorCode::Forbidden,
            "changing ripping.outputDir requires folders:manage",
        ));
    }
    if let Patch::Set(ref dir) = r.output_dir
        && (dir.trim().is_empty() || !Path::new(dir).is_absolute())
    {
        return Err(RpcError::new(
            ErrorCode::Invalid,
            "ripping.outputDir must be an absolute path",
        )
        .with_detail("field", "ripping.outputDir"));
    }
    if let Some(ref template) = r.naming_template {
        validate_naming_template(template).map_err(|why| {
            RpcError::new(ErrorCode::Invalid, why).with_detail("field", "ripping.namingTemplate")
        })?;
    }
    Ok(())
}

impl Core {
    /// Resolves effective ripping settings with strict precedence:
    /// CLI flag -> `RITORNEL_*` env -> `config.toml` -> saved `server_setting`
    /// (`SetBy::Call`) -> default.
    #[cfg(feature = "discs")]
    pub(crate) fn effective_ripping_settings(
        &self,
        stores: &Stores,
        show_paths: bool,
    ) -> Result<RippingSettings, RpcError> {
        let startup = &self.services.start_up.ripping;
        let stored = stores
            .server()
            .ripping_settings()
            .map_err(crate::Error::Store)
            .map_err(super::failed)?;
        let (dir_value, dir_set_by) = if let Some((path, origin)) = &startup.output_dir {
            (
                Some(path.to_string_lossy().into_owned()),
                set_by(Some(*origin)),
            )
        } else if let Patch::Set(ref dir) = stored.output_dir {
            (Some(dir.clone()), SetBy::Call)
        } else {
            (
                self.discs()
                    .default_folder()
                    .map(|p| p.to_string_lossy().into_owned()),
                SetBy::Default,
            )
        };
        Ok(RippingSettings {
            output_dir: OptionalSetting {
                value: if show_paths { dir_value } else { None },
                set_by: dir_set_by,
            },
            rip_mode: resolve_setting(&startup.rip_mode, stored.rip_mode, DiscRipMode::Secure),
            output_format: resolve_setting(
                &startup.output_format,
                stored.output_format,
                DiscOutputFormat::Flac,
            ),
            flac_compression: resolve_setting(
                &startup.flac_compression,
                stored.flac_compression,
                DiscFlacCompression::Best,
            ),
            gap_mode: resolve_setting(&startup.gap_mode, stored.gap_mode, DiscGapMode::Append),
            compute_replaygain: resolve_setting(
                &startup.compute_replaygain,
                stored.compute_replaygain,
                true,
            ),
            deemphasize: resolve_setting(&startup.deemphasize, stored.deemphasize, false),
            write_cue: resolve_setting(&startup.write_cue, stored.write_cue, true),
            write_log: resolve_setting(&startup.write_log, stored.write_log, true),
            strict_edges: resolve_setting(&startup.strict_edges, stored.strict_edges, false),
            auto_lookup: resolve_setting(&startup.auto_lookup, stored.auto_lookup, true),
            eject_after_rip: resolve_setting(
                &startup.eject_after_rip,
                stored.eject_after_rip,
                false,
            ),
            naming_template: resolve_setting(
                &startup.naming_template,
                stored.naming_template,
                "auto".to_owned(),
            ),
        })
    }

    #[cfg(not(feature = "discs"))]
    pub(crate) fn effective_ripping_settings(
        &self,
        _stores: &Stores,
        _show_paths: bool,
    ) -> Result<Option<RippingSettings>, RpcError> {
        Ok(None)
    }

    /// `server.settings`: this server's own, a satellite's included.
    /// `backup_dir.value` and `ripping.output_dir.value` are omitted when
    /// `show_paths` is false.
    pub(super) fn server_settings(
        &self,
        stores: &Stores,
        show_paths: bool,
    ) -> Result<ServerSettings, RpcError> {
        let start_up = &self.services.start_up;
        let origins = start_up.origins;
        let awake = {
            let awake = lock(&self.awake);
            Setting {
                value: awake.setting,
                set_by: if awake.set_by_call {
                    SetBy::Call
                } else {
                    SetBy::Default
                },
            }
        };
        #[cfg(feature = "discs")]
        let ripping = if self.uplink().is_some() {
            None
        } else {
            Some(self.effective_ripping_settings(stores, show_paths)?)
        };
        #[cfg(not(feature = "discs"))]
        let ripping = self.effective_ripping_settings(stores, show_paths)?;
        Ok(ServerSettings {
            ripping,
            transcode: self.transcode_status(stores)?,
            name: Setting {
                value: self.name(),
                set_by: set_by(origins.name),
            },
            awake,
            cache_budget_bytes: Setting {
                value: self.cache_bytes(),
                set_by: set_by(origins.cache_budget),
            },
            listen: Setting {
                value: start_up.listen.into(),
                set_by: set_by(origins.listen),
            },
            log_level: Setting {
                value: log_level(start_up.log_level),
                set_by: set_by(origins.log_level),
            },
            backup_dir: OptionalSetting {
                value: self.backup_place(show_paths),
                set_by: set_by(origins.backup_dir),
            },
        })
    }

    /// `server.setSettings`: the change and its receipt are kept in
    /// `server.db` together, and the server follows it at once.
    pub(super) fn server_set_settings(
        &self,
        stores: &Stores,
        params: &SetServerSettingsParams,
        show_paths: bool,
    ) -> Result<ServerSettingsSet, RpcError> {
        if params.awake.is_none() && params.ripping.is_none() {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "name a setting to change: awake or ripping",
            ));
        }
        if let Some(awake) = params.awake
            && !awake.is_valid()
        {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                format!("minutes are at most {}, a week", Awake::MAX_MINUTES),
            ));
        }
        if let Some(ref ripping) = params.ripping {
            if self.uplink().is_some() {
                return Err(RpcError::new(
                    ErrorCode::Unsupported,
                    "ripping settings are managed on the library hub",
                )
                .with_reason(ErrorReason::HubOnly));
            }
            #[cfg(not(feature = "discs"))]
            {
                let _ = ripping;
                return Err(RpcError::not_built("CD ripping"));
            }
            #[cfg(feature = "discs")]
            {
                if is_empty_ripping_patch(ripping) {
                    return Err(RpcError::new(
                        ErrorCode::Invalid,
                        "ripping must change at least one setting",
                    ));
                }
                validate_ripping_patch(ripping, show_paths)?;
            }
        }
        let command = Command {
            id: params.command_id.into(),
            fingerprint: super::fingerprint::<ServerSetSettings>(params)?,
        };
        let changed = stores
            .server()
            .change_once(
                command,
                ServerSetSettings::NAME,
                SettingChange::ServerSettings {
                    awake: params.awake,
                    ripping: params.ripping.clone(),
                },
            )
            .map_err(crate::Error::Store)
            .map_err(super::failed)?;
        if changed.now && params.awake.is_some() {
            self.follow_stored_awake(stores);
        }
        Ok(ServerSettingsSet {
            receipt: Receipt::done(params.command_id, None),
            settings: self.server_settings(stores, show_paths)?,
        })
    }
}
