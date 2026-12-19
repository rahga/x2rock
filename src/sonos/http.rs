//! The one HTTP client, deliberately minimal, over TCP or TLS.
//!
//! Lifted out of `upnp.rs` when SMAPI arrived. UPnP talks plain HTTP to a player
//! on the LAN; SMAPI talks HTTPS to a music service on the internet. The framing
//! is the same HTTP/1.1 in both directions, and there is little enough of it that
//! one small client beats a dependency.
//!
//! It reads to end of stream, so it needs `Connection: close` and handles
//! `Transfer-Encoding: chunked`, which is what both ends actually send.
//!
//! **Timeouts are the caller's, not this module's.** A player on the same switch
//! and a service in another country do not deserve the same patience, and search
//! is invoked from a bar widget where an unbounded wait is the failure mode that
//! matters. See "Rule: talking to a service never enters the daemon" in
//! docs/architecture.md.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

/// Sent on every request that does not carry its own.
///
/// Not politeness. Deezer's SMAPI endpoint answers `getDeviceLinkCode` with an
/// empty HTTP 200 when the request has no `User-Agent`, which arrives here as
/// "answered HTTP 200 with an empty body" and made the service look dead - it
/// was recorded for a fortnight as Deezer being broken. Any non-empty value
/// satisfies it; verified 2026-09-17 against `api.deezer.com/sonos`, where even
/// `a` gets the real reply. A caller that sends its own `User-Agent` keeps it.
const AGENT: &str = concat!("x2rock/", env!("CARGO_PKG_VERSION"));

/// The ceiling on a text response, as read off the wire and again after it is
/// decompressed. No SMAPI page, UPnP reply or radio directory document comes
/// anywhere near it - a browse page is a hundred items, a queue a thousand - so
/// it is not a size the services hit, but a stop against the two things a caller
/// cannot otherwise bound: a server that never closes the connection, and a
/// compressed body that inflates far past what it sent. Both would otherwise
/// grow in memory until the request's timeout, and a service's reply ultimately
/// reaches the long-lived bar widget. The binary paths (cover art, speech) carry
/// their own, smaller caps; this is the one for documents.
const MAX_TEXT_BYTES: usize = 16 * 1024 * 1024;

/// Where a request is going, and how to reach it: the host and port out of a
/// URL, and whether its scheme wants TLS. A player on the LAN arrives here as
/// an `http://<ip>:1400` URL like everything else.
struct Endpoint {
    host: String,
    port: u16,
    tls: bool,
}

impl Endpoint {
    fn authority(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// The `Host` header. Port 443 is elided because some services answer a
    /// literal `host:443` with a redirect to themselves.
    fn host_header(&self) -> String {
        if self.port == 443 {
            self.host.clone()
        } else {
            self.authority()
        }
    }
}

/// Split `https://host[:port]/path` into an endpoint and a path.
///
/// Only the two schemes a Sonos deployment produces are accepted; anything else
/// is a service descriptor we have misread, and guessing at it would turn that
/// into a confusing network error later.
fn parse_url(url: &str) -> Result<(Endpoint, String)> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| anyhow!("not a URL: {}", without_query(url)))?;
    let tls = match scheme {
        "https" => true,
        "http" => false,
        other => bail!("unsupported scheme {other:?} in {}", without_query(url)),
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    // A bare IPv6 authority would need brackets; no Sonos service uses one, and
    // accepting it silently would mis-split on the colons.
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
            (h, p.parse().context("port")?)
        }
        _ => (authority, if tls { 443 } else { 80 }),
    };
    if host.is_empty() {
        bail!("no host in {}", without_query(url));
    }
    Ok((
        Endpoint {
            host: host.to_string(),
            port,
            tls,
        },
        path.to_string(),
    ))
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            // Real certificate validation here, unlike the player socket in
            // `local.rs`: a music service is a public host with a real name and
            // a real chain, and this one leaves the LAN.
            let roots = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            // The shared provider, named rather than taken from the process
            // default; see `sonos::crypto_provider` for why.
            let provider = super::crypto_provider();
            Arc::new(
                rustls::ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .expect("the default provider supports the default protocol versions")
                    .with_root_certificates(roots)
                    .with_no_client_auth(),
            )
        })
        .clone()
}

