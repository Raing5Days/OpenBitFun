//! Web UI files by hash on the mesh listener: the third opening of a Link
//! stream, next to TLS (account devices, paired phones) and the end-to-end
//! channel (browsers through the gateway).
//!
//! The server's pool (`openbitfun-link-gateway`, `/app/cas/`) pulls a file it
//! has not stored yet from the device whose bundle lists it:
//!
//! ```text
//! GET /obp-ui/v1/<sha256> HTTP/1.1\r\n...\r\n\r\n
//! ```
//!
//! The answer is `200` with the bytes of the bundle file, or of its `.br`
//! sibling (then with `Content-Encoding: br`), whose own SHA-256 is
//! `<sha256>`, as `application/octet-stream` with `Content-Length`; `404` for
//! any hash not in this host's current manifest (or when it ships no
//! bundle); `400` for a malformed request; `405` for another method; `503`
//! while every fetch slot stays busy. One request per stream, then close.
//! It serves only the public bundle files listed in the manifest (no user
//! data), re-checks their bytes on every read, and only account network
//! members reach it (Link). Browsers never trust these bytes: they check
//! each file against the manifest they got over the end-to-end channel.
//!
//! The same opening answers `GET /obp/mesh/info` with this device's public
//! mesh facts (the JSON the TLS listener serves at that path: device id,
//! protocol, capabilities such as `fleet_v1`, version, certificate
//! fingerprint and `fleetLoad`), so the gateway can rank entry candidates
//! without a TLS handshake. Nothing in it is secret. Older devices answer
//! `404` (or close), which a reader treats as "unknown".

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::mesh::HANDSHAKE_TIMEOUT;
use super::ObpServer;
use crate::authority::MeshIo;
use crate::ui_bundle::{is_sha256_hex, FileEncoding, UiFile, FETCH_PATH_PREFIX};

/// The first byte of the only request this opening takes (`GET`).
pub(crate) const FIRST_BYTE: u8 = b'G';
/// Fetches served at once; more wait for a slot.
pub(crate) const MAX_CONCURRENT: usize = 8;
/// Response writers allowed to feed the Link userspace TCP stack at once.
/// Each stream holds up to a 256 KiB smoltcp send buffer (~211 packets at the
/// Link MTU); capping concurrent writers at 2 keeps bursts inside EasyTier's
/// 512-packet connection queue instead of triggering `Tunnel(BufferFull)`.
pub(crate) const MAX_CONCURRENT_WRITES: usize = 2;
/// Maximum payload bytes handed to `write_all` before yielding to the runtime.
/// Matches `openbitfun-link`'s `RelayWindow` burst size (32 KiB) so one large
/// bundle asset cannot starve pingpong heartbeats or control RPCs on the
/// single-threaded Link runtime.
pub(crate) const WRITE_CHUNK_BYTES: usize = 32 * 1024;
/// How long a fetch waits for a slot before `503`.
const SLOT_WAIT: Duration = Duration::from_secs(10);
/// Write timeout applied once a response has acquired its write slot.
const WRITE_TIMEOUT: Duration = Duration::from_secs(120);
/// The largest request head read.
const MAX_HEAD_BYTES: usize = 8 * 1024;

/// What a request asks for, or how it is refused.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Request {
    Fetch(String),
    /// `GET /obp/mesh/info`.
    Info,
    Refuse(u16, &'static str),
}

/// The info path served on this opening.
pub(crate) const INFO_PATH: &str = "/obp/mesh/info";

