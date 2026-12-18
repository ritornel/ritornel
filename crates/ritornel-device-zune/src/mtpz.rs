//! Pure-Rust MTPZ session handshake for Microsoft Zune devices.
//!
//! Microsoft Zune firmware requires an ephemeral session-level cryptographic
//! handshake before exposing objects or accepting file operations. Key material
//! is kept out of the source code in the standard 5-line `.mtpz-data` format
//! (`exponent`, `encryption_key`, `modulus`, `private_key`, `certificates`),
//! loaded from `RITORNEL_MTPZ_DATA` when set, from the standalone
//! `assets/mtpz-data` file when built with the default `bundled-mtpz-keys`
//! feature, or from `~/.mtpz-data` when built without bundled keys.
//!
//! The 6-step handshake executes over [`PtpTransport`]:
//!
//! 1. `SetDevicePropValue(0xD406)` — session initiator version string
//! 2. `EndTrustedAppSession(0x9216)` — reset any stale handshake state
//! 3. `SendWMDRMPDAppRequest(0x9212)` — signed Application Certificate Message
//! 4. `GetWMDRMPDAppResponse(0x9213)` — decrypt device response & challenge MAC
//! 5. `SendWMDRMPDAppRequest(0x9212)` — AES-128-CMAC confirmation message
//! 6. `EnableTrustedFilesOperations(0x9214)` — unlock session file operations

use std::io;
use std::path::Path;
#[cfg(any(test, feature = "bundled-mtpz-keys"))]
use std::sync::OnceLock;

use aes::cipher::{BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use aes::{Aes128, Block};
use num_bigint::BigUint;
use ritornel_device::{DeviceError, Result};
use sha1::{Digest as _, Sha1};

use crate::proto::{
    DEV_PROP_SESSION_INITIATOR, OP_ENABLE_TRUSTED_FILES_OPS, OP_END_TRUSTED_APP_SESSION,
    OP_GET_WMDRMPD_APP_RESPONSE, OP_SEND_WMDRMPD_APP_REQUEST, PtpTransport, check_response,
};

const SESSION_INITIATOR: &str = "Ritornel - MTPZClassDriver";
const RSA_BYTES: usize = 128;
const ENCRYPTION_KEY_BYTES: usize = 16;
const CERTS_TOTAL_LEN: usize = 0x0275;
const ACM_TOTAL_LEN: usize = 785;
const HANDSHAKE_ENCRYPTED_LEN: usize = 832;
const MTPZ_DATA_ENV: &str = "RITORNEL_MTPZ_DATA";

#[derive(Clone)]
struct MtpzKeys {
    #[cfg(test)]
    e: BigUint,
    n: BigUint,
    d: BigUint,
    certs: Vec<u8>,
}

impl MtpzKeys {
    /// Parses the standard 5-line `.mtpz-data` format (`libmtp` / AFTL):
    /// 1. Public exponent (hex, e.g. `10001`)
    /// 2. 16-byte WMDRM encryption key (32 hex chars; validated but unused for
    ///    plain file transfers)
    /// 3. 128-byte RSA-1024 modulus (256 big-endian hex chars)
    /// 4. 128-byte RSA-1024 private exponent (256 big-endian hex chars)
    /// 5. 629-byte Zune certificate chain (1258 hex chars, prefixed with `0x02`)
    fn parse(text: &str) -> Result<Self> {
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect();
        if lines.len() != 5 {
            return Err(protocol_err(
                "MTPZ key data must contain exactly 5 non-empty lines",
            ));
        }
        let exp_hex = lines.first().copied().unwrap_or_default();
        let enc_hex = lines.get(1).copied().unwrap_or_default();
        let mod_hex = lines.get(2).copied().unwrap_or_default();
        let priv_hex = lines.get(3).copied().unwrap_or_default();
        let cert_hex = lines.get(4).copied().unwrap_or_default();

        let e = BigUint::parse_bytes(exp_hex.as_bytes(), 16)
            .ok_or_else(|| protocol_err("invalid MTPZ public exponent hex"))?;
        if e <= BigUint::from(1u32) || !e.bit(0) {
            return Err(protocol_err("invalid MTPZ public exponent"));
        }

        let enc_key =
            decode_hex(enc_hex).ok_or_else(|| protocol_err("invalid MTPZ encryption key hex"))?;
        if enc_key.len() != ENCRYPTION_KEY_BYTES {
            return Err(protocol_err("MTPZ encryption key must be 16 bytes"));
        }

        let mod_bytes =
            decode_hex(mod_hex).ok_or_else(|| protocol_err("invalid MTPZ RSA modulus hex"))?;
        if mod_bytes.len() != RSA_BYTES {
            return Err(protocol_err("MTPZ RSA modulus must be 128 bytes"));
        }
        let n = BigUint::from_bytes_be(&mod_bytes);

        let priv_bytes =
            decode_hex(priv_hex).ok_or_else(|| protocol_err("invalid MTPZ RSA private key hex"))?;
        if priv_bytes.len() != RSA_BYTES {
            return Err(protocol_err("MTPZ RSA private key must be 128 bytes"));
        }
        let d = BigUint::from_bytes_be(&priv_bytes);

        let certs = decode_hex(cert_hex)
            .ok_or_else(|| protocol_err("invalid MTPZ certificate chain hex"))?;
        if certs.len() != CERTS_TOTAL_LEN || certs.first().copied() != Some(0x02) {
            return Err(protocol_err("MTPZ certificate chain has unexpected format"));
        }

        // Fast RSA round-trip invariant check on the parsed keypair.
        let probe = BigUint::from(0x0001_0203_0405_0607_u64);
        if probe.modpow(&e, &n).modpow(&d, &n) != probe
            || probe.modpow(&d, &n).modpow(&e, &n) != probe
        {
            return Err(protocol_err("MTPZ RSA keypair failed self-check"));
        }

        Ok(Self {
            #[cfg(test)]
            e,
            n,
            d,
            certs,
        })
    }

    fn load_file(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|err| {
            DeviceError::Io(io::Error::new(
                err.kind(),
                format!("failed to read MTPZ key data at {}: {err}", path.display()),
            ))
        })?;
        Self::parse(&text)
    }
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    let bytes = hex.as_bytes();
    let (pairs, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    let nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(pairs.len());
    for &[a, b] in pairs {
        out.push((nibble(a)? << 4) | nibble(b)?);
    }
    Some(out)
}

#[cfg(feature = "bundled-mtpz-keys")]
fn bundled_keys() -> Result<&'static MtpzKeys> {
    static KEYS: OnceLock<std::result::Result<MtpzKeys, String>> = OnceLock::new();
    let keys = KEYS.get_or_init(|| {
        MtpzKeys::parse(include_str!("../assets/mtpz-data")).map_err(|err| err.to_string())
    });
    keys.as_ref().map_err(|msg| protocol_err(msg))
}

