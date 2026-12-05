//! In-memory Zune MTPZ responder implementing [`PtpTransport`] and offline
//! tests for [`crate::session::ZuneSession`].

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use ritornel_device::{
    Authority, CarryUsage, Close, DeviceError, DeviceSession, Digest, Expected, InventoryScope,
    Logging, Marker, MtpEndpoint, ObjectDbStorage, ObjectKey, ObjectPath, PlayCounterSource,
    Progress, Put, Replaces, Result, RootMarker, SAMPLE_BYTES, Signature, Token, TrackMetadata,
};

use crate::mtpz::{aes128_cmac_single_block, build_test_device_response};
use crate::proto::{
    DEV_PROP_FRIENDLY_NAME, DEV_PROP_SESSION_INITIATOR, FMT_ABSTRACT_ARTIST,
    FMT_ABSTRACT_AUDIO_ALBUM, FMT_MP3, FMT_UNDEFINED, OP_ENABLE_TRUSTED_FILES_OPS,
    OP_END_TRUSTED_APP_SESSION, OP_GET_OBJECT_PROP_LIST, OP_GET_OBJECT_REFERENCES,
    OP_GET_WMDRMPD_APP_RESPONSE, OP_SEND_OBJECT_PROP_LIST, OP_SEND_WMDRMPD_APP_REQUEST,
    OP_SET_OBJECT_PROP_LIST, OP_SET_OBJECT_REFERENCES, PROP_ARTIST, PROP_NAME,
    PROP_OBJECT_FILE_NAME, PROP_OBJECT_SIZE, PROP_PUOID, PROP_RATING, PROP_SAMPLE_DATA,
    PROP_SAMPLE_FORMAT, PROP_TRACK, PROP_USE_COUNT, PROP_ZUNE_ARTIST_ID, PROP_ZUNE_OWNERSHIP_TOKEN,
    PropListBuilder, PropValue, PtpDeviceInfo, PtpObjectInfo, PtpStorageInfo, PtpTransport,
    RESP_INVALID_OBJECT_HANDLE, RESP_OK, RESP_OPERATION_NOT_SUPPORTED, RESP_STORE_FULL,
    UPLOAD_CHUNK_BYTES, drive_upload_stream, encode_auint8, encode_u32_array, parse_auint8,
    parse_prop_list, parse_u32_array,
};
use crate::session::{
    ROOT_MARKER_FILENAME, ZuneSession, ritornel_album_token, ritornel_artist_token,
    ritornel_root_prefix,
};

const STORAGE_ID: u32 = 0x0001_0001;

#[derive(Debug, Clone)]
struct FakeObject {
    format: u16,
    parent: u32,
    filename: String,
    puoid: u128,
    bytes: Vec<u8>,
    props: BTreeMap<u16, PropValue>,
    refs: Vec<u32>,
}

#[derive(Debug)]
struct FakeState {
    info: PtpDeviceInfo,
    friendly_name: Option<String>,
    max_capacity: u64,
    objects: BTreeMap<u32, FakeObject>,
    next_handle: u32,
    next_puoid: u128,
    // Handshake state per connection
    initiator: Option<String>,
    pending_mac_hash: Option<[u8; 32]>,
    pending_response: Option<Vec<u8>>,
    confirmed: bool,
    trusted: bool,
    pending_upload: Option<u32>,
    // Configurable firmware quirks & fault injection
    rewrite_mp3_filenames: bool,
    zero_bulk_object_size: bool,
    auto_gc_empty_albums: bool,
    fail_next_send_object: Option<io::ErrorKind>,
    corrupt_next_upload: bool,
    fail_next_set_refs: bool,
    fail_next_delete: Option<u16>,
    fail_next_send_prop_list_code: Option<u16>,
    force_next_created_handle: Option<u32>,
    fail_next_get_object_handles: bool,
    omit_bulk_usage_for: Vec<u32>,
    inject_spurious_puoid_in_album_tokens: bool,
    vanish_album_on_get_refs: Option<u32>,
    short_read_next_partial: bool,
    drop_carried_usage_on_send: bool,
    reject_carried_usage_prop_writes: bool,
    closed_sessions: u32,
    deleted_handles: Vec<u32>,
}

impl Default for FakeState {
    fn default() -> Self {
        Self {
            info: PtpDeviceInfo {
                manufacturer: "Microsoft".to_owned(),
                model: "Zune".to_owned(),
                device_version: "03.30.00039.00-00435".to_owned(),
                serial_number: "00000000-0000-0000-0000-000000000042".to_owned(),
                supports_abstract_artist: false,
                playback_formats: vec![FMT_UNDEFINED, FMT_MP3, FMT_ABSTRACT_AUDIO_ALBUM, 0xb901],
            },
            friendly_name: Some("Travel Zune".to_owned()),
            max_capacity: 8 * 1024 * 1024,
            objects: BTreeMap::new(),
            next_handle: 0x0001_0001,
            next_puoid: 0x1000_0000_0000_0001,
            initiator: None,
            pending_mac_hash: None,
            pending_response: None,
            confirmed: false,
            trusted: false,
            pending_upload: None,
            rewrite_mp3_filenames: true,
            zero_bulk_object_size: false,
            auto_gc_empty_albums: true,
            fail_next_send_object: None,
            corrupt_next_upload: false,
            fail_next_set_refs: false,
            fail_next_delete: None,
            fail_next_send_prop_list_code: None,
            force_next_created_handle: None,
            fail_next_get_object_handles: false,
            omit_bulk_usage_for: Vec::new(),
            inject_spurious_puoid_in_album_tokens: false,
            vanish_album_on_get_refs: None,
            short_read_next_partial: false,
            drop_carried_usage_on_send: false,
            reject_carried_usage_prop_writes: false,
            closed_sessions: 0,
            deleted_handles: Vec::new(),
        }
    }
}

impl FakeState {
    fn used_bytes(&self) -> u64 {
        self.objects
            .values()
            .map(|o| {
                let cover_len = match o.props.get(&PROP_SAMPLE_DATA) {
                    Some(PropValue::Bytes(b)) => b.len() as u64,
                    _ => 0,
                };
                o.bytes.len() as u64 + cover_len
            })
            .sum()
    }

    fn free_bytes(&self) -> u64 {
        self.max_capacity.saturating_sub(self.used_bytes())
    }

    fn alloc_handle(&mut self) -> u32 {
        let h = self.next_handle;
        self.next_handle += 1;
        h
    }

    fn alloc_puoid(&mut self) -> u128 {
        let p = self.next_puoid;
        self.next_puoid += 1;
        p
    }

    fn add_artist(&mut self, name: &str, token: u128) -> u32 {
        let handle = self.alloc_handle();
        let puoid = self.alloc_puoid();
        let mut props = BTreeMap::new();
        props.insert(PROP_PUOID, PropValue::U128(puoid));
        props.insert(PROP_NAME, PropValue::Str(name.to_owned()));
        props.insert(PROP_ZUNE_OWNERSHIP_TOKEN, PropValue::U128(token));
        self.objects.insert(
            handle,
            FakeObject {
                format: FMT_ABSTRACT_ARTIST,
                parent: 0,
                filename: format!("{name}.art"),
                puoid,
                bytes: Vec::new(),
                props,
                refs: Vec::new(),
            },
        );
        handle
    }

    fn zune_hd() -> (Self, u32) {
        let mut state = Self::default();
        state.info.device_version = "04.05.00114.00-04.05.00114.00-04.05.00114.00".to_owned();
        state.info.supports_abstract_artist = true;
        state.info.playback_formats = vec![
            FMT_UNDEFINED,
            0x3001, // Association
            FMT_MP3,
            0x3801, // JPEG
            FMT_ABSTRACT_ARTIST,
            0xb901, // WMA
            0xb903, // AAC
            FMT_ABSTRACT_AUDIO_ALBUM,
            0xba05, // AbstractAudioVideoPlaylist (no ArtistId)
        ];
        let unknown_artist = state.add_artist("Unknown Artist", 0);
        (state, unknown_artist)
    }

    fn add_mp3(
        &mut self,
        filename: &str,
        bytes: Vec<u8>,
        play_count: u32,
        rating: u16,
    ) -> (u32, u128) {
        let handle = self.alloc_handle();
        let puoid = self.alloc_puoid();
        let mut props = BTreeMap::new();
        props.insert(PROP_PUOID, PropValue::U128(puoid));
        props.insert(PROP_USE_COUNT, PropValue::U32(play_count));
        props.insert(PROP_RATING, PropValue::U16(rating));
        props.insert(PROP_OBJECT_FILE_NAME, PropValue::Str(filename.to_owned()));
        self.objects.insert(
            handle,
            FakeObject {
                format: FMT_MP3,
                parent: 0,
                filename: filename.to_owned(),
                puoid,
                bytes,
                props,
                refs: Vec::new(),
            },
        );
        (handle, puoid)
    }

    fn add_album_with_token(
        &mut self,
        token: u128,
        name: &str,
        artist: &str,
        cover: &[u8],
        refs: Vec<u32>,
    ) -> u32 {
        let handle = self.alloc_handle();
        let puoid = self.alloc_puoid();
        let mut props = BTreeMap::new();
        props.insert(PROP_PUOID, PropValue::U128(puoid));
        props.insert(PROP_ZUNE_OWNERSHIP_TOKEN, PropValue::U128(token));
        props.insert(PROP_NAME, PropValue::Str(name.to_owned()));
        props.insert(PROP_ARTIST, PropValue::Str(artist.to_owned()));
        props.insert(PROP_SAMPLE_DATA, PropValue::Bytes(cover.to_vec()));
        self.objects.insert(
            handle,
            FakeObject {
                format: FMT_ABSTRACT_AUDIO_ALBUM,
                parent: 0,
                filename: format!("{name}.alb"),
                puoid,
                bytes: Vec::new(),
                props,
                refs,
            },
        );
        handle
    }

    fn add_unmanaged_album(
        &mut self,
        name: &str,
        artist: &str,
        cover: &[u8],
        refs: Vec<u32>,
    ) -> u32 {
        self.add_album_with_token(0, name, artist, cover, refs)
    }

    fn apply_mp3_rewrite(&mut self, handle: u32) {
        if !self.rewrite_mp3_filenames {
            return;
        }
        let Some(obj) = self.objects.get_mut(&handle) else {
            return;
        };
        if obj.format != FMT_MP3 {
            return;
        }
        let title = match obj.props.get(&PROP_NAME) {
            Some(PropValue::Str(s)) if !s.is_empty() => s.clone(),
            _ => return,
        };
        let track = match obj.props.get(&PROP_TRACK) {
            Some(PropValue::U16(t)) => *t,
            _ => 0,
        };
        obj.filename = if track > 0 {
            format!("{track:02} {title}.mp3")
        } else {
            format!("{title}.mp3")
        };
        obj.props
            .insert(PROP_OBJECT_FILE_NAME, PropValue::Str(obj.filename.clone()));
    }
}

#[derive(Debug, Clone)]
struct FakeTransport {
    state: Arc<Mutex<FakeState>>,
}

impl FakeTransport {
    fn new(state: Arc<Mutex<FakeState>>) -> Self {
        Self { state }
    }

    fn require_trusted(state: &FakeState) -> Result<()> {
        if state.trusted {
            Ok(())
        } else {
            Err(DeviceError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "MTPZ session not unlocked",
            )))
        }
    }
}

impl PtpTransport for FakeTransport {
    fn get_device_info(&mut self) -> Result<PtpDeviceInfo> {
        Ok(self.state.lock().unwrap().info.clone())
    }

    fn get_device_prop_string(&mut self, prop: u16) -> Result<Option<String>> {
        let state = self.state.lock().unwrap();
        match prop {
            DEV_PROP_FRIENDLY_NAME => Ok(state.friendly_name.clone()),
            DEV_PROP_SESSION_INITIATOR => Ok(state.initiator.clone()),
            _ => Ok(None),
        }
    }

