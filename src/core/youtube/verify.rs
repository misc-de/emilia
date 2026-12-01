//! Authenticity check for `yt-dlp` self-updates.
//!
//! The managed zipapp is executed, so a download that merely arrived over TLS
//! from the same release page is not enough: a compromised release asset would
//! be code execution. yt-dlp publishes `SHA2-256SUMS` plus a detached OpenPGP
//! signature `SHA2-256SUMS.sig` with every stable and nightly release. We verify
//! that signature against the **embedded** release signing key, then check the
//! zipapp's SHA-256 against the signed `yt-dlp` line.
//!
//! The signature is a plain OpenPGP v4 RSA/PKCS#1 v1.5 signature over SHA-512,
//! so it is checked here with the `rsa`/`sha2` crates the tree already has
//! instead of pulling in a full OpenPGP implementation. Only exactly that shape
//! is accepted (v4, binary document, RSA, SHA-256/512); anything else fails
//! closed.

use anyhow::{Result, anyhow, bail};
use base64::Engine;
use rsa::{BoxedUint, Pkcs1v15Sign, RsaPublicKey, traits::PublicKeyParts};
use sha2::Digest;

/// yt-dlp release signing key ("Simon Sawicki (yt-dlp signing key)"), verbatim
/// copy of `public.key` from the yt-dlp repository (added in commit 12647e03d4,
/// "[build] Sign SHA files and release public key", 2023-03-03; unchanged since).
/// Fingerprint cross-checked against keys.openpgp.org and keyserver.ubuntu.com.
/// If yt-dlp ever rotates this key, updates fail verification (the existing or
/// bundled copy keeps working) until the app ships the new key.
const SIGNING_KEY_ASC: &str = include_str!("yt-dlp-signing-key.asc");

/// v4 fingerprint of [`SIGNING_KEY_ASC`]:
/// `AC0C BBE6 848D 6A87 3464  AF4E 57CF 6593 3B5A 7581`.
/// Checked every time the key is loaded, so an edited key file cannot slip in.
const SIGNING_KEY_FPR: [u8; 20] = [
    0xAC, 0x0C, 0xBB, 0xE6, 0x84, 0x8D, 0x6A, 0x87, 0x34, 0x64, 0xAF, 0x4E, 0x57, 0xCF, 0x65, 0x93,
    0x3B, 0x5A, 0x75, 0x81,
];

/// DER `DigestInfo` prefixes (RFC 8017 §9.2, note 1) for PKCS#1 v1.5.
const SHA256_PREFIX: &[u8] = &[
    0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05,
    0x00, 0x04, 0x20,
];
const SHA512_PREFIX: &[u8] = &[
    0x30, 0x51, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x03, 0x05,
    0x00, 0x04, 0x40,
];

/// Name of the zipapp's line in `SHA2-256SUMS`.
pub(super) const ZIPAPP_NAME: &str = "yt-dlp";

/// Full check of a downloaded update: `sig` must be a valid signature by the
/// yt-dlp release key over `sums`, and `zipapp` must hash to the signed
/// [`ZIPAPP_NAME`] entry and look like a Python zipapp. Returns that SHA-256.
pub(super) fn verify_update(zipapp: &[u8], sums: &[u8], sig: &[u8]) -> Result<[u8; 32]> {
    verify_detached(sums, sig)?;
    let sums = std::str::from_utf8(sums).map_err(|_| anyhow!("SHA2-256SUMS is not text"))?;
    let expected = expected_sha256(sums, ZIPAPP_NAME)
        .ok_or_else(|| anyhow!("SHA2-256SUMS has no entry for {ZIPAPP_NAME}"))?;
    if sha2::Sha256::digest(zipapp).as_slice() != expected {
        bail!("yt-dlp checksum does not match the signed SHA2-256SUMS");
    }
    check_zipapp(zipapp)?;
    Ok(expected)
}