#[cfg(not(feature = "bundled-mtpz-keys"))]
fn default_external_path() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    if home.is_empty() {
        return None;
    }
    Some(std::path::PathBuf::from(home).join(".mtpz-data"))
}

fn load_keys() -> Result<MtpzKeys> {
    if let Some(path) = std::env::var_os(MTPZ_DATA_ENV)
        && !path.is_empty()
    {
        return MtpzKeys::load_file(Path::new(&path));
    }
    #[cfg(feature = "bundled-mtpz-keys")]
    {
        bundled_keys().cloned()
    }
    #[cfg(not(feature = "bundled-mtpz-keys"))]
    {
        let path = default_external_path().ok_or_else(|| {
            DeviceError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                "MTPZ key data not found; set RITORNEL_MTPZ_DATA or place ~/.mtpz-data",
            ))
        })?;
        MtpzKeys::load_file(&path)
    }
}

fn protocol_err(message: &str) -> DeviceError {
    DeviceError::Io(io::Error::new(io::ErrorKind::InvalidData, message))
}

fn rsa_private_raw(keys: &MtpzKeys, input_be: &[u8; RSA_BYTES]) -> [u8; RSA_BYTES] {
    let m = BigUint::from_bytes_be(input_be);
    let r = m.modpow(&keys.d, &keys.n).to_bytes_be();
    let mut out = [0u8; RSA_BYTES];
    let pad = RSA_BYTES.saturating_sub(r.len());
    if let Some(dest) = out.get_mut(pad..)
        && let Some(src) = r.get(..dest.len())
    {
        dest.copy_from_slice(src);
    }
    out
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut hasher = Sha1::new();
    hasher.update(data);
    hasher.finalize().into()
}

fn mgf1_sha1(seed: &[u8], out_len: usize) -> Vec<u8> {
    let blocks = out_len / 20 + 1;
    let mut out = Vec::with_capacity(blocks * 20);
    let mut buf = Vec::with_capacity(seed.len() + 4);
    buf.extend_from_slice(seed);
    buf.extend_from_slice(&[0u8; 4]);
    let slen = seed.len();
    for counter in 0..blocks {
        if let Some(slot) = buf.get_mut(slen..slen + 4) {
            slot.copy_from_slice(&(counter as u32).to_be_bytes());
        }
        out.extend_from_slice(&sha1(&buf));
    }
    out.truncate(out_len);
    out
}

fn xor_into(dst: &mut [u8], mask: &[u8]) {
    for (d, m) in dst.iter_mut().zip(mask.iter()) {
        *d ^= *m;
    }
}

fn aes128_cbc_decrypt_zero_iv(key: &[u8; 16], data: &mut [u8]) {
    let cipher = Aes128::new(key.into());
    let mut prev = [0u8; 16];
    for chunk in data.as_chunks_mut::<16>().0 {
        let ct = *chunk;
        let mut block = Block::from(*chunk);
        cipher.decrypt_block(&mut block);
        for ((out, dec), iv) in chunk.iter_mut().zip(block.iter()).zip(prev.iter()) {
            *out = *dec ^ *iv;
        }
        prev = ct;
    }
}

