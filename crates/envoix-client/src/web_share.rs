//! Read-only, foreground HTTP sharing of a sealed selection on a trusted LAN.
//! Readers open one sealed file at a time, including during ZIP downloads.
//! No peer, history or link is registered with the Agent or rendezvous service.

mod archive;
mod page;

use archive::ARCHIVE_PATH;

use crate::api::{CanonicalTransferJob, CompressionPolicyV2, ManifestEntryKindV2};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures_util::{StreamExt, TryStreamExt, stream};
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::{Bytes, Frame};
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use std::collections::BTreeSet;
use std::convert::Infallible;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::Instant;

pub const LINK_LIFETIME: Duration = Duration::from_secs(15 * 60);
// Monotonic time can pause during system suspend. Even idle listeners
// should notice a wall-clock expiry soon after the device wakes.
const CLOCK_RECHECK: Duration = Duration::from_secs(15);
const MAX_CLIENTS: usize = 12;
const CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const HEADER_LIMIT: usize = 32 * 1024;
const STREAM_CHUNK: usize = 128 * 1024;
const TOKEN_BYTES: usize = 16;

type Body = UnsyncBoxBody<Bytes, io::Error>;

pub struct WebShare {
    listener: TcpListener,
    address: SocketAddrV4,
    state: Arc<ShareState>,
}

struct ShareState {
    job: CanonicalTransferJob,
    files: Vec<u32>,
    archive_names: Vec<String>,
    prefix: String,
    authority: String,
    expires: Instant,
    wall_expiry: SystemTime,
}

fn local(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_loopback()
}

/// Offer concrete private IPv4 addresses. The sender chooses an interface,
/// particularly when a VPN and a Wi-Fi connection are both available.
pub fn private_addresses() -> io::Result<Vec<Ipv4Addr>> {
    Ok(if_addrs::get_if_addrs()?
        .into_iter()
        .filter_map(|iface| match iface.ip() {
            IpAddr::V4(ip) if ip.is_private() => Some(ip),
            _ => None,
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect())
}

impl WebShare {
    /// Prepare desktop/CLI paths in memory, completing enumeration and
    /// refusing unresolved sources before opening the listener.
    pub async fn bind_paths(paths: Vec<PathBuf>, listen: SocketAddrV4) -> io::Result<Self> {
        let mut job =
            CanonicalTransferJob::new(CompressionPolicyV2::Never).map_err(io::Error::other)?;
        for path in paths {
            job.add_local_path(path).await.map_err(io::Error::other)?;
        }
        job.prepare_all().await.map_err(io::Error::other)?;
        job.seal_for_send().map_err(io::Error::other)?;
        Self::bind(job, listen).await
    }

    /// Bind a single local IPv4 address. Port zero lets the OS choose.
    pub async fn bind(job: CanonicalTransferJob, listen: SocketAddrV4) -> io::Result<Self> {
        if !local(*listen.ip()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "choose a private LAN or loopback IPv4 address",
            ));
        }
        job.validate_durable()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid selection"))?;
        let manifest = job.sendable_manifest().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "seal the selection before sharing",
            )
        })?;
        let files: Vec<_> = manifest
            .entries
            .iter()
            .filter(|entry| entry.kind == ManifestEntryKindV2::RegularFile)
            .map(|entry| entry.entry_id)
            .collect();
        if files.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "select at least one regular file",
            ));
        }
        let archive_names = if manifest.entries.len() > 1 {
            job.portable_entry_names().map_err(io::Error::other)?
        } else {
            Vec::new()
        };
        let mut secret = [0; TOKEN_BYTES];
        getrandom::fill(&mut secret)
            .map_err(|_| io::Error::other("could not create a temporary link"))?;
        let listener = TcpListener::bind(listen).await?;
        let SocketAddr::V4(address) = listener.local_addr()? else {
            return Err(io::Error::other("expected an IPv4 listener"));
        };
        let authority = if address.port() == 80 {
            address.ip().to_string()
        } else {
            address.to_string()
        };
        let state = Arc::new(ShareState {
            job,
            files,
            archive_names,
            authority,
            prefix: format!("/s/{}", URL_SAFE_NO_PAD.encode(secret)),
            expires: Instant::now() + LINK_LIFETIME,
            wall_expiry: SystemTime::now() + LINK_LIFETIME,
        });
        Ok(Self {
            listener,
            address,
            state,
        })
    }

    pub fn totals(&self) -> envoix_protocol::manifest_v2::ManifestTotalsV2 {
        self.state.job.manifest().expect("sealed selection").totals
    }

    pub fn expires_at(&self) -> SystemTime {
        self.state.wall_expiry
    }

    /// A temporary bearer URL. Display it only to the sender.
    pub fn url(&self) -> String {
        format!("http://{}{}", self.state.authority, self.state.prefix)
    }

    /// Stop admitting requests on expiry. Dropping this future immediately
    /// revokes the listener and all active downloads, including on Ctrl+C.
    pub async fn serve(self) -> io::Result<()> {
        let mut clients = JoinSet::new();
        loop {
            let remaining = self.state.remaining();
            if remaining.is_zero() {
                break;
            }
            tokio::select! {
                biased;
                _ = tokio::time::sleep(remaining.min(CLOCK_RECHECK)) => continue,
                Some(result) = clients.join_next(), if !clients.is_empty() => result?,
                incoming = self.listener.accept(), if clients.len() < MAX_CLIENTS => {
                    let (socket, peer) = incoming?;
                    if let SocketAddr::V4(peer) = peer && local(*peer.ip()) && peer.ip().is_loopback() == self.address.ip().is_loopback() {
                        clients.spawn(serve_client(socket, self.state.clone()));
                    }
                }
            }
        }
        drop(self.listener);
        while let Some(result) = clients.join_next().await {
            result?;
        }
        Ok(())
    }
}

