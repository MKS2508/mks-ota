//! Phases of one install, reported to the app as they happen.
//!
//! The crate already streams byte-level progress from
//! [`crate::download::download`]; what an app could not tell its user was
//! *where* in the cycle an update is (downloading · verifying · ready to
//! apply). [`Phase`] is that vocabulary, and the `*_with_progress`
//! functions here wrap the existing download → verify → stage steps and
//! report each one through `on_phase`. They add no behaviour: the same
//! gates run in the same order as calling the steps by hand.
//!
//! `Failed` is reported right before the `Err` is returned, so a UI driven
//! only by phases never stays stuck on "verifying".

use std::path::{Path, PathBuf};

use crate::download::{self, DownloadOutcome};
use crate::error::OtaError;
use crate::manifest::HubLatest;
use crate::verify;

/// Where an install is. Serialised as `{"phase": "downloading",
/// "downloaded": 10, "total": 20}` (camelCase tag) for webview consumers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "phase", rename_all = "camelCase")]
pub enum Phase {
    /// Asking the hub what is published.
    Checking,
    /// Bytes arriving. `total` is `None` without `Content-Length`.
    Downloading { downloaded: u64, total: Option<u64> },
    /// sha256 + minisign over the bytes on disk.
    Verifying,
    /// Verified and left ready on disk, not active yet.
    Staged,
    /// The app is swapping it in (reload, daemon swap, relaunch).
    Applying,
    /// Applied.
    Done,
    /// Stopped; the string is the error shown to the user.
    Failed { error: String },
}

fn fail<T>(on_phase: &mut impl FnMut(Phase), err: OtaError) -> Result<T, OtaError> {
    on_phase(Phase::Failed { error: err.to_string() });
    Err(err)
}

/// Downloads `latest`'s artifact into `dest` and verifies its minisign
/// signature, reporting `Downloading{..}` per chunk, then `Verifying`, then
/// `Staged`. For full installs (`install::full::{macos,linux}::install`)
/// and sidecar binaries: whatever the app does next with the verified file
/// (swap, relaunch) it reports as `Applying`/`Done` itself.
pub fn download_verified_with_progress(
    latest: &HubLatest,
    dest: &Path,
    pubkey: &str,
    mut on_phase: impl FnMut(Phase),
) -> Result<DownloadOutcome, OtaError> {
    on_phase(Phase::Downloading { downloaded: 0, total: None });
    let outcome = match download::download(&latest.url, dest, latest.sha256_hex(), |p| {
        on_phase(Phase::Downloading { downloaded: p.downloaded, total: p.total })
    }) {
        Ok(o) => o,
        Err(e) => return fail(&mut on_phase, e),
    };
    on_phase(Phase::Verifying);
    if let Err(e) = verify::verify_stream_from_file(&outcome.path, &latest.signature, pubkey) {
        return fail(&mut on_phase, e);
    }
    on_phase(Phase::Staged);
    Ok(outcome)
}

/// Download + [`crate::install::partial::stage`], reporting each phase.
/// `zip_dest` is where the zip is downloaded; it is removed after staging
/// (staged or not), as the slot holds the extracted copy.
///
/// @returns The id of the staged slot (activation stays with the app).
pub fn install_partial_with_progress(
    app_data_dir: &Path,
    latest: &HubLatest,
    zip_dest: &Path,
    pubkey: &str,
    native_version: &str,
    mut on_phase: impl FnMut(Phase),
) -> Result<String, OtaError> {
    on_phase(Phase::Downloading { downloaded: 0, total: None });
    let outcome = match download::download(&latest.url, zip_dest, latest.sha256_hex(), |p| {
        on_phase(Phase::Downloading { downloaded: p.downloaded, total: p.total })
    }) {
        Ok(o) => o,
        Err(e) => return fail(&mut on_phase, e),
    };
    install_partial_from_file_with_progress(
        app_data_dir,
        latest,
        &outcome.path,
        pubkey,
        native_version,
        on_phase,
    )
}