pub(crate) fn aes128_cmac_single_block(key: &[u8; 16], msg: &[u8]) -> Result<[u8; 16]> {
    if msg.len() > 16 {
        return Err(protocol_err("CMAC single-block input exceeds 16 bytes"));
    }
    let cipher = Aes128::new(key.into());
    let mut l_block = Block::default();
    cipher.encrypt_block(&mut l_block);
    let mut l = [0u8; 16];
    l.copy_from_slice(&l_block);
    let k1 = cmac_subkey(&l);
    let k2 = cmac_subkey(&k1);

    let mut block_in = [0u8; 16];
    if msg.len() == 16 {
        block_in.copy_from_slice(msg);
        xor_into(&mut block_in, &k1);
    } else {
        if let Some(prefix) = block_in.get_mut(..msg.len()) {
            prefix.copy_from_slice(msg);
        }
        if let Some(pad_byte) = block_in.get_mut(msg.len()) {
            *pad_byte = 0x80;
        }
        xor_into(&mut block_in, &k2);
    }
    let mut block = Block::from(block_in);
    cipher.encrypt_block(&mut block);
    let mut out = [0u8; 16];
    out.copy_from_slice(&block);
    Ok(out)
}

fn cmac_subkey(input: &[u8; 16]) -> [u8; 16] {
    let mut out = [0u8; 16];
    for (idx, dst) in out.iter_mut().enumerate() {
        let cur = input.get(idx).copied().unwrap_or(0);
        let next = input.get(idx + 1).copied().unwrap_or(0);
        *dst = (cur << 1) | (next >> 7);
    }
    if input.first().copied().unwrap_or(0) & 0x80 != 0
        && let Some(last) = out.last_mut()
    {
        *last ^= 0x87;
    }
    out
}

fn make_application_certificate_message(keys: &MtpzKeys, random: &[u8; 16]) -> Result<Vec<u8>> {
    let mut acm = Vec::with_capacity(ACM_TOTAL_LEN);
    acm.extend_from_slice(&[0x02, 0x01, 0x01, 0x00, 0x00, 0x02, 0x75]);
    acm.extend_from_slice(&keys.certs);
    acm.extend_from_slice(&[0x00, 0x10]);
    acm.extend_from_slice(random);

    let signed_body = acm
        .get(2..)
        .ok_or_else(|| protocol_err("ACM body unexpectedly short"))?;
    let mut v16 = [0u8; 28];
    if let Some(slot) = v16.get_mut(8..28) {
        slot.copy_from_slice(&sha1(signed_body));
    }
    let h = sha1(&v16);
    let mask = mgf1_sha1(&h, 107);

    let mut odata = [0u8; RSA_BYTES];
    if let Some(slot) = odata.get_mut(107..127) {
        slot.copy_from_slice(&h);
    }
    if let Some(byte) = odata.get_mut(106) {
        *byte = 0x01;
    }
    if let Some(db) = odata.get_mut(..107) {
        xor_into(db, &mask);
    }
    if let Some(first) = odata.first_mut() {
        *first &= 0x7f;
    }
    if let Some(last) = odata.last_mut() {
        *last = 0xbc;
    }

    let sig = rsa_private_raw(keys, &odata);
    acm.extend_from_slice(&[0x01, 0x00, 0x80]);
    acm.extend_from_slice(&sig);
    if acm.len() != ACM_TOTAL_LEN {
        return Err(protocol_err("generated ACM has unexpected length"));
    }
    Ok(acm)
}

fn read_be_u16(slice: &[u8], off: usize) -> Result<u16> {
    let end = off
        .checked_add(2)
        .ok_or_else(|| protocol_err("MTPZ handshake response u16 offset overflow"))?;
    let bytes: [u8; 2] = slice
        .get(off..end)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| protocol_err("MTPZ handshake response truncated reading u16"))?;
    Ok(u16::from_be_bytes(bytes))
}

fn read_be_u32(slice: &[u8], off: usize) -> Result<u32> {
    let end = off
        .checked_add(4)
        .ok_or_else(|| protocol_err("MTPZ handshake response u32 offset overflow"))?;
    let bytes: [u8; 4] = slice
        .get(off..end)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| protocol_err("MTPZ handshake response truncated reading u32"))?;
    Ok(u32::from_be_bytes(bytes))
}