    fn set_device_prop_string(&mut self, prop: u16, value: &str) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        match prop {
            DEV_PROP_SESSION_INITIATOR => {
                state.initiator = Some(value.to_owned());
                Ok(())
            }
            DEV_PROP_FRIENDLY_NAME => {
                state.friendly_name = Some(value.to_owned());
                Ok(())
            }
            _ => Err(DeviceError::Unsupported),
        }
    }

    fn get_storage_ids(&mut self) -> Result<Vec<u32>> {
        let state = self.state.lock().unwrap();
        Self::require_trusted(&state)?;
        Ok(vec![STORAGE_ID])
    }

    fn get_storage_info(&mut self, storage: u32) -> Result<PtpStorageInfo> {
        let state = self.state.lock().unwrap();
        Self::require_trusted(&state)?;
        assert_eq!(storage, STORAGE_ID);
        Ok(PtpStorageInfo {
            max_capacity: state.max_capacity,
            free_space_bytes: state.free_bytes(),
            description: "Zune Storage".to_owned(),
            volume_identifier: "ZUNE-VOL".to_owned(),
        })
    }

    fn get_object_handles(
        &mut self,
        _storage: u32,
        format: Option<u16>,
        parent: Option<u32>,
    ) -> Result<Vec<u32>> {
        let mut state = self.state.lock().unwrap();
        Self::require_trusted(&state)?;
        if state.fail_next_get_object_handles {
            state.fail_next_get_object_handles = false;
            return Err(DeviceError::Io(io::Error::other(
                "injected handles failure",
            )));
        }
        Ok(state
            .objects
            .iter()
            .filter(|(_, obj)| {
                format.is_none_or(|f| obj.format == f) && parent.is_none_or(|p| obj.parent == p)
            })
            .map(|(h, _)| *h)
            .collect())
    }

    fn get_object_info(&mut self, handle: u32) -> Result<PtpObjectInfo> {
        let state = self.state.lock().unwrap();
        Self::require_trusted(&state)?;
        let obj = state.objects.get(&handle).ok_or(DeviceError::NotFound)?;
        Ok(PtpObjectInfo {
            format: obj.format,
            size: obj.bytes.len() as u64,
            parent: obj.parent,
            filename: obj.filename.clone(),
        })
    }

    fn get_object(&mut self, handle: u32) -> Result<Vec<u8>> {
        let state = self.state.lock().unwrap();
        Self::require_trusted(&state)?;
        let obj = state.objects.get(&handle).ok_or(DeviceError::NotFound)?;
        Ok(obj.bytes.clone())
    }

    fn get_partial_object(&mut self, handle: u32, offset: u32, max_bytes: u32) -> Result<Vec<u8>> {
        let mut state = self.state.lock().unwrap();
        Self::require_trusted(&state)?;
        let short = state.short_read_next_partial;
        state.short_read_next_partial = false;
        let obj = state.objects.get(&handle).ok_or(DeviceError::NotFound)?;
        let start = (offset as usize).min(obj.bytes.len());
        let mut end = start
            .saturating_add(max_bytes as usize)
            .min(obj.bytes.len());
        if short && end > start {
            end -= 1;
        }
        Ok(obj.bytes[start..end].to_vec())
    }

    fn send_object_info(
        &mut self,
        _storage: u32,
        parent: u32,
        format: u16,
        size: u32,
        filename: &str,
    ) -> Result<u32> {
        let mut state = self.state.lock().unwrap();
        Self::require_trusted(&state)?;
        if u64::from(size) > state.free_bytes() {
            return Err(DeviceError::NoSpace);
        }
        let handle = state.alloc_handle();
        let puoid = state.alloc_puoid();
        let mut props = BTreeMap::new();
        props.insert(PROP_PUOID, PropValue::U128(puoid));
        props.insert(PROP_OBJECT_FILE_NAME, PropValue::Str(filename.to_owned()));
        state.objects.insert(
            handle,
            FakeObject {
                format,
                parent,
                filename: filename.to_owned(),
                puoid,
                bytes: Vec::with_capacity(size as usize),
                props,
                refs: Vec::new(),
            },
        );
        state.pending_upload = Some(handle);
        Ok(handle)
    }

    fn send_object_bytes(&mut self, data: &[u8]) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        Self::require_trusted(&state)?;
        let handle = state
            .pending_upload
            .take()
            .ok_or_else(|| DeviceError::Io(io::Error::other("no pending SendObject")))?;
        if let Some(obj) = state.objects.get_mut(&handle) {
            obj.bytes = data.to_vec();
        }
        Ok(())
    }

    fn send_object_stream(
        &mut self,
        reader: &mut dyn Read,
        expected_bytes: u64,
        expected_digest: Digest,
        progress: &dyn Progress,
    ) -> Result<()> {
        let handle = {
            let mut state = self.state.lock().unwrap();
            Self::require_trusted(&state)?;
            let handle = state
                .pending_upload
                .take()
                .ok_or_else(|| DeviceError::Io(io::Error::other("no pending SendObject")))?;
            if let Some(kind) = state.fail_next_send_object.take() {
                return Err(DeviceError::Io(io::Error::new(
                    kind,
                    "injected send failure",
                )));
            }
            handle
        };
        let state = Arc::clone(&self.state);
        drive_upload_stream(
            reader,
            expected_bytes,
            expected_digest,
            progress,
            |mut stream| async move {
                let mut data = Vec::with_capacity(expected_bytes as usize);
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.map_err(DeviceError::Io)?;
                    data.extend_from_slice(&chunk);
                }
                let mut state = state.lock().unwrap();
                if state.corrupt_next_upload {
                    state.corrupt_next_upload = false;
                    if let Some(first) = data.first_mut() {
                        *first ^= 0xff;
                    }
                }
                if let Some(obj) = state.objects.get_mut(&handle) {
                    obj.bytes = data;
                }
                Ok(())
            },
            |err| err,
        )
    }

    fn delete_object(&mut self, handle: u32) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        Self::require_trusted(&state)?;
        state.deleted_handles.push(handle);
        if let Some(code) = state.fail_next_delete.take() {
            return crate::proto::check_response(code, "injected DeleteObject");
        }
        state
            .objects
            .remove(&handle)
            .map(|_| ())
            .ok_or(DeviceError::NotFound)
    }

    fn set_object_prop_value(&mut self, handle: u32, prop: u16, data: &[u8]) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        Self::require_trusted(&state)?;
        let reject_usage = state.reject_carried_usage_prop_writes;
        let obj = state
            .objects
            .get_mut(&handle)
            .ok_or(DeviceError::NotFound)?;
        match prop {
            PROP_SAMPLE_FORMAT => {
                let code = u16::from_le_bytes(data.try_into().unwrap());
                obj.props.insert(prop, PropValue::U16(code));
            }
            PROP_SAMPLE_DATA => {
                let bytes = parse_auint8(data)?;
                obj.props.insert(prop, PropValue::Bytes(bytes));
            }
            PROP_USE_COUNT => {
                if !reject_usage {
                    let count = u32::from_le_bytes(data.try_into().unwrap());
                    obj.props.insert(prop, PropValue::U32(count));
                }
            }
            PROP_RATING => {
                if !reject_usage {
                    let rating = u16::from_le_bytes(data.try_into().unwrap());
                    obj.props.insert(prop, PropValue::U16(rating));
                }
            }
            _ => {
                obj.props.insert(prop, PropValue::Bytes(data.to_vec()));
            }
        }
        Ok(())
    }

    fn get_object_prop_value(&mut self, handle: u32, prop: u16) -> Result<Vec<u8>> {
        let state = self.state.lock().unwrap();
        Self::require_trusted(&state)?;
        let obj = state.objects.get(&handle).ok_or(DeviceError::NotFound)?;
        match prop {
            PROP_PUOID => Ok(obj.puoid.to_le_bytes().to_vec()),
            PROP_USE_COUNT => {
                let c = match obj.props.get(&PROP_USE_COUNT) {
                    Some(PropValue::U32(v)) => *v,
                    _ => 0,
                };
                Ok(c.to_le_bytes().to_vec())
            }
            PROP_RATING => {
                let r = match obj.props.get(&PROP_RATING) {
                    Some(PropValue::U16(v)) => *v,
                    _ => 0,
                };
                Ok(r.to_le_bytes().to_vec())
            }
            PROP_ZUNE_OWNERSHIP_TOKEN => {
                let token = match obj.props.get(&PROP_ZUNE_OWNERSHIP_TOKEN) {
                    Some(PropValue::U128(v)) => *v,
                    _ => 0,
                };
                Ok(token.to_le_bytes().to_vec())
            }
            PROP_ZUNE_ARTIST_ID => {
                if obj.format == 0xba05 {
                    return Err(DeviceError::Unsupported);
                }
                let id = match obj.props.get(&PROP_ZUNE_ARTIST_ID) {
                    Some(PropValue::U32(v)) => *v,
                    _ => 0,
                };
                Ok(id.to_le_bytes().to_vec())
            }
            PROP_SAMPLE_DATA => {
                let bytes = match obj.props.get(&PROP_SAMPLE_DATA) {
                    Some(PropValue::Bytes(b)) => b.as_slice(),
                    _ => &[],
                };
                Ok(encode_auint8(bytes))
            }
            _ => Err(DeviceError::Unsupported),
        }
    }

    fn execute(&mut self, op: u16, params: &[u32]) -> Result<(u16, Vec<u32>)> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match op {
            OP_END_TRUSTED_APP_SESSION => {
                state.trusted = false;
                state.confirmed = false;
                state.pending_mac_hash = None;
                state.pending_response = None;
                Ok((RESP_OK, Vec::new()))
            }
            OP_ENABLE_TRUSTED_FILES_OPS => {
                if !state.confirmed {
                    return Ok((0x2002, Vec::new()));
                }
                let hash = state.pending_mac_hash.unwrap();
                let key: [u8; 16] = hash[..16].try_into().unwrap();
                let mch = aes128_cmac_single_block(&key, &hash[16..20])?;
                let expected = [
                    u32::from_be_bytes(mch[0..4].try_into().unwrap()),
                    u32::from_be_bytes(mch[4..8].try_into().unwrap()),
                    u32::from_be_bytes(mch[8..12].try_into().unwrap()),
                    u32::from_be_bytes(mch[12..16].try_into().unwrap()),
                ];
                if params == expected {
                    state.trusted = true;
                    Ok((RESP_OK, Vec::new()))
                } else {
                    Ok((0x2002, Vec::new()))
                }
            }
            _ => Err(DeviceError::Unsupported),
        }
    }

    fn execute_with_send(
        &mut self,
        op: u16,
        params: &[u32],
        data: &[u8],
    ) -> Result<(u16, Vec<u32>)> {
        let mut state = self.state.lock().unwrap();
        match op {
            OP_SEND_WMDRMPD_APP_REQUEST => {
                if data.len() == 785 && data.starts_with(&[0x02, 0x01]) {
                    let host_random: [u8; 16] =
                        data[7 + 0x0275 + 2..7 + 0x0275 + 18].try_into().unwrap();
                    let aes_key = [0x37u8; 16];
                    let mac_hash = [0x5au8; 32];
                    let resp = build_test_device_response(&host_random, &aes_key, &mac_hash);
                    state.pending_mac_hash = Some(mac_hash);
                    state.pending_response = Some(resp);
                    Ok((RESP_OK, Vec::new()))
                } else if data.len() == 20 && data.starts_with(&[0x02, 0x03, 0x00, 0x10]) {
                    let hash = state.pending_mac_hash.unwrap();
                    let key: [u8; 16] = hash[..16].try_into().unwrap();
                    let mut seed = [0u8; 16];
                    seed[15] = 0x01;
                    let expected = aes128_cmac_single_block(&key, &seed)?;
                    if data[4..20] == expected[..] {
                        state.confirmed = true;
                        Ok((RESP_OK, Vec::new()))
                    } else {
                        Ok((0x2002, Vec::new()))
                    }
                } else {
                    Ok((0x2002, Vec::new()))
                }
            }
            OP_SEND_OBJECT_PROP_LIST => {
                Self::require_trusted(&state)?;
                if let Some(code) = state.fail_next_send_prop_list_code.take() {
                    return Ok((code, Vec::new()));
                }
                let parent = params[1];
                let format = params[2] as u16;
                let size = (u64::from(params[3]) << 32) | u64::from(params[4]);
                if size > state.free_bytes() {
                    return Ok((RESP_STORE_FULL, Vec::new()));
                }
                if let Some(forced) = state.force_next_created_handle.take() {
                    return Ok((RESP_OK, vec![STORAGE_ID, parent, forced]));
                }
                let entries = parse_prop_list(data)?;
                for entry in &entries {
                    if entry.prop == PROP_ZUNE_ARTIST_ID
                        && let PropValue::U32(artist_handle) = entry.value
                        && artist_handle != 0
                        && !state
                            .objects
                            .get(&artist_handle)
                            .is_some_and(|o| o.format == FMT_ABSTRACT_ARTIST)
                    {
                        return Ok((RESP_INVALID_OBJECT_HANDLE, Vec::new()));
                    }
                }
                let handle = state.alloc_handle();
                let puoid = state.alloc_puoid();
                let mut props = BTreeMap::new();
                props.insert(PROP_PUOID, PropValue::U128(puoid));
                let mut filename = format!("object-{handle}.bin");
                for entry in entries {
                    if state.drop_carried_usage_on_send
                        && matches!(entry.prop, PROP_USE_COUNT | PROP_RATING)
                    {
                        continue;
                    }
                    if entry.prop == PROP_OBJECT_FILE_NAME
                        && let PropValue::Str(ref name) = entry.value
                    {
                        filename = name.clone();
                    }
                    props.insert(entry.prop, entry.value);
                }
                state.objects.insert(
                    handle,
                    FakeObject {
                        format,
                        parent,
                        filename,
                        puoid,
                        bytes: Vec::new(),
                        props,
                        refs: Vec::new(),
                    },
                );
                state.apply_mp3_rewrite(handle);
                state.pending_upload = Some(handle);
                Ok((RESP_OK, vec![STORAGE_ID, parent, handle]))
            }
            OP_SET_OBJECT_PROP_LIST => {
                Self::require_trusted(&state)?;
                let entries = parse_prop_list(data)?;
                for entry in &entries {
                    if entry.prop == PROP_ZUNE_ARTIST_ID
                        && let PropValue::U32(artist_handle) = entry.value
                        && artist_handle != 0
                        && !state
                            .objects
                            .get(&artist_handle)
                            .is_some_and(|o| o.format == FMT_ABSTRACT_ARTIST)
                    {
                        return Ok((RESP_INVALID_OBJECT_HANDLE, Vec::new()));
                    }
                }
                let mut touched = Vec::new();
                for entry in entries {
                    let Some(obj) = state.objects.get_mut(&entry.handle) else {
                        return Ok((RESP_INVALID_OBJECT_HANDLE, Vec::new()));
                    };
                    if entry.prop == PROP_OBJECT_FILE_NAME
                        && let PropValue::Str(ref name) = entry.value
                    {
                        obj.filename = name.clone();
                    }
                    if entry.prop == PROP_ZUNE_ARTIST_ID && matches!(entry.value, PropValue::U32(0))
                    {
                        // Real Zune HD firmware ignores 0xDAB9 = 0 on SetObjectPropList.
                        continue;
                    }
                    obj.props.insert(entry.prop, entry.value);
                    if !touched.contains(&entry.handle) {
                        touched.push(entry.handle);
                    }
                }
                for handle in touched {
                    state.apply_mp3_rewrite(handle);
                }
                Ok((RESP_OK, Vec::new()))
            }
            OP_SET_OBJECT_REFERENCES => {
                Self::require_trusted(&state)?;
                if state.fail_next_set_refs {
                    state.fail_next_set_refs = false;
                    return Err(DeviceError::Io(io::Error::other(
                        "injected SetObjectReferences failure",
                    )));
                }
                let album_handle = params[0];
                let refs = parse_u32_array(data)?;
                let auto_gc_enabled = state.auto_gc_empty_albums;
                let Some(obj) = state.objects.get_mut(&album_handle) else {
                    return Ok((RESP_INVALID_OBJECT_HANDLE, Vec::new()));
                };
                obj.refs = refs;
                let auto_gc = auto_gc_enabled
                    && obj.format == FMT_ABSTRACT_AUDIO_ALBUM
                    && obj.refs.is_empty();
                if auto_gc {
                    state.objects.remove(&album_handle);
                }
                Ok((RESP_OK, Vec::new()))
            }
            _ => Err(DeviceError::Unsupported),
        }
    }

    fn execute_with_receive(
        &mut self,
        op: u16,
        params: &[u32],
    ) -> Result<(u16, Vec<u32>, Vec<u8>)> {
        let mut state = self.state.lock().unwrap();
        match op {
            OP_GET_WMDRMPD_APP_RESPONSE => {
                let data = state.pending_response.take().unwrap_or_default();
                Ok((RESP_OK, Vec::new(), data))
            }
            OP_GET_OBJECT_PROP_LIST => {
                Self::require_trusted(&state)?;
                let format = params[1] as u16;
                let prop = params[2] as u16;
                if format == 0xba05 && prop == PROP_ZUNE_ARTIST_ID {
                    return Ok((RESP_OPERATION_NOT_SUPPORTED, Vec::new(), Vec::new()));
                }
                let mut builder = PropListBuilder::new();
                for (&handle, obj) in &state.objects {
                    if format != 0 && obj.format != format {
                        continue;
                    }
                    match prop {
                        PROP_PUOID => builder.push_u128(handle, PROP_PUOID, obj.puoid),
                        PROP_OBJECT_SIZE => {
                            let sz = if state.zero_bulk_object_size {
                                0
                            } else {
                                obj.bytes.len() as u32
                            };
                            builder.push_u32(handle, PROP_OBJECT_SIZE, sz);
                        }
                        PROP_OBJECT_FILE_NAME => {
                            builder.push_str(handle, PROP_OBJECT_FILE_NAME, &obj.filename);
                        }
                        PROP_ZUNE_OWNERSHIP_TOKEN => {
                            if state.inject_spurious_puoid_in_album_tokens {
                                // Emit a PUOID row (wrong property code) alongside the token.
                                builder.push_u128(handle, PROP_PUOID, obj.puoid);
                            }
                            let token = match obj.props.get(&PROP_ZUNE_OWNERSHIP_TOKEN) {
                                Some(PropValue::U128(v)) => *v,
                                _ => 0,
                            };
                            builder.push_u128(handle, PROP_ZUNE_OWNERSHIP_TOKEN, token);
                        }
                        PROP_ZUNE_ARTIST_ID => {
                            let id = match obj.props.get(&PROP_ZUNE_ARTIST_ID) {
                                Some(PropValue::U32(v)) => *v,
                                _ => 0,
                            };
                            builder.push_u32(handle, PROP_ZUNE_ARTIST_ID, id);
                        }
                        PROP_USE_COUNT => {
                            if state.omit_bulk_usage_for.contains(&handle) {
                                continue;
                            }
                            let c = match obj.props.get(&PROP_USE_COUNT) {
                                Some(PropValue::U32(v)) => *v,
                                _ => 0,
                            };
                            builder.push_u32(handle, PROP_USE_COUNT, c);
                        }
                        PROP_RATING => {
                            if state.omit_bulk_usage_for.contains(&handle) {
                                continue;
                            }
                            let r = match obj.props.get(&PROP_RATING) {
                                Some(PropValue::U16(v)) => *v,
                                _ => 0,
                            };
                            builder.push_u16(handle, PROP_RATING, r);
                        }
                        other => match obj.props.get(&other) {
                            Some(PropValue::U16(v)) => builder.push_u16(handle, other, *v),
                            Some(PropValue::U32(v)) => builder.push_u32(handle, other, *v),
                            Some(PropValue::U128(v)) => builder.push_u128(handle, other, *v),
                            Some(PropValue::Str(s)) => builder.push_str(handle, other, s),
                            _ => {}
                        },
                    }
                }
                Ok((RESP_OK, Vec::new(), builder.finish()))
            }
            OP_GET_OBJECT_REFERENCES => {
                Self::require_trusted(&state)?;
                let album_handle = params[0];
                if state.vanish_album_on_get_refs == Some(album_handle) {
                    state.vanish_album_on_get_refs = None;
                    state.objects.remove(&album_handle);
                    return Ok((RESP_INVALID_OBJECT_HANDLE, Vec::new(), Vec::new()));
                }
                let Some(obj) = state.objects.get(&album_handle) else {
                    return Ok((RESP_INVALID_OBJECT_HANDLE, Vec::new(), Vec::new()));
                };
                Ok((RESP_OK, Vec::new(), encode_u32_array(&obj.refs)))
            }
            _ => Err(DeviceError::Unsupported),
        }
    }

    fn close(&mut self) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed_sessions += 1;
        state.trusted = false;
        Ok(())
    }
}

