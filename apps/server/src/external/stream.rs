//! Capabilities live for a loaded or queued track. Dropping its lease also cuts off ongoing transfers.

use ritornel_contract::{Id, hex};
use ritornel_engine::playback::FileFacts;
use std::{
    fmt, io,
    net::{IpAddr, SocketAddr, UdpSocket},
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError, atomic::AtomicU64},
};
use subtle::ConstantTimeEq;
use tokio::sync::watch;

#[derive(Debug, Clone)]
pub(crate) struct StreamFile {
    pub path: PathBuf,
    pub facts: FileFacts,
    pub mime: String,
    pub allowed_audio_ip: IpAddr,
    pub art_id: Option<Id>,
    pub audio_hits: Arc<AtomicU64>,
}

struct Entry {
    secret: [u8; 32],
    file: Arc<StreamFile>,
    ended: watch::Sender<()>,
}

#[derive(Default)]
struct Table {
    entries: Vec<Entry>,
    closed: bool,
}
#[derive(Clone, Default)]
pub(crate) struct StreamTokens(Arc<Mutex<Table>>);

impl fmt::Debug for StreamTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StreamTokens")
    }
}

pub(super) struct Lease {
    tokens: StreamTokens,
    secret: [u8; 32],
}
impl fmt::Debug for Lease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Lease")
    }
}
impl Lease {
    pub(crate) fn url(&self, endpoint: SocketAddr, name: &str) -> String {
        format!(
            "http://{endpoint}/v1/stream/{}/{name}",
            hex::encode(&self.secret)
        )
    }
    /// Admit requests immediately before the device receives the URI.
    pub(super) fn publish(&self, file: Arc<StreamFile>) -> io::Result<()> {
        let mut table = self.tokens.0.lock().unwrap_or_else(PoisonError::into_inner);
        if table.closed {
            return Err(io::Error::other("the listener has stopped"));
        }
        table.entries.push(Entry {
            secret: self.secret,
            file,
            ended: watch::channel(()).0,
        });
        Ok(())
    }
    pub(crate) fn revoke(&self) {
        self.tokens
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .retain(|e| !bool::from(e.secret.ct_eq(&self.secret)));
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.revoke();
    }
}

impl StreamTokens {
    pub(super) fn reserve(&self) -> io::Result<Lease> {
        let mut secret = [0; 32];
        getrandom::fill(&mut secret)
            .map_err(|_| io::Error::other("could not generate a stream token"))?;
        Ok(Lease {
            tokens: self.clone(),
            secret,
        })
    }
    pub(crate) fn lookup(&self, text: &str) -> Option<(Arc<StreamFile>, watch::Receiver<()>)> {
        let secret = crate::media::secret_of(text)?;
        let mut found = None;
        for entry in &self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
        {
            if bool::from(secret.ct_eq(&entry.secret)) {
                found = Some((entry.file.clone(), entry.ended.subscribe()));
            }
        }
        found
    }
    pub(crate) fn shutdown(&self) {
        let mut table = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        table.closed = true;
        table.entries.clear();
    }

    #[cfg(test)]
    pub(crate) fn publish_test_stream(
        &self,
        path: PathBuf,
        endpoint: SocketAddr,
    ) -> (Box<dyn Send>, String) {
        let meta = std::fs::metadata(&path).unwrap();
        let lease = self.reserve().unwrap();
        let grant = Arc::new(StreamFile {
            path,
            facts: FileFacts::of(&meta),
            mime: "audio/flac".into(),
            allowed_audio_ip: endpoint.ip(),
            art_id: None,
            audio_hits: Default::default(),
        });
        lease.publish(grant).unwrap();
        let url = lease.url(endpoint, "track.flac");
        let path = url
            .strip_prefix(&format!("http://{endpoint}"))
            .unwrap()
            .to_owned();
        (Box::new(lease), path)
    }
}

pub(crate) fn hub_lan_ip_for(renderer_ip: IpAddr) -> io::Result<IpAddr> {
    let socket = UdpSocket::bind(if renderer_ip.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })?;
    socket.connect(SocketAddr::new(renderer_ip, 49152))?;
    Ok(socket.local_addr()?.ip())
}