/// One HTTP/1.1 POST, returning `(status, body)`.
///
/// `timeout` bounds the whole exchange, connect included, so a caller always
/// gets an answer or an error within it.
pub async fn post(
    url: &str,
    headers: &[(&str, &str)],
    body: &str,
    timeout: Duration,
) -> Result<(u16, String)> {
    let (endpoint, path) = parse_url(url)?;
    let authority = endpoint.authority();
    let (status, head, body) = within(
        timeout,
        "talking to",
        &authority,
        exchange(
            &endpoint,
            "POST",
            &path,
            headers,
            Some(body),
            false,
            Some(MAX_TEXT_BYTES),
        ),
    )
    .await?;
    Ok((status, text(&head, body, &authority)?))
}

/// `fut` under `timeout`, its expiry reported as "timed out after .. `doing`
/// `target`". The one place the deadline is applied, so every request below
/// gets the same bound - connect included - and says what it was doing when it
/// ran out.
///
/// The target is named without its query string, which is where a credential
/// rides - Plex's `X-Plex-Token` in a cover URL - and this error is logged.
async fn within<T>(
    timeout: Duration,
    doing: &str,
    target: &str,
    fut: impl Future<Output = Result<T>>,
) -> Result<T> {
    let target = without_query(target);
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| anyhow!("timed out after {timeout:?} {doing} {target}"))?
}

/// `url` up to its `?`, so a query-string credential never reaches an error.
/// Every error in this module that names a URL names it through this.
fn without_query(url: &str) -> &str {
    url.split_once('?').map_or(url, |(before, _)| before)
}

/// One HTTP/1.1 GET. Service manifests and presentation maps are plain
/// documents on a CDN, fetched with no credential of any kind.
pub async fn get(url: &str, timeout: Duration) -> Result<(u16, String)> {
    get_with(url, timeout, &[]).await
}

/// A GET that carries headers. Only the radio directory needs this so far, to
/// send the `User-Agent` its operators ask third-party clients for; Sonos's own
/// CDN wants nothing.
pub async fn get_with(
    url: &str,
    timeout: Duration,
    headers: &[(&str, &str)],
) -> Result<(u16, String)> {
    let (endpoint, path) = parse_url(url)?;
    let (status, head, body) = within(
        timeout,
        "fetching",
        url,
        exchange(
            &endpoint,
            "GET",
            &path,
            headers,
            None,
            false,
            Some(MAX_TEXT_BYTES),
        ),
    )
    .await?;
    Ok((status, text(&head, body, &endpoint.authority())?))
}

/// A GET for a binary body, read to at most `limit` bytes: `(status, head,
/// body)`, the body with any chunked framing removed and nothing else done to
/// it - no gunzip, which would undo the cap, so a caller that cannot use a
/// compressed body checks `Content-Encoding` in the head and refuses it.
///
/// **Over `limit` is an error, not a truncated body.** The read stops as soon
/// as the raw response passes the cap and the socket is dropped, so a server
/// that sends more - or never stops - costs at most `limit` plus one read of
/// memory. Written for cover art, which the bar widget used to hand straight
/// to Qt with no bound at all.
pub async fn get_bytes(
    url: &str,
    timeout: Duration,
    limit: usize,
) -> Result<(u16, String, Vec<u8>)> {
    get_bytes_with(url, &[], timeout, limit).await
}

/// [`get_bytes`] with headers: a capped binary GET that carries a credential.
pub async fn get_bytes_with(
    url: &str,
    headers: &[(&str, &str)],
    timeout: Duration,
    limit: usize,
) -> Result<(u16, String, Vec<u8>)> {
    bytes("GET", url, headers, None, timeout, limit).await
}

/// A POST whose answer is a binary body - speech from a text-to-speech
/// service - under the same cap as [`get_bytes`].
pub async fn post_bytes(
    url: &str,
    headers: &[(&str, &str)],
    body: &str,
    timeout: Duration,
    limit: usize,
) -> Result<(u16, String, Vec<u8>)> {
    bytes("POST", url, headers, Some(body), timeout, limit).await
}

/// The one capped binary exchange the three above name.
async fn bytes(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
    timeout: Duration,
    limit: usize,
) -> Result<(u16, String, Vec<u8>)> {
    let (endpoint, path) = parse_url(url)?;
    within(
        timeout,
        "talking to",
        url,
        exchange(&endpoint, method, &path, headers, body, false, Some(limit)),
    )
    .await
}

