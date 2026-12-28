//! Little-endian music records. Only generate the two-section music profile.
//! Keep track order, track IDs and 64-bit library IDs separate.
use std::collections::HashSet;
use std::io::{Error, ErrorKind};

use ritornel_device::{DeviceError, ObjectKey, ObjectPath, ObjectUsage, Result, TrackMetadata};

pub(crate) fn invalid() -> DeviceError {
    Error::new(ErrorKind::InvalidData, "inconsistent iPod database").into()
}

pub(crate) fn number(n: usize) -> Result<u32> {
    n.try_into().map_err(|_| invalid())
}

pub(crate) fn read32(data: &[u8], offset: usize) -> Result<u32> {
    let bytes = data.get(offset..offset + 4).ok_or_else(invalid)?;
    Ok(u32::from_le_bytes(bytes.try_into().map_err(|_| invalid())?))
}

pub(crate) fn read64(data: &[u8], offset: usize) -> Result<u64> {
    let bytes = data.get(offset..offset + 8).ok_or_else(invalid)?;
    Ok(u64::from_le_bytes(bytes.try_into().map_err(|_| invalid())?))
}

/// Fixed fields in headers allocated here. No input determines their offsets.
pub(crate) fn write(data: &mut [u8], at: usize, value: &[u8]) {
    let (_, rest) = data.split_at_mut(at);
    let (field, _) = rest.split_at_mut(value.len());
    field.copy_from_slice(value);
}

pub(crate) fn set(data: &mut [u8], at: usize, word: u32) {
    write(data, at, &word.to_le_bytes());
}

pub(crate) fn record(tag: &[u8; 4], len: u32, fields: &[(usize, u32)]) -> Vec<u8> {
    let mut out = vec![0; len as usize];
    write(&mut out, 0, tag);
    set(&mut out, 4, len);
    for &(offset, value) in fields {
        set(&mut out, offset, value);
    }
    out
}

pub(crate) fn finish(mut bytes: Vec<u8>) -> Result<Vec<u8>> {
    let size = number(bytes.len())?;
    set(&mut bytes, 8, size);
    Ok(bytes)
}

pub(crate) fn section(kind: u32, list: &[u8; 4], count: u32, body: &[u8]) -> Result<Vec<u8>> {
    let mut out = record(b"mhsd", 96, &[(12, kind)]);
    out.extend(record(list, 92, &[(8, count)]));
    out.extend(body);
    finish(out)
}

pub(crate) fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn field(kind: u32, text: &str) -> Result<Vec<u8>> {
    let mut out = record(b"mhod", 24, &[(12, kind)]);
    let bytes = utf16(text);
    for n in [1, number(bytes.len())?, 1, 0] {
        out.extend(n.to_le_bytes());
    }
    out.extend(bytes);
    finish(out)
}

/// Read inside the parent's declared length, never scan for four-byte tags in text.
pub(crate) fn take<'a>(data: &mut &'a [u8], tag: &[u8; 4]) -> Result<&'a [u8]> {
    let header = read32(data, 4)? as usize;
    let length = read32(data, 8)? as usize;
    if !data.starts_with(tag) || header < 12 || header > length || length > data.len() {
        return Err(invalid());
    }
    let (this, rest) = data.split_at(length);
    *data = rest;
    Ok(this)
}

pub(crate) fn body(data: &[u8]) -> Result<&[u8]> {
    data.get(read32(data, 4)? as usize..).ok_or_else(invalid)
}

pub(crate) fn list<'a>(section: &'a [u8], tag: &[u8; 4]) -> Result<(u32, &'a [u8])> {
    let data = body(section)?;
    if !data.starts_with(tag) || read32(data, 4)? < 12 {
        return Err(invalid());
    }
    Ok((read32(data, 8)?, body(data)?))
}