/// Verifies a detached binary OpenPGP signature over `data` against the
/// embedded release key. Accepts the file if any signature packet in it checks
/// out (a key transition may ship several).
pub(super) fn verify_detached(data: &[u8], sig: &[u8]) -> Result<()> {
    let key = signing_key()?;
    let mut rest = sig;
    let mut last_err = anyhow!("no signature packet");
    while !rest.is_empty() {
        let (tag, body, tail) = next_packet(rest)?;
        rest = tail;
        if tag != 2 {
            continue;
        }
        match verify_signature_packet(&key, data, body) {
            Ok(()) => return Ok(()),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

/// The SHA-256 listed for `name` in a GNU-style `SHA2-256SUMS` file.
pub(super) fn expected_sha256(sums: &str, name: &str) -> Option<[u8; 32]> {
    sums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let (hex, file) = (parts.next()?, parts.next()?);
        if parts.next().is_some() || file.strip_prefix('*').unwrap_or(file) != name {
            return None;
        }
        decode_hex32(hex)
    })
}

/// Cheap sanity check that the file really is a Python zipapp (shebang line
/// naming python, then a zip archive) — so we never hand `python3` anything
/// else, even if a checksum list were to name some other kind of file.
pub(super) fn check_zipapp(data: &[u8]) -> Result<()> {
    let line_end = data
        .iter()
        .take(256)
        .position(|&b| b == b'\n')
        .ok_or_else(|| anyhow!("yt-dlp download has no shebang line"))?;
    let shebang = &data[..line_end];
    if !shebang.starts_with(b"#!") || !shebang.windows(6).any(|w| w == b"python") {
        bail!("yt-dlp download is not a Python zipapp");
    }
    let zip = &data[line_end + 1..];
    // Local file header right after the shebang, end-of-central-directory
    // record within the last 64 KiB + 22 bytes (max comment length + record).
    let tail = &zip[zip.len().saturating_sub(0xFFFF + 22)..];
    if !zip.starts_with(b"PK\x03\x04") || !tail.windows(4).any(|w| w == b"PK\x05\x06") {
        bail!("yt-dlp download is not a zip archive");
    }
    Ok(())
}

/// Parses the embedded armored key, checks its fingerprint and returns the RSA
/// public key of its primary key packet.
fn signing_key() -> Result<RsaPublicKey> {
    let bin = dearmor(SIGNING_KEY_ASC)?;
    let (tag, body, _) = next_packet(&bin)?;
    if tag != 6 {
        bail!("embedded yt-dlp key: no public key packet");
    }
    if v4_fingerprint(body)? != SIGNING_KEY_FPR {
        bail!("embedded yt-dlp key: fingerprint mismatch");
    }
    // v4 key: version, 4-byte creation time, algorithm, then the MPIs n and e.
    if body.len() < 6 || body[0] != 4 || body[5] != 1 {
        bail!("embedded yt-dlp key: not a v4 RSA key");
    }
    let (n, rest) = read_mpi(&body[6..])?;
    let (e, _) = read_mpi(rest)?;
    Ok(RsaPublicKey::new(
        BoxedUint::from_be_slice_vartime(n),
        BoxedUint::from_be_slice_vartime(e),
    )?)
}

/// v4 key fingerprint: SHA-1 over `0x99 || u16 length || key packet body`.
fn v4_fingerprint(body: &[u8]) -> Result<[u8; 20]> {
    let len = u16::try_from(body.len()).map_err(|_| anyhow!("key packet too long"))?;
    let mut h = sha1::Sha1::new();
    h.update([0x99]);
    h.update(len.to_be_bytes());
    h.update(body);
    Ok(h.finalize().into())
}

/// Checks one v4 signature packet body (RFC 9580 §5.2.3, §5.2.4).
fn verify_signature_packet(key: &RsaPublicKey, data: &[u8], body: &[u8]) -> Result<()> {
    let &[version, sig_type, pk_algo, hash_algo, h1, h2, ..] = body else {
        bail!("truncated signature packet");
    };
    if version != 4 {
        bail!("unsupported signature version {version}");
    }
    // 0x00 = signature of a binary document; a text signature (0x01) would
    // need line-ending canonicalisation and is never what yt-dlp ships.
    if sig_type != 0x00 {
        bail!("unexpected signature type {sig_type:#04x}");
    }
    if pk_algo != 1 && pk_algo != 3 {
        bail!("signature is not RSA");
    }
    let hashed_end = 6 + usize::from(u16::from_be_bytes([h1, h2]));
    let hashed_subpackets = body
        .get(6..hashed_end)
        .ok_or_else(|| anyhow!("truncated signature packet"))?;
    check_hashed_subpackets(hashed_subpackets)?;
    let unhashed_len = body
        .get(hashed_end..hashed_end + 2)
        .map(|b| usize::from(u16::from_be_bytes([b[0], b[1]])))
        .ok_or_else(|| anyhow!("truncated signature packet"))?;
    let p = hashed_end + 2 + unhashed_len;
    let left16 = body
        .get(p..p + 2)
        .ok_or_else(|| anyhow!("truncated signature packet"))?;
    let (sig_mpi, _) = read_mpi(&body[p + 2..])?;

    // Hashed: the data, the signed part of the packet, then the v4 trailer.
    let mut trailer = vec![0x04, 0xFF];
    trailer.extend_from_slice(&(hashed_end as u32).to_be_bytes());
    let signed = &body[..hashed_end];
    let (digest, prefix): (Vec<u8>, &[u8]) = match hash_algo {
        8 => (
            hash_parts::<sha2::Sha256>(&[data, signed, &trailer]),
            SHA256_PREFIX,
        ),
        10 => (
            hash_parts::<sha2::Sha512>(&[data, signed, &trailer]),
            SHA512_PREFIX,
        ),
        other => bail!("unsupported signature hash algorithm {other}"),
    };
    // Quick reject (and a sanity check of our parsing) before the RSA math.
    if digest[..2] != *left16 {
        bail!("signature does not match the data");
    }
    // The MPI drops leading zero bytes; RSA wants the full modulus width.
    let size = key.size();
    if sig_mpi.len() > size {
        bail!("signature too long");
    }
    let mut sig = vec![0u8; size - sig_mpi.len()];
    sig.extend_from_slice(sig_mpi);
    let mut digest_info = prefix.to_vec();
    digest_info.extend_from_slice(&digest);
    key.verify(Pkcs1v15Sign::new_unprefixed(), &digest_info, &sig)
        .map_err(|_| anyhow!("bad signature over SHA2-256SUMS"))
}

fn hash_parts<D: Digest>(parts: &[&[u8]]) -> Vec<u8> {
    let mut h = D::new();
    for part in parts {
        h.update(part);
    }
    h.finalize().to_vec()
}

/// Rejects signatures carrying a critical subpacket we do not understand (as
/// the spec requires) and ones that have expired.
fn check_hashed_subpackets(mut sp: &[u8]) -> Result<()> {
    let mut created: Option<u64> = None;
    let mut expires_after: Option<u64> = None;
    while !sp.is_empty() {
        let (len, hdr) = match sp[0] {
            l @ 0..192 => (usize::from(l), 1),
            l @ 192..255 => {
                let b = *sp.get(1).ok_or_else(|| anyhow!("truncated subpacket"))?;
                (((usize::from(l) - 192) << 8) + usize::from(b) + 192, 2)
            }
            255 => {
                let b = sp.get(1..5).ok_or_else(|| anyhow!("truncated subpacket"))?;
                (u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize, 5)
            }
        };
        let sub = sp
            .get(hdr..hdr + len)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("truncated subpacket"))?;
        sp = &sp[hdr + len..];
        let (kind, critical, val) = (sub[0] & 0x7F, sub[0] & 0x80 != 0, &sub[1..]);
        let as_u32 =
            || -> Option<u64> { Some(u64::from(u32::from_be_bytes(val.try_into().ok()?))) };
        match kind {
            2 => created = as_u32(),
            3 => expires_after = as_u32(),
            // Issuer key id / fingerprint and the like: informational only.
            _ if !critical => {}
            _ => bail!("signature has an unknown critical subpacket {kind}"),
        }
    }
    if let (Some(created), Some(after)) = (created, expires_after)
        && after != 0
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if now >= created.saturating_add(after) {
            bail!("signature has expired");
        }
    }
    Ok(())
}