fn parse_handshake_response(
    keys: &MtpzKeys,
    response: &[u8],
    expected_random: &[u8; 16],
) -> Result<[u8; 20]> {
    let min_len = 4 + RSA_BYTES + 4 + HANDSHAKE_ENCRYPTED_LEN;
    if response.len() < min_len {
        return Err(protocol_err("MTPZ handshake response is too short"));
    }
    let header = response
        .get(..4)
        .ok_or_else(|| protocol_err("MTPZ handshake response missing header"))?;
    if header != [0x02, 0x02, 0x00, 0x80] {
        return Err(protocol_err("unexpected MTPZ handshake response header"));
    }
    let enc_key: [u8; RSA_BYTES] = response
        .get(4..4 + RSA_BYTES)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| protocol_err("MTPZ handshake response missing encrypted key"))?;
    let mut msg_dec = rsa_private_raw(keys, &enc_key);

    let seed_mask = mgf1_sha1(msg_dec.get(21..128).unwrap_or_default(), 20);
    if let Some(slot) = msg_dec.get_mut(1..21) {
        xor_into(slot, &seed_mask);
    }
    let db_mask = mgf1_sha1(msg_dec.get(1..21).unwrap_or_default(), 107);
    if let Some(slot) = msg_dec.get_mut(21..128) {
        xor_into(slot, &db_mask);
    }
    let aes_key: [u8; 16] = msg_dec
        .get(112..128)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| protocol_err("failed to derive MTPZ AES key"))?;

    let len_hdr = response
        .get(132..136)
        .ok_or_else(|| protocol_err("MTPZ handshake response missing payload length"))?;
    if len_hdr != [0x00, 0x00, 0x03, 0x40] {
        return Err(protocol_err(
            "unexpected MTPZ encrypted handshake payload length",
        ));
    }
    let mut act_msg = response
        .get(136..136 + HANDSHAKE_ENCRYPTED_LEN)
        .ok_or_else(|| protocol_err("MTPZ encrypted handshake payload truncated"))?
        .to_vec();
    aes128_cbc_decrypt_zero_iv(&aes_key, &mut act_msg);

    let mut off = 1usize;
    let certs_len = read_be_u32(&act_msg, off)? as usize;
    off = off
        .checked_add(4)
        .and_then(|v| v.checked_add(certs_len))
        .ok_or_else(|| protocol_err("MTPZ device cert length overflow"))?;

    let rand_len = read_be_u16(&act_msg, off)? as usize;
    off = off
        .checked_add(2)
        .ok_or_else(|| protocol_err("MTPZ random offset overflow"))?;
    let echoed = act_msg
        .get(off..off.saturating_add(rand_len))
        .ok_or_else(|| protocol_err("MTPZ echoed challenge truncated"))?;
    if rand_len != 16 || echoed != expected_random {
        return Err(protocol_err("MTPZ handshake challenge mismatch"));
    }
    off = off
        .checked_add(rand_len)
        .ok_or_else(|| protocol_err("MTPZ random offset overflow"))?;

    let dev_rand_len = read_be_u16(&act_msg, off)? as usize;
    off = off
        .checked_add(2)
        .and_then(|v| v.checked_add(dev_rand_len))
        .and_then(|v| v.checked_add(1))
        .ok_or_else(|| protocol_err("MTPZ device random offset overflow"))?;

    let sig_len = read_be_u16(&act_msg, off)? as usize;
    off = off
        .checked_add(2)
        .and_then(|v| v.checked_add(sig_len))
        .and_then(|v| v.checked_add(1))
        .ok_or_else(|| protocol_err("MTPZ signature offset overflow"))?;

    let mac_len = read_be_u16(&act_msg, off)? as usize;
    off = off
        .checked_add(2)
        .ok_or_else(|| protocol_err("MTPZ MAC offset overflow"))?;
    if mac_len < 20 {
        return Err(protocol_err("MTPZ MAC hash shorter than 20 bytes"));
    }
    let mac_slice = act_msg
        .get(off..off.saturating_add(mac_len))
        .ok_or_else(|| protocol_err("MTPZ MAC hash out of bounds"))?;
    let hash20: [u8; 20] = mac_slice
        .get(..20)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| protocol_err("MTPZ MAC hash missing prefix"))?;
    Ok(hash20)
}

fn make_confirmation_message(hash: &[u8; 20]) -> Result<[u8; 20]> {
    let key: [u8; 16] = hash
        .get(..16)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| protocol_err("missing confirmation CMAC key"))?;
    let mut seed = [0u8; 16];
    if let Some(last) = seed.last_mut() {
        *last = 0x01;
    }
    let mac = aes128_cmac_single_block(&key, &seed)?;
    let mut msg = [0u8; 20];
    if let Some(hdr) = msg.get_mut(..4) {
        hdr.copy_from_slice(&[0x02, 0x03, 0x00, 0x10]);
    }
    if let Some(body) = msg.get_mut(4..20) {
        body.copy_from_slice(&mac);
    }
    Ok(msg)
}

fn enable_trusted_params(hash: &[u8; 20]) -> Result<[u32; 4]> {
    let key: [u8; 16] = hash
        .get(..16)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| protocol_err("missing unlock CMAC key"))?;
    let tail = hash
        .get(16..20)
        .ok_or_else(|| protocol_err("missing unlock CMAC message"))?;
    let mch = aes128_cmac_single_block(&key, tail)?;
    let word = |at: usize| -> Result<u32> {
        let bytes: [u8; 4] = mch
            .get(at..at + 4)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| protocol_err("CMAC output truncated"))?;
        Ok(u32::from_be_bytes(bytes))
    };
    Ok([word(0)?, word(4)?, word(8)?, word(12)?])
}

/// Executes the MTPZ handshake on an already-open PTP session.
pub(crate) fn perform_handshake(transport: &mut dyn PtpTransport) -> Result<()> {
    let keys = load_keys()?;
    perform_handshake_with_keys(transport, &keys)
}

#[cfg(test)]
pub(crate) fn perform_test_handshake(transport: &mut dyn PtpTransport) -> Result<()> {
    perform_handshake_with_keys(transport, test_keys::keys())
}

