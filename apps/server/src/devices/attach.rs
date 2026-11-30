//! What is attached: the volumes of this machine and the folders on it,
//! matched to the targets the library knows.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ritornel_contract::{
    Id, SyncDeviceActivity, SyncDeviceChange, SyncDeviceKind, SyncDeviceProblemReason,
    SyncDeviceSetup,
};
use ritornel_device::{DeviceDriver, ObjectPath, Token, Volume, VolumeIdentity};
use ritornel_engine::sync::{
    FolderDriver, KnownFolder, NewTarget, SyncTarget, TargetIdentity, find_folder,
};
use ritornel_engine::{Error, LibraryStore, ServerStore, WriteRequest};
use tracing::info;

use super::{Here, log_failed, plan, read};
use crate::dispatch::Core;

/// What a write made as a device appears is called.
const SEEN_METHOD: &str = "devices.record";

/// Looks at every volume and folder, and at each device says whether it is
/// here.
pub(super) fn look(core: &Arc<Core>) {
    if !core.is_hub() || core.synced().stopping() {
        return;
    }
    let devices = core.synced();
    let ejected = super::lock(&devices.ejecting).over;
    let forgotten = super::lock(&devices.forgotten).count;
    let volumes = devices.volumes();
    super::lock(&devices.forgotten)
        .volumes
        .retain(|(at, gone)| {
            *at > forgotten || volumes.iter().any(|volume| volume.identity == *gone)
        });
    // Read before the databases are held: a disk may be slow to answer.
    let families = devices.families();
    let players: Vec<Player> = volumes
        .iter()
        .filter_map(|volume| {
            let driver = families.iter().find(|driver| driver.recognises(volume))?;
            Some((volume.clone(), Arc::clone(driver)))
        })
        .collect();
    let found = core.with_library(|server, library| -> Result<_, Error> {
        let targets = with_new_players(core, library, &players)?;
        let places = targets
            .iter()
            .map(|target| Ok((target.id, place(core, server, target, &volumes, &players)?)))
            .collect::<Result<BTreeMap<Id, Place>, Error>>()?;
        Ok((targets, places))
    });
    let (targets, mut places) = match found {
        Some(Ok(found)) => found,
        Some(Err(failed)) => {
            return tracing::warn!(error = %failed, "the devices could not be looked at");
        }
        None => return,
    };
    for target in targets {
        if let Some(place) = places.remove(&target.id) {
            settle(core, &target, place, ejected);
        }
    }
}

/// A volume that is a player, and its family.
type Player = (Volume, Arc<dyn DeviceDriver>);

/// Where a target is now.
enum Place {
    Here(Box<Here>),
    Away(Option<SyncDeviceProblemReason>),
}

/// Every target, with one for each player attached that was not known.
fn with_new_players(
    core: &Core,
    library: &LibraryStore,
    players: &[Player],
) -> Result<Vec<SyncTarget>, Error> {
    let devices = core.synced();
    let mut targets = library.sync_targets()?;
    for (volume, driver) in players {
        // One with no serial of its own cannot be known again.
        if volume.identity.serial.is_none() || volume.identity.bytes.is_none() {
            continue;
        }
        let known = targets
            .iter()
            .any(|target| is_player_on(target, driver, &volume.identity));
        let forgotten = super::lock(&devices.forgotten)
            .volumes
            .iter()
            .any(|(_, gone)| *gone == volume.identity);
        if known || forgotten {
            continue;
        }
        let description = driver.description();
        let name = volume
            .root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| "Player".to_owned());
        let new = NewTarget {
            kind: SyncDeviceKind::Player,
            family: description.family.to_owned(),
            removable: true,
            name,
            format: player_format(),
            purpose: None,
            cover_px: description.cover_px.iter().copied().max(),
            music_root: plan::MUSIC_ROOT.to_owned(),
            identity: TargetIdentity {
                volume: volume.identity.clone(),
                host: None,
                root: None,
                relative_path: None,
            },
        };
        let written = library.add_sync_target(
            WriteRequest {
                method: SEEN_METHOD,
                command: None,
                client: None,
            },
            new,
        )?;
        info!(device = %written.result_json, family = description.family, "a player is seen for the first time");
        targets = library.sync_targets()?;
    }
    Ok(targets)
}

