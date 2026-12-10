//! minisign signature verification — content signature AND the trusted
//! comment's global signature (ADR-0045 D8 L5: "verificación completa").
//! The hub verifies only the content signature and explicitly delegates
//! the rest to the client (`hub/lib/minisign.ts:40-42`); `minisign-verify`
//! does both for free (`rust-minisign-verify` `lib.rs:334-346`, per
//! `/tmp/ota-crates-report.md` §1).

use std::fs::File;
use std::io::Read;
use std::path::Path;

use base64::Engine as _;
use minisign_verify::{PublicKey, Signature};

use crate::error::OtaError;

const CHUNK: usize = 64 * 1024;

/// Verifies `artifact` against `sig` (minisign `.sig` text) with `pubkey`
/// (bare base64 public-key payload, e.g. what `HubLatest` does not carry —
/// the pubkey is app-specific, baked in by the caller). Whole artifact in
/// memory — use [`verify_stream_from_file`] for large artifacts already on
/// disk.
pub fn verify_bytes(artifact: &[u8], sig: &str, pubkey: &str) -> Result<(), OtaError> {
    let pk = parse_pubkey(pubkey)?;
    let signature = decode_signature(sig)?;
    pk.verify(artifact, &signature, false).map_err(map_minisign_err)
}

/// Verifies a file on disk with constant RAM via
/// `PublicKey::verify_stream` — only prehashed (`ED`) signatures support
/// this, and `tauri signer sign` always produces those
/// (`/tmp/ota-crates-report.md` §1, "Streaming: sólo prehashed"). A legacy
/// (`Ed`) signature fails closed with `UnsupportedLegacyMode` — it does not
/// silently fall back to loading the file into memory.
pub fn verify_stream_from_file(path: &Path, sig: &str, pubkey: &str) -> Result<(), OtaError> {
    let pk = parse_pubkey(pubkey)?;
    let signature = decode_signature(sig)?;
    let mut verifier = pk.verify_stream(&signature).map_err(map_minisign_err)?;
    let mut file = File::open(path)?;
    let mut buf = [0u8; CHUNK];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        verifier.update(&buf[..n]);
    }
    verifier.finalize().map_err(map_minisign_err)
}

fn parse_pubkey(pubkey: &str) -> Result<PublicKey, OtaError> {
    PublicKey::from_base64(pubkey.trim()).map_err(|e| OtaError::SignatureMalformed(e.to_string()))
}

/// Decodes a minisign `.sig`, tolerating the base64-wrapped form some
/// legacy rows carry (`tpv-el-haido2`'s backfilled releases). Tries the
/// raw multi-line format first; on failure, unwraps base64 **once** and
/// retries — never loops (handoff M1: "Una vez, no en bucle").
fn decode_signature(sig: &str) -> Result<Signature, OtaError> {
    if let Ok(signature) = Signature::decode(sig) {
        return Ok(signature);
    }
    let decoded = base64::engine::general_purpose::STANDARD.decode(sig.trim()).map_err(|_| {
        OtaError::SignatureMalformed("not a minisign signature, and not valid base64 either".into())
    })?;
    let text = String::from_utf8(decoded)
        .map_err(|_| OtaError::SignatureMalformed("base64-decoded signature is not valid UTF-8".into()))?;
    Signature::decode(&text).map_err(map_minisign_err)
}

fn map_minisign_err(e: minisign_verify::Error) -> OtaError {
    use minisign_verify::Error as E;
    match e {
        E::UnexpectedKeyId => OtaError::UnexpectedKeyId,
        E::InvalidSignature => OtaError::InvalidSignature,
        other => OtaError::SignatureMalformed(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_artifact::{signed_artifact, SignedArtifact};
    use std::sync::OnceLock;

    /// One signed artifact for the module: the key is throwaway, generated
    /// per process, so nothing here depends on a published release.
    fn art() -> &'static SignedArtifact {
        static ART: OnceLock<SignedArtifact> = OnceLock::new();
        ART.get_or_init(signed_artifact)
    }

    #[test]
    fn verifies_the_artifact_and_signature() {
        let a = art();
        verify_bytes(&a.bytes, &a.raw_signature, &a.pubkey).expect("artifact + its signature must verify");
    }

    #[test]
    fn one_byte_tampering_fails() {
        let a = art();
        let mut tampered = a.bytes.clone();
        tampered[0] ^= 0xFF;
        let err = verify_bytes(&tampered, &a.raw_signature, &a.pubkey).unwrap_err();
        assert!(matches!(err, OtaError::InvalidSignature), "got {err:?}");
    }

    #[test]
    fn wrong_key_gives_unexpected_key_id_not_a_generic_error() {
        let a = art();
        let err = verify_bytes(&a.bytes, &a.raw_signature, &a.other_pubkey).unwrap_err();
        assert!(matches!(err, OtaError::UnexpectedKeyId), "got {err:?}");
    }

    #[test]
    fn accepts_raw_and_base64_wrapped_signature_forms() {
        let a = art();
        verify_bytes(&a.bytes, &a.raw_signature, &a.pubkey).expect("raw 4-line form");
        let wrapped = base64::engine::general_purpose::STANDARD.encode(&a.raw_signature);
        verify_bytes(&a.bytes, &wrapped, &a.pubkey).expect("base64-wrapped Tauri form");
    }

    #[test]
    fn streams_the_artifact_from_a_temp_file() {
        let a = art();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Wraith.app.tar.gz");
        std::fs::write(&path, &a.bytes).unwrap();
        verify_stream_from_file(&path, &a.raw_signature, &a.pubkey).expect("streaming verify of the file");
    }

    #[test]
    fn streaming_also_rejects_a_tampered_file() {
        let a = art();
        let mut tampered = a.bytes.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xFF;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Wraith.app.tar.gz");
        std::fs::write(&path, &tampered).unwrap();
        let err = verify_stream_from_file(&path, &a.raw_signature, &a.pubkey).unwrap_err();
        assert!(matches!(err, OtaError::InvalidSignature), "got {err:?}");
    }
}