struct TestProgress {
    cancel_after_bytes: Option<u64>,
    seen: Mutex<Vec<u64>>,
    written_so_far: Mutex<u64>,
}

impl TestProgress {
    fn none() -> Self {
        Self {
            cancel_after_bytes: None,
            seen: Mutex::new(Vec::new()),
            written_so_far: Mutex::new(0),
        }
    }

    fn cancel_after(bytes: u64) -> Self {
        Self {
            cancel_after_bytes: Some(bytes),
            seen: Mutex::new(Vec::new()),
            written_so_far: Mutex::new(0),
        }
    }
}

impl Progress for TestProgress {
    fn cancelled(&self) -> bool {
        self.cancel_after_bytes
            .is_some_and(|limit| *self.written_so_far.lock().unwrap() >= limit)
    }

    fn written(&self, bytes: u64) {
        *self.written_so_far.lock().unwrap() = bytes;
        self.seen.lock().unwrap().push(bytes);
    }
}

fn test_endpoint() -> MtpEndpoint {
    MtpEndpoint {
        vendor_id: 0x045e,
        product_id: 0x0710,
        serial: Some("00000000-0000-0000-0000-000000000042".to_owned()),
        location_id: 0x0110_0000,
        vendor: Some("Microsoft".to_owned()),
        product: Some("Zune".to_owned()),
        speed: Some("high".to_owned()),
    }
}

fn open_fake(state: Arc<Mutex<FakeState>>) -> ZuneSession {
    ZuneSession::open_with_test_transport(Box::new(FakeTransport::new(state)), test_endpoint())
        .unwrap()
}

fn expected_of(bytes: &[u8]) -> Expected {
    let digest = Digest(*blake3::hash(bytes).as_bytes());
    let sampled = if (bytes.len() as u64) <= 2 * SAMPLE_BYTES {
        digest
    } else {
        let sample = SAMPLE_BYTES as usize;
        let mut h = blake3::Hasher::new();
        h.update(&bytes[..sample]);
        h.update(&bytes[bytes.len() - sample..]);
        Digest(*h.finalize().as_bytes())
    };
    Expected {
        signature: Signature {
            bytes: bytes.len() as u64,
            sampled,
        },
        digest,
    }
}

fn authorise_session(session: &mut ZuneSession, inv: u8, root: u8, epoch: u64) -> Authority {
    let scope = InventoryScope {
        inventory: Token([inv; 16]),
        music_root: None,
    };
    let _ = session.inventory(&scope, None, &|| false).unwrap();
    let auth = Authority {
        inventory: Token([inv; 16]),
        root: Token([root; 16]),
        epoch,
        reserve_bytes: 0,
    };
    let marker = RootMarker {
        target: Token([0xfe; 16]),
        root: auth.root,
        epoch: auth.epoch,
        run: None,
    };
    session
        .write_marker(&auth, Marker::Root, &marker.to_text())
        .unwrap();
    auth
}

#[test]
fn handshake_probe_inventory_with_zero_size_fallback_and_usage() {
    let state = Arc::new(Mutex::new(FakeState {
        zero_bulk_object_size: true,
        ..FakeState::default()
    }));
    let (_h1, p1) = state
        .lock()
        .unwrap()
        .add_mp3("01 Harbor Light.mp3", vec![0xaa; 512], 4, 8);
    let (_h2, p2) = state
        .lock()
        .unwrap()
        .add_mp3("01 Harbor Light.mp3", vec![0xbb; 1024], 1, 3);

    let mut session = open_fake(Arc::clone(&state));
    let probe = session.probe().unwrap();
    assert_eq!(probe.model.as_deref(), Some("Zune"));
    assert_eq!(probe.firmware.as_deref(), Some("03.30.00039.00-00435"));
    assert_eq!(probe.mode.as_deref(), Some("mtpz"));
    assert_eq!(probe.logging, Logging::On);
    assert!(
        probe
            .raw
            .iter()
            .any(|(k, v)| k == "device.friendly_name" && v == "Travel Zune")
    );

    let page = session
        .inventory(
            &InventoryScope {
                inventory: Token([1; 16]),
                music_root: None,
            },
            None,
            &|| false,
        )
        .unwrap();
    assert_eq!(page.next, None);
    assert_eq!(page.objects.len(), 2);
    assert_eq!(page.objects[0].key, ObjectKey::Persistent(p1));
    assert_eq!(page.objects[0].bytes, 512);
    assert_eq!(page.objects[1].key, ObjectKey::Persistent(p2));
    assert_eq!(page.objects[1].bytes, 1024);

    let usage = session.read_usage().unwrap();
    assert_eq!(usage.len(), 2);
    assert_eq!(usage[0].key, ObjectKey::Persistent(p1));
    assert_eq!((usage[0].play_count, usage[0].rating), (4, 8));
    assert_eq!(usage[1].key, ObjectKey::Persistent(p2));
    assert_eq!((usage[1].play_count, usage[1].rating), (1, 3));

    Box::new(session).close(Close::Keep).unwrap();
    assert_eq!(state.lock().unwrap().closed_sessions, 1);
}

#[test]
fn dropping_session_without_close_tears_down_transport_once() {
    let state = Arc::new(Mutex::new(FakeState::default()));
    {
        let _session = open_fake(Arc::clone(&state));
    }
    assert_eq!(state.lock().unwrap().closed_sessions, 1);
    assert!(!state.lock().unwrap().trusted);
}

#[test]
fn whole_and_signature_cover_boundary_sizes_clamped_range_and_short_read() {
    let state = Arc::new(Mutex::new(FakeState {
        max_capacity: 16 * 1024 * 1024,
        ..FakeState::default()
    }));
    let sizes = [
        0usize,
        4096,
        SAMPLE_BYTES as usize,
        (2 * SAMPLE_BYTES) as usize,
        (2 * SAMPLE_BYTES + 1) as usize,
    ];
    let mut keys = Vec::new();
    for (idx, len) in sizes.iter().enumerate() {
        let data: Vec<u8> = (0..*len)
            .map(|i| ((i.wrapping_mul(31) ^ idx) & 0xff) as u8)
            .collect();
        let (_, puoid) = state
            .lock()
            .unwrap()
            .add_mp3(&format!("f{idx}.mp3"), data.clone(), 0, 0);
        keys.push((ObjectKey::Persistent(puoid), data));
    }

    let mut session = open_fake(Arc::clone(&state));
    for (key, data) in &keys {
        let want = expected_of(data);
        assert_eq!(session.signature(key).unwrap(), want.signature);
        assert_eq!(session.whole(key).unwrap(), want);
        // Clamped range past EOF returns only remaining bytes (or empty at/past EOF).
        let tail = session
            .read_range(key, data.len().saturating_sub(8) as u64, 64)
            .unwrap();
        assert_eq!(tail, &data[data.len().saturating_sub(8)..]);
        assert!(
            session
                .read_range(key, data.len() as u64, 64)
                .unwrap()
                .is_empty()
        );
    }

    // Short read during signature/whole fails cleanly with UnexpectedEof.
    state.lock().unwrap().short_read_next_partial = true;
    assert!(matches!(
        session.signature(&keys[1].0),
        Err(DeviceError::Io(ref err)) if err.kind() == io::ErrorKind::UnexpectedEof
    ));
}

#[test]
fn marker_write_is_atomic_prefers_highest_epoch_and_protects_unreadable_or_mismatched() {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut session = open_fake(Arc::clone(&state));
    let scope = InventoryScope {
        inventory: Token([2; 16]),
        music_root: None,
    };
    let _ = session.inventory(&scope, None, &|| false).unwrap();

    assert_eq!(session.read_marker(Marker::Root).unwrap(), None);

    let auth1 = Authority {
        inventory: Token([2; 16]),
        root: Token([0xaa; 16]),
        epoch: 1,
        reserve_bytes: 0,
    };
    let text1 = RootMarker {
        target: Token([0xfe; 16]),
        root: auth1.root,
        epoch: 1,
        run: None,
    }
    .to_text();
    session.write_marker(&auth1, Marker::Root, &text1).unwrap();
    assert_eq!(session.read_marker(Marker::Root).unwrap(), Some(text1));

    // Second write replaces the old handle rather than leaking duplicates.
    let auth2 = Authority { epoch: 2, ..auth1 };
    let text2 = RootMarker {
        target: Token([0xfe; 16]),
        root: auth2.root,
        epoch: 2,
        run: Some(Token([0xbb; 16])),
    }
    .to_text();
    session.write_marker(&auth2, Marker::Root, &text2).unwrap();
    let marker_count = state
        .lock()
        .unwrap()
        .objects
        .values()
        .filter(|o| o.format == FMT_UNDEFINED && o.filename == ROOT_MARKER_FILENAME)
        .count();
    assert_eq!(marker_count, 1);
    assert_eq!(
        session.read_marker(Marker::Root).unwrap(),
        Some(text2.clone())
    );

    // Higher epoch wins even if its handle number is LOWER than the older epoch's handle!
    let higher_epoch = RootMarker {
        target: Token([0xfe; 16]),
        root: auth2.root,
        epoch: 3,
        run: None,
    }
    .to_text();
    {
        let mut s = state.lock().unwrap();
        let p = s.alloc_puoid();
        s.objects.insert(
            1, // Lower handle than existing marker!
            FakeObject {
                format: FMT_UNDEFINED,
                parent: 0,
                filename: ROOT_MARKER_FILENAME.to_owned(),
                puoid: p,
                bytes: higher_epoch.as_bytes().to_vec(),
                props: BTreeMap::new(),
                refs: Vec::new(),
            },
        );
    }
    assert_eq!(
        session.read_marker(Marker::Root).unwrap(),
        Some(higher_epoch)
    );

    // Removing with an outdated epoch returns NotAuthorised and leaves markers intact.
    assert!(matches!(
        session.remove_marker(&auth2, Marker::Root),
        Err(DeviceError::NotAuthorised)
    ));
    assert!(session.read_marker(Marker::Root).unwrap().is_some());

    // Removing with the matching epoch removes all marker copies.
    let auth3 = Authority { epoch: 3, ..auth1 };
    session.remove_marker(&auth3, Marker::Root).unwrap();
    assert_eq!(session.read_marker(Marker::Root).unwrap(), None);

    // Unreadable markers (non-UTF-8, newer format, oversized) read as Some(unparseable),
    // never None, and remove_marker refuses with NotAuthorised rather than deleting them!
    for bad_bytes in [
        vec![0xff, 0xfe, 0xfd],
        b"{\"format\":99,\"target\":\"00000000000000000000000000000000\"}".to_vec(),
        vec![b' '; 70 * 1024],
    ] {
        {
            let mut s = state.lock().unwrap();
            let h = s.alloc_handle();
            let p = s.alloc_puoid();
            s.objects.insert(
                h,
                FakeObject {
                    format: FMT_UNDEFINED,
                    parent: 0,
                    filename: ROOT_MARKER_FILENAME.to_owned(),
                    puoid: p,
                    bytes: bad_bytes,
                    props: BTreeMap::new(),
                    refs: Vec::new(),
                },
            );
        }
        let read = session.read_marker(Marker::Root).unwrap();
        assert!(read.is_some());
        assert!(RootMarker::parse(read.as_deref().unwrap()).is_err());
        assert!(matches!(
            session.remove_marker(&auth3, Marker::Root),
            Err(DeviceError::NotAuthorised)
        ));
        // Overwriting via write_marker cleans up the stale/oversized handle.
        let fresh = RootMarker {
            target: Token([0xfe; 16]),
            root: auth3.root,
            epoch: 3,
            run: None,
        }
        .to_text();
        session.write_marker(&auth3, Marker::Root, &fresh).unwrap();
        session.remove_marker(&auth3, Marker::Root).unwrap();
    }

    // Oversized valid JSON (> 64 KiB) is rejected by write_marker upfront.
    let padded = format!(
        "{}{}",
        RootMarker {
            target: Token([0xfe; 16]),
            root: auth3.root,
            epoch: 3,
            run: None,
        }
        .to_text(),
        " ".repeat(70 * 1024)
    );
    assert!(matches!(
        session.write_marker(&auth3, Marker::Root, &padded),
        Err(DeviceError::NoSpace)
    ));
}