fn perform_handshake_with_keys(transport: &mut dyn PtpTransport, keys: &MtpzKeys) -> Result<()> {
    // 1. Identify as an MTPZ initiator.
    transport.set_device_prop_string(DEV_PROP_SESSION_INITIATOR, SESSION_INITIATOR)?;

    // 2. Reset any prior trusted app session.
    let (code, _) = transport.execute(OP_END_TRUSTED_APP_SESSION, &[])?;
    check_response(code, "EndTrustedAppSession")?;

    // 3. Send signed Application Certificate Message with 16 CSPRNG challenge bytes.
    let mut random = [0u8; 16];
    getrandom::fill(&mut random)
        .map_err(|err| DeviceError::Io(io::Error::other(format!("OS randomness failed: {err}"))))?;
    let acm = make_application_certificate_message(keys, &random)?;
    let (code, _) = transport.execute_with_send(OP_SEND_WMDRMPD_APP_REQUEST, &[], &acm)?;
    check_response(code, "SendWMDRMPDAppRequest(ACM)")?;

    // 4. Receive and decrypt the device's handshake response.
    let (code, _, data) = transport.execute_with_receive(OP_GET_WMDRMPD_APP_RESPONSE, &[])?;
    check_response(code, "GetWMDRMPDAppResponse")?;
    let hash = parse_handshake_response(keys, &data, &random)?;

    // 5. Send CMAC confirmation message.
    let conf = make_confirmation_message(&hash)?;
    let (code, _) = transport.execute_with_send(OP_SEND_WMDRMPD_APP_REQUEST, &[], &conf)?;
    check_response(code, "SendWMDRMPDAppRequest(Confirm)")?;

    // 6. Enable trusted file operations for this session.
    let params = enable_trusted_params(&hash)?;
    let (code, _) = transport.execute(OP_ENABLE_TRUSTED_FILES_OPS, &params)?;
    check_response(code, "EnableTrustedFilesOperations")?;

    Ok(())
}

/// Best-effort teardown of the MTPZ trusted app session before closing PTP.
pub(crate) fn end_handshake(transport: &mut dyn PtpTransport) {
    let _ = transport.execute(OP_END_TRUSTED_APP_SESSION, &[]);
}

/// Ephemeral 1024-bit RSA test keypair generated once per test process so
/// offline MTPZ handshake and session tests never depend on `bundled-mtpz-keys`
/// or embedded private keys.
#[cfg(test)]
mod test_keys {
    use super::*;

    const SMALL_PRIMES: &[u32] = &[
        3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53, 59, 61, 67, 71, 73, 79, 83, 89,
        97, 101, 103, 107, 109, 113, 127, 131, 137, 139, 149, 151, 157, 163, 167, 173, 179, 181,
        191, 193, 197, 199, 211, 223, 227, 229, 233, 239, 241, 251,
    ];

    fn is_probable_prime(n: &BigUint) -> bool {
        let zero = BigUint::from(0u32);
        let one = BigUint::from(1u32);
        for &p in SMALL_PRIMES {
            if (n % p) == zero {
                return false;
            }
        }
        let n_minus_1 = n - &one;
        let s = n_minus_1.trailing_zeros().unwrap_or(0);
        let d = &n_minus_1 >> s;
        for base in [2u32, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37] {
            let mut x = BigUint::from(base).modpow(&d, n);
            if x == one || x == n_minus_1 {
                continue;
            }
            let mut passed = false;
            for _ in 1..s {
                x = (&x * &x) % n;
                if x == n_minus_1 {
                    passed = true;
                    break;
                }
            }
            if !passed {
                return false;
            }
        }
        true
    }

    fn random_512_bit_prime() -> BigUint {
        loop {
            let mut bytes = [0u8; RSA_BYTES / 2];
            getrandom::fill(&mut bytes).unwrap();
            // Setting the top two bits guarantees p * q is strictly in
            // [2^1023, 2^1024), so the modulus is always 128 bytes with MSB 1.
            bytes[0] |= 0xc0;
            bytes[RSA_BYTES / 2 - 1] |= 1;
            let mut candidate = BigUint::from_bytes_be(&bytes);
            while candidate.bits() == (RSA_BYTES * 4) as u64 {
                if is_probable_prime(&candidate) {
                    return candidate;
                }
                candidate += 2u32;
            }
        }
    }

    fn encode_fixed_hex(val: &BigUint, byte_len: usize) -> String {
        let raw = val.to_bytes_be();
        assert!(raw.len() <= byte_len);
        let mut padded = vec![0u8; byte_len];
        padded[byte_len - raw.len()..].copy_from_slice(&raw);
        let mut out = String::with_capacity(byte_len * 2);
        for byte in padded {
            use std::fmt::Write as _;
            write!(&mut out, "{byte:02x}").unwrap();
        }
        out
    }

    fn bundle() -> &'static (String, MtpzKeys) {
        static BUNDLE: OnceLock<(String, MtpzKeys)> = OnceLock::new();
        BUNDLE.get_or_init(|| {
            let e = BigUint::from(0x0001_0001_u32);
            loop {
                let p = random_512_bit_prime();
                let q = random_512_bit_prime();
                if p == q {
                    continue;
                }
                let phi = (&p - 1u32) * (&q - 1u32);
                let Some(d) = e.modinv(&phi) else {
                    continue;
                };
                let n = &p * &q;
                let text = format!(
                    "10001\n{}\n{}\n{}\n02{}\n",
                    "00".repeat(ENCRYPTION_KEY_BYTES),
                    encode_fixed_hex(&n, RSA_BYTES),
                    encode_fixed_hex(&d, RSA_BYTES),
                    "11".repeat(CERTS_TOTAL_LEN - 1),
                );
                let parsed = MtpzKeys::parse(&text).unwrap();
                return (text, parsed);
            }
        })
    }

    pub(super) fn keys() -> &'static MtpzKeys {
        &bundle().1
    }

    pub(super) fn mtpz_data() -> &'static str {
        &bundle().0
    }
}