/// Splits off one OpenPGP packet: `(tag, body, rest)`. Partial and
/// indeterminate lengths are rejected; neither appears in keys or signatures.
fn next_packet(data: &[u8]) -> Result<(u8, &[u8], &[u8])> {
    let truncated = || anyhow!("truncated OpenPGP packet");
    let ctb = *data.first().ok_or_else(truncated)?;
    if ctb & 0x80 == 0 {
        bail!("not an OpenPGP packet");
    }
    let (tag, len, hdr): (u8, usize, usize) = if ctb & 0x40 != 0 {
        // New format.
        let o1 = *data.get(1).ok_or_else(truncated)?;
        match o1 {
            0..192 => (ctb & 0x3F, usize::from(o1), 2),
            192..224 => {
                let o2 = *data.get(2).ok_or_else(truncated)?;
                (
                    ctb & 0x3F,
                    ((usize::from(o1) - 192) << 8) + usize::from(o2) + 192,
                    3,
                )
            }
            255 => {
                let b = data.get(2..6).ok_or_else(truncated)?;
                (
                    ctb & 0x3F,
                    u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize,
                    6,
                )
            }
            _ => bail!("partial-length OpenPGP packet"),
        }
    } else {
        // Old format: tag in bits 5..2, length type in bits 1..0.
        let tag = (ctb >> 2) & 0x0F;
        match ctb & 0x03 {
            0 => (tag, usize::from(*data.get(1).ok_or_else(truncated)?), 2),
            1 => {
                let b = data.get(1..3).ok_or_else(truncated)?;
                (tag, usize::from(u16::from_be_bytes([b[0], b[1]])), 3)
            }
            2 => {
                let b = data.get(1..5).ok_or_else(truncated)?;
                (
                    tag,
                    u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize,
                    5,
                )
            }
            _ => bail!("indeterminate-length OpenPGP packet"),
        }
    };
    let end = hdr.checked_add(len).ok_or_else(truncated)?;
    let body = data.get(hdr..end).ok_or_else(truncated)?;
    Ok((tag, body, &data[end..]))
}