async fn serve_client(socket: TcpStream, state: Arc<ShareState>) {
    let progress = Arc::new(tokio::sync::Notify::new());
    let activity = progress.clone();
    let service = service_fn(move |request| {
        let state = state.clone();
        let activity = activity.clone();
        async move {
            let mut response = state.handle(request).await.map(|content| {
                content.map_frame(move |frame| {
                    activity.notify_one();
                    frame
                })
            });
            let headers = response.headers_mut();
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            headers.insert(
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            );
            headers.insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(
                "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'"));
            Ok::<_, Infallible>(response)
        }
    });
    // No connection reuse. Bound header time and memory per client.
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT)
        .max_buf_size(HEADER_LIMIT)
        .keep_alive(false)
        .serve_connection(TokioIo::new(socket), service);
    // An idle reader cannot keep the foreground command alive indefinitely.
    tokio::pin!(connection);
    loop {
        tokio::select! {
            _ = &mut connection => return,
            _ = tokio::time::sleep(CLIENT_IDLE_TIMEOUT) => return,
            _ = progress.notified() => {}
        }
    }
}

fn body(data: impl Into<Bytes>) -> Body {
    Full::new(data.into())
        .map_err(|never| match never {})
        .boxed_unsync()
}

fn error(status: StatusCode) -> Response<Body> {
    let mut response = Response::new(body(status.canonical_reason().unwrap_or("Request failed")));
    *response.status_mut() = status;
    response
}

impl ShareState {
    fn remaining(&self) -> Duration {
        self.expires.saturating_duration_since(Instant::now()).min(
            self.wall_expiry
                .duration_since(SystemTime::now())
                .unwrap_or_default(),
        )
    }

    async fn handle(self: &Arc<Self>, request: Request<hyper::body::Incoming>) -> Response<Body> {
        let headers = request.headers();
        let uri = request.uri();
        if self.remaining().is_zero()
            || uri.authority().is_some()
            || headers.get_all(header::HOST).iter().count() != 1
            || headers
                .get(header::HOST)
                .is_none_or(|h| h != self.authority.as_str())
        {
            return error(StatusCode::NOT_FOUND);
        }
        let Some(path) = uri.path().strip_prefix(&self.prefix) else {
            return error(StatusCode::NOT_FOUND);
        };
        if !matches!(*request.method(), Method::GET | Method::HEAD) {
            let mut response = error(StatusCode::METHOD_NOT_ALLOWED);
            response
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
            return response;
        }
        if path.is_empty() || path == "/" {
            return page::listing(self, uri.query(), headers);
        }
        if path == ARCHIVE_PATH && uri.query().is_none() && !self.archive_names.is_empty() {
            return self.archive_response(request.method() == Method::HEAD);
        }
        let Some(id) = path
            .strip_prefix("/d/")
            .and_then(decimal)
            .and_then(|id| u32::try_from(id).ok())
            .filter(|id| uri.query().is_none() && self.files.binary_search(id).is_ok())
        else {
            return error(StatusCode::NOT_FOUND);
        };
        self.download(id, headers, request.method() == Method::HEAD)
            .await
    }