/// One header's value out of a raw HTTP head, by name, case-insensitively.
/// The first line - a status line or a request line - is skipped.
pub fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().skip(1).find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

/// Ask a URL what it is, reading its headers and nothing else.
///
/// Returns the status and the raw response head, for a caller that needs the
/// headers rather than the body - which so far is one caller, deciding whether
/// a URL a music service handed back is a finite file or a live broadcast.
///
/// **The `Range` is a courtesy; stopping at the headers is the guarantee.** A
/// one-byte range asks the server to send almost nothing, and most honour it -
/// but plenty do not: of six stations taken from the radio directory on
/// 2026-09-22, two (`jking.cdnstream1.com`, `jazzblues.ice.infomaniak.ch`)
/// ignored it and streamed indefinitely. So the read stops as soon as the
/// header terminator arrives and the socket is dropped, which bounds this at
/// one round trip whatever the server decides to send. The first version of
/// this read to end of stream and would have buffered a live station for the
/// whole of its caller's timeout, on every fallback play.
///
/// `HEAD` would be the obvious method and is not used: CDNs answer it
/// inconsistently, and some of the signed URLs here reject it outright while
/// serving the same URL to a `GET` perfectly well.
pub async fn probe(url: &str, timeout: Duration) -> Result<(u16, String)> {
    let (endpoint, path) = parse_url(url)?;
    let (status, head, _) = within(
        timeout,
        "probing",
        url,
        exchange(
            &endpoint,
            "GET",
            &path,
            &[("Range", "bytes=0-0")],
            None,
            true,
            None,
        ),
    )
    .await?;
    Ok((status, head))
}

/// The answer to any inbound request for something not served here - a
/// favicon, a stray prefetch, a wrong path.
pub const NOT_FOUND: &[u8] =
    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// Read one inbound HTTP message - the head plus any `Content-Length` body - to
/// a string, giving up after `within` or once it runs past `cap` bytes.
///
/// For the few listeners this tool opens (the GENA callback, the sign-in
/// redirect, the clip server), each on a port open to anything on the network,
/// not only the peer it is waiting for: a peer that connects and says nothing,
/// or never stops talking, costs a bounded wait and a bounded buffer. A read
/// error ends the message where it stands.
pub async fn read_message<S: AsyncRead + Unpin>(
    stream: &mut S,
    within: Duration,
    cap: usize,
) -> Result<String> {
    tokio::time::timeout(within, read_bounded(stream, cap))
        .await
        .map_err(|_| anyhow!("no complete HTTP message within {within:?}"))?
}

async fn read_bounded<S: AsyncRead + Unpin>(stream: &mut S, cap: usize) -> Result<String> {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if raw.len() > cap {
            bail!("an HTTP message ran past {cap} bytes");
        }
        let head_end = raw.windows(4).position(|w| w == b"\r\n\r\n");
        if let Some(end) = head_end {
            let head = String::from_utf8_lossy(&raw[..end]);
            let want = header(&head, "Content-Length")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
            // Saturating: the length is the peer's to name, and an absurd one
            // must run into the cap above rather than overflow the sum.
            if raw.len() >= (end + 4).saturating_add(want) {
                break;
            }
        }
        match stream.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

/// The method and the path (query stripped) off a request line, or `None` for
/// anything that is not one.
pub fn parse_request(head: &str) -> Option<(&str, &str)> {
    let line = head.lines().next()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    let version = parts.next()?;
    if !version.starts_with("HTTP/") {
        return None;
    }
    let path = target.split(['?', '#']).next().unwrap_or(target);
    Some((method, path))
}

/// Percent-encode one value for a URL: everything unreserved passes through,
/// everything else becomes `%xx` in lowercase hex.
///
/// Shared rather than copied - it was written for Plex's client identifier and
/// pin code, and a search term going to the radio directory needs exactly the
/// same treatment. A second copy would be a second chance to get it wrong.
pub fn urlencode(value: &str) -> String {
    const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push('%');
                out.push(HEX_DIGITS[(b >> 4) as usize] as char);
                out.push(HEX_DIGITS[(b & 0xf) as usize] as char);
            }
        }
    }
    out
}