/// Reads one multiprecision integer: `(big-endian bytes, rest)`.
fn read_mpi(data: &[u8]) -> Result<(&[u8], &[u8])> {
    let b = data.get(..2).ok_or_else(|| anyhow!("truncated MPI"))?;
    let bytes = usize::from(u16::from_be_bytes([b[0], b[1]])).div_ceil(8);
    let mpi = data
        .get(2..2 + bytes)
        .ok_or_else(|| anyhow!("truncated MPI"))?;
    Ok((mpi, &data[2 + bytes..]))
}

/// Decodes the base64 body of an ASCII-armored block (headers and the CRC24
/// line are skipped; the fingerprint check covers integrity).
fn dearmor(text: &str) -> Result<Vec<u8>> {
    let mut lines = text.lines().map(str::trim);
    lines
        .find(|l| l.starts_with("-----BEGIN PGP "))
        .ok_or_else(|| anyhow!("no armor header"))?;
    // Armor headers ("Comment: …") end at the first blank line.
    for l in lines.by_ref() {
        if l.is_empty() {
            break;
        }
    }
    let mut b64 = String::new();
    for l in lines {
        if l.starts_with("-----END ") || (l.starts_with('=') && l.len() == 5) {
            break;
        }
        b64.push_str(l);
    }
    Ok(base64::engine::general_purpose::STANDARD.decode(b64)?)
}