/// The second half of [`install_partial_with_progress`], for a zip already
/// on disk: `Verifying` (both gates run inside `stage`, before any
/// decompression) then `Staged`. Removes `zip_path` either way.
pub fn install_partial_from_file_with_progress(
    app_data_dir: &Path,
    latest: &HubLatest,
    zip_path: &Path,
    pubkey: &str,
    native_version: &str,
    mut on_phase: impl FnMut(Phase),
) -> Result<String, OtaError> {
    on_phase(Phase::Verifying);
    let staged = crate::install::partial::stage(app_data_dir, latest, zip_path, pubkey, native_version);
    let _ = std::fs::remove_file(zip_path);
    match staged {
        Ok(id) => {
            on_phase(Phase::Staged);
            Ok(id)
        }
        Err(e) => fail(&mut on_phase, e),
    }
}

/// Convenience for callers that keep the download in a temp dir.
pub fn temp_zip_path(component: &str, version: &str) -> PathBuf {
    std::env::temp_dir().join(format!("mks-ota-{component}-{version}.zip"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::partial::testkit::{signed_latest, tmpdir, write_file, zip_with, TestKey};

    fn phases_of(f: impl FnOnce(&mut dyn FnMut(Phase))) -> Vec<Phase> {
        let mut seen = Vec::new();
        f(&mut |p| seen.push(p));
        seen
    }

    #[test]
    fn a_good_partial_reports_verifying_then_staged() {
        let dir = tmpdir("progress-good");
        let key = TestKey::generate();
        let zip = zip_with(&[("index.html", b"<html></html>")]);
        let latest = signed_latest(&zip, &key, "1.2.3");
        let path = write_file(&dir, "a.zip", &zip);
        let mut result = None;
        let seen = phases_of(|cb| {
            result = Some(install_partial_from_file_with_progress(
                &dir,
                &latest,
                &path,
                &key.pubkey_payload(),
                "0.0.0",
                cb,
            ));
        });
        assert!(result.unwrap().is_ok());
        assert_eq!(seen, vec![Phase::Verifying, Phase::Staged]);
        assert!(!path.exists(), "the zip is removed after staging");
    }

    #[test]
    fn a_bad_signature_reports_failed_and_never_staged() {
        let dir = tmpdir("progress-bad");
        let key = TestKey::generate();
        let other = TestKey::generate();
        let zip = zip_with(&[("index.html", b"<html></html>")]);
        let latest = signed_latest(&zip, &key, "1.2.3");
        let path = write_file(&dir, "a.zip", &zip);
        let mut result = None;
        let seen = phases_of(|cb| {
            result = Some(install_partial_from_file_with_progress(
                &dir,
                &latest,
                &path,
                &other.pubkey_payload(),
                "0.0.0",
                cb,
            ));
        });
        assert!(result.unwrap().is_err());
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[0], Phase::Verifying);
        assert!(matches!(seen[1], Phase::Failed { .. }), "{seen:?}");
        assert!(!seen.contains(&Phase::Staged));
    }

    #[test]
    fn an_unreachable_url_reports_downloading_then_failed() {
        let dir = tmpdir("progress-unreachable");
        let key = TestKey::generate();
        let zip = zip_with(&[("index.html", b"x")]);
        // signed_latest points at 127.0.0.1:9 (discard port): connection refused.
        let latest = signed_latest(&zip, &key, "1.2.3");
        let seen = phases_of(|cb| {
            let r = download_verified_with_progress(&latest, &dir.join("f"), &key.pubkey_payload(), cb);
            assert!(r.is_err());
        });
        assert_eq!(seen.first(), Some(&Phase::Downloading { downloaded: 0, total: None }));
        assert!(matches!(seen.last(), Some(Phase::Failed { .. })), "{seen:?}");
        assert!(!seen.contains(&Phase::Verifying));
    }

    #[test]
    fn phases_serialise_with_a_camel_case_tag() {
        let v = serde_json::to_value(Phase::Downloading { downloaded: 1, total: Some(2) }).unwrap();
        assert_eq!(v, serde_json::json!({"phase":"downloading","downloaded":1,"total":2}));
        let v = serde_json::to_value(Phase::Staged).unwrap();
        assert_eq!(v, serde_json::json!({"phase":"staged"}));
    }
}