#[test]
fn put_links_namespaced_album_and_leaves_unmanaged_foreign_and_other_root_albums_untouched() {
    let state = Arc::new(Mutex::new(FakeState {
        inject_spurious_puoid_in_album_tokens: true,
        ..FakeState::default()
    }));
    let (user_track, _) = state
        .lock()
        .unwrap()
        .add_mp3("01 Old Track.mp3", vec![0x11; 2048], 7, 8);
    let user_cover = b"\xff\xd8\xff\xe0USER-COVER\xff\xd9";
    let user_album = state.lock().unwrap().add_unmanaged_album(
        "Harbor Fog",
        "The Cedar Trio",
        user_cover,
        vec![user_track],
    );
    // Foreign non-zero GUID (e.g. marketplace content GUID) and another Ritornel root's album.
    let foreign_guid = 0xdead_beef_1234_5678_9abc_def0_1122_3344u128;
    let foreign_album = state.lock().unwrap().add_album_with_token(
        foreign_guid,
        "Harbor Fog",
        "The Cedar Trio",
        user_cover,
        vec![user_track],
    );
    let other_root_token = ritornel_album_token(Token([0x99; 16]), Token([0x01; 16]));
    let other_root_album = state.lock().unwrap().add_album_with_token(
        other_root_token,
        "Harbor Fog",
        "The Cedar Trio",
        user_cover,
        vec![user_track],
    );

    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 3, 0x10, 1);

    let body = vec![0x42u8; 131_072];
    let expected = expected_of(&body);
    let ritornel_cover = b"\xff\xd8\xff\xe0RITORNEL-COVER\xff\xd9".to_vec();
    let album_token = Token([0x01; 16]);
    let expected_wire = ritornel_album_token(auth.root, album_token);
    let meta = TrackMetadata {
        title: Some("Salt Air".to_owned()),
        artist: Some("The Cedar Trio".to_owned()),
        album: Some("Harbor Fog".to_owned()),
        album_artist: Some("The Cedar Trio".to_owned()),
        track: Some(2),
        disc: Some(1),
        year: Some(2024),
        genre: Some("Folk".to_owned()),
        duration_ms: Some(215_000),
        cover_jpeg: Some(ritornel_cover.clone()),
        album_token: Some(album_token),
        carry: Some(CarryUsage {
            play_count: 11,
            rating: 8,
        }),
    };
    let path = ObjectPath::new("02 Salt Air.mp3").unwrap();
    let mut cursor = io::Cursor::new(&body);
    let progress = TestProgress::none();
    let written = session
        .put(
            &auth,
            Put {
                path: &path,
                expected,
                replaces: None,
                metadata: Some(&meta),
                reader: &mut cursor,
            },
            &progress,
        )
        .unwrap();

    assert_eq!(written.bytes, body.len() as u64);
    assert_eq!(written.path, "02 Salt Air.mp3");
    assert_eq!(*progress.written_so_far.lock().unwrap(), body.len() as u64);

    // Untokened, foreign-GUID, and other-root albums are all 100% untouched.
    {
        let s = state.lock().unwrap();
        for (h, expected_tok) in [
            (user_album, 0),
            (foreign_album, foreign_guid),
            (other_root_album, other_root_token),
        ] {
            let alb = s.objects.get(&h).unwrap();
            assert_eq!(alb.refs, vec![user_track]);
            assert_eq!(
                alb.props.get(&PROP_SAMPLE_DATA),
                Some(&PropValue::Bytes(user_cover.to_vec()))
            );
            assert_eq!(
                alb.props.get(&PROP_ZUNE_OWNERSHIP_TOKEN),
                Some(&PropValue::U128(expected_tok))
            );
        }
        let managed: Vec<&FakeObject> = s
            .objects
            .values()
            .filter(|o| {
                o.format == FMT_ABSTRACT_AUDIO_ALBUM
                    && o.props.get(&PROP_ZUNE_OWNERSHIP_TOKEN)
                        == Some(&PropValue::U128(expected_wire))
            })
            .collect();
        assert_eq!(managed.len(), 1);
        assert_eq!(managed[0].refs.len(), 1);
        assert_eq!(
            managed[0].props.get(&PROP_SAMPLE_DATA),
            Some(&PropValue::Bytes(ritornel_cover))
        );
    }

    let usage = session.read_usage().unwrap();
    let ours = usage.iter().find(|u| u.key == written.key).unwrap();
    assert_eq!((ours.play_count, ours.rating), (11, 8));
}

#[test]
fn put_rejects_preflight_errors_and_rolls_back_both_mp3_and_orphan_album() {
    let state = Arc::new(Mutex::new(FakeState {
        max_capacity: 256 * 1024,
        ..FakeState::default()
    }));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 4, 0x20, 1);

    let body = vec![0x55u8; 4096];
    let good_expected = expected_of(&body);
    let path = ObjectPath::new("01 Mist.mp3").unwrap();

    // 1. Stale authority fails before touching USB.
    let bad_auth = Authority {
        inventory: Token([99; 16]),
        ..auth
    };
    assert!(matches!(
        session.put(
            &bad_auth,
            Put {
                path: &path,
                expected: good_expected,
                replaces: None,
                metadata: None,
                reader: &mut io::Cursor::new(&body),
            },
            &TestProgress::none(),
        ),
        Err(DeviceError::NotAuthorised)
    ));

    // 2. Insufficient room including cover + album cluster fails preflight with NoSpace.
    let tight_auth = Authority {
        reserve_bytes: 255 * 1024,
        ..auth
    };
    assert!(matches!(
        session.put(
            &tight_auth,
            Put {
                path: &path,
                expected: good_expected,
                replaces: None,
                metadata: None,
                reader: &mut io::Cursor::new(&body),
            },
            &TestProgress::none(),
        ),
        Err(DeviceError::NoSpace)
    ));

    // 3. Wrong source bytes fail with DigestMismatch and roll back the new handle.
    let wrong_body = vec![0x99u8; 4096];
    assert!(matches!(
        session.put(
            &auth,
            Put {
                path: &path,
                expected: good_expected,
                replaces: None,
                metadata: None,
                reader: &mut io::Cursor::new(&wrong_body),
            },
            &TestProgress::none(),
        ),
        Err(DeviceError::DigestMismatch)
    ));

    // 4. Mid-stream cancel rolls back the partially uploaded handle.
    let big = vec![0x77u8; 131_072];
    let big_expected = expected_of(&big);
    assert!(matches!(
        session.put(
            &auth,
            Put {
                path: &path,
                expected: big_expected,
                replaces: None,
                metadata: None,
                reader: &mut io::Cursor::new(&big),
            },
            &TestProgress::cancel_after(65_536),
        ),
        Err(DeviceError::Cancelled)
    ));

    // 5. Device corruption caught by readback signature check rolls back the handle.
    state.lock().unwrap().corrupt_next_upload = true;
    assert!(matches!(
        session.put(
            &auth,
            Put {
                path: &path,
                expected: good_expected,
                replaces: None,
                metadata: None,
                reader: &mut io::Cursor::new(&body),
            },
            &TestProgress::none(),
        ),
        Err(DeviceError::DigestMismatch)
    ));

    // 6. Album reference failure inside put() rolls back BOTH the MP3 AND the orphan 0xBA03 album!
    state.lock().unwrap().fail_next_set_refs = true;
    let meta = TrackMetadata {
        title: Some("Mist".to_owned()),
        album: Some("Fog".to_owned()),
        album_token: Some(Token([0xab; 16])),
        ..TrackMetadata::default()
    };
    assert!(matches!(
        session.put(
            &auth,
            Put {
                path: &path,
                expected: good_expected,
                replaces: None,
                metadata: Some(&meta),
                reader: &mut io::Cursor::new(&body),
            },
            &TestProgress::none(),
        ),
        Err(DeviceError::Io(_))
    ));

    // Zero MP3 objects AND zero 0xBA03 albums remain on the device after all failed puts!
    let s = state.lock().unwrap();
    assert_eq!(
        s.objects.values().filter(|o| o.format == FMT_MP3).count(),
        0
    );
    assert_eq!(
        s.objects
            .values()
            .filter(|o| o.format == FMT_ABSTRACT_AUDIO_ALBUM)
            .count(),
        0
    );
}

#[test]
fn post_mutation_errors_never_return_pre_publish_guaranteed_variants() {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 7, 0x50, 1);

    let v1 = vec![0x11u8; 4096];
    let exp1 = expected_of(&v1);
    let obj1 = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 One.mp3").unwrap(),
                expected: exp1,
                replaces: None,
                metadata: None,
                reader: &mut io::Cursor::new(&v1),
            },
            &TestProgress::none(),
        )
        .unwrap();

    // Case 1: delete_first = true deletes old, then SendObjectPropList returns StoreFull ->
    // MUST NOT return DeviceError::NoSpace!
    state.lock().unwrap().fail_next_send_prop_list_code = Some(RESP_STORE_FULL);
    let v2 = vec![0x22u8; 4096];
    let exp2 = expected_of(&v2);
    let err = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 One.mp3").unwrap(),
                expected: exp2,
                replaces: Some(Replaces {
                    key: &obj1.key,
                    signature: exp1.signature,
                    delete_first: true,
                }),
                metadata: None,
                reader: &mut io::Cursor::new(&v2),
            },
            &TestProgress::none(),
        )
        .unwrap_err();
    assert!(
        matches!(err, DeviceError::Io(_)),
        "expected Io, got {err:?}"
    );

    // Case 2: delete_first = false publishes new, then DeleteObject returns OperationNotSupported ->
    // MUST NOT return DeviceError::Unsupported!
    let obj2 = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("02 Two.mp3").unwrap(),
                expected: exp2,
                replaces: None,
                metadata: None,
                reader: &mut io::Cursor::new(&v2),
            },
            &TestProgress::none(),
        )
        .unwrap();
    state.lock().unwrap().fail_next_delete = Some(RESP_OPERATION_NOT_SUPPORTED);
    let v3 = vec![0x33u8; 4096];
    let exp3 = expected_of(&v3);
    let err = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("02 Two.mp3").unwrap(),
                expected: exp3,
                replaces: Some(Replaces {
                    key: &obj2.key,
                    signature: exp2.signature,
                    delete_first: false,
                }),
                metadata: None,
                reader: &mut io::Cursor::new(&v3),
            },
            &TestProgress::none(),
        )
        .unwrap_err();
    assert!(
        matches!(err, DeviceError::Io(_)),
        "expected Io, got {err:?}"
    );
}

#[test]
fn delete_failure_preserves_album_and_album_move_failure_preserves_old_album() {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 8, 0x60, 1);

    let body = vec![0x44u8; 4096];
    let exp = expected_of(&body);
    let token_a = Token([0xa1; 16]);
    let token_b = Token([0xb2; 16]);
    let cover_a = b"\xff\xd8\xff\xe0A\xff\xd9".to_vec();
    let meta_a = TrackMetadata {
        title: Some("Drift".to_owned()),
        album: Some("Coast".to_owned()),
        cover_jpeg: Some(cover_a.clone()),
        album_token: Some(token_a),
        ..TrackMetadata::default()
    };
    let obj = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 Drift.mp3").unwrap(),
                expected: exp,
                replaces: None,
                metadata: Some(&meta_a),
                reader: &mut io::Cursor::new(&body),
            },
            &TestProgress::none(),
        )
        .unwrap();

    // 1. Delete fails on DeleteObject: album & cover & refs MUST remain intact!
    state.lock().unwrap().fail_next_delete = Some(0x2019); // DeviceBusy
    assert!(matches!(
        session.delete(&auth, &obj.key, exp.signature),
        Err(DeviceError::Busy)
    ));
    {
        let s = state.lock().unwrap();
        assert_eq!(
            s.objects.values().filter(|o| o.format == FMT_MP3).count(),
            1
        );
        let alb = s
            .objects
            .values()
            .find(|o| o.format == FMT_ABSTRACT_AUDIO_ALBUM)
            .unwrap();
        assert_eq!(alb.refs.len(), 1);
        assert_eq!(
            alb.props.get(&PROP_SAMPLE_DATA),
            Some(&PropValue::Bytes(cover_a.clone()))
        );
    }

    // 2. Retag move to token_b fails on creating/linking token_b: old album A MUST remain intact!
    state.lock().unwrap().fail_next_set_refs = true;
    let meta_b = TrackMetadata {
        album: Some("Inland".to_owned()),
        album_token: Some(token_b),
        ..meta_a
    };
    assert!(
        session
            .retag(&auth, &obj.key, exp.signature, &meta_b)
            .is_err()
    );
    {
        let s = state.lock().unwrap();
        let albums: Vec<&FakeObject> = s
            .objects
            .values()
            .filter(|o| o.format == FMT_ABSTRACT_AUDIO_ALBUM)
            .collect();
        assert_eq!(albums.len(), 1);
        assert_eq!(
            albums[0].props.get(&PROP_ZUNE_OWNERSHIP_TOKEN),
            Some(&PropValue::U128(ritornel_album_token(auth.root, token_a)))
        );
        assert_eq!(albums[0].refs.len(), 1);
    }
}

#[test]
fn vanished_album_is_skipped_on_load_and_recreated_on_update() {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 9, 0x70, 1);

    let token_a = Token([0xaa; 16]);
    let wire_a = ritornel_album_token(auth.root, token_a);
    let ghost_album =
        state
            .lock()
            .unwrap()
            .add_album_with_token(wire_a, "Ghost", "Artist", &[], Vec::new());
    // Vanishes mid-scan during GetObjectReferences: ensure_albums_loaded skips it cleanly.
    state.lock().unwrap().vanish_album_on_get_refs = Some(ghost_album);

    let body = vec![0x55u8; 4096];
    let exp = expected_of(&body);
    let meta = TrackMetadata {
        title: Some("Echo".to_owned()),
        album: Some("Ghost".to_owned()),
        album_token: Some(token_a),
        ..TrackMetadata::default()
    };
    let obj = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 Echo.mp3").unwrap(),
                expected: exp,
                replaces: None,
                metadata: Some(&meta),
                reader: &mut io::Cursor::new(&body),
            },
            &TestProgress::none(),
        )
        .unwrap();

    // Now delete the live album out from under the session cache; retag evicts & recreates it!
    let live_album_handle = *state
        .lock()
        .unwrap()
        .objects
        .iter()
        .find(|(_, o)| o.format == FMT_ABSTRACT_AUDIO_ALBUM)
        .unwrap()
        .0;
    state.lock().unwrap().objects.remove(&live_album_handle);

    session
        .retag(&auth, &obj.key, exp.signature, &meta)
        .unwrap();
    let s = state.lock().unwrap();
    let recreated: Vec<&FakeObject> = s
        .objects
        .values()
        .filter(|o| o.format == FMT_ABSTRACT_AUDIO_ALBUM)
        .collect();
    assert_eq!(recreated.len(), 1);
    assert_eq!(recreated[0].refs.len(), 1);
}