/// What a player starts with: what it plays as it is, and no more than a
/// CD's bits and rate.
fn player_format() -> ritornel_contract::SyncDeviceFormat {
    ritornel_contract::SyncDeviceFormat::Lossless {
        hi_res: ritornel_contract::SyncDeviceHiRes::Cd,
    }
}

fn is_player_on(
    target: &SyncTarget,
    driver: &Arc<dyn DeviceDriver>,
    volume: &VolumeIdentity,
) -> bool {
    target.kind == SyncDeviceKind::Player
        && target.family == driver.description().family
        && target.identities.iter().any(|one| one.volume == *volume)
}

/// Where a target is.
fn place(
    core: &Core,
    server: &ServerStore,
    target: &SyncTarget,
    volumes: &[Volume],
    players: &[Player],
) -> Result<Place, Error> {
    if target.kind == SyncDeviceKind::Player {
        let here = players
            .iter()
            .find(|(volume, driver)| is_player_on(target, driver, &volume.identity))
            .map(|(volume, driver)| Here {
                volume: volume.clone(),
                driver: Arc::clone(driver),
            });
        return Ok(here.map_or(Place::Away(None), |here| Place::Here(Box::new(here))));
    }
    let driver: Arc<dyn DeviceDriver> = Arc::new(FolderDriver::new(
        plan::folder_plays(target),
        core.synced().eject(),
    ));
    let Some(identity) = target.identities.first() else {
        return Ok(Place::Away(Some(SyncDeviceProblemReason::RootUnbound)));
    };
    let Some(root) = identity.root else {
        return Ok(Place::Away(Some(SyncDeviceProblemReason::RootUnbound)));
    };
    if let Some(relative) = &identity.relative_path {
        let Some((path, volume)) = removable_folder(target, root, identity, relative, volumes)
        else {
            return Ok(Place::Away(None));
        };
        // Its place here follows the volume, wherever that is mounted.
        if server.sync_root(root)?.as_deref() != Some(&path) {
            server.bind_sync_root(root, &path)?;
        }
        return Ok(Place::Here(Box::new(Here {
            volume: Volume {
                root: path,
                ..volume
            },
            driver,
        })));
    }
    let bound = server
        .sync_folder(target.id, root)?
        .filter(|path| path.is_dir());
    let (Some(path), Some(true)) = (bound, identity.host.map(|host| host == core.server_id()))
    else {
        return Ok(Place::Away(Some(SyncDeviceProblemReason::RootUnbound)));
    };
    Ok(Place::Here(Box::new(Here {
        volume: Volume {
            root: path,
            identity: VolumeIdentity::default(),
            filesystem: None,
            removable: false,
            usb: None,
        },
        driver,
    })))
}

/// A removable folder on the volume it is known by: where its marker names
/// it, or where it was, with a marker that says it begins again.
fn removable_folder(
    target: &SyncTarget,
    root: Token,
    identity: &TargetIdentity,
    relative: &str,
    volumes: &[Volume],
) -> Option<(PathBuf, Volume)> {
    let known = KnownFolder {
        target: Token(*target.id.as_bytes()),
        root,
        volume: identity.volume.clone(),
        relative_path: relative.to_owned(),
    };
    let of = |path: &Path| {
        volumes
            .iter()
            .find(|volume| volume.identity == identity.volume && path.starts_with(&volume.root))
            .cloned()
    };
    if let Some(path) = find_folder(&known, volumes)
        && let Some(volume) = of(&path)
    {
        return Some((path, volume));
    }
    let volume = volumes
        .iter()
        .find(|volume| volume.identity == identity.volume)?;
    // Where it was, reached through no link, as the marker would have been.
    let mut path = volume.root.clone();
    for part in relative.split('/').filter(|part| !part.is_empty()) {
        path = ObjectPath::new(part)?.under(&path)?;
        let found = std::fs::symlink_metadata(&path).ok()?;
        if !found.file_type().is_dir() {
            return None;
        }
    }
    path.is_dir().then(|| (path, volume.clone()))
}

