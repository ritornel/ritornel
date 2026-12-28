//! A directory presented alongside the host's volumes for desktop development.
//! It goes through the same family detection, reads and writes as a USB disk.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ritornel_sync::device::{Volume, VolumeIdentity};

use super::VolumeHost;

#[derive(Debug)]
pub(crate) struct Invented {
    system: Option<Arc<dyn VolumeHost>>,
    folder: PathBuf,
    ejected: AtomicBool,
}

impl Invented {
    pub(crate) fn new(folder: &Path, system: Option<Arc<dyn VolumeHost>>) -> io::Result<Self> {
        let folder = folder.canonicalize()?;
        if !folder.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        Ok(Self {
            system,
            folder,
            ejected: AtomicBool::new(false),
        })
    }

    fn system(&self) -> io::Result<&dyn VolumeHost> {
        self.system.as_deref().ok_or(io::ErrorKind::NotFound.into())
    }
}

impl VolumeHost for Invented {
    fn volumes(&self) -> Vec<Volume> {
        let mut volumes = self
            .system
            .as_deref()
            .map_or_else(Vec::new, VolumeHost::volumes);
        if !self.ejected.load(Ordering::Acquire)
            && self.folder.is_dir()
            && !volumes.iter().any(|v| self.folder.starts_with(&v.root))
        {
            volumes.push(Volume {
                root: self.folder.clone(),
                identity: VolumeIdentity {
                    serial: Some("invented-player".to_owned()),
                    bytes: Some(30_000_000_000),
                    partition: None,
                },
                filesystem: None,
                removable: true,
                usb: None,
            });
        }
        volumes
    }

    fn eject(&self, volume: &Volume) -> io::Result<()> {
        if volume.root == self.folder {
            self.ejected.store(true, Ordering::Release);
            return Ok(());
        }
        self.system()?.eject(volume)
    }

    fn disk(&self, volume: &Volume) -> io::Result<String> {
        if volume.root == self.folder {
            return Ok("invented-player".into());
        }
        self.system()?.disk(volume)
    }

    fn is_hidden_removable(&self, path: &Path) -> bool {
        self.system
            .as_ref()
            .is_some_and(|host| host.is_hidden_removable(path))
    }

    fn watch(&self, wake: Box<dyn Fn() + Send + Sync>) -> Option<Box<dyn Send>> {
        self.system.as_ref()?.watch(wake)
    }
}