#[test]
fn reserved_and_known_handles_are_rejected_and_never_passed_to_delete() {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let (existing_handle, _) =
        state
            .lock()
            .unwrap()
            .add_mp3("existing.mp3", vec![0x11; 2048], 0, 0);
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 10, 0x71, 1);

    let body = vec![0x22u8; 4096];
    let exp = expected_of(&body);
    let path = ObjectPath::new("01 New.mp3").unwrap();

    for bad_handle in [0u32, u32::MAX, existing_handle] {
        state.lock().unwrap().force_next_created_handle = Some(bad_handle);
        let err = session
            .put(
                &auth,
                Put {
                    path: &path,
                    expected: exp,
                    replaces: None,
                    metadata: None,
                    reader: &mut io::Cursor::new(&body),
                },
                &TestProgress::none(),
            )
            .unwrap_err();
        assert!(matches!(err, DeviceError::Io(_)));
    }
    let s = state.lock().unwrap();
    assert!(s.deleted_handles.is_empty());
    assert!(s.objects.contains_key(&existing_handle));
}

#[test]
fn failed_reinventory_invalidates_authority_and_stat_refreshes_cache_miss() {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 11, 0x72, 1);

    // Begin a new inventory that fails: prior authority MUST immediately become invalid!
    state.lock().unwrap().fail_next_get_object_handles = true;
    assert!(
        session
            .inventory(
                &InventoryScope {
                    inventory: Token([12; 16]),
                    music_root: None,
                },
                None,
                &|| false,
            )
            .is_err()
    );
    assert!(matches!(
        session.clear_partial(&auth),
        Err(DeviceError::NotAuthorised)
    ));
    assert!(matches!(
        session.retag(
            &auth,
            &ObjectKey::Persistent(1),
            Signature {
                bytes: 1,
                sampled: Digest([0; 32])
            },
            &TrackMetadata::default()
        ),
        Err(DeviceError::NotAuthorised)
    ));
    assert!(matches!(
        session.delete(
            &auth,
            &ObjectKey::Persistent(1),
            Signature {
                bytes: 1,
                sampled: Digest([0; 32])
            },
        ),
        Err(DeviceError::NotAuthorised)
    ));
    assert!(matches!(
        session.write_marker(&auth, Marker::Root, "{}"),
        Err(DeviceError::NotAuthorised)
    ));

    // Track appears on device after cache was populated: stat refreshes once and finds it!
    let (_, late_puoid) = state
        .lock()
        .unwrap()
        .add_mp3("late.mp3", vec![0xab; 1024], 2, 8);
    let late_key = ObjectKey::Persistent(late_puoid);
    let found = session.stat(std::slice::from_ref(&late_key)).unwrap();
    assert_eq!(found[0].as_ref().map(|o| o.bytes), Some(1024));
}

#[test]
fn read_usage_falls_back_to_single_property_reads_when_bulk_omits_a_handle() {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let (h1, p1) = state
        .lock()
        .unwrap()
        .add_mp3("01 Track.mp3", vec![0xaa; 1024], 14, 8);
    state.lock().unwrap().omit_bulk_usage_for.push(h1);

    let mut session = open_fake(state);
    let usage = session.read_usage().unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].key, ObjectKey::Persistent(p1));
    assert_eq!((usage[0].play_count, usage[0].rating), (14, 8));
}

#[test]
fn retag_updates_props_renames_moves_album_updates_cover_and_preserves_usage() {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 5, 0x30, 1);

    let body = vec![0x33u8; 8192];
    let expected = expected_of(&body);
    let token_a = Token([0x11; 16]);
    let token_b = Token([0x55; 16]);
    let cover_a = b"\xff\xd8\xff\xe0A\xff\xd9".to_vec();
    let cover_b = b"\xff\xd8\xff\xe0B\xff\xd9".to_vec();

    let initial = TrackMetadata {
        title: Some("Morning".to_owned()),
        artist: Some("Fern".to_owned()),
        album: Some("Valley".to_owned()),
        album_artist: Some("Fern".to_owned()),
        track: Some(1),
        disc: Some(1),
        year: Some(2020),
        genre: Some("Ambient".to_owned()),
        duration_ms: Some(180_000),
        cover_jpeg: Some(cover_a),
        album_token: Some(token_a),
        carry: Some(CarryUsage {
            play_count: 5,
            rating: 8,
        }),
    };
    let obj = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 Morning.mp3").unwrap(),
                expected,
                replaces: None,
                metadata: Some(&initial),
                reader: &mut io::Cursor::new(&body),
            },
            &TestProgress::none(),
        )
        .unwrap();

    // 1. Retag in place: rename track & album, clear genre & cover, same album_token.
    let renamed = TrackMetadata {
        title: Some("Morning (Remaster)".to_owned()),
        artist: Some("Fern".to_owned()),
        album: Some("Valley Deluxe".to_owned()),
        album_artist: Some("Fern".to_owned()),
        track: Some(1),
        disc: Some(1),
        year: Some(2021),
        genre: None,
        duration_ms: Some(180_000),
        cover_jpeg: None,
        album_token: Some(token_a),
        carry: None,
    };
    session
        .retag(&auth, &obj.key, expected.signature, &renamed)
        .unwrap();

    let usage = session.read_usage().unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].key, obj.key);
    assert_eq!((usage[0].play_count, usage[0].rating), (5, 8));
    {
        let s = state.lock().unwrap();
        let album = s
            .objects
            .values()
            .find(|o| o.format == FMT_ABSTRACT_AUDIO_ALBUM)
            .unwrap();
        assert_eq!(
            album.props.get(&PROP_NAME),
            Some(&PropValue::Str("Valley Deluxe".to_owned()))
        );
        assert_eq!(
            album.props.get(&PROP_SAMPLE_DATA),
            Some(&PropValue::Bytes(Vec::new()))
        );
    }

    // 2. Retag moving track to a new album_token with new cover: old album auto-GCs cleanly.
    let moved = TrackMetadata {
        album: Some("Collected".to_owned()),
        cover_jpeg: Some(cover_b.clone()),
        album_token: Some(token_b),
        ..renamed
    };
    session
        .retag(&auth, &obj.key, expected.signature, &moved)
        .unwrap();
    {
        let s = state.lock().unwrap();
        let albums: Vec<&FakeObject> = s
            .objects
            .values()
            .filter(|o| o.format == FMT_ABSTRACT_AUDIO_ALBUM)
            .collect();
        assert_eq!(albums.len(), 1);
        assert_eq!(
            albums[0].props.get(&PROP_ZUNE_OWNERSHIP_TOKEN),
            Some(&PropValue::U128(ritornel_album_token(auth.root, token_b)))
        );
        assert_eq!(
            albums[0].props.get(&PROP_SAMPLE_DATA),
            Some(&PropValue::Bytes(cover_b))
        );
    }

    // 3. Retag refuses with Conflict when signature does not match.
    let bad_sig = Signature {
        bytes: 999,
        sampled: Digest([0; 32]),
    };
    let err = session.retag(&auth, &obj.key, bad_sig, &moved).unwrap_err();
    assert!(matches!(err, DeviceError::Conflict(Some(found)) if found == expected.signature));
}

#[test]
fn put_replaces_and_delete_verify_signature_and_gc_empty_managed_albums_with_and_without_auto_gc() {
    for auto_gc in [true, false] {
        let state = Arc::new(Mutex::new(FakeState {
            auto_gc_empty_albums: auto_gc,
            ..FakeState::default()
        }));
        let mut session = open_fake(Arc::clone(&state));
        let auth = authorise_session(&mut session, 6, 0x40, 1);

        let v1 = vec![0x11u8; 4096];
        let exp1 = expected_of(&v1);
        let token = Token([0xaa; 16]);
        let meta1 = TrackMetadata {
            title: Some("River".to_owned()),
            album: Some("Delta".to_owned()),
            album_token: Some(token),
            ..TrackMetadata::default()
        };
        let first = session
            .put(
                &auth,
                Put {
                    path: &ObjectPath::new("01 River.mp3").unwrap(),
                    expected: exp1,
                    replaces: None,
                    metadata: Some(&meta1),
                    reader: &mut io::Cursor::new(&v1),
                },
                &TestProgress::none(),
            )
            .unwrap();

        let v2 = vec![0x22u8; 6144];
        let exp2 = expected_of(&v2);
        let meta2 = TrackMetadata {
            carry: Some(CarryUsage {
                play_count: 9,
                rating: 8,
            }),
            ..meta1.clone()
        };
        let second = session
            .put(
                &auth,
                Put {
                    path: &ObjectPath::new("01 River.mp3").unwrap(),
                    expected: exp2,
                    replaces: Some(Replaces {
                        key: &first.key,
                        signature: exp1.signature,
                        delete_first: false,
                    }),
                    metadata: Some(&meta2),
                    reader: &mut io::Cursor::new(&v2),
                },
                &TestProgress::none(),
            )
            .unwrap();
        assert_ne!(second.key, first.key);
        assert_eq!(
            session.stat(std::slice::from_ref(&first.key)).unwrap(),
            vec![None]
        );
        assert!(session.stat(std::slice::from_ref(&second.key)).unwrap()[0].is_some());

        let v3 = vec![0x33u8; 5120];
        let exp3 = expected_of(&v3);
        let third = session
            .put(
                &auth,
                Put {
                    path: &ObjectPath::new("01 River.mp3").unwrap(),
                    expected: exp3,
                    replaces: Some(Replaces {
                        key: &second.key,
                        signature: exp2.signature,
                        delete_first: true,
                    }),
                    metadata: Some(&meta2),
                    reader: &mut io::Cursor::new(&v3),
                },
                &TestProgress::none(),
            )
            .unwrap();
        assert_ne!(third.key, second.key);

        let err = session
            .delete(&auth, &third.key, exp1.signature)
            .unwrap_err();
        assert!(matches!(err, DeviceError::Conflict(Some(found)) if found == exp3.signature));

        session.delete(&auth, &third.key, exp3.signature).unwrap();
        let s = state.lock().unwrap();
        assert_eq!(
            s.objects.values().filter(|o| o.format == FMT_MP3).count(),
            0
        );
        assert_eq!(
            s.objects
                .values()
                .filter(|o| o.format == FMT_ABSTRACT_AUDIO_ALBUM)
                .count(),
            0
        );
    }
}

#[test]
fn zune_hd_creates_links_retags_and_gcs_b218_artists_and_preserves_unmanaged() {
    let (mut init_state, unknown_artist) = FakeState::zune_hd();
    let unmanaged_user_artist = init_state.add_artist("Existing User Artist", 0);
    let foreign_guid_artist = init_state.add_artist("Foreign Artist", 0xdead_beef_cafe_babe_u128);
    let state = Arc::new(Mutex::new(init_state));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 0x01, 0x88, 1);
    let root = auth.root;

    // 1. Upload compilation track: distinct Track Artist (managed) & Album Artist (managed).
    let album_tok = Token([0xa7; 16]);
    let data1 = vec![0x11u8; 4096];
    let exp1 = expected_of(&data1);
    let meta1 = TrackMetadata {
        title: Some("Harbor".to_owned()),
        artist: Some("Solo Performer".to_owned()),
        album: Some("Compilation Vol. 1".to_owned()),
        album_artist: Some("Various Artists".to_owned()),
        track: Some(1),
        disc: Some(1),
        year: Some(2026),
        genre: Some("Electronic".to_owned()),
        duration_ms: Some(180_000),
        cover_jpeg: None,
        album_token: Some(album_tok),
        carry: None,
    };
    let obj1 = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 Harbor.mp3").unwrap(),
                expected: exp1,
                replaces: None,
                metadata: Some(&meta1),
                reader: &mut io::Cursor::new(&data1),
            },
            &TestProgress::none(),
        )
        .unwrap();

    // Verify two managed 0xB218 artists were created and linked via 0xDAB9 (not 0xDC46).
    let (solo_handle, various_handle) = {
        let s = state.lock().unwrap();
        let artists: Vec<(&u32, &FakeObject)> = s
            .objects
            .iter()
            .filter(|(_, o)| o.format == FMT_ABSTRACT_ARTIST)
            .collect();
        assert_eq!(artists.len(), 5); // Unknown + Existing User + Foreign + Solo + Various
        let solo = artists
            .iter()
            .find(|(_, o)| {
                o.props.get(&PROP_NAME) == Some(&PropValue::Str("Solo Performer".to_owned()))
            })
            .unwrap();
        assert_eq!(
            solo.1.props.get(&PROP_ZUNE_OWNERSHIP_TOKEN),
            Some(&PropValue::U128(ritornel_artist_token(
                root,
                "Solo Performer"
            )))
        );
        let various = artists
            .iter()
            .find(|(_, o)| {
                o.props.get(&PROP_NAME) == Some(&PropValue::Str("Various Artists".to_owned()))
            })
            .unwrap();
        let mp3 = s
            .objects
            .values()
            .find(|o| o.format == FMT_MP3 && ObjectKey::Persistent(o.puoid) == obj1.key)
            .unwrap();
        assert_eq!(
            mp3.props.get(&PROP_ZUNE_ARTIST_ID),
            Some(&PropValue::U32(*solo.0))
        );
        assert_eq!(mp3.props.get(&PROP_ARTIST), None);
        let album = s
            .objects
            .values()
            .find(|o| o.format == FMT_ABSTRACT_AUDIO_ALBUM)
            .unwrap();
        assert_eq!(
            album.props.get(&PROP_ZUNE_ARTIST_ID),
            Some(&PropValue::U32(*various.0))
        );
        assert_eq!(album.props.get(&PROP_ARTIST), None);
        (*solo.0, *various.0)
    };

    // 2. Retag track to link against the existing unmanaged user artist + clear album artist to None (falls back to track artist).
    let retag_unmanaged = TrackMetadata {
        artist: Some("Existing User Artist".to_owned()),
        album_artist: None,
        ..meta1.clone()
    };
    session
        .retag(&auth, &obj1.key, exp1.signature, &retag_unmanaged)
        .unwrap();
    // Managed artists are collected once in `flush()` rather than per track.
    session.flush().unwrap();
    {
        let s = state.lock().unwrap();
        // Both previously managed artists must be GC'd; unmanaged & foreign remain untouched.
        assert!(!s.objects.contains_key(&solo_handle));
        assert!(!s.objects.contains_key(&various_handle));
        assert!(s.objects.contains_key(&unknown_artist));
        assert!(s.objects.contains_key(&unmanaged_user_artist));
        assert!(s.objects.contains_key(&foreign_guid_artist));
        let mp3 = s
            .objects
            .values()
            .find(|o| o.format == FMT_MP3 && ObjectKey::Persistent(o.puoid) == obj1.key)
            .unwrap();
        assert_eq!(
            mp3.props.get(&PROP_ZUNE_ARTIST_ID),
            Some(&PropValue::U32(unmanaged_user_artist))
        );
        let album = s
            .objects
            .values()
            .find(|o| o.format == FMT_ABSTRACT_AUDIO_ALBUM)
            .unwrap();
        assert_eq!(
            album.props.get(&PROP_ZUNE_ARTIST_ID),
            Some(&PropValue::U32(unmanaged_user_artist))
        );
    }

    // 3. Retag with artist = None clears track back to built-in "Unknown Artist" handle (never writes 0).
    let retag_clear = TrackMetadata {
        artist: None,
        album_artist: None,
        ..meta1.clone()
    };
    session
        .retag(&auth, &obj1.key, exp1.signature, &retag_clear)
        .unwrap();
    {
        let s = state.lock().unwrap();
        let mp3 = s
            .objects
            .values()
            .find(|o| o.format == FMT_MP3 && ObjectKey::Persistent(o.puoid) == obj1.key)
            .unwrap();
        assert_eq!(
            mp3.props.get(&PROP_ZUNE_ARTIST_ID),
            Some(&PropValue::U32(unknown_artist))
        );
    }

    // 4. Failed upload rolls back both MP3 and any newly created orphan 0xB218 artist.
    let data2 = vec![0x22u8; 4096];
    let exp2 = expected_of(&data2);
    let meta2 = TrackMetadata {
        title: Some("Transient".to_owned()),
        artist: Some("Orphan Candidate".to_owned()),
        album_artist: Some("Orphan Candidate".to_owned()),
        ..meta1.clone()
    };
    state.lock().unwrap().fail_next_send_object = Some(io::ErrorKind::BrokenPipe);
    assert!(
        session
            .put(
                &auth,
                Put {
                    path: &ObjectPath::new("02 Transient.mp3").unwrap(),
                    expected: exp2,
                    replaces: None,
                    metadata: Some(&meta2),
                    reader: &mut io::Cursor::new(&data2),
                },
                &TestProgress::none(),
            )
            .is_err()
    );
    {
        let s = state.lock().unwrap();
        assert!(
            !s.objects.values().any(|o| {
                o.format == FMT_ABSTRACT_ARTIST
                    && o.props.get(&PROP_NAME)
                        == Some(&PropValue::Str("Orphan Candidate".to_owned()))
            }),
            "failed put must GC newly created orphan 0xB218 artist"
        );
    }

    // 5. Deleting the track and flushing leaves built-in Unknown Artist, unmanaged user artist, and foreign artist intact.
    session.delete(&auth, &obj1.key, exp1.signature).unwrap();
    session.flush().unwrap();
    let s = state.lock().unwrap();
    let remaining_artists: Vec<u32> = s
        .objects
        .iter()
        .filter(|(_, o)| o.format == FMT_ABSTRACT_ARTIST)
        .map(|(&h, _)| h)
        .collect();
    assert_eq!(
        remaining_artists,
        vec![unknown_artist, unmanaged_user_artist, foreign_guid_artist]
    );
}