/// Says where a target is, and reads it if it has just come. `ejected` is how
/// many ejects were over as it was looked for.
fn settle(core: &Arc<Core>, target: &SyncTarget, place: Place, ejected: u64) {
    let devices = core.synced();
    // Forgotten as it was looked for.
    let Some(device) = devices.known_still(target.id) else {
        return;
    };
    let now = core.now_ms();
    match place {
        Place::Here(here) => {
            let here = *here;
            // Clear any prior clean-eject timestamp and open-eject rows BEFORE
            // publishing `state.here = Some(here)` for a new arrival, so a
            // concurrent `devices.eject` on the new arrival cannot race with
            // and lose its rows to a delayed clear.
            let arriving = {
                let ejecting = super::lock(&devices.ejecting);
                if devices.is_leaving(&ejecting.disks, &here.volume)
                    || (here.volume.removable && ejecting.over != ejected)
                {
                    return;
                }
                let state = device.state();
                if state.activity() == SyncDeviceActivity::Ejecting {
                    return;
                }
                !state.here.as_ref().is_some_and(|there| {
                    there.volume.root == here.volume.root
                        && there.volume.identity == here.volume.identity
                })
            };
            if arriving {
                let _ = core.with_library(|server, _| {
                    if let Err(failed) = server.clear_sync_ejected_at(target.id) {
                        log_failed(
                            target.id,
                            "could not clear eject timestamp on attach",
                            &failed,
                        );
                    }
                });
            }
            let (came, unread) = {
                let ejecting = super::lock(&devices.ejecting);
                // It goes, or may have gone: it is looked for again as the
                // eject ends.
                if devices.is_leaving(&ejecting.disks, &here.volume)
                    || (here.volume.removable && ejecting.over != ejected)
                {
                    return;
                }
                let mut state = device.state();
                if state.activity() == SyncDeviceActivity::Ejecting {
                    return;
                }
                let same = state.here.as_ref().is_some_and(|there| {
                    there.volume.root == here.volume.root
                        && there.volume.identity == here.volume.identity
                });
                if same {
                    // What a folder plays follows what it is for.
                    state.here = Some(here);
                    (false, state.read.is_none() && state.trouble.is_none())
                } else {
                    state.here = Some(here);
                    state.arrivals += 1;
                    state.since_ms = Some(now);
                    state.problem = None;
                    state.read = None;
                    state.trouble = None;
                    (true, true)
                }
            };
            let wanted = target.setup != SyncDeviceSetup::Ignored;
            if !came {
                // What was read of it is let go of and it is here still, as
                // after an eject that failed.
                if unread && wanted {
                    read::start(core, &device, read::Trigger::Again);
                }
                return;
            }
            info!(device = %target.id, name = %target.name, "a device is attached");
            devices.changed(&device, &[SyncDeviceChange::State]);
            if wanted {
                read::start(core, &device, read::Trigger::Attached);
            }
        }
        Place::Away(problem) => {
            let (went, said, first, running) = {
                let mut state = device.state();
                let went = state.here.take().is_some();
                if went {
                    state.since_ms = Some(now);
                    state.read = None;
                    state.trouble = None;
                }
                let said = state.problem != problem;
                state.problem = problem;
                (
                    went,
                    said,
                    !std::mem::replace(&mut state.looked, true),
                    state.run.is_some(),
                )
            };
            if went {
                info!(device = %target.id, name = %target.name, "a device is away");
            }
            if went || said {
                devices.changed(&device, &[SyncDeviceChange::State]);
            }
            if (went || first) && !running {
                let _ = core.with_library(|server, library| {
                    if let Err(failed) = plan::replan(core, server, library, &device) {
                        log_failed(
                            device.id,
                            "a device that is away could not be planned",
                            &failed,
                        );
                    }
                });
            }
        }
    }
}