#[derive(Clone, Debug)]
pub(crate) struct Track {
    pub(crate) raw: Vec<u8>,
    pub(crate) id: u32,
    pub(crate) dbid: u64,
    pub(crate) path: ObjectPath,
}

impl Track {
    pub(crate) fn key(&self) -> ObjectKey {
        ObjectKey::Persistent(self.dbid.into())
    }

    pub(crate) fn parse(record: &[u8]) -> Result<Self> {
        if read32(record, 4)? < 120 {
            return Err(invalid());
        }
        let mut fields = body(record)?;
        let mut path = None;
        for _ in 0..read32(record, 12)? {
            let item = take(&mut fields, b"mhod")?;
            if read32(item, 12)? != 2 {
                continue;
            }
            let text = body(item)?;
            let len = read32(text, 4)? as usize;
            if path.is_some() || !len.is_multiple_of(2) || read32(text, 0)? != 1 {
                return Err(invalid());
            }
            let units: Vec<_> = text
                .get(16..)
                .and_then(|b| b.get(..len))
                .ok_or_else(invalid)?
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&bytes| u16::from_le_bytes(bytes))
                .collect();
            let name = String::from_utf16(&units).map_err(|_| invalid())?;
            let name = name
                .strip_prefix(':')
                .ok_or_else(invalid)?
                .replace(':', "/");
            if !name.starts_with("iPod_Control/Music/") {
                return Err(invalid());
            }
            path = ObjectPath::new(name);
        }
        if !fields.is_empty() {
            return Err(invalid());
        }
        Ok(Self {
            raw: record.to_vec(),
            id: read32(record, 16)?,
            dbid: read64(record, 112)?,
            path: path.ok_or_else(invalid)?,
        })
    }

    pub(crate) fn mp3(
        id: u32,
        dbid: u64,
        path: ObjectPath,
        meta: &TrackMetadata,
        size: u32,
        rate: u32,
    ) -> Result<Self> {
        let duration = meta.duration_ms.filter(|ms| *ms > 0).ok_or_else(invalid)?;
        let usage = meta.carry.unwrap_or_default();
        let mut out = record(
            b"mhit",
            328,
            &[
                (16, id),
                (20, 1),
                (36, size),
                (40, duration),
                (44, meta.track.unwrap_or_default()),
                (52, meta.year.unwrap_or_default().into()),
                (56, ((u64::from(size) * 8) / u64::from(duration)) as u32),
                (60, rate << 16),
                (80, usage.play_count),
                (84, usage.play_count),
                (92, meta.disc.unwrap_or_default()),
                (136, (rate as f32).to_bits()),
                (208, 1),
            ],
        );
        write(
            &mut out,
            31,
            &[usage.rating.try_into().map_err(|_| invalid())?],
        );
        for at in [112, 168] {
            write(&mut out, at, &dbid.to_le_bytes());
        }
        write(&mut out, 126, &[0xff, 0xff]);
        write(&mut out, 164, &[2]);
        if let Some(cover) = &meta.cover_jpeg {
            write(&mut out, 124, &[1]);
            write(&mut out, 164, &[1]);
            set(&mut out, 128, number(cover.len())?);
        }
        let location = format!(":{}", path.as_str().replace('/', ":"));
        let mut count = 0;
        for (kind, text) in [
            (1, meta.title.as_deref()),
            (2, Some(location.as_str())),
            (3, meta.album.as_deref()),
            (4, meta.artist.as_deref()),
            (5, meta.genre.as_deref()),
            (6, Some("MPEG audio file")),
            (22, meta.album_artist.as_deref()),
        ] {
            if let Some(value) = text {
                out.extend(field(kind, value)?);
                count += 1;
            }
        }
        set(&mut out, 12, count);
        Ok(Self {
            raw: finish(out)?,
            id,
            dbid,
            path,
        })
    }
}