#[test]
fn zune_hd_clear_artist_creates_managed_unknown_artist_when_builtin_absent() {
    let (mut init_state, unknown_artist) = FakeState::zune_hd();
    // Simulate a Zune HD whose built-in "Unknown Artist" was GC'd or localised.
    init_state.objects.remove(&unknown_artist);
    let state = Arc::new(Mutex::new(init_state));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 0x02, 0x89, 1);

    let data = vec![0x33u8; 4096];
    let exp = expected_of(&data);
    let meta = TrackMetadata {
        title: Some("Clear Me".to_owned()),
        artist: Some("Miles Davis".to_owned()),
        album: Some("Kind of Blue".to_owned()),
        album_artist: Some("Miles Davis".to_owned()),
        track: Some(1),
        disc: Some(1),
        year: Some(1959),
        genre: Some("Jazz".to_owned()),
        duration_ms: Some(120_000),
        cover_jpeg: None,
        album_token: Some(Token([0xb1; 16])),
        carry: None,
    };
    let obj = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 Clear Me.mp3").unwrap(),
                expected: exp,
                replaces: None,
                metadata: Some(&meta),
                reader: &mut io::Cursor::new(&data),
            },
            &TestProgress::none(),
        )
        .unwrap();

    // Retagging to None must create a managed "Unknown Artist" 0xB218 and update 0xDAB9.
    let cleared = TrackMetadata {
        artist: None,
        album_artist: None,
        ..meta
    };
    session
        .retag(&auth, &obj.key, exp.signature, &cleared)
        .unwrap();
    session.flush().unwrap();
    {
        let s = state.lock().unwrap();
        let artists: Vec<(&u32, &FakeObject)> = s
            .objects
            .iter()
            .filter(|(_, o)| o.format == FMT_ABSTRACT_ARTIST)
            .collect();
        assert_eq!(artists.len(), 1);
        let (&unk_handle, unk_obj) = artists[0];
        assert_eq!(
            unk_obj.props.get(&PROP_NAME),
            Some(&PropValue::Str("Unknown Artist".to_owned()))
        );
        let mp3 = s
            .objects
            .values()
            .find(|o| o.format == FMT_MP3 && ObjectKey::Persistent(o.puoid) == obj.key)
            .unwrap();
        assert_eq!(
            mp3.props.get(&PROP_ZUNE_ARTIST_ID),
            Some(&PropValue::U32(unk_handle))
        );
        let album = s
            .objects
            .values()
            .find(|o| o.format == FMT_ABSTRACT_AUDIO_ALBUM)
            .unwrap();
        assert_eq!(
            album.props.get(&PROP_ZUNE_ARTIST_ID),
            Some(&PropValue::U32(unk_handle))
        );
    }

    // Deleting the track + flush cleans up the managed "Unknown Artist" back to 0 artists.
    session.delete(&auth, &obj.key, exp.signature).unwrap();
    session.flush().unwrap();
    assert_eq!(
        state
            .lock()
            .unwrap()
            .objects
            .values()
            .filter(|o| o.format == FMT_ABSTRACT_ARTIST)
            .count(),
        0
    );
}

#[test]
fn zune_hd_matches_managed_artist_by_token_and_reuses_foreign_artist_readonly() {
    let (mut init_state, _unknown) = FakeState::zune_hd();
    let root = Token([0x44; 16]);
    let long_name = "A".repeat(260);
    // Simulate a previously created managed artist whose wire Name was truncated at 254 chars.
    let truncated_managed =
        init_state.add_artist(&long_name[..254], ritornel_artist_token(root, &long_name));
    // Foreign-GUID artist (e.g. from Zune Desktop Software) should be reused read-only.
    let foreign_handle = init_state.add_artist("Zune Software Artist", 0xface_feed_dead_beef_u128);
    let state = Arc::new(Mutex::new(init_state));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 0x03, 0x44, 1);

    let data = vec![0x44u8; 4096];
    let exp = expected_of(&data);
    let meta = TrackMetadata {
        title: Some("Long Artist Track".to_owned()),
        artist: Some(long_name.clone()),
        album: Some("Foreign Album".to_owned()),
        album_artist: Some("Zune Software Artist".to_owned()),
        track: Some(1),
        disc: Some(1),
        year: Some(2026),
        genre: None,
        duration_ms: Some(100_000),
        cover_jpeg: None,
        album_token: Some(Token([0xc2; 16])),
        carry: None,
    };
    let obj = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 Long.mp3").unwrap(),
                expected: exp,
                replaces: None,
                metadata: Some(&meta),
                reader: &mut io::Cursor::new(&data),
            },
            &TestProgress::none(),
        )
        .unwrap();

    {
        let s = state.lock().unwrap();
        let mp3 = s
            .objects
            .values()
            .find(|o| o.format == FMT_MP3 && ObjectKey::Persistent(o.puoid) == obj.key)
            .unwrap();
        assert_eq!(
            mp3.props.get(&PROP_ZUNE_ARTIST_ID),
            Some(&PropValue::U32(truncated_managed)),
            "managed artist must match by token even when wire Name is truncated"
        );
        let album = s
            .objects
            .values()
            .find(|o| o.format == FMT_ABSTRACT_AUDIO_ALBUM)
            .unwrap();
        assert_eq!(
            album.props.get(&PROP_ZUNE_ARTIST_ID),
            Some(&PropValue::U32(foreign_handle)),
            "foreign-GUID artist should be reused read-only instead of duplicated"
        );
        assert_eq!(
            s.objects
                .values()
                .filter(|o| o.format == FMT_ABSTRACT_ARTIST)
                .count(),
            3
        );
    }

    // Deleting the track + flush GCs only our managed artist, never the foreign-GUID artist.
    session.delete(&auth, &obj.key, exp.signature).unwrap();
    session.flush().unwrap();
    let s = state.lock().unwrap();
    assert!(!s.objects.contains_key(&truncated_managed));
    assert!(s.objects.contains_key(&foreign_handle));
}

#[test]
fn zune_hd_inventory_invalidates_artists_and_gc_preserves_non_mp3_references() {
    let (mut init_state, _unknown) = FakeState::zune_hd();
    // Seed a playlist object (0xBA05, does not support 0xDAB9) to verify GC tolerates it.
    let pl_handle = init_state.alloc_handle();
    let pl_puoid = init_state.alloc_puoid();
    init_state.objects.insert(
        pl_handle,
        FakeObject {
            format: 0xba05,
            parent: 0,
            filename: "Favorites.zpl".to_owned(),
            puoid: pl_puoid,
            bytes: b"playlist".to_vec(),
            props: BTreeMap::new(),
            refs: Vec::new(),
        },
    );
    let state = Arc::new(Mutex::new(init_state));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 0x04, 0x55, 1);

    let data = vec![0x55u8; 4096];
    let exp = expected_of(&data);
    let meta = TrackMetadata {
        title: Some("Shared Artist Track".to_owned()),
        artist: Some("Shared Artist".to_owned()),
        album: Some("Album One".to_owned()),
        album_artist: Some("Shared Artist".to_owned()),
        track: Some(1),
        disc: Some(1),
        year: Some(2026),
        genre: None,
        duration_ms: Some(100_000),
        cover_jpeg: None,
        album_token: Some(Token([0xd1; 16])),
        carry: None,
    };
    let obj = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 Shared.mp3").unwrap(),
                expected: exp,
                replaces: None,
                metadata: Some(&meta),
                reader: &mut io::Cursor::new(&data),
            },
            &TestProgress::none(),
        )
        .unwrap();

    // A user-synced WMA file (0xB901) also links to the managed "Shared Artist" 0xB218.
    let (shared_artist_handle, wma_handle) = {
        let mut s = state.lock().unwrap();
        let artist_handle = *s
            .objects
            .iter()
            .find(|(_, o)| {
                o.format == FMT_ABSTRACT_ARTIST
                    && o.props.get(&PROP_NAME) == Some(&PropValue::Str("Shared Artist".to_owned()))
            })
            .unwrap()
            .0;
        let wma_h = s.alloc_handle();
        let wma_p = s.alloc_puoid();
        let mut props = BTreeMap::new();
        props.insert(PROP_PUOID, PropValue::U128(wma_p));
        props.insert(PROP_ZUNE_ARTIST_ID, PropValue::U32(artist_handle));
        s.objects.insert(
            wma_h,
            FakeObject {
                format: 0xb901,
                parent: 0,
                filename: "User Track.wma".to_owned(),
                puoid: wma_p,
                bytes: vec![0x99; 2048],
                props,
                refs: Vec::new(),
            },
        );
        (artist_handle, wma_h)
    };

    // Deleting our MP3 + flush MUST keep the managed artist because the WMA still references it.
    session.delete(&auth, &obj.key, exp.signature).unwrap();
    session.flush().unwrap();
    assert!(
        state
            .lock()
            .unwrap()
            .objects
            .contains_key(&shared_artist_handle),
        "managed artist referenced by a non-MP3 WMA track must not be GC'd"
    );

    // Externally remove both the WMA and the artist object, then take a fresh inventory:
    // `inventory()` must invalidate the artist cache so a new upload recreates the artist cleanly
    // instead of sending a stale 0xDAB9 handle.
    {
        let mut s = state.lock().unwrap();
        s.objects.remove(&wma_handle);
        s.objects.remove(&shared_artist_handle);
    }
    let inv2 = Token([0x05; 16]);
    let _ = session
        .inventory(
            &InventoryScope {
                inventory: inv2,
                music_root: None,
            },
            None,
            &|| false,
        )
        .unwrap();
    let auth2 = Authority {
        inventory: inv2,
        ..auth
    };
    let obj2 = session
        .put(
            &auth2,
            Put {
                path: &ObjectPath::new("01 Shared.mp3").unwrap(),
                expected: exp,
                replaces: None,
                metadata: Some(&meta),
                reader: &mut io::Cursor::new(&data),
            },
            &TestProgress::none(),
        )
        .unwrap();
    session.delete(&auth2, &obj2.key, exp.signature).unwrap();
    Box::new(session).close(Close::Keep).unwrap();
    assert!(
        !state
            .lock()
            .unwrap()
            .objects
            .values()
            .any(|o| o.format == FMT_ABSTRACT_ARTIST
                && o.props.get(&PROP_NAME) == Some(&PropValue::Str("Shared Artist".to_owned()))),
        "close() must flush deferred artist GC"
    );
}

#[test]
fn remove_marker_deletes_only_owned_handles_and_preserves_foreign_and_malformed() {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 0x06, 0x66, 2);

    let foreign_marker = RootMarker {
        target: Token([0xaa; 16]),
        root: Token([0xbb; 16]),
        epoch: 1,
        run: None,
    }
    .to_text();
    let (foreign_handle, malformed_handle) = {
        let mut s = state.lock().unwrap();
        let fh = s.alloc_handle();
        let fp = s.alloc_puoid();
        s.objects.insert(
            fh,
            FakeObject {
                format: FMT_UNDEFINED,
                parent: 0,
                filename: ROOT_MARKER_FILENAME.to_owned(),
                puoid: fp,
                bytes: foreign_marker.as_bytes().to_vec(),
                props: BTreeMap::new(),
                refs: Vec::new(),
            },
        );
        let mh = s.alloc_handle();
        let mp = s.alloc_puoid();
        s.objects.insert(
            mh,
            FakeObject {
                format: FMT_UNDEFINED,
                parent: 0,
                filename: ROOT_MARKER_FILENAME.to_owned(),
                puoid: mp,
                bytes: b"not-json".to_vec(),
                props: BTreeMap::new(),
                refs: Vec::new(),
            },
        );
        (fh, mh)
    };

    session.remove_marker(&auth, Marker::Root).unwrap();
    let s = state.lock().unwrap();
    // Owned marker (root=0x66, epoch=2) is gone; foreign and malformed handles survive.
    assert!(s.objects.contains_key(&foreign_handle));
    assert!(s.objects.contains_key(&malformed_handle));
    assert_eq!(
        s.objects
            .values()
            .filter(|o| o.format == FMT_UNDEFINED && o.filename == ROOT_MARKER_FILENAME)
            .count(),
        2
    );
}