/// [`urlencode`] undone: each `%xx` becomes its byte, and a `%` not followed by
/// two hex digits is left as it is.
pub fn urldecode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = bytes.get(i + 1..i + 3)
            && let Ok(hex) = std::str::from_utf8(hex)
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `head_only` stops the read as soon as the response headers are complete,
/// leaving the body unread and the socket to be dropped. Only [`probe`] wants
/// it, and it is not an optimisation: without it a server that ignores `Range`
/// streams its whole body into memory, which for a live radio station never
/// ends at all. `limit` caps the raw response in bytes - see [`get_bytes`].
///
/// Returns the status, the head, and the body with chunked framing removed;
/// [`text`] makes a document of it.
async fn exchange(
    endpoint: &Endpoint,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
    head_only: bool,
    limit: Option<usize>,
) -> Result<(u16, String, Vec<u8>)> {
    let authority = endpoint.authority();
    let stream = TcpStream::connect(&authority)
        .await
        .with_context(|| format!("connecting to {authority}"))?;

    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {}\r\n",
        endpoint.host_header()
    );
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("user-agent"))
    {
        head.push_str(&format!("User-Agent: {AGENT}\r\n"));
    }
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    // A GET carries no Content-Length: some servers read one as a promise of a
    // body and wait for it.
    if let Some(body) = body {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("Connection: close\r\n\r\n");
    let request = format!("{head}{}", body.unwrap_or(""));

    if endpoint.tls {
        let host = &endpoint.host;
        let name = rustls::pki_types::ServerName::try_from(host.clone())
            .with_context(|| format!("not a valid TLS server name: {host}"))?;
        let stream = TlsConnector::from(tls_config())
            .connect(name, stream)
            .await
            .with_context(|| format!("TLS handshake with {host}"))?;
        round_trip(stream, &request, &authority, head_only, limit).await
    } else {
        round_trip(stream, &request, &authority, head_only, limit).await
    }
}

async fn round_trip<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    request: &str,
    authority: &str,
    head_only: bool,
    limit: Option<usize>,
) -> Result<(u16, String, Vec<u8>)> {
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;

    // Read to end of stream, but tolerate an unclean one. Plenty of servers -
    // SomaFM among them - answer a `Connection: close` request by dropping the
    // socket without a TLS close_notify, which rustls reports as
    // `UnexpectedEof`. The response is already complete at that point, so
    // failing on it would turn a working service into an intermittent one.
    // A truncated body is caught below, against the length the head promised:
    // a parse alone does not catch it for a body nobody parses - cover art is
    // judged by its first bytes, a speech clip by being non-empty - nor for a
    // JSON prefix that happens to be valid on its own.
    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    // Where to resume looking for the header terminator, so a `head_only` read
    // does not rescan everything it already has on each pass. Three back, since
    // the terminator can straddle a chunk boundary.
    let mut scanned = 0usize;
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if let Some(limit) = limit
                    && raw.len() > limit
                {
                    bail!("{authority} sent more than {limit} bytes");
                }
                if head_only {
                    if raw[scanned..].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                    scanned = raw.len().saturating_sub(3);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && !raw.is_empty() => break,
            Err(e) => return Err(e).with_context(|| format!("reading from {authority}")),
        }
    }

    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("malformed HTTP response from {authority}"))?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let body = &raw[split + 4..];

    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow!("no HTTP status in response from {authority}"))?;
    // A head-only read left the body unread on purpose, so there is none to
    // decode: handing its first fragment to `dechunk` failed a chunked reply
    // as truncated, and failed it or not depending on how the reads fell.
    if head_only {
        return Ok((status, head.into_owned(), Vec::new()));
    }
    let chunked = header(&head, "Transfer-Encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let body = if chunked {
        // Chunked framing wins over any Content-Length, and `dechunk` checks
        // its own end.
        dechunk(body)?
    } else {
        // A status that carries no body is exempt whatever its header says.
        let bodiless = (100..200).contains(&status) || status == 204 || status == 304;
        if let Some(promised) = header(&head, "Content-Length").and_then(|v| v.trim().parse().ok())
            && !bodiless
            && body.len() < promised
        {
            bail!(
                "{authority} promised {promised} bytes and sent {} before closing",
                body.len()
            );
        }
        body.to_vec()
    };
    Ok((status, head.into_owned(), body))
}