    async fn download(&self, id: u32, headers: &HeaderMap, head: bool) -> Response<Body> {
        let entry = &self.job.manifest().expect("sealed selection").entries[id as usize];
        let size = entry.plaintext_size;
        // Browsers may require a validator to resume. The manifest revision
        // identifies the sealed selection. Every read still checks the source.
        let revision = self.job.structural_digest().expect("sealed selection");
        let etag = format!("\"{}-{id}\"", URL_SAFE_NO_PAD.encode(revision.0));
        let mut validators = headers.get_all(header::IF_RANGE).iter();
        let partial = !head
            && headers.contains_key(header::RANGE)
            && validators.next().is_none_or(|v| v == etag.as_str())
            && validators.next().is_none();
        let range = if partial {
            let mut values = headers.get_all(header::RANGE).iter();
            let Some(range) = values
                .next()
                .and_then(|value| value.to_str().ok())
                .and_then(|raw| byte_range(raw, size))
                .filter(|_| values.next().is_none())
            else {
                let mut response = error(StatusCode::RANGE_NOT_SATISFIABLE);
                response.headers_mut().insert(
                    header::CONTENT_RANGE,
                    HeaderValue::from_str(&format!("bytes */{size}")).expect("numeric range"),
                );
                return response;
            };
            range
        } else {
            0..size
        };
        let Ok(chunks) = self.open_chunks(id, range.clone()).await else {
            return error(StatusCode::CONFLICT);
        };
        let length = range.end - range.start;
        let mut response = Response::builder()
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_DISPOSITION, attachment(&entry.component))
            .header(header::ETAG, etag)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_LENGTH, length);
        if partial {
            response = response.status(StatusCode::PARTIAL_CONTENT).header(
                header::CONTENT_RANGE,
                format!("bytes {}-{}/{size}", range.start, range.end - 1),
            );
        }
        let content = if head || length == 0 {
            body(Bytes::new())
        } else {
            StreamBody::new(chunks.map_ok(Frame::data)).boxed_unsync()
        };
        response.body(content).expect("validated download headers")
    }

    async fn open_chunks(
        &self,
        id: u32,
        range: Range<u64>,
    ) -> io::Result<stream::BoxStream<'static, io::Result<Bytes>>> {
        let source = self
            .job
            .source_for_sealed_entry(id)
            .map_err(io::Error::other)?;
        let mut file = source.open().await.map_err(io::Error::other)?;
        if range.start != 0 {
            file.seek(io::SeekFrom::Start(range.start)).await?;
        }
        let length = range.end - range.start;
        // One independent cursor per reader. Never read past the sealed
        // length. A changed or truncated source must not complete the body.
        let chunks = stream::try_unfold(
            (file, source, length),
            |(mut file, source, left)| async move {
                if left == 0 {
                    return Ok::<_, io::Error>(None);
                }
                let count = left.min(STREAM_CHUNK as u64) as usize;
                let mut bytes = vec![0; count];
                file.read_exact(&mut bytes).await?;
                source
                    .verify_unchanged()
                    .await
                    .map_err(|_| io::Error::other("source changed"))?;
                Ok(Some((
                    Bytes::from(bytes),
                    (file, source, left - count as u64),
                )))
            },
        );
        Ok(chunks.boxed())
    }
}

fn attachment(name: &str) -> String {
    let fallback: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded = utf8_percent_encode(name, NON_ALPHANUMERIC);
    format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

fn decimal(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

/// A single HTTP byte range, normalized to Rust's half-open convention.
fn byte_range(raw: &str, size: u64) -> Option<Range<u64>> {
    let (unit, interval) = raw.split_once('=')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (first, last) = interval.split_once('-')?;
    let (start, end) = match (first, last) {
        ("", suffix) => (size.saturating_sub(decimal(suffix)?), size),
        (first, "") => (decimal(first)?, size),
        (first, last) => (decimal(first)?, decimal(last)?.saturating_add(1).min(size)),
    };
    (start < end).then_some(start..end)
}

#[cfg(test)]
mod tests;