fn decode_hex32(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let nibble = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = [0u8; 32];
    for (o, &[hi, lo]) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
        *o = (nibble(hi)? << 4) | nibble(lo)?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Real release data (signature by the yt-dlp key), stored without the
    // zipapp itself: stable 2026.11.23 and nightly 2026.11.24.232653 (whose
    // signature MPI is shorter than the modulus, exercising the padding).
    const STABLE_SUMS: &[u8] = include_bytes!("testdata/SHA2-256SUMS-2026.11.23");
    const STABLE_SIG: &[u8] = include_bytes!("testdata/SHA2-256SUMS-2026.11.23.sig");
    const NIGHTLY_SUMS: &[u8] = include_bytes!("testdata/SHA2-256SUMS-nightly-2026.11.24.232653");
    const NIGHTLY_SIG: &[u8] =
        include_bytes!("testdata/SHA2-256SUMS-nightly-2026.11.24.232653.sig");

    #[test]
    fn embedded_key_loads_with_the_pinned_fingerprint() {
        let key = signing_key().expect("embedded key");
        assert_eq!(key.size(), 512, "RSA-4096");
    }

    #[test]
    fn real_release_signatures_verify() {
        verify_detached(STABLE_SUMS, STABLE_SIG).expect("stable");
        verify_detached(NIGHTLY_SUMS, NIGHTLY_SIG).expect("nightly");
    }

    #[test]
    fn tampered_sums_are_rejected() {
        let mut sums = STABLE_SUMS.to_vec();
        // Swap one hex digit of the yt-dlp checksum.
        sums[0] = if sums[0] == b'e' { b'f' } else { b'e' };
        assert!(verify_detached(&sums, STABLE_SIG).is_err());
        // Appending a forged line must fail too.
        let mut sums = STABLE_SUMS.to_vec();
        sums.extend_from_slice(format!("{}  yt-dlp\n", "0".repeat(64)).as_bytes());
        assert!(verify_detached(&sums, STABLE_SIG).is_err());
        // The other release's signature does not cover this file.
        assert!(verify_detached(STABLE_SUMS, NIGHTLY_SIG).is_err());
    }

    #[test]
    fn tampered_or_garbage_signatures_are_rejected() {
        let mut sig = STABLE_SIG.to_vec();
        let last = sig.len() - 1;
        sig[last] ^= 0x01;
        assert!(verify_detached(STABLE_SUMS, &sig).is_err());
        assert!(verify_detached(STABLE_SUMS, &[]).is_err());
        assert!(verify_detached(STABLE_SUMS, &STABLE_SIG[..100]).is_err());
        assert!(verify_detached(STABLE_SUMS, b"not a signature").is_err());
    }

    #[test]
    fn sums_lookup_finds_exactly_the_zipapp_line() {
        let sums = std::str::from_utf8(STABLE_SUMS).unwrap();
        let want = decode_hex32("e8665ed64d6b9172773e812f891fb707a0cb1ee8d9ef4fc1acb00cabee4c5256");
        assert_eq!(expected_sha256(sums, ZIPAPP_NAME), want);
        // `yt-dlp.exe`, `yt-dlp_linux` etc. must not match.
        assert_eq!(expected_sha256("ab  yt-dlp.exe\n", ZIPAPP_NAME), None);
        let line = format!("{}  yt-dlp_linux\n", "1".repeat(64));
        assert_eq!(expected_sha256(&line, ZIPAPP_NAME), None);
    }

    /// A minimal well-formed zipapp: shebang, local file header, empty EOCD.
    fn fake_zipapp() -> Vec<u8> {
        let mut z = b"#!/usr/bin/env python3\nPK\x03\x04".to_vec();
        z.extend_from_slice(&[0; 26]);
        z.extend_from_slice(b"PK\x05\x06");
        z.extend_from_slice(&[0; 18]);
        z
    }

    #[test]
    fn zipapp_shape_is_checked() {
        check_zipapp(&fake_zipapp()).expect("zipapp");
        assert!(check_zipapp(b"#!/bin/sh\nPK\x03\x04PK\x05\x06").is_err());
        assert!(check_zipapp(b"<html>rate limited</html>").is_err());
        let mut no_zip = b"#!/usr/bin/env python3\n".to_vec();
        no_zip.extend_from_slice(b"print('hi')\n");
        assert!(check_zipapp(&no_zip).is_err());
    }

    #[test]
    fn update_with_a_checksum_mismatch_is_rejected() {
        // Valid signature, valid zipapp shape, but not the signed file.
        assert!(verify_update(&fake_zipapp(), STABLE_SUMS, STABLE_SIG).is_err());
    }
}