/// A response body as a document: gunzipped if it says so, then UTF-8.
fn text(head: &str, body: Vec<u8>, authority: &str) -> Result<String> {
    // Transfer-Encoding is unwrapped before Content-Encoding, which is the order
    // they were applied in.
    //
    // This client never asks for a compressed body - it sends no
    // `Accept-Encoding` at all, and HTTP/1.1 says that means any encoding is
    // acceptable rather than none. Deezer takes it at its word and gzips, and
    // ignores an explicit `Accept-Encoding: identity` too, so declining is not
    // on offer: the only way to read the reply is to be able to decompress it.
    // `x-gzip` included, since it contains `gzip`.
    let encoded =
        header(head, "Content-Encoding").is_some_and(|v| v.to_ascii_lowercase().contains("gzip"));
    let body = if encoded {
        gunzip(&body, MAX_TEXT_BYTES).with_context(|| format!("gzip body from {authority}"))?
    } else {
        body
    };
    // Services answer UTF-8 and some of them lead with a BOM, which every XML
    // parser then refuses as content before the declaration. Its bytes are
    // dropped before decoding, so the text is built once.
    let body = body.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&body);
    Ok(String::from_utf8_lossy(body).into_owned())
}

/// Unwrap one gzip member (RFC 1952) into the deflate stream inside it.
///
/// `miniz_oxide` decompresses raw deflate and zlib, not gzip, and the only
/// difference is the wrapper: a ten-byte header, up to four optional
/// variable-length fields, then deflate, then an eight-byte trailer. The
/// trailer needs no handling - inflate stops at the final block and ignores
/// what follows - so this is header arithmetic and nothing more. Pulling in a
/// second crate to do that much would be the larger change.
fn gunzip(data: &[u8], limit: usize) -> Result<Vec<u8>> {
    // Magic, then the compression method: deflate is the only one ever defined.
    let [0x1f, 0x8b, 0x08, flags, ..] = data else {
        bail!("not a gzip member");
    };
    let flags = *flags;
    let mut at = 10;
    // FEXTRA: a two-byte little-endian length, then that many bytes.
    if flags & 0b0000_0100 != 0 {
        let len = data
            .get(at..at + 2)
            .ok_or_else(|| anyhow!("truncated gzip extra field"))?;
        at += 2 + u16::from_le_bytes([len[0], len[1]]) as usize;
    }
    // FNAME and FCOMMENT: NUL-terminated strings, skipped including the NUL.
    for flag in [0b0000_1000, 0b0001_0000] {
        if flags & flag != 0 {
            let end = data
                .get(at..)
                .and_then(|rest| rest.iter().position(|b| *b == 0))
                .ok_or_else(|| anyhow!("unterminated gzip header string"))?;
            at += end + 1;
        }
    }
    // FHCRC: a two-byte CRC over the header, which is not checked here - a
    // corrupt header will fail the inflate that follows anyway.
    if flags & 0b0000_0010 != 0 {
        at += 2;
    }
    let deflate = data
        .get(at..)
        .ok_or_else(|| anyhow!("gzip header runs past the end of the body"))?;
    // A capped inflate: the raw body was already read under a cap, but a gzip
    // member can inflate to many times its compressed size, so the cap is
    // applied again here rather than trusting the ratio. A body over the limit
    // reports `HasMoreOutput`, and a corrupt one its own status; either way the
    // reply is unusable, so both become the same error.
    miniz_oxide::inflate::decompress_to_vec_with_limit(deflate, limit)
        .map_err(|e| anyhow!("would not decompress: {:?}", e.status))
}