/// Reads the request line of `head` (`GET /obp-ui/v1/<sha256> HTTP/1.x`).
pub(crate) fn parse_request(head: &[u8]) -> Request {
    let Ok(text) = std::str::from_utf8(head) else {
        return Request::Refuse(400, "the request is not text");
    };
    let line = text.split("\r\n").next().unwrap_or_default();
    let parts: Vec<&str> = line.split(' ').collect();
    let [method, target, version] = parts[..] else {
        return Request::Refuse(400, "malformed request line");
    };
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Request::Refuse(400, "unsupported HTTP version");
    }
    if method != "GET" {
        return Request::Refuse(405, "only GET is served here");
    }
    if target == INFO_PATH {
        return Request::Info;
    }
    match target.strip_prefix(FETCH_PATH_PREFIX) {
        Some(hash) if is_sha256_hex(hash) => Request::Fetch(hash.to_string()),
        _ => Request::Refuse(404, "not found"),
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

/// The response head and body for `status` (`file` for a `200`).
pub(crate) fn response(status: u16, file: Option<&UiFile>, message: &str) -> (String, Vec<u8>) {
    let mut head = format!("HTTP/1.1 {status} {}\r\n", reason(status));
    let mut cache_control = "no-store";
    let body = match file {
        Some(file) => {
            head.push_str("Content-Type: application/octet-stream\r\n");
            if file.encoding == FileEncoding::Brotli {
                head.push_str("Content-Encoding: br\r\n");
            }
            if status == 200 {
                // Content-addressed by SHA-256 and verified on every read.
                cache_control = "public, max-age=31536000, immutable";
            }
            file.bytes.to_vec()
        }
        None => {
            head.push_str("Content-Type: text/plain; charset=utf-8\r\n");
            if status == 405 {
                head.push_str("Allow: GET\r\n");
            }
            if status == 503 {
                head.push_str("Retry-After: 1\r\n");
            }
            format!("{message}\n").into_bytes()
        }
    };
    head.push_str(&format!(
        "Content-Length: {}\r\nCache-Control: {cache_control}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    (head, body)
}

/// The `200` answer to `GET /obp/mesh/info`, or `503` while signed out.
pub(crate) fn info_response(info: Option<&crate::authority::MeshInfo>) -> (String, Vec<u8>) {
    let Some(body) = info.and_then(|info| serde_json::to_vec(info).ok()) else {
        return response(
            503,
            None,
            "mesh_signed_out: this device is not signed in to an account mesh",
        );
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    (head, body)
}

/// Reads up to the end of the request head.
async fn read_head(stream: &mut Box<dyn MeshIo>) -> std::io::Result<Option<Vec<u8>>> {
    let mut head = Vec::with_capacity(512);
    let mut chunk = [0u8; 1024];
    loop {
        if head.windows(4).any(|window| window == b"\r\n\r\n") {
            return Ok(Some(head));
        }
        if head.len() >= MAX_HEAD_BYTES {
            return Ok(None);
        }
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        head.extend_from_slice(&chunk[..read]);
    }
}

/// The file `hash` names in this host's current bundle (status, file, text),
/// along with the admission permit that stays held until the response finishes
/// writing so the concurrency cap covers network output as well as disk IO.
async fn lookup(
    server: &Arc<ObpServer>,
    hash: String,
) -> (
    u16,
    Option<UiFile>,
    String,
    Option<tokio::sync::OwnedSemaphorePermit>,
) {
    let slots = Arc::clone(&server.ui_fetch_slots);
    let Ok(Ok(permit)) = tokio::time::timeout(SLOT_WAIT, slots.acquire_owned()).await else {
        return (503, None, "busy; retry".to_string(), None);
    };
    let source = Arc::clone(server.ui_bundle());
    let found = tokio::task::spawn_blocking(move || match source.current() {
        Ok(bundle) => Ok(bundle.read(&hash)),
        Err(reason) => Err(reason),
    })
    .await;
    match found {
        Ok(Ok(Some(file))) => (200, Some(file), String::new(), Some(permit)),
        Ok(Ok(None)) => (
            404,
            None,
            "not in this device's web UI bundle".to_string(),
            Some(permit),
        ),
        Ok(Err(reason)) => (404, None, reason, Some(permit)),
        Err(_) => (
            404,
            None,
            "the bundle could not be read".to_string(),
            Some(permit),
        ),
    }
}

/// Writes an HTTP response in bounded chunks, yielding between chunks so large
/// assets never starve heartbeats or control traffic on the Link runtime.
pub(crate) async fn write_response(
    stream: &mut Box<dyn MeshIo>,
    head: &str,
    body: &[u8],
) -> std::io::Result<()> {
    stream.write_all(head.as_bytes()).await?;
    let mut chunks = body.chunks(WRITE_CHUNK_BYTES).peekable();
    while let Some(chunk) = chunks.next() {
        stream.write_all(chunk).await?;
        if chunks.peek().is_some() {
            tokio::task::yield_now().await;
        }
    }
    stream.flush().await?;
    stream.shutdown().await
}

/// Serves one fetch on an inbound mesh stream, then closes it.
pub(crate) async fn serve(server: Arc<ObpServer>, mut stream: Box<dyn MeshIo>, peer: SocketAddr) {
    let head = match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_head(&mut stream)).await {
        Ok(Ok(Some(head))) => Some(head),
        Ok(Ok(None)) => None,
        Ok(Err(_)) | Err(_) => {
            log::debug!("OBP UI fetch closed before its request: peer={}", peer);
            return;
        }
    };
    let (status, head, body, fetch_permit, needs_write_slot) = match head
        .as_deref()
        .map(parse_request)
    {
        Some(Request::Info) => {
            let info = server.mesh_info();
            let (head, body) = info_response(info.as_ref());
            (
                if info.is_some() { 200 } else { 503 },
                head,
                body,
                None,
                false,
            )
        }
        request => {
            let (status, file, message, permit) = match request {
                Some(Request::Fetch(hash)) => lookup(&server, hash).await,
                Some(Request::Refuse(status, message)) => (status, None, message.to_string(), None),
                _ => (431, None, "request head too large".to_string(), None),
            };
            let needs_write_slot = status == 200 && file.is_some();
            let (head, body) = response(status, file.as_ref(), &message);
            (status, head, body, permit, needs_write_slot)
        }
    };
    let write_permit = if needs_write_slot {
        match Arc::clone(&server.ui_fetch_write_slots)
            .acquire_owned()
            .await
        {
            Ok(permit) => Some(permit),
            Err(_) => return,
        }
    } else {
        None
    };
    let written = write_response(&mut stream, &head, &body);
    match tokio::time::timeout(WRITE_TIMEOUT, written).await {
        Ok(Ok(())) => log::debug!(
            "OBP UI fetch answered: peer={}, status={}, bytes={}",
            peer,
            status,
            body.len()
        ),
        Ok(Err(error)) => {
            log::debug!("OBP UI fetch write failed: peer={}, error={}", peer, error)
        }
        Err(_) => log::debug!("OBP UI fetch write timed out: peer={}", peer),
    }
    drop(write_permit);
    drop(fetch_permit);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_lines_are_read_strictly() {
        let hash = "a".repeat(64);
        assert_eq!(
            parse_request(format!("GET /obp-ui/v1/{hash} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes()),
            Request::Fetch(hash.clone())
        );
        assert_eq!(
            parse_request(format!("GET /obp-ui/v1/{hash} HTTP/1.0\r\n\r\n").as_bytes()),
            Request::Fetch(hash.clone())
        );
        let refused = |head: String| match parse_request(head.as_bytes()) {
            Request::Refuse(status, _) => status,
            Request::Fetch(hash) => panic!("{head:?} fetched {hash}"),
            Request::Info => panic!("{head:?} asked for the info"),
        };
        assert_eq!(
            refused(format!("POST /obp-ui/v1/{hash} HTTP/1.1\r\n\r\n")),
            405
        );
        assert_eq!(
            refused(format!(
                "GET /obp-ui/v1/{} HTTP/1.1\r\n\r\n",
                "A".repeat(64)
            )),
            404
        );
        assert_eq!(
            refused(format!("GET /obp-ui/v1/{hash}/x HTTP/1.1\r\n\r\n")),
            404
        );
        assert_eq!(
            refused(format!("GET /obp-ui/v1/../{hash} HTTP/1.1\r\n\r\n")),
            404
        );
        assert_eq!(refused("GET /index.html HTTP/1.1\r\n\r\n".into()), 404);
        assert_eq!(
            refused(format!("GET /obp-ui/v1/{hash} HTTP/2\r\n\r\n")),
            400
        );
        assert_eq!(
            refused(format!("GET  /obp-ui/v1/{hash} HTTP/1.1\r\n\r\n")),
            400
        );
        assert_eq!(refused("GET\r\n\r\n".into()), 400);
        assert_eq!(
            parse_request(b"GET /obp/mesh/info HTTP/1.1\r\nHost: x\r\n\r\n"),
            Request::Info
        );
        assert_eq!(refused("GET /obp/mesh/info/x HTTP/1.1\r\n\r\n".into()), 404);
        assert_eq!(refused("POST /obp/mesh/info HTTP/1.1\r\n\r\n".into()), 405);
    }

    #[test]
    fn brotli_files_are_marked_and_plain_files_are_not() {
        let plain = UiFile {
            bytes: b"abc".to_vec().into(),
            encoding: FileEncoding::Identity,
        };
        let (head, body) = response(200, Some(&plain), "");
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(head.contains("Content-Type: application/octet-stream\r\n"));
        assert!(head.contains("Content-Length: 3\r\n"));
        assert!(head.contains("Cache-Control: public, max-age=31536000, immutable\r\n"));
        assert!(!head.to_ascii_lowercase().contains("content-encoding"));
        assert_eq!(body, b"abc");
        let br = UiFile {
            bytes: b"xy".to_vec().into(),
            encoding: FileEncoding::Brotli,
        };
        let (head, _) = response(200, Some(&br), "");
        assert!(head.contains("Content-Encoding: br\r\n"));
        assert!(head.contains("Cache-Control: public, max-age=31536000, immutable\r\n"));
        let (head, body) = response(404, None, "not found");
        assert!(head.starts_with("HTTP/1.1 404 Not Found\r\n"));
        assert!(head.contains("Cache-Control: no-store\r\n"));
        assert_eq!(body, b"not found\n");
        let (info_head, _) = info_response(None);
        assert!(info_head.contains("Cache-Control: no-store\r\n"));
    }

    #[tokio::test]
    async fn large_bodies_respect_chunk_cap_and_preserve_bytes() {
        use std::pin::Pin;
        use std::sync::Mutex;
        use std::task::{Context, Poll};
        use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

        #[derive(Default)]
        struct Recorded {
            bytes: Vec<u8>,
            write_sizes: Vec<usize>,
            flushed: bool,
            shutdown: bool,
        }

        struct SharedWriter(Arc<Mutex<Recorded>>);

        impl AsyncRead for SharedWriter {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        impl AsyncWrite for SharedWriter {
            fn poll_write(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                let mut guard = self.0.lock().unwrap();
                guard.write_sizes.push(buf.len());
                guard.bytes.extend_from_slice(buf);
                Poll::Ready(Ok(buf.len()))
            }

            fn poll_flush(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                self.0.lock().unwrap().flushed = true;
                Poll::Ready(Ok(()))
            }

            fn poll_shutdown(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                self.0.lock().unwrap().shutdown = true;
                Poll::Ready(Ok(()))
            }
        }

        let head = "HTTP/1.1 200 OK\r\n\r\n";
        let payload: Vec<u8> = (0..(WRITE_CHUNK_BYTES * 3 + 137))
            .map(|i| (i % 251) as u8)
            .collect();
        let recorded = Arc::new(Mutex::new(Recorded::default()));
        let mut stream: Box<dyn MeshIo> = Box::new(SharedWriter(Arc::clone(&recorded)));
        write_response(&mut stream, head, &payload).await.unwrap();

        let state = recorded.lock().unwrap();
        assert!(state.flushed);
        assert!(state.shutdown);
        assert_eq!(state.write_sizes.len(), 5, "head + 4 payload chunks");
        assert_eq!(state.write_sizes[0], head.len());
        assert!(
            state.write_sizes[1..]
                .iter()
                .all(|&n| n <= WRITE_CHUNK_BYTES),
            "unexpected chunk sizes: {:?}",
            state.write_sizes
        );
        assert_eq!(&state.bytes[..head.len()], head.as_bytes());
        assert_eq!(&state.bytes[head.len()..], payload.as_slice());
    }
}