#[test]
fn put_verifies_carried_usage_fallback_and_rolls_back_when_device_drops_it() {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 0x07, 0x77, 1);

    let data = vec![0x66u8; 4096];
    let exp = expected_of(&data);
    let meta = TrackMetadata {
        title: Some("Carried".to_owned()),
        artist: Some("Artist".to_owned()),
        album: Some("Album".to_owned()),
        album_artist: Some("Artist".to_owned()),
        track: Some(1),
        disc: Some(1),
        year: Some(2026),
        genre: None,
        duration_ms: Some(120_000),
        cover_jpeg: None,
        album_token: Some(Token([0xe1; 16])),
        carry: Some(CarryUsage {
            play_count: 7,
            rating: 8,
        }),
    };

    // 1. If SendObjectPropList drops carried usage, SetObjectPropValue fallback recovers it.
    state.lock().unwrap().drop_carried_usage_on_send = true;
    let obj = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 Carried.mp3").unwrap(),
                expected: exp,
                replaces: None,
                metadata: Some(&meta),
                reader: &mut io::Cursor::new(&data),
            },
            &TestProgress::none(),
        )
        .unwrap();
    let usage = session.read_usage().unwrap();
    let entry = usage.iter().find(|u| u.key == obj.key).unwrap();
    assert_eq!((entry.play_count, entry.rating), (7, 8));

    // 2. If the device ignores both SendObjectPropList and SetObjectPropValue for usage,
    //    put() must fail and roll back the new object instead of committing zeroed usage.
    {
        let mut s = state.lock().unwrap();
        s.reject_carried_usage_prop_writes = true;
    }
    let data2 = vec![0x77u8; 4096];
    let exp2 = expected_of(&data2);
    let err = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("02 Carried.mp3").unwrap(),
                expected: exp2,
                replaces: None,
                metadata: Some(&meta),
                reader: &mut io::Cursor::new(&data2),
            },
            &TestProgress::none(),
        )
        .unwrap_err();
    assert!(matches!(err, DeviceError::Io(_)));
    assert_eq!(
        state
            .lock()
            .unwrap()
            .objects
            .values()
            .filter(|o| o.format == FMT_MP3)
            .count(),
        1,
        "failed carry verification must roll back the newly created MP3"
    );
}

#[test]
fn put_succeeds_under_tight_space_when_album_already_holds_same_cover() {
    let mut init_state = FakeState::default();
    let cover = vec![0xab_u8; 32 * 1024];
    init_state.max_capacity = 64 * 1024;
    let state = Arc::new(Mutex::new(init_state));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 0x08, 0x88, 1);

    let track1 = vec![0x11u8; 8 * 1024];
    let exp1 = expected_of(&track1);
    let meta = TrackMetadata {
        title: Some("One".to_owned()),
        artist: Some("Band".to_owned()),
        album: Some("Tight Album".to_owned()),
        album_artist: Some("Band".to_owned()),
        track: Some(1),
        disc: Some(1),
        year: Some(2026),
        genre: None,
        duration_ms: Some(120_000),
        cover_jpeg: Some(cover.clone()),
        album_token: Some(Token([0xf1; 16])),
        carry: None,
    };
    session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 One.mp3").unwrap(),
                expected: exp1,
                replaces: None,
                metadata: Some(&meta),
                reader: &mut io::Cursor::new(&track1),
            },
            &TestProgress::none(),
        )
        .unwrap();

    // Free space is now ~24 KiB — smaller than the 32 KiB cover, but big enough for
    // track 2 (8 KiB) because the managed album already holds the exact same cover!
    let track2 = vec![0x22u8; 8 * 1024];
    let exp2 = expected_of(&track2);
    let meta2 = TrackMetadata {
        title: Some("Two".to_owned()),
        track: Some(2),
        ..meta
    };
    session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("02 Two.mp3").unwrap(),
                expected: exp2,
                replaces: None,
                metadata: Some(&meta2),
                reader: &mut io::Cursor::new(&track2),
            },
            &TestProgress::none(),
        )
        .unwrap();
}

#[test]
fn root_prefix_is_64_bits_non_zero_and_isolated_across_roots() {
    let p1 = ritornel_root_prefix(Token([0x01; 16]));
    let p2 = ritornel_root_prefix(Token([0x02; 16]));
    assert_ne!(p1, 0);
    assert_ne!(p2, 0);
    assert_ne!(p1, p2);
    // High 48 bits vary across roots (no fixed 48-bit magic reducing entropy to 16 bits).
    assert_ne!(p1 >> 16, p2 >> 16);
}

#[test]
fn cancelled_inventory_returns_cancelled_and_clears_authority() {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 0x31, 0x73, 1);

    // Immediate cancellation before listing invalidates prior write authority
    // and never installs the new inventory token.
    let scope = InventoryScope {
        inventory: Token([0x32; 16]),
        music_root: None,
    };
    assert!(matches!(
        session.inventory(&scope, None, &|| true),
        Err(DeviceError::Cancelled)
    ));
    assert!(matches!(
        session.clear_partial(&auth),
        Err(DeviceError::NotAuthorised)
    ));
    assert!(matches!(
        session.clear_partial(&Authority {
            inventory: scope.inventory,
            ..auth
        }),
        Err(DeviceError::NotAuthorised)
    ));

    // Late cancellation (after `get_object_handles` returns empty) must also
    // return `Cancelled` without installing write authority.
    let calls = std::cell::Cell::new(0usize);
    let late_scope = InventoryScope {
        inventory: Token([0x33; 16]),
        music_root: None,
    };
    assert!(matches!(
        session.inventory(&late_scope, None, &|| {
            let n = calls.get();
            calls.set(n + 1);
            n >= 1
        }),
        Err(DeviceError::Cancelled)
    ));
    assert!(matches!(
        session.clear_partial(&Authority {
            inventory: late_scope.inventory,
            ..auth
        }),
        Err(DeviceError::NotAuthorised)
    ));
}

#[test]
fn put_enforces_metadata_space_budgets() {
    // 1. New 0xBA03 album cluster budget on classic Zune.
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 0x41, 0x91, 1);

    let audio = vec![0x11u8; 8192];
    let exp = expected_of(&audio);
    let album_meta = TrackMetadata {
        title: Some("Track".to_owned()),
        artist: Some("Band".to_owned()),
        album: Some("Record".to_owned()),
        album_artist: Some("Band".to_owned()),
        track: Some(1),
        disc: Some(1),
        year: Some(2026),
        genre: None,
        duration_ms: Some(180_000),
        cover_jpeg: None,
        album_token: Some(Token([0x12; 16])),
        carry: None,
    };
    let free = state.lock().unwrap().free_bytes();
    // Needed: 8192 (audio) + 4096 (new album) = 12288.
    let short_album_auth = Authority {
        reserve_bytes: free - (8192 + 4096 - 1),
        ..auth
    };
    assert!(matches!(
        session.put(
            &short_album_auth,
            Put {
                path: &ObjectPath::new("01 Track.mp3").unwrap(),
                expected: exp,
                replaces: None,
                metadata: Some(&album_meta),
                reader: &mut io::Cursor::new(&audio),
            },
            &TestProgress::none(),
        ),
        Err(DeviceError::NoSpace)
    ));
    assert_eq!(
        state
            .lock()
            .unwrap()
            .objects
            .values()
            .filter(|o| matches!(o.format, FMT_MP3 | FMT_ABSTRACT_AUDIO_ALBUM))
            .count(),
        0
    );

    // 2. New cover art budget (8192 audio + 4096 album + 8192 cover = 20480).
    let cover = vec![0xaa_u8; 6000]; // rounds to 8192 on 4096-byte clusters
    let cover_meta = TrackMetadata {
        cover_jpeg: Some(cover),
        ..album_meta.clone()
    };
    let short_cover_auth = Authority {
        reserve_bytes: free - (8192 + 4096 + 8192 - 1),
        ..auth
    };
    assert!(matches!(
        session.put(
            &short_cover_auth,
            Put {
                path: &ObjectPath::new("01 Track.mp3").unwrap(),
                expected: exp,
                replaces: None,
                metadata: Some(&cover_meta),
                reader: &mut io::Cursor::new(&audio),
            },
            &TestProgress::none(),
        ),
        Err(DeviceError::NoSpace)
    ));

    // Exact budget succeeds.
    let exact_auth = Authority {
        reserve_bytes: free - (8192 + 4096),
        ..auth
    };
    let placed = session
        .put(
            &exact_auth,
            Put {
                path: &ObjectPath::new("01 Track.mp3").unwrap(),
                expected: exp,
                replaces: None,
                metadata: Some(&album_meta),
                reader: &mut io::Cursor::new(&audio),
            },
            &TestProgress::none(),
        )
        .unwrap();

    // 3. delete_first = true must still refuse BEFORE deleting the old track when a
    //    new album cluster pushes total space past free + freed - reserve.
    let free_after = state.lock().unwrap().free_bytes();
    let new_album_meta = TrackMetadata {
        album: Some("Second Record".to_owned()),
        album_token: Some(Token([0x34; 16])),
        ..album_meta
    };
    // Audio (8192) is offset by freed (8192), leaving 4096 needed for new album.
    let short_replace_auth = Authority {
        reserve_bytes: free_after - (4096 - 1),
        ..auth
    };
    assert!(matches!(
        session.put(
            &short_replace_auth,
            Put {
                path: &ObjectPath::new("01 Track.mp3").unwrap(),
                expected: exp,
                replaces: Some(Replaces {
                    key: &placed.key,
                    signature: exp.signature,
                    delete_first: true,
                }),
                metadata: Some(&new_album_meta),
                reader: &mut io::Cursor::new(&audio),
            },
            &TestProgress::none(),
        ),
        Err(DeviceError::NoSpace)
    ));
    assert_eq!(
        state
            .lock()
            .unwrap()
            .objects
            .values()
            .filter(|o| o.format == FMT_MP3)
            .count(),
        1,
        "NoSpace on delete_first replace must leave the existing track intact"
    );

    // 4. Zune HD budgets BOTH track artist and distinct album artist 0xB218 clusters.
    let (hd_state, _) = FakeState::zune_hd();
    let hd_state = Arc::new(Mutex::new(hd_state));
    let mut hd_session = open_fake(Arc::clone(&hd_state));
    let hd_auth = authorise_session(&mut hd_session, 0x42, 0x92, 1);
    let hd_meta = TrackMetadata {
        title: Some("Guest Feature".to_owned()),
        artist: Some("Soloist".to_owned()),
        album: Some("Compilation".to_owned()),
        album_artist: Some("Various Artists".to_owned()),
        track: Some(1),
        disc: Some(1),
        year: Some(2026),
        genre: None,
        duration_ms: Some(200_000),
        cover_jpeg: None,
        album_token: Some(Token([0x56; 16])),
        carry: None,
    };
    let hd_free = hd_state.lock().unwrap().free_bytes();
    // Needed: 8192 audio + 4096 album + 8192 (two new 0xB218 artists) = 20480.
    let short_artists_auth = Authority {
        reserve_bytes: hd_free - (8192 + 4096 + 8192 - 1),
        ..hd_auth
    };
    assert!(matches!(
        hd_session.put(
            &short_artists_auth,
            Put {
                path: &ObjectPath::new("01 Guest.mp3").unwrap(),
                expected: exp,
                replaces: None,
                metadata: Some(&hd_meta),
                reader: &mut io::Cursor::new(&audio),
            },
            &TestProgress::none(),
        ),
        Err(DeviceError::NoSpace)
    ));
    assert_eq!(
        hd_state
            .lock()
            .unwrap()
            .objects
            .values()
            .filter(|o| o.format == FMT_MP3)
            .count(),
        0
    );
    let exact_artists_auth = Authority {
        reserve_bytes: hd_free - (8192 + 4096 + 8192),
        ..hd_auth
    };
    hd_session
        .put(
            &exact_artists_auth,
            Put {
                path: &ObjectPath::new("01 Guest.mp3").unwrap(),
                expected: exp,
                replaces: None,
                metadata: Some(&hd_meta),
                reader: &mut io::Cursor::new(&audio),
            },
            &TestProgress::none(),
        )
        .unwrap();
}

