//! Click-wheel cover frames and ArtworkDB. Every image has a track link, but
//! tracks with the same cover may share the bytes in both thumbnail files.
use image::{ImageFormat, imageops::FilterType};
use ritornel_device::Result;

use crate::catalog::{body, finish, invalid, list, number, record, section, take, utf16};
use crate::catalog::{read64, set, write};
use crate::model::Frames;

pub(crate) const DB: &str = "iPod_Control/Artwork/ArtworkDB";

pub(crate) fn path(format: u32) -> String {
    format!("iPod_Control/Artwork/F{format}_1.ithmb")
}

pub(crate) fn encode(formats: Frames, jpeg: &[u8]) -> Result<[Vec<u8>; 2]> {
    let image =
        image::load_from_memory_with_format(jpeg, ImageFormat::Jpeg).map_err(|_| invalid())?;
    Ok(formats.map(|(_, size)| {
        let thumb = image
            .resize_to_fill(size, size, FilterType::Triangle)
            .to_rgb8();
        let mut out = Vec::with_capacity((size * size * 2) as usize);
        for pixel in thumb.pixels() {
            let [r, g, b] = pixel.0.map(u16::from);
            let value = ((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3);
            out.extend(value.to_le_bytes());
        }
        out
    }))
}

fn reference(format: u32, size: u32, offset: u32) -> Result<Vec<u8>> {
    let len = size * size * 2;
    let mut file = record(b"mhod", 24, &[(12, 3)]);
    let name = utf16(&format!(":F{format}_1.ithmb"));
    file.extend(number(name.len())?.to_le_bytes());
    file.extend(2u32.to_le_bytes());
    file.extend([0; 4]);
    file.extend(name);
    let aligned = file.len().next_multiple_of(4);
    let pad = (aligned - file.len()) as u8;
    write(&mut file, 15, &[pad]);
    file.resize(aligned, 0);
    let mut frame = record(
        b"mhni",
        76,
        &[
            (12, 1),
            (16, format),
            (20, offset),
            (24, len),
            (32, size << 16 | size),
            (40, len),
        ],
    );
    frame.extend(finish(file)?);
    let mut link = record(b"mhod", 24, &[(12, 2)]);
    link.extend(finish(frame)?);
    finish(link)
}

pub(crate) fn update(
    formats: Frames,
    old: Option<&[u8]>,
    dbid: u64,
    bytes: u32,
    offsets: [u32; 2],
) -> Result<Vec<u8>> {
    let (count, mut images) = if let Some(mut db) = old {
        let header = take(&mut db, b"mhfd")?;
        let mut sets = body(header)?;
        let (n, existing) = list(take(&mut sets, b"mhsd")?, b"mhli")?;
        if n as usize > existing.len() / 28
            || !db.is_empty()
            || database(formats, n, existing)? != header
        {
            return Err(invalid());
        }
        let mut rest = existing;
        let mut kept = Vec::new();
        let mut count = 0;
        for _ in 0..n {
            let item = take(&mut rest, b"mhii")?;
            if read64(item, 20)? != dbid {
                let at = kept.len();
                kept.extend(item);
                set(&mut kept, at + 16, 64 + count);
                count += 1;
            }
        }
        if !rest.is_empty() {
            return Err(invalid());
        }
        (count, kept)
    } else {
        (0, Vec::new())
    };
    let mut entry = record(b"mhii", 152, &[(12, 2), (16, 64 + count), (48, bytes)]);
    write(&mut entry, 20, &dbid.to_le_bytes());
    for ((format, size), offset) in formats.into_iter().zip(offsets) {
        entry.extend(reference(format, size, offset)?);
    }
    images.extend(finish(entry)?);
    database(formats, count + 1, &images)
}

// Only this layout can be extended without losing other sections.
fn database(formats: Frames, count: u32, images: &[u8]) -> Result<Vec<u8>> {
    let mut files = Vec::new();
    for (format, size) in formats {
        files.extend(finish(record(
            b"mhif",
            124,
            &[(16, format), (20, size * size * 2)],
        ))?);
    }
    let mut result = record(b"mhfd", 132, &[(16, 2), (20, 3), (28, 64 + count), (48, 2)]);
    result.extend(section(1, b"mhli", count, images)?);
    result.extend(section(2, b"mhla", 0, &[])?);
    result.extend(section(3, b"mhlf", 2, &files)?);
    finish(result)
}
