//! Playback adapter over `ritornel_audio::decode` supporting partially
//! arrived remote streams (`Arriving`).

use std::ops::{Deref, DerefMut, Range};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use ritornel_audio::decode::{ByteSource, DecodeError};

use crate::arriving::{Arriving, Wait};
use crate::renderer::{FileFacts, RenderError};

pub(crate) use ritornel_audio::decode::{NOT_ARRIVED, OutputSpec};
#[cfg(test)]
pub(crate) use ritornel_audio::gain::{GainTag, GainTags};

/// Playback's open handle to a whole file or a stream that is still arriving.
#[derive(Debug)]
pub(crate) struct Opened {
    path: PathBuf,
    inner: ritornel_audio::decode::Opened,
    arriving: Option<Arc<Arriving>>,
}

#[derive(Debug)]
struct ArrivingBytes {
    path: PathBuf,
    arriving: Arc<Arriving>,
    wait: Arc<Wait>,
}

impl ByteSource for ArrivingBytes {
    fn read_at(&self, buffer: &mut [u8], at: u64) -> std::io::Result<usize> {
        self.arriving.read_at(buffer, at, &self.wait)
    }

    fn unchanged(&self) -> Result<(), DecodeError> {
        let Some(facts) = self.arriving.facts() else {
            return Ok(());
        };
        let meta = self
            .arriving
            .file()
            .metadata()
            .map_err(|error| DecodeError::new("unreadable", error.to_string()))?;
        if FileFacts::of(&meta) == facts {
            Ok(())
        } else {
            Err(DecodeError::new(
                "file_changed",
                format!(
                    "{} is not the file the library last read: its size or time is not the \
                     same. A rescan of its folder reads it again",
                    self.path.display()
                ),
            ))
        }
    }

    fn gave_up(&self) -> bool {
        self.wait.gave_up().is_some()
    }

    fn has(&self, range: Range<u64>) -> bool {
        self.arriving.has(range)
    }
}

impl Opened {
    pub(crate) fn open(path: &Path, expected: Option<FileFacts>) -> Result<Self, RenderError> {
        Ok(Self {
            path: path.to_owned(),
            inner: ritornel_audio::decode::Opened::open(path, expected)?,
            arriving: None,
        })
    }

    pub(crate) fn arriving(
        path: &Path,
        arriving: Arc<Arriving>,
        wait: &Arc<Wait>,
    ) -> Result<Self, RenderError> {
        let len = arriving.size_bytes();
        let bytes = Arc::new(ArrivingBytes {
            path: path.to_owned(),
            arriving: Arc::clone(&arriving),
            wait: Arc::clone(wait),
        });
        let inner = ritornel_audio::decode::Opened::from_bytes(path, bytes, len)?;
        Ok(Self {
            path: path.to_owned(),
            inner,
            arriving: Some(arriving),
        })
    }

    pub(crate) fn unchanged(&self) -> Result<(), RenderError> {
        Ok(self.inner.unchanged()?)
    }
}

/// Playback's decoded stream wrapper carrying the `Wait` used by arriving streams.
#[derive(Debug)]
pub(crate) struct Source {
    inner: ritornel_audio::decode::Source,
    pub(crate) wait: Arc<Wait>,
}

impl Deref for Source {
    type Target = ritornel_audio::decode::Source;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for Source {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl Source {
    #[cfg(test)]
    pub(crate) fn open(path: &Path, start_ms: u64) -> Result<Self, RenderError> {
        Self::of(&Opened::open(path, None)?, start_ms)
    }

    pub(crate) fn of(opened: &Opened, start_ms: u64) -> Result<Self, RenderError> {
        Self::waiting(opened, start_ms, &Arc::default())
    }

    pub(crate) fn waiting(
        opened: &Opened,
        start_ms: u64,
        wait: &Arc<Wait>,
    ) -> Result<Self, RenderError> {
        let inner = match &opened.arriving {
            Some(arriving) => {
                let view = opened.inner.with_bytes(Arc::new(ArrivingBytes {
                    path: opened.path.clone(),
                    arriving: Arc::clone(arriving),
                    wait: Arc::clone(wait),
                }));
                ritornel_audio::decode::Source::of(&view, start_ms)?
            }
            None => ritornel_audio::decode::Source::of(&opened.inner, start_ms)?,
        };
        #[cfg(test)]
        let mut inner = inner;
        #[cfg(test)]
        if opened
            .path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("unreadable-"))
        {
            inner.fail_next_packet();
        }
        Ok(Self {
            inner,
            wait: Arc::clone(wait),
        })
    }

    pub(crate) fn next(&mut self) -> Result<bool, RenderError> {
        Ok(self.inner.next_frames()?)
    }
}

pub(crate) trait Stream {
    fn write(&mut self, frames: &[f32]) -> bool;
    fn next(&mut self) -> Option<(u64, Source)>;
    fn skipped_packets(&mut self, _count: u64) {}
    fn mark(&mut self, _at: u64, _span: u64) {}
}

struct StreamAdapter<'a, S>(&'a mut S);

impl<S: Stream> ritornel_audio::decode::Stream for StreamAdapter<'_, S> {
    fn write(&mut self, frames: &[f32]) -> bool {
        self.0.write(frames)
    }

    fn next(&mut self) -> Option<(u64, ritornel_audio::decode::Source)> {
        self.0.next().map(|(span, source)| (span, source.inner))
    }

    fn skipped_packets(&mut self, count: u64) {
        self.0.skipped_packets(count);
    }

    fn mark(&mut self, at: u64, span: u64) {
        self.0.mark(at, span);
    }
}

pub(crate) fn run_joined(
    source: Source,
    spec: OutputSpec,
    stop: &AtomicBool,
    stream: &mut impl Stream,
) -> Result<(), RenderError> {
    let mut adapter = StreamAdapter(stream);
    Ok(ritornel_audio::decode::run_joined(
        source.inner,
        spec,
        stop,
        &mut adapter,
    )?)
}

#[cfg(test)]
pub(crate) fn run(
    source: Source,
    spec: OutputSpec,
    stop: &AtomicBool,
    write: &mut dyn FnMut(&[f32]) -> bool,
) -> Result<(), RenderError> {
    Ok(ritornel_audio::decode::run(
        source.inner,
        spec,
        stop,
        write,
    )?)
}