fn dechunk(mut data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len());
    loop {
        let line_end = data
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| anyhow!("truncated chunked body"))?;
        let size_text = std::str::from_utf8(&data[..line_end])?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_text, 16)
            .with_context(|| format!("bad chunk size {size_text:?}"))?;
        data = &data[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        // `checked_add`, because `size` came off the wire: a hex size near
        // `usize::MAX` would wrap `size + 2` to something tiny, pass the length
        // check, and the slice below would panic - and this is the daemon,
        // which aborts on panic. A bad chunk header is a bad reply, not a crash.
        let Some(need) = size.checked_add(2) else {
            bail!("bad chunk size {size_text:?}");
        };
        if data.len() < need {
            bail!("truncated chunk");
        }
        out.extend_from_slice(&data[..size]);
        data = &data[need..];
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn a_timeout_names_the_url_without_its_query() {
        let e = super::within(
            Duration::from_millis(1),
            "fetching",
            "http://10.0.0.5:32400/photo?X-Plex-Token=secret",
            std::future::pending::<Result<()>>(),
        )
        .await
        .unwrap_err();
        let text = format!("{e:#}");
        assert!(
            text.ends_with("fetching http://10.0.0.5:32400/photo"),
            "{text}"
        );
        assert!(!text.contains("secret"), "{text}");
    }

    use super::*;

    #[test]
    fn a_request_line_yields_method_and_path_without_the_query() {
        assert_eq!(
            parse_request("GET /a.mp3?x=1 HTTP/1.1\r\nHost: h\r\n\r\n"),
            Some(("GET", "/a.mp3"))
        );
        assert_eq!(
            parse_request("HEAD /a.mp3 HTTP/1.0\r\n\r\n"),
            Some(("HEAD", "/a.mp3"))
        );
        assert_eq!(parse_request("nonsense\r\n\r\n"), None);
        assert_eq!(parse_request(""), None);
    }

    const CAP: usize = 512 * 1024;

    #[tokio::test(start_paused = true)]
    async fn a_peer_that_connects_and_says_nothing_is_given_up_on() {
        let (mut ours, _theirs) = tokio::io::duplex(64);
        let read = read_message(&mut ours, Duration::from_secs(5), CAP).await;
        assert!(read.is_err(), "a silent peer must time out, not hang");
    }

    #[tokio::test]
    async fn a_message_past_the_cap_is_refused_rather_than_buffered() {
        let (mut ours, mut theirs) = tokio::io::duplex(64 * 1024);
        let writer = tokio::spawn(async move {
            let head = format!(
                "NOTIFY / HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
                usize::MAX
            );
            let _ = theirs.write_all(head.as_bytes()).await;
            let filler = vec![b'x'; 64 * 1024];
            while theirs.write_all(&filler).await.is_ok() {}
        });
        let read = read_message(&mut ours, Duration::from_secs(30), CAP).await;
        assert!(read.is_err(), "an endless body must stop at the cap");
        drop(ours);
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn a_whole_message_reads_to_its_content_length() {
        let (mut ours, mut theirs) = tokio::io::duplex(1024);
        theirs
            .write_all(b"HTTP/1.1 200 OK\r\nSID: uuid:1\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
        let read = read_message(&mut ours, Duration::from_secs(5), CAP)
            .await
            .unwrap();
        assert!(read.ends_with("\r\n\r\nok"));
    }

    #[test]
    fn urldecode_leaves_a_stray_percent_alone() {
        assert_eq!(urldecode("a%3Ab%"), "a:b%");
        assert_eq!(urldecode("%a\u{e9}"), "%a\u{e9}");
        assert_eq!(urldecode(&urlencode("a:b c")), "a:b c");
    }

    #[test]
    fn a_header_is_found_whatever_its_case_and_the_first_line_is_skipped() {
        let head = "HTTP/1.1 302 Found\r\nlocation: https://x/y\r\nContent-Encoding: gzip";
        assert_eq!(header(head, "Location"), Some("https://x/y"));
        assert_eq!(header(head, "content-encoding"), Some("gzip"));
        assert_eq!(header(head, "etag"), None);
        // A request line is skipped the same way, so a NOTIFY's headers read too.
        let notify = "NOTIFY /cb HTTP/1.1\r\nSID: uuid:abc\r\nCONTENT-LENGTH: 0\r\n";
        assert_eq!(header(notify, "sid"), Some("uuid:abc"));
        assert_eq!(header(notify, "Content-Length"), Some("0"));
    }

    /// A socket that serves a canned response and counts what was taken from
    /// it, so a test can assert the reader *stopped* rather than just that it
    /// returned the right thing.
    struct Tap {
        data: Vec<u8>,
        read: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl tokio::io::AsyncRead for Tap {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let at = self.read.load(std::sync::atomic::Ordering::SeqCst);
            let remaining = &self.data[at.min(self.data.len())..];
            // A byte at a time: a real socket delivers the head across several
            // reads, and this is where an off-by-one in the terminator scan
            // would hide.
            let n = remaining.len().min(1).min(buf.remaining());
            if n > 0 {
                buf.put_slice(&remaining[..n]);
                self.read.store(at + n, std::sync::atomic::Ordering::SeqCst);
            }
            std::task::Poll::Ready(Ok(()))
        }
    }

    impl tokio::io::AsyncWrite for Tap {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// The case that made `head_only` necessary: a server that ignores `Range`
    /// and sends a body that, on a live station, never ends. Reading to end of
    /// stream here would consume all of it - and on the real thing, would run
    /// until the caller's timeout on every fallback play.
    #[tokio::test]
    async fn a_head_only_read_stops_at_the_headers_and_leaves_the_body() {
        let head = "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: 40000\r\n\r\n";
        let mut data = head.as_bytes().to_vec();
        data.extend(std::iter::repeat_n(b'A', 40_000));
        let read = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tap = Tap {
            data,
            read: std::sync::Arc::clone(&read),
        };

        let (status, got_head, body) =
            round_trip(tap, "GET / HTTP/1.1\r\n\r\n", "test", true, None)
                .await
                .expect("a complete head is a complete response");

        assert_eq!(status, 200);
        assert!(got_head.contains("Content-Length: 40000"));
        assert!(body.is_empty(), "the body must not be collected");
        let consumed = read.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            consumed,
            head.len(),
            "read past the header terminator into a body it had no use for"
        );
    }

    /// A probe of a chunked reply gets its head, wherever the reads fall -
    /// rather than the start of a body it never read, failed as truncated.
    #[tokio::test]
    async fn a_head_only_read_of_a_chunked_reply_returns_its_head() {
        let head = "HTTP/1.1 206 Partial Content\r\nTransfer-Encoding: chunked\r\n\
                    Content-Range: bytes 0-0/30000\r\nETag: abc\r\n\r\n";
        for tail in ["", "1\r\nA", "1\r\nA\r\n0\r\n\r\n"] {
            let tap = Tap {
                data: format!("{head}{tail}").into_bytes(),
                read: Default::default(),
            };
            let (status, got, body) = round_trip(tap, "GET / HTTP/1.1\r\n\r\n", "test", true, None)
                .await
                .unwrap_or_else(|e| panic!("with {tail:?} after the head: {e:#}"));
            assert_eq!(status, 206);
            assert!(got.contains("Content-Range: bytes 0-0/30000"));
            assert!(body.is_empty());
        }
    }

    /// A body cut short of its Content-Length is an error, not a smaller
    /// success; a complete one is fine however the stream ends.
    #[tokio::test]
    async fn a_body_short_of_its_content_length_is_refused() {
        let read = |data: &[u8]| {
            round_trip(
                Tap {
                    data: data.to_vec(),
                    read: Default::default(),
                },
                "GET / HTTP/1.1\r\n\r\n",
                "test",
                false,
                None,
            )
        };
        let short = read(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n[]").await;
        assert!(short.is_err(), "accepted 2 bytes of a promised 100");
        let whole = read(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]").await;
        assert_eq!(whole.unwrap().2, b"[]");
        let none = read(b"HTTP/1.1 304 Not Modified\r\nContent-Length: 100\r\n\r\n").await;
        assert!(none.is_ok(), "a 304 carries no body whatever it says");
    }

    /// And the ordinary path is unchanged: everything else here needs the body.
    #[tokio::test]
    async fn a_normal_read_still_takes_the_whole_body() {
        let data = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello".to_vec();
        let read = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (status, _, body) = round_trip(
            Tap {
                data,
                read: std::sync::Arc::clone(&read),
            },
            "GET / HTTP/1.1\r\n\r\n",
            "test",
            false,
            None,
        )
        .await
        .expect("a well-formed response");
        assert_eq!(status, 200);
        assert_eq!(body, b"hello");
    }

    /// A capped read gives up as soon as it is past the cap, rather than
    /// taking the rest and then refusing it - which is the point of a cap on a
    /// server that may never stop sending.
    #[tokio::test]
    async fn a_capped_read_stops_once_past_its_limit() {
        let head = "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\n\r\n";
        let mut data = head.as_bytes().to_vec();
        data.extend(std::iter::repeat_n(b'A', 100_000));
        let read = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tap = Tap {
            data,
            read: std::sync::Arc::clone(&read),
        };
        let refused = round_trip(tap, "GET / HTTP/1.1\r\n\r\n", "test", false, Some(10_000))
            .await
            .expect_err("over the cap");
        assert!(format!("{refused:#}").contains("more than 10000 bytes"));
        let consumed = read.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            consumed < 20_000,
            "read {consumed} bytes of a 10000-byte cap"
        );
    }

    #[test]
    fn gunzip_reads_a_real_member_with_a_filename_in_its_header() {
        // Produced by gzip(1) with -N, so FNAME is set and the header is not
        // the bare ten bytes: the optional fields are the part worth pinning.
        const GZ: &[u8] = include_bytes!("testdata/hello.gz");
        assert_eq!(GZ[3] & 0b0000_1000, 0b0000_1000, "FNAME is set");
        assert_eq!(
            gunzip(GZ, MAX_TEXT_BYTES).unwrap(),
            b"<hello>SMAPI</hello>\n"
        );
    }

    #[test]
    fn gunzip_refuses_what_is_not_a_member() {
        assert!(
            gunzip(b"<?xml version=\"1.0\"?>", MAX_TEXT_BYTES).is_err(),
            "plain XML"
        );
        assert!(
            gunzip(&[0x1f, 0x8b], MAX_TEXT_BYTES).is_err(),
            "truncated magic"
        );
    }

    #[test]
    fn gunzip_refuses_a_member_that_inflates_past_the_cap() {
        // A member that decompresses to more than the limit allows is an error,
        // not a body truncated to the cap: a reply that big is unusable and a
        // compressed one must not be the way around the read-time ceiling.
        const GZ: &[u8] = include_bytes!("testdata/hello.gz");
        assert!(gunzip(GZ, 4).is_err(), "21 bytes decompressed, cap 4");
        assert_eq!(
            gunzip(GZ, MAX_TEXT_BYTES).unwrap().len(),
            b"<hello>SMAPI</hello>\n".len(),
        );
    }

    #[test]
    fn dechunk_reassembles_and_ignores_extensions() {
        // "in\r\n\r\nchunks." is 13 bytes = 0xD, and the middle chunk carries an extension.
        let body = b"4\r\nWiki\r\n6;ext=1\r\npedia \r\nD\r\nin\r\n\r\nchunks.\r\n0\r\n\r\n";
        assert_eq!(dechunk(body).unwrap(), b"Wikipedia in\r\n\r\nchunks.");
        assert!(dechunk(b"5\r\nabc").is_err(), "truncated");
    }

    #[test]
    fn urls_split_into_endpoint_path_and_scheme() {
        let (e, path) = parse_url("https://legato.radiotime.com/Radio.asmx").unwrap();
        assert!(e.tls);
        assert_eq!(path, "/Radio.asmx");
        assert_eq!(e.authority(), "legato.radiotime.com:443");
        // 443 is elided from Host; anything else is kept.
        assert_eq!(e.host_header(), "legato.radiotime.com");

        let (e, path) = parse_url("http://example.test:8080").unwrap();
        assert!(!e.tls);
        assert_eq!(path, "/", "a URL with no path still posts to root");
        assert_eq!(e.host_header(), "example.test:8080");

        assert!(parse_url("ftp://example.test/x").is_err(), "scheme");
        assert!(parse_url("example.test/x").is_err(), "no scheme");
        assert!(parse_url("https:///x").is_err(), "no host");
    }

    #[test]
    fn a_colon_that_is_not_a_port_is_left_alone() {
        // Only an all-digit suffix is a port; otherwise the whole authority is
        // the host and the scheme's default port applies.
        let (e, _) = parse_url("https://host.test:notaport/x").unwrap();
        assert_eq!(e.authority(), "host.test:notaport:443");
    }

    #[test]
    fn urlencode_escapes_special_characters() {
        assert_eq!(urlencode("foo bar"), "foo%20bar");
        assert_eq!(urlencode("a/b?c=d&e+f"), "a%2fb%3fc%3dd%26e%2bf");
        assert_eq!(urlencode("plain_text-1.0~"), "plain_text-1.0~");
    }
}