pub(crate) fn tracks(mut data: &[u8]) -> Result<Vec<Track>> {
    let db = take(&mut data, b"mhbd")?;
    if !data.is_empty() || read32(db, 4)? < 24 {
        return Err(invalid());
    }
    let mut sections = body(db)?;
    let mut found = None;
    for _ in 0..read32(db, 20)? {
        let set = take(&mut sections, b"mhsd")?;
        if read32(set, 12)? != 1 {
            continue;
        }
        if found.is_some() {
            return Err(invalid());
        }
        let (count, mut items) = list(set, b"mhlt")?;
        let mut ids = HashSet::new();
        let mut dbids = HashSet::new();
        let mut paths = HashSet::new();
        let mut tracks = Vec::new();
        for _ in 0..count {
            let track = Track::parse(take(&mut items, b"mhit")?)?;
            let path = ritornel_device::mounted::folded(track.path.as_str());
            if track.id == 0
                || track.dbid == 0
                || !ids.insert(track.id)
                || !dbids.insert(track.dbid)
                || !paths.insert(path)
            {
                return Err(invalid());
            }
            tracks.push(track);
        }
        if !items.is_empty() {
            return Err(invalid());
        }
        found = Some(tracks);
    }
    if !sections.is_empty() {
        return Err(invalid());
    }
    found.ok_or_else(invalid)
}

pub(crate) fn music(tracks: &[Track], library: u64) -> Result<Vec<u8>> {
    let count = number(tracks.len())?;
    let mut items = Vec::new();
    let mut master = record(
        b"mhyp",
        184,
        &[(12, 1), (16, count), (20, 1), (28, 2), (40, 1)],
    );
    master.extend(field(1, "Ritornel")?);
    for (index, track) in tracks.iter().enumerate() {
        items.extend(&track.raw);
        let pos = number(index)?;
        let mut link = record(b"mhip", 76, &[(12, 1), (20, pos + 1), (24, track.id)]);
        let mut order = record(b"mhod", 24, &[(12, 100)]);
        order.resize(44, 0);
        set(&mut order, 24, pos);
        link.extend(finish(order)?);
        master.extend(finish(link)?);
    }
    let mut db = record(b"mhbd", 244, &[(12, 1), (16, 0x19), (20, 2)]);
    write(&mut db, 24, &library.to_le_bytes());
    db.extend(section(1, b"mhlt", count, &items)?);
    db.extend(section(2, b"mhlp", 1, &finish(master)?)?);
    finish(db)
}

/// A sidecar describes positions in one exact catalog. These are increments
/// against that catalog, never increments against the previous read.
pub(crate) fn usage(tracks: &[Track], counts: Option<&[u8]>) -> Result<Vec<ObjectUsage>> {
    let entries = if let Some(bytes) = counts {
        let stride = read32(bytes, 8)? as usize;
        let count = read32(bytes, 12)? as usize;
        if !bytes.starts_with(b"mhdp")
            || read32(bytes, 4)? != 96
            || !matches!(stride, 12 | 16 | 20 | 28)
            || count != tracks.len()
            || count.checked_mul(stride).and_then(|n| n.checked_add(96)) != Some(bytes.len())
        {
            return Err(invalid());
        }
        Some((stride, bytes.split_at(96).1))
    } else {
        None
    };
    tracks
        .iter()
        .enumerate()
        .map(|(index, track)| {
            let mut play_count = read32(&track.raw, 80)?;
            let mut rating = u32::from(*track.raw.get(31).ok_or_else(invalid)?);
            if let Some((stride, data)) = entries {
                let row = data
                    .get(index * stride..(index + 1) * stride)
                    .ok_or_else(invalid)?;
                play_count = play_count
                    .checked_add(read32(row, 0)?)
                    .ok_or_else(invalid)?;
                if stride >= 16 {
                    rating = read32(row, 12)?;
                }
            }
            if rating > 100 {
                return Err(invalid());
            }
            Ok(ObjectUsage {
                key: track.key(),
                play_count,
                rating: rating as u16,
            })
        })
        .collect()
}