/// Test-only helper for building a valid device-side MTPZ handshake response
/// encrypted under the ephemeral test public key, used by both unit tests and
/// the in-memory fake Zune responder.
#[cfg(test)]
pub(crate) fn build_test_device_response(
    host_random: &[u8; 16],
    aes_key: &[u8; 16],
    mac_hash: &[u8; 32],
) -> Vec<u8> {
    let keys = test_keys::keys();

    // Assemble plaintext device message (832 bytes, padded with zeroes).
    let mut plain = Vec::with_capacity(HANDSHAKE_ENCRYPTED_LEN);
    plain.push(0x01); // marker
    let fake_certs = [0x01u8; 8];
    plain.extend_from_slice(&(fake_certs.len() as u32).to_be_bytes());
    plain.extend_from_slice(&fake_certs);
    plain.extend_from_slice(&16u16.to_be_bytes());
    plain.extend_from_slice(host_random);
    let dev_rand = [0x42u8; 16];
    plain.extend_from_slice(&16u16.to_be_bytes());
    plain.extend_from_slice(&dev_rand);
    plain.push(0x01); // sig marker
    let fake_sig = [0xaa; 128];
    plain.extend_from_slice(&128u16.to_be_bytes());
    plain.extend_from_slice(&fake_sig);
    plain.push(0x01); // mac marker
    plain.extend_from_slice(&32u16.to_be_bytes());
    plain.extend_from_slice(mac_hash);
    assert!(plain.len() <= HANDSHAKE_ENCRYPTED_LEN);
    plain.resize(HANDSHAKE_ENCRYPTED_LEN, 0);

    // AES-128-CBC encrypt with zero IV.
    let cipher = Aes128::new(aes_key.into());
    let mut prev = [0u8; 16];
    for chunk in plain.as_chunks_mut::<16>().0 {
        let mut xored = [0u8; 16];
        for i in 0..16 {
            xored[i] = chunk[i] ^ prev[i];
        }
        let mut block = Block::from(xored);
        cipher.encrypt_block(&mut block);
        chunk.copy_from_slice(&block);
        prev.copy_from_slice(&block);
    }

    // OAEP-like key masking and RSA public-key encryption (m^e mod n).
    let mut msg = [0u8; RSA_BYTES];
    msg[1..21].copy_from_slice(&[0x55; 20]); // seed
    msg[111] = 0x01;
    msg[112..128].copy_from_slice(aes_key);
    let db_mask = mgf1_sha1(&msg[1..21], 107);
    xor_into(&mut msg[21..128], &db_mask);
    let seed_mask = mgf1_sha1(&msg[21..128], 20);
    xor_into(&mut msg[1..21], &seed_mask);

    let enc_key_bytes = BigUint::from_bytes_be(&msg)
        .modpow(&keys.e, &keys.n)
        .to_bytes_be();
    let mut enc_key = [0u8; RSA_BYTES];
    let pad = RSA_BYTES - enc_key_bytes.len();
    enc_key[pad..].copy_from_slice(&enc_key_bytes);

    let mut out = Vec::with_capacity(4 + RSA_BYTES + 4 + HANDSHAKE_ENCRYPTED_LEN);
    out.extend_from_slice(&[0x02, 0x02, 0x00, 0x80]);
    out.extend_from_slice(&enc_key);
    out.extend_from_slice(&[0x00, 0x00, 0x03, 0x40]);
    out.extend_from_slice(&plain);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mtpz_data_parser_rejects_malformed_and_mismatched_inputs() {
        // Missing lines.
        assert!(MtpzKeys::parse("10001\n").is_err());

        // Non-hex exponent.
        assert!(MtpzKeys::parse("zzzz\n00\n00\n00\n00\n").is_err());

        // Even public exponent rejected.
        let valid_like = format!(
            "10000\n{}\n{}\n{}\n02{}\n",
            "00".repeat(16),
            "aa".repeat(128),
            "bb".repeat(128),
            "cc".repeat(CERTS_TOTAL_LEN - 1)
        );
        assert!(MtpzKeys::parse(&valid_like).is_err());

        // Wrong encryption key length.
        let short_enc = format!(
            "10001\n{}\n{}\n{}\n02{}\n",
            "00".repeat(15),
            "aa".repeat(128),
            "bb".repeat(128),
            "cc".repeat(CERTS_TOTAL_LEN - 1)
        );
        assert!(MtpzKeys::parse(&short_enc).is_err());

        // Bad cert prefix (must begin with 0x02).
        let bad_cert = format!(
            "10001\n{}\n{}\n{}\n01{}\n",
            "00".repeat(16),
            "aa".repeat(128),
            "bb".repeat(128),
            "cc".repeat(CERTS_TOTAL_LEN - 1)
        );
        assert!(MtpzKeys::parse(&bad_cert).is_err());

        // Syntactically valid lengths but mismatched RSA keypair fails self-check.
        let mismatched = format!(
            "10001\n{}\n{}\n{}\n02{}\n",
            "00".repeat(16),
            "aa".repeat(128),
            "bb".repeat(128),
            "cc".repeat(CERTS_TOTAL_LEN - 1)
        );
        assert!(MtpzKeys::parse(&mismatched).is_err());
    }

    #[test]
    fn ephemeral_mtpz_data_parses_with_comments_and_satisfies_invariants() {
        let keys = test_keys::keys();
        assert_eq!(keys.e, BigUint::from(0x0001_0001_u32));
        assert_eq!(keys.n.to_bytes_be().len(), RSA_BYTES);
        assert_eq!(keys.certs.len(), CERTS_TOTAL_LEN);
        assert_eq!(keys.certs[0], 0x02);

        // Annotated copy with CRLF and comments parses identically.
        let annotated = format!(
            "# comment\r\n\r\n{}",
            test_keys::mtpz_data().replace('\n', "\r\n")
        );
        let parsed = MtpzKeys::parse(&annotated).unwrap();
        assert_eq!(parsed.e, keys.e);
        assert_eq!(parsed.n, keys.n);
        assert_eq!(parsed.d, keys.d);
        assert_eq!(parsed.certs, keys.certs);
    }

    #[cfg(feature = "bundled-mtpz-keys")]
    #[test]
    fn bundled_mtpz_data_parses_with_comments_and_satisfies_invariants() {
        let keys = bundled_keys().unwrap();
        assert_eq!(keys.e, BigUint::from(0x0001_0001_u32));
        assert_eq!(keys.n.to_bytes_be().len(), RSA_BYTES);
        assert_eq!(keys.certs.len(), CERTS_TOTAL_LEN);
        assert_eq!(keys.certs[0], 0x02);

        // Annotated copy with CRLF and comments parses identically.
        let annotated = format!(
            "# comment\r\n\r\n{}",
            include_str!("../assets/mtpz-data").replace('\n', "\r\n")
        );
        let parsed = MtpzKeys::parse(&annotated).unwrap();
        assert_eq!(parsed.e, keys.e);
        assert_eq!(parsed.n, keys.n);
        assert_eq!(parsed.d, keys.d);
        assert_eq!(parsed.certs, keys.certs);
    }

    #[test]
    fn acm_signature_verifies_with_public_key_and_matches_expected_layout() {
        let keys = test_keys::keys();
        let random = [0x11; 16];
        let acm = make_application_certificate_message(keys, &random).unwrap();
        assert_eq!(acm.len(), ACM_TOTAL_LEN);
        assert_eq!(&acm[..7], &[0x02, 0x01, 0x01, 0x00, 0x00, 0x02, 0x75]);
        assert_eq!(
            &acm[7 + CERTS_TOTAL_LEN..7 + CERTS_TOTAL_LEN + 2],
            &[0x00, 0x10]
        );
        assert_eq!(
            &acm[7 + CERTS_TOTAL_LEN + 2..7 + CERTS_TOTAL_LEN + 18],
            &random
        );
        // Verify signature via public exponent: sig^e mod n ends in 0xBC.
        let sig = BigUint::from_bytes_be(&acm[ACM_TOTAL_LEN - RSA_BYTES..]);
        let recovered = sig.modpow(&keys.e, &keys.n).to_bytes_be();
        assert_eq!(recovered.last().copied(), Some(0xbc));
    }

    #[test]
    fn aes128_cmac_matches_rfc4493_test_vectors() {
        let key: [u8; 16] = [
            0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf,
            0x4f, 0x3c,
        ];
        // RFC 4493 Section 4 Example 1: Mlen = 0
        assert_eq!(
            aes128_cmac_single_block(&key, &[]).unwrap(),
            [
                0xbb, 0x1d, 0x69, 0x29, 0xe9, 0x59, 0x37, 0x28, 0x7f, 0xa3, 0x7d, 0x12, 0x9b, 0x75,
                0x67, 0x46,
            ]
        );
        // RFC 4493 Section 4 Example 2: Mlen = 16
        let msg16: [u8; 16] = [
            0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93,
            0x17, 0x2a,
        ];
        assert_eq!(
            aes128_cmac_single_block(&key, &msg16).unwrap(),
            [
                0x07, 0x0a, 0x16, 0xb4, 0x6b, 0x4d, 0x41, 0x44, 0xf7, 0x9b, 0xdd, 0x9d, 0xd0, 0x4a,
                0x28, 0x7c,
            ]
        );
    }

    #[test]
    fn handshake_response_decrypts_and_computes_confirmation_and_unlock_params() {
        let keys = test_keys::keys();
        let random = [0x11; 16];
        let aes_key = [0x33; 16];
        let mac_hash: [u8; 32] = [
            0xf7, 0x7e, 0x47, 0x7a, 0x8e, 0x31, 0x3b, 0x0b, 0x97, 0xd2, 0x61, 0x4c, 0xcf, 0x57,
            0x5f, 0x6f, 0x38, 0x59, 0x18, 0x70, 0x91, 0xfb, 0xad, 0xea, 0x89, 0x50, 0xbf, 0xba,
            0x17, 0x6b, 0xbf, 0xb5,
        ];
        let response = build_test_device_response(&random, &aes_key, &mac_hash);
        let parsed = parse_handshake_response(keys, &response, &random).unwrap();
        assert_eq!(&parsed[..], &mac_hash[..20]);

        let conf = make_confirmation_message(&parsed).unwrap();
        assert_eq!(&conf[..4], &[0x02, 0x03, 0x00, 0x10]);
        let key: [u8; 16] = mac_hash[..16].try_into().unwrap();
        let mut seed = [0u8; 16];
        seed[15] = 0x01;
        assert_eq!(&conf[4..], &aes128_cmac_single_block(&key, &seed).unwrap());

        let params = enable_trusted_params(&parsed).unwrap();
        let mch = aes128_cmac_single_block(&key, &mac_hash[16..20]).unwrap();
        assert_eq!(params[0].to_be_bytes(), mch[0..4]);
        assert_eq!(params[1].to_be_bytes(), mch[4..8]);
        assert_eq!(params[2].to_be_bytes(), mch[8..12]);
        assert_eq!(params[3].to_be_bytes(), mch[12..16]);

        // Wrong expected challenge is rejected cleanly.
        assert!(parse_handshake_response(keys, &response, &[0x22; 16]).is_err());
        // Truncated responses are rejected without panicking.
        assert!(parse_handshake_response(keys, &response[..20], &random).is_err());
    }

    fn encrypt_custom_plaintext(plain_in: &[u8], aes_key: &[u8; 16]) -> Vec<u8> {
        let keys = test_keys::keys();
        let mut plain = plain_in.to_vec();
        plain.resize(HANDSHAKE_ENCRYPTED_LEN, 0);
        let cipher = Aes128::new(aes_key.into());
        let mut prev = [0u8; 16];
        for chunk in plain.as_chunks_mut::<16>().0 {
            let mut xored = [0u8; 16];
            for i in 0..16 {
                xored[i] = chunk[i] ^ prev[i];
            }
            let mut block = Block::from(xored);
            cipher.encrypt_block(&mut block);
            chunk.copy_from_slice(&block);
            prev.copy_from_slice(&block);
        }
        let mut msg = [0u8; RSA_BYTES];
        msg[1..21].copy_from_slice(&[0x55; 20]);
        msg[111] = 0x01;
        msg[112..128].copy_from_slice(aes_key);
        let db_mask = mgf1_sha1(&msg[1..21], 107);
        xor_into(&mut msg[21..128], &db_mask);
        let seed_mask = mgf1_sha1(&msg[21..128], 20);
        xor_into(&mut msg[1..21], &seed_mask);
        let enc_key_bytes = BigUint::from_bytes_be(&msg)
            .modpow(&keys.e, &keys.n)
            .to_bytes_be();
        let mut enc_key = [0u8; RSA_BYTES];
        let pad = RSA_BYTES - enc_key_bytes.len();
        enc_key[pad..].copy_from_slice(&enc_key_bytes);
        let mut out = Vec::with_capacity(4 + RSA_BYTES + 4 + HANDSHAKE_ENCRYPTED_LEN);
        out.extend_from_slice(&[0x02, 0x02, 0x00, 0x80]);
        out.extend_from_slice(&enc_key);
        out.extend_from_slice(&[0x00, 0x00, 0x03, 0x40]);
        out.extend_from_slice(&plain);
        out
    }

    #[test]
    fn malformed_inner_handshake_lengths_are_rejected_without_panicking() {
        let keys = test_keys::keys();
        let random = [0x11; 16];
        let aes_key = [0x44; 16];

        // 1. certs_len overflows the 832-byte payload.
        let mut p1 = vec![0x01];
        p1.extend_from_slice(&0xffff_fff0u32.to_be_bytes());
        assert!(
            parse_handshake_response(keys, &encrypt_custom_plaintext(&p1, &aes_key), &random)
                .is_err()
        );

        // 2. rand_len != 16.
        let mut p2 = vec![0x01];
        p2.extend_from_slice(&0u32.to_be_bytes()); // certs_len = 0
        p2.extend_from_slice(&8u16.to_be_bytes());
        p2.extend_from_slice(&[0x11; 8]);
        assert!(
            parse_handshake_response(keys, &encrypt_custom_plaintext(&p2, &aes_key), &random)
                .is_err()
        );

        // 3. sig_len pushes past payload end.
        let mut p3 = vec![0x01];
        p3.extend_from_slice(&0u32.to_be_bytes());
        p3.extend_from_slice(&16u16.to_be_bytes());
        p3.extend_from_slice(&random);
        p3.extend_from_slice(&0u16.to_be_bytes()); // dev_rand_len = 0
        p3.push(0x01);
        p3.extend_from_slice(&900u16.to_be_bytes()); // > 832
        assert!(
            parse_handshake_response(keys, &encrypt_custom_plaintext(&p3, &aes_key), &random)
                .is_err()
        );

        // 4. mac_len < 20.
        let mut p4 = vec![0x01];
        p4.extend_from_slice(&0u32.to_be_bytes());
        p4.extend_from_slice(&16u16.to_be_bytes());
        p4.extend_from_slice(&random);
        p4.extend_from_slice(&0u16.to_be_bytes());
        p4.push(0x01);
        p4.extend_from_slice(&0u16.to_be_bytes()); // sig_len = 0
        p4.push(0x01);
        p4.extend_from_slice(&10u16.to_be_bytes()); // mac_len = 10 < 20
        assert!(
            parse_handshake_response(keys, &encrypt_custom_plaintext(&p4, &aes_key), &random)
                .is_err()
        );
    }
}