#[test]
fn retag_enforces_metadata_space_budgets() {
    let (hd_state, _) = FakeState::zune_hd();
    let state = Arc::new(Mutex::new(hd_state));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 0x43, 0x93, 1);

    let audio = vec![0x33u8; 8192];
    let exp = expected_of(&audio);
    let cover_a = vec![0x1a_u8; 5000]; // rounds to 8192
    let meta = TrackMetadata {
        title: Some("Original".to_owned()),
        artist: Some("Band".to_owned()),
        album: Some("Album A".to_owned()),
        album_artist: Some("Band".to_owned()),
        track: Some(1),
        disc: Some(1),
        year: Some(2026),
        genre: None,
        duration_ms: Some(180_000),
        cover_jpeg: Some(cover_a.clone()),
        album_token: Some(Token([0x61; 16])),
        carry: None,
    };
    let placed = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 Original.mp3").unwrap(),
                expected: exp,
                replaces: None,
                metadata: Some(&meta),
                reader: &mut io::Cursor::new(&audio),
            },
            &TestProgress::none(),
        )
        .unwrap();

    let free = state.lock().unwrap().free_bytes();

    // 1. Retagging onto a NEW 0xBA03 album (same artist, no cover) must enforce the
    //    4096-byte album cluster budget before mutating the track.
    let new_album = TrackMetadata {
        album: Some("Album B".to_owned()),
        cover_jpeg: None,
        album_token: Some(Token([0x62; 16])),
        ..meta.clone()
    };
    let short_album_auth = Authority {
        reserve_bytes: free - (4096 - 1),
        ..auth
    };
    assert!(matches!(
        session.retag(&short_album_auth, &placed.key, exp.signature, &new_album),
        Err(DeviceError::NoSpace)
    ));
    assert_eq!(
        state
            .lock()
            .unwrap()
            .objects
            .values()
            .filter(|o| o.format == FMT_ABSTRACT_AUDIO_ALBUM)
            .count(),
        1,
        "NoSpace on retag must not create the new album"
    );

    // 2. Retagging to a NEW Zune HD artist (same album, same cover) enforces the
    //    4096-byte 0xB218 artist cluster budget.
    let new_artist = TrackMetadata {
        artist: Some("New Artist".to_owned()),
        ..meta.clone()
    };
    assert!(matches!(
        session.retag(&short_album_auth, &placed.key, exp.signature, &new_artist),
        Err(DeviceError::NoSpace)
    ));
    assert!(
        !state
            .lock()
            .unwrap()
            .objects
            .values()
            .any(|o| o.format == FMT_ABSTRACT_ARTIST
                && o.props.get(&PROP_NAME) == Some(&PropValue::Str("New Artist".to_owned())))
    );

    // 3. Retagging with CHANGED cover art enforces the cover byte budget.
    let cover_b = vec![0x2b_u8; 9000]; // rounds to 12288
    let changed_cover = TrackMetadata {
        cover_jpeg: Some(cover_b),
        ..meta.clone()
    };
    let short_cover_auth = Authority {
        reserve_bytes: free - (12288 - 1),
        ..auth
    };
    assert!(matches!(
        session.retag(
            &short_cover_auth,
            &placed.key,
            exp.signature,
            &changed_cover
        ),
        Err(DeviceError::NoSpace)
    ));
    let album_obj = state
        .lock()
        .unwrap()
        .objects
        .values()
        .find(|o| o.format == FMT_ABSTRACT_AUDIO_ALBUM)
        .unwrap()
        .clone();
    assert_eq!(
        album_obj.props.get(&PROP_SAMPLE_DATA),
        Some(&PropValue::Bytes(cover_a))
    );

    // 4. Pure in-place tag edit (existing album, existing artist, identical cover ->
    //    total budget == 0) succeeds even when free_bytes < reserve_bytes.
    let below_reserve_auth = Authority {
        reserve_bytes: free + 64 * 1024,
        ..auth
    };
    let title_only = TrackMetadata {
        title: Some("Renamed In Place".to_owned()),
        ..meta
    };
    session
        .retag(&below_reserve_auth, &placed.key, exp.signature, &title_only)
        .unwrap();

    // 5. Exact album budget (free - 4096 reserve) succeeds for creating Album B.
    let exact_album_auth = Authority {
        reserve_bytes: free - 4096,
        ..auth
    };
    session
        .retag(&exact_album_auth, &placed.key, exp.signature, &new_album)
        .unwrap();
}

#[test]
fn put_streams_multi_chunk_uploads() {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 0x44, 0x94, 1);

    // 1. Multi-chunk streaming upload succeeds with monotonically increasing progress.
    let big: Vec<u8> = (0..(UPLOAD_CHUNK_BYTES * 3 + 777))
        .map(|i| (i.wrapping_mul(17) & 0xff) as u8)
        .collect();
    let big_exp = expected_of(&big);
    let progress = TestProgress::none();
    let placed = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 Long.mp3").unwrap(),
                expected: big_exp,
                replaces: None,
                metadata: None,
                reader: &mut io::Cursor::new(&big),
            },
            &progress,
        )
        .unwrap();
    assert_eq!(placed.bytes, big.len() as u64);
    let seen = progress.seen.lock().unwrap().clone();
    assert!(seen.len() >= 4);
    assert!(seen.windows(2).all(|w| w[0] < w[1]));
    assert_eq!(seen.last().copied(), Some(big.len() as u64));

    // 2. Final-byte digest mismatch aborts stream and rolls back the new handle.
    let mut corrupted = big.clone();
    *corrupted.last_mut().unwrap() ^= 0xff;
    let err = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("02 Corrupt.mp3").unwrap(),
                expected: big_exp,
                replaces: None,
                metadata: None,
                reader: &mut io::Cursor::new(&corrupted),
            },
            &TestProgress::none(),
        )
        .unwrap_err();
    assert!(matches!(err, DeviceError::DigestMismatch));
    assert_eq!(
        state
            .lock()
            .unwrap()
            .objects
            .values()
            .filter(|o| o.format == FMT_MP3)
            .count(),
        1,
        "late digest mismatch must roll back the uncommitted MP3 handle"
    );

    // 3. Zero-byte upload succeeds when empty and rejects trailing bytes before USB.
    let empty_exp = expected_of(&[]);
    let err = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("03 BadEmpty.mp3").unwrap(),
                expected: empty_exp,
                replaces: None,
                metadata: None,
                reader: &mut io::Cursor::new(b"x"),
            },
            &TestProgress::none(),
        )
        .unwrap_err();
    assert!(matches!(err, DeviceError::DigestMismatch));
    assert_eq!(
        state
            .lock()
            .unwrap()
            .objects
            .values()
            .filter(|o| o.format == FMT_MP3)
            .count(),
        1
    );

    let zero_obj = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("04 Empty.mp3").unwrap(),
                expected: empty_exp,
                replaces: None,
                metadata: None,
                reader: &mut io::Cursor::new(&[]),
            },
            &TestProgress::none(),
        )
        .unwrap();
    assert_eq!(zero_obj.bytes, 0);
}

#[test]
fn put_cancels_during_replace_verification_before_delete_first() {
    struct CancelOnSecondCheck {
        checks: std::sync::atomic::AtomicUsize,
    }

    impl Progress for CancelOnSecondCheck {
        fn cancelled(&self) -> bool {
            self.checks
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                >= 1
        }

        fn written(&self, _bytes: u64) {}
    }

    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 0x45, 0x95, 1);

    let old_audio = vec![0x21u8; 4096];
    let old_exp = expected_of(&old_audio);
    let placed = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 Old.mp3").unwrap(),
                expected: old_exp,
                replaces: None,
                metadata: None,
                reader: &mut io::Cursor::new(&old_audio),
            },
            &TestProgress::none(),
        )
        .unwrap();

    let new_audio = vec![0x22u8; 4096];
    let new_exp = expected_of(&new_audio);
    let progress = CancelOnSecondCheck {
        checks: std::sync::atomic::AtomicUsize::new(0),
    };
    let err = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 New.mp3").unwrap(),
                expected: new_exp,
                replaces: Some(Replaces {
                    key: &placed.key,
                    signature: old_exp.signature,
                    delete_first: true,
                }),
                metadata: None,
                reader: &mut io::Cursor::new(&new_audio),
            },
            &progress,
        )
        .unwrap_err();
    assert!(matches!(err, DeviceError::Cancelled));
    let s = state.lock().unwrap();
    assert!(
        s.deleted_handles.is_empty(),
        "cancel before mutation must not delete the replaced track"
    );
    assert_eq!(
        s.objects.values().filter(|o| o.format == FMT_MP3).count(),
        1
    );
}

#[test]
fn put_replaces_empty_object_without_reading_past_verified_eof() {
    struct EofOnceThenError {
        reads: usize,
    }

    impl Read for EofOnceThenError {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            self.reads += 1;
            if self.reads == 1 {
                Ok(0)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "read called again after verified EOF",
                ))
            }
        }
    }

    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 0x46, 0x96, 1);

    let old_audio = vec![0x31u8; 4096];
    let old_exp = expected_of(&old_audio);
    let placed = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 Old.mp3").unwrap(),
                expected: old_exp,
                replaces: None,
                metadata: None,
                reader: &mut io::Cursor::new(&old_audio),
            },
            &TestProgress::none(),
        )
        .unwrap();

    let mut reader = EofOnceThenError { reads: 0 };
    let replaced = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 Empty.mp3").unwrap(),
                expected: expected_of(&[]),
                replaces: Some(Replaces {
                    key: &placed.key,
                    signature: old_exp.signature,
                    delete_first: true,
                }),
                metadata: None,
                reader: &mut reader,
            },
            &TestProgress::none(),
        )
        .unwrap();
    assert_eq!(replaced.bytes, 0);
    assert_eq!(reader.reads, 1);
}

#[test]
fn put_empty_replacement_cancels_before_deleting_original() {
    struct CancelOnceNewHandleExists {
        state: Arc<Mutex<FakeState>>,
    }

    impl Progress for CancelOnceNewHandleExists {
        fn cancelled(&self) -> bool {
            self.state
                .lock()
                .unwrap()
                .objects
                .values()
                .filter(|o| o.format == FMT_MP3)
                .count()
                >= 2
        }

        fn written(&self, _bytes: u64) {}
    }

    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 0x4a, 0x9a, 1);

    let old_audio = vec![0x61u8; 4096];
    let old_exp = expected_of(&old_audio);
    let placed = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 Keep.mp3").unwrap(),
                expected: old_exp,
                replaces: None,
                metadata: None,
                reader: &mut io::Cursor::new(&old_audio),
            },
            &TestProgress::none(),
        )
        .unwrap();

    let progress = CancelOnceNewHandleExists {
        state: Arc::clone(&state),
    };
    let err = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 Empty.mp3").unwrap(),
                expected: expected_of(&[]),
                replaces: Some(Replaces {
                    key: &placed.key,
                    signature: old_exp.signature,
                    delete_first: false,
                }),
                metadata: None,
                reader: &mut io::Cursor::new(&[]),
            },
            &progress,
        )
        .unwrap_err();
    assert!(matches!(err, DeviceError::Cancelled));
    let s = state.lock().unwrap();
    let mp3s: Vec<_> = s.objects.values().filter(|o| o.format == FMT_MP3).collect();
    assert_eq!(mp3s.len(), 1);
    assert_eq!(
        mp3s[0].bytes, old_audio,
        "cancelled empty replacement must roll back the new handle and keep the original"
    );
}

#[test]
fn retag_enforces_cover_budget_with_duplicate_album_handles() {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 0x47, 0x97, 1);

    let track_a = vec![0x41u8; 4096];
    let exp_a = expected_of(&track_a);
    let token = Token([0x71; 16]);
    let cover = vec![0xcc_u8; 8192];

    let meta_no_cover = TrackMetadata {
        title: Some("Track A".to_owned()),
        artist: Some("Band".to_owned()),
        album: Some("Dup Album".to_owned()),
        album_artist: Some("Band".to_owned()),
        track: Some(1),
        disc: Some(1),
        year: Some(2026),
        genre: None,
        duration_ms: Some(120_000),
        cover_jpeg: None,
        album_token: Some(token),
        carry: None,
    };
    let placed_a = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 A.mp3").unwrap(),
                expected: exp_a,
                replaces: None,
                metadata: Some(&meta_no_cover),
                reader: &mut io::Cursor::new(&track_a),
            },
            &TestProgress::none(),
        )
        .unwrap();

    // Seed a second populated managed album with a higher handle sharing the
    // same wire token that ALREADY holds the requested cover art.
    {
        let mut s = state.lock().unwrap();
        let (other_mp3, _) = s.add_mp3("02 B.mp3", vec![0x42u8; 4096], 0, 0);
        let wire = ritornel_album_token(auth.root, token);
        let dup_handle = s.alloc_handle();
        let dup_puoid = s.alloc_puoid();
        let mut props = BTreeMap::new();
        props.insert(PROP_PUOID, PropValue::U128(dup_puoid));
        props.insert(PROP_ZUNE_OWNERSHIP_TOKEN, PropValue::U128(wire));
        props.insert(PROP_NAME, PropValue::Str("Dup Album".to_owned()));
        props.insert(PROP_ARTIST, PropValue::Str("Band".to_owned()));
        props.insert(PROP_SAMPLE_FORMAT, PropValue::U16(0x3801));
        props.insert(PROP_SAMPLE_DATA, PropValue::Bytes(cover.clone()));
        s.objects.insert(
            dup_handle,
            FakeObject {
                format: FMT_ABSTRACT_AUDIO_ALBUM,
                parent: 0,
                filename: "Dup Album.alb".to_owned(),
                puoid: dup_puoid,
                bytes: Vec::new(),
                props,
                refs: vec![other_mp3],
            },
        );
    }

    // Reopen session so both duplicate managed albums are loaded fresh.
    drop(session);
    let mut session = open_fake(Arc::clone(&state));
    let inv2 = Token([0x48; 16]);
    let _ = session
        .inventory(
            &InventoryScope {
                inventory: inv2,
                music_root: None,
            },
            None,
            &|| false,
        )
        .unwrap();
    let free = state.lock().unwrap().free_bytes();
    let tight_auth = Authority {
        inventory: inv2,
        reserve_bytes: free,
        ..auth
    };
    let meta_with_cover = TrackMetadata {
        cover_jpeg: Some(cover),
        ..meta_no_cover
    };
    let err = session
        .retag(
            &tight_auth,
            &placed_a.key,
            exp_a.signature,
            &meta_with_cover,
        )
        .unwrap_err();
    assert!(matches!(err, DeviceError::NoSpace));
    assert_eq!(state.lock().unwrap().free_bytes(), free);
}

#[test]
fn retag_refuses_vanished_album_recreation_into_reserve() {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut session = open_fake(Arc::clone(&state));
    let auth = authorise_session(&mut session, 0x49, 0x99, 1);

    let audio = vec![0x51u8; 4096];
    let exp = expected_of(&audio);
    let cover = vec![0xdd_u8; 8192];
    let meta = TrackMetadata {
        title: Some("Track".to_owned()),
        artist: Some("Band".to_owned()),
        album: Some("Vanishing".to_owned()),
        album_artist: Some("Band".to_owned()),
        track: Some(1),
        disc: Some(1),
        year: Some(2026),
        genre: None,
        duration_ms: Some(120_000),
        cover_jpeg: Some(cover),
        album_token: Some(Token([0x72; 16])),
        carry: None,
    };
    let placed = session
        .put(
            &auth,
            Put {
                path: &ObjectPath::new("01 Track.mp3").unwrap(),
                expected: exp,
                replaces: None,
                metadata: Some(&meta),
                reader: &mut io::Cursor::new(&audio),
            },
            &TestProgress::none(),
        )
        .unwrap();

    // Remove the cached managed album behind the session's back, then set
    // reserve_bytes == free_bytes so recreating it would steal from reserve.
    let album_handle = {
        let mut s = state.lock().unwrap();
        let h = *s
            .objects
            .iter()
            .find(|(_, o)| o.format == FMT_ABSTRACT_AUDIO_ALBUM)
            .unwrap()
            .0;
        s.objects.remove(&h);
        h
    };
    let free = state.lock().unwrap().free_bytes();
    let tight_auth = Authority {
        reserve_bytes: free,
        ..auth
    };
    let err = session
        .retag(&tight_auth, &placed.key, exp.signature, &meta)
        .unwrap_err();
    assert!(matches!(err, DeviceError::Io(_)));
    let s = state.lock().unwrap();
    assert_eq!(s.free_bytes(), free);
    assert!(!s.objects.contains_key(&album_handle));
    assert_eq!(
        s.objects
            .values()
            .filter(|o| o.format == FMT_ABSTRACT_AUDIO_ALBUM)
            .count(),
        0,
        "vanished album must not be recreated when doing so would violate reserve"
    );
}
