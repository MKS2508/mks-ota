//! Hermetic stand-in for the artifact the hub used to serve to these tests:
//! a `Wraith.app.tar.gz` built in memory, signed with a throwaway minisign
//! key, and a loopback HTTP server that honours `Range` (what `download`
//! resumes with). No network, no state outside the process.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;

use sha2::{Digest, Sha256};

use crate::install::partial::testkit::TestKey;

/// Pseudo-random filler: gzip cannot shrink it, so the archive spans many
/// download chunks (64 KiB) and "half of it" is a meaningful resume point.
fn filler(len: usize) -> Vec<u8> {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..len)
        .map(|_| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (state >> 33) as u8
        })
        .collect()
}

/// A `.tar.gz` shaped like what `tauri build` emits: everything under a
/// leading `Wraith.app/` component.
pub(crate) fn app_bundle_tar_gz() -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    let mut add = |path: &str, bytes: &[u8]| {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        tar.append_data(&mut header, path, bytes).unwrap();
    };
    add("Wraith.app/Contents/Info.plist", b"<plist>hermetic fixture</plist>");
    add("Wraith.app/Contents/MacOS/wraithd", &filler(1_000_000));
    tar.into_inner().unwrap().finish().unwrap()
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// The artifact, its sha256, and a signature under a fresh key.
pub(crate) struct SignedArtifact {
    pub bytes: Vec<u8>,
    pub sha256: String,
    pub raw_signature: String,
    pub pubkey: String,
    /// Payload of a keypair unrelated to `pubkey`.
    pub other_pubkey: String,
}

pub(crate) fn signed_artifact() -> SignedArtifact {
    let bytes = app_bundle_tar_gz();
    let key = TestKey::generate();
    SignedArtifact {
        sha256: sha256_hex(&bytes),
        raw_signature: key.sign(&bytes),
        pubkey: key.pubkey_payload(),
        other_pubkey: TestKey::generate().pubkey_payload(),
        bytes,
    }
}

/// Serves `bytes` on every GET at the returned URL; understands
/// `Range: bytes=a-b` / `bytes=a-` (206 / 416). The thread dies with the
/// test process.
pub(crate) fn serve(bytes: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let bytes = bytes.clone();
            thread::spawn(move || handle(stream, &bytes));
        }
    });
    format!("http://{addr}/Wraith.app.tar.gz")
}

fn handle(mut stream: TcpStream, bytes: &[u8]) {
    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
    }
    let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
    let len = bytes.len() as u64;
    let range = head.lines().find_map(|l| l.strip_prefix("range: bytes=")).map(|r| {
        let (a, b) = r.trim().split_once('-').unwrap_or((r, ""));
        let start: u64 = a.parse().unwrap_or(0);
        let end: u64 = b.parse().unwrap_or(len.saturating_sub(1)).min(len.saturating_sub(1));
        (start, end)
    });
    let response_head = match range {
        Some((start, _)) if start >= len => {
            format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        }
        Some((start, end)) => format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{len}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            end - start + 1
        ),
        None => format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"),
    };
    let body = match range {
        Some((start, _)) if start >= len => &bytes[0..0],
        Some((start, end)) => &bytes[start as usize..=end as usize],
        None => bytes,
    };
    let _ = stream.write_all(response_head.as_bytes());
    let _ = stream.write_all(body);
}
