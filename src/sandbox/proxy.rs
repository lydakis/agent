//! The network a sandboxed command reaches when its bot names domains, as
//! Codex's network proxy gives it: an HTTP proxy that lets a request
//! through to a host its `domains` allow and none deny, and answers any
//! other with `403` and `x-proxy-error`. The command's own network is off;
//! it reaches this proxy alone (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`),
//! by a descriptor on Linux ([`super::bridge`]) and by one loopback port
//! on macOS. Plain HTTP is forwarded and HTTPS tunneled (`CONNECT`), never
//! opened, as Codex's full mode does. Other TCP, such as git over ssh, goes
//! through the same port as SOCKS5 (`ALL_PROXY=socks5h://`), told apart by
//! its first byte, under the same domains. Every host the proxy lets
//! through or refuses is told to the call's [`Recorder`], with Codex's
//! audit fields.
//!
//! Patterns are Codex's: an exact host; `*.example.com`, its subdomains;
//! `**.example.com`, the domain and its subdomains; `?` one byte and `*`
//! within a pattern any run of a label's bytes; a lone `*`, every host, as
//! an allow only. Any case.
//! A deny wins over every allow, and with no allow nothing goes. A local or
//! private address is reached only when its own literal (or `localhost`)
//! is allowed, and a name that resolves to one never is: the proxy
//! connects to the addresses it checked, so a name can't resolve again
//! elsewhere between the check and the connection.

use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

/// What a domain pattern lets through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    Allow,
    Deny,
}

/// The most patterns a bot names.
pub const DOMAINS: usize = 256;

/// The longest request head the proxy reads.
const HEAD_BYTES: usize = 64 * 1024;

/// The longest host name DNS has, `[` and `]` around an address aside.
const HOST_BYTES: usize = 255;

/// The pattern that lets every host through, as an allow alone: a deny
/// of every host is no network, which `network` off already says.
pub const EVERY: &str = "*";

/// Whether `pattern` is one a bot may name with `access`, or why not.
pub fn check(pattern: &str, access: Access) -> std::result::Result<(), String> {
    if pattern == EVERY {
        return match access {
            Access::Allow => Ok(()),
            Access::Deny => Err(format!("{EVERY:?} is allowed, never denied")),
        };
    }
    let host = pattern
        .strip_prefix("**.")
        .or_else(|| pattern.strip_prefix("*."))
        .unwrap_or(pattern);
    if pattern.is_empty() || pattern.len() > 253 || host.is_empty() || host == "*" {
        return Err(format!(
            "{pattern:?} is a host, *.domain, **.domain or {EVERY:?} alone"
        ));
    }
    let literal = host.starts_with('[') && host.ends_with(']');
    if !literal
        && !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-.*?_:".contains(&b))
    {
        return Err(format!(
            "{pattern:?} is a host name: letters, digits, - . _ ? *"
        ));
    }
    Ok(())
}

/// `PATTERN`, `PATTERN=allow` or `PATTERN=deny`, as a command line names
/// a domain.
pub fn flag(given: &str) -> std::result::Result<(String, Access), String> {
    let (pattern, access) = match given.rsplit_once('=') {
        Some((pattern, "allow")) => (pattern, Access::Allow),
        Some((pattern, "deny")) => (pattern, Access::Deny),
        Some(_) => {
            return Err(format!(
                "{given:?} is PATTERN, PATTERN=allow or PATTERN=deny"
            ));
        }
        None => (given, Access::Allow),
    };
    check(pattern, access)?;
    Ok((pattern.to_ascii_lowercase(), access))
}

/// Whether `host`, lowercase, matches `pattern`: one pass of the pattern
/// over the host, `*.` and `**.` included.
pub fn matches(pattern: &str, host: &str) -> bool {
    if pattern == EVERY {
        return true;
    }
    let pattern = pattern.to_ascii_lowercase();
    if let Some(domain) = pattern.strip_prefix("**.") {
        return glob(domain.as_bytes(), host.as_bytes(), Labels::AnyOrNone);
    }
    if let Some(domain) = pattern.strip_prefix("*.") {
        return glob(domain.as_bytes(), host.as_bytes(), Labels::Some);
    }
    glob(pattern.as_bytes(), host.as_bytes(), Labels::None)
}

/// What comes before the rest of a pattern: nothing, one or more labels
/// (`*.`), or either (`**.`).
#[derive(Clone, Copy)]
enum Labels {
    None,
    Some,
    AnyOrNone,
}

/// `?` one byte, `*` any run of bytes but a dot; the rest itself, after
/// `labels`. One pass of the pattern over a row per text position: time
/// pattern times text, whatever the pattern, never backtracking.
fn glob(pattern: &[u8], text: &[u8], labels: Labels) -> bool {
    // `ends[n]`: the pattern so far matches the text's first `n` bytes.
    let mut ends: Vec<bool> = (0..=text.len())
        .map(|n| match labels {
            Labels::None => n == 0,
            Labels::Some => n > 0 && text[n - 1] == b'.',
            Labels::AnyOrNone => n == 0 || text[n - 1] == b'.',
        })
        .collect();
    let mut next = vec![false; text.len() + 1];
    for &byte in pattern {
        #[cfg(test)]
        tests::CELLS.with(|cells| cells.set(cells.get() + text.len() + 1));
        match byte {
            b'*' => {
                for n in 0..=text.len() {
                    next[n] = ends[n] || (n > 0 && next[n - 1] && text[n - 1] != b'.');
                }
            }
            _ => {
                next[0] = false;
                for n in 1..=text.len() {
                    next[n] = ends[n - 1] && (byte == b'?' || text[n - 1] == byte);
                }
            }
        }
        std::mem::swap(&mut ends, &mut next);
    }
    ends[text.len()]
}

/// Why a host is not reached, as the proxy's `x-proxy-error` says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocked {
    Denied,
    NotAllowed,
    Local,
}

impl Blocked {
    /// Why `host` is not reached, in words.
    pub fn why(self, host: &str) -> String {
        match self {
            Blocked::Denied => format!("{host} is among the domains this agent may not reach"),
            Blocked::NotAllowed => format!("{host} is not among the domains this agent reaches"),
            Blocked::Local => {
                format!("{host} is on a local network, which it reaches only by an allowed address")
            }
        }
    }

    fn header(self) -> &'static str {
        match self {
            Blocked::Denied => "blocked-by-denylist",
            Blocked::NotAllowed => "blocked-by-allowlist",
            Blocked::Local => "blocked-by-local-network",
        }
    }

    /// Why, in the word Codex's audit event gives.
    fn reason(self) -> &'static str {
        match self {
            Blocked::Denied => "denied",
            Blocked::NotAllowed => "not_allowed",
            Blocked::Local => "not_allowed_local",
        }
    }
}

/// One host the proxy let through or refused, with the fields of Codex's
/// audit event: when, by which protocol (`http`, `https_connect` or
/// `socks5_tcp`), the host and port asked for, and why: `allow`, or the
/// reason it was refused (`denied`, `not_allowed`, `not_allowed_local`),
/// which is Codex's decision, `deny`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reached {
    pub at_ms: i64,
    pub protocol: &'static str,
    pub host: String,
    pub port: u16,
    pub reason: &'static str,
}

/// What hears of each host the proxy lets through or refuses for the
/// commands of one call. It returns at once: the connection never waits
/// on it.
#[derive(Clone)]
pub struct Recorder(pub std::sync::Arc<dyn Fn(Reached) + Send + Sync>);

impl Recorder {
    fn tell(&self, protocol: &'static str, host: &str, port: u16, verdict: Result<(), Blocked>) {
        let at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as i64);
        (self.0)(Reached {
            at_ms,
            protocol,
            host: host.to_owned(),
            port,
            reason: verdict.map_or_else(Blocked::reason, |()| "allow"),
        });
    }
}

/// Who hears of the hosts is no part of what a sandbox lets through: a
/// terminal a call started keeps its sandbox when a later call, with a
/// recorder of its own, writes to it.
impl PartialEq for Recorder {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}
impl Eq for Recorder {}
impl std::fmt::Debug for Recorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Recorder")
    }
}

/// What `domains` make of `host`, lowercase, before it is resolved.
pub fn decide(
    domains: &std::collections::BTreeMap<String, Access>,
    host: &str,
) -> Result<(), Blocked> {
    // No name past DNS's longest is matched: none could be reached, and
    // matching one costs its length again for each of its labels.
    if host.len() > HOST_BYTES {
        return Err(Blocked::NotAllowed);
    }
    let hit = |access| {
        (domains.iter())
            .filter(|(_, given)| **given == access)
            .any(|(pattern, _)| matches(pattern, host))
    };
    if hit(Access::Deny) {
        return Err(Blocked::Denied);
    }
    if !hit(Access::Allow) {
        return Err(Blocked::NotAllowed);
    }
    Ok(())
}

/// What `domains` make of `host`, as a URL names it: `[::1]` is named
/// either way.
pub fn allowed(
    domains: &std::collections::BTreeMap<String, Access>,
    host: &str,
) -> Result<(), Blocked> {
    let host = host.to_ascii_lowercase();
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let named = decide(domains, &host);
    if bare == host {
        return named;
    }
    let other = decide(domains, bare);
    // Both spellings name one place: a deny of either wins, and an allow
    // of either lets it through.
    match (named, other) {
        (Err(Blocked::Denied), _) | (_, Err(Blocked::Denied)) => Err(Blocked::Denied),
        (Ok(()), _) | (_, Ok(())) => Ok(()),
        (Err(blocked), _) => Err(blocked),
    }
}

/// Whether `ip` is on this machine or a private network.
fn local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_broadcast()
                || ip.is_multicast()
                || (a == 100 && (64..128).contains(&b))
                || a == 0
        }
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(v4) => local(IpAddr::V4(v4)),
            None => {
                let first = ip.segments()[0];
                ip.is_loopback()
                    || ip.is_unspecified()
                    || ip.is_multicast()
                    || (first & 0xfe00) == 0xfc00
                    || (first & 0xffc0) == 0xfe80
            }
        },
    }
}

/// The addresses to connect to for `host:port`, once `domains` let it:
/// a local one only when its literal, or `localhost`, is allowed by name.
async fn reach(
    domains: &std::collections::BTreeMap<String, Access>,
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, Blocked> {
    let host = host.to_ascii_lowercase();
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    allowed(domains, &host)?;
    // A local address only by its own name allowed, as written: no
    // pattern lets one through.
    let named = (domains.iter())
        .filter(|(_, access)| **access == Access::Allow)
        .any(|(pattern, _)| {
            pattern.eq_ignore_ascii_case(&host) || pattern.eq_ignore_ascii_case(bare)
        });
    if let Ok(ip) = bare.parse::<IpAddr>() {
        if local(ip) && !named {
            return Err(Blocked::Local);
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let found: Vec<SocketAddr> = tokio::net::lookup_host((bare, port))
        .await
        .map(Iterator::collect)
        .unwrap_or_default();
    let named_local = bare == "localhost" && named;
    if found.iter().any(|addr| local(addr.ip())) && !named_local {
        return Err(Blocked::Local);
    }
    Ok(found)
}

/// Answer one client of the proxy on `stream` under `domains`, telling
/// `recorder` of the host it asks for: one request forwarded, or one
/// tunnel, HTTP's or SOCKS5's, then the two ends joined until either
/// closes.
pub async fn serve<S>(
    stream: S,
    domains: std::sync::Arc<std::collections::BTreeMap<String, Access>>,
    recorder: Option<Recorder>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut client = BufReader::new(stream);
    // SOCKS5 opens with its version, 5; HTTP with a method's letter.
    match client.fill_buf().await {
        Ok([5, ..]) => return socks(client, &domains, recorder.as_ref()).await,
        Ok([]) | Err(_) => return,
        Ok(_) => {}
    }
    let Some(head) = read_head(&mut client).await else {
        return;
    };
    let mut lines = head.split("\r\n");
    let request = lines.next().unwrap_or_default();
    let mut words = request.split(' ');
    let (Some(method), Some(target), Some(version)) = (words.next(), words.next(), words.next())
    else {
        let _ = refuse(
            client.get_mut(),
            "400 Bad Request",
            None,
            "not an HTTP request",
        )
        .await;
        return;
    };
    let connect = method.eq_ignore_ascii_case("CONNECT");
    let (authority, path) = match connect {
        true => (target, ""),
        false => match target.strip_prefix("http://") {
            Some(rest) => rest.split_at(rest.find('/').unwrap_or(rest.len())),
            None => {
                let _ = refuse(
                    client.get_mut(),
                    "400 Bad Request",
                    None,
                    "the proxy forwards http:// requests and tunnels the rest with CONNECT",
                )
                .await;
                return;
            }
        },
    };
    let Some((host, port)) = split_authority(authority, if connect { 443 } else { 80 }) else {
        let _ = refuse(
            client.get_mut(),
            "400 Bad Request",
            None,
            "no host to reach",
        )
        .await;
        return;
    };
    let reached = reach(&domains, &host, port).await;
    if let Some(recorder) = &recorder {
        let protocol = if connect { "https_connect" } else { "http" };
        recorder.tell(
            protocol,
            &host,
            port,
            reached.as_ref().map(drop).map_err(|b| *b),
        );
    }
    let addresses = match reached {
        Ok(addresses) => addresses,
        Err(blocked) => {
            let why = blocked.why(&host);
            let _ = refuse(client.get_mut(), "403 Forbidden", Some(blocked), &why).await;
            return;
        }
    };
    let Ok(mut upstream) = tokio::net::TcpStream::connect(&addresses[..]).await else {
        let _ = refuse(
            client.get_mut(),
            "502 Bad Gateway",
            None,
            &format!("{host} did not answer"),
        )
        .await;
        return;
    };
    if connect {
        if client
            .get_mut()
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .is_err()
        {
            return;
        }
    } else {
        // In origin form, without what is the proxy's, one request alone:
        // a next one on the connection may be for another host.
        let path = if path.is_empty() { "/" } else { path };
        let mut sent = format!("{method} {path} {version}\r\n");
        for line in lines.filter(|line| !line.is_empty()) {
            let name = line.split(':').next().unwrap_or_default().trim();
            if [
                "proxy-connection",
                "proxy-authorization",
                "connection",
                "keep-alive",
            ]
            .iter()
            .any(|own| name.eq_ignore_ascii_case(own))
            {
                continue;
            }
            sent.push_str(line);
            sent.push_str("\r\n");
        }
        sent.push_str("Connection: close\r\n\r\n");
        if upstream.write_all(sent.as_bytes()).await.is_err() {
            return;
        }
    }
    // What the client sent past its head is the body, or the tunnel's start.
    let early = client.buffer().to_vec();
    if !early.is_empty() && upstream.write_all(&early).await.is_err() {
        return;
    }
    relay(client.into_inner(), upstream).await;
}

/// One SOCKS5 client (RFC 1928), as Codex's listener answers one: no
/// authentication, and `CONNECT` to a host `domains` let through, told to
/// `recorder` as `socks5_tcp`. `UDP ASSOCIATE` is refused: a command's
/// datagrams have no way to the proxy on Linux, where its bridge carries
/// stream connections alone.
async fn socks<S>(
    mut client: BufReader<S>,
    domains: &std::collections::BTreeMap<String, Access>,
    recorder: Option<&Recorder>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // The greeting: version, how many methods, the methods.
    let mut greeting = [0; 2];
    if client.read_exact(&mut greeting).await.is_err() {
        return;
    }
    let mut methods = vec![0; usize::from(greeting[1])];
    if client.read_exact(&mut methods).await.is_err() {
        return;
    }
    let none = if methods.contains(&0) { 0 } else { 0xff };
    if client.get_mut().write_all(&[5, none]).await.is_err() || none != 0 {
        return;
    }
    // The request: version, command, a reserved byte, the address's type,
    // the address, the port.
    let mut request = [0; 4];
    if client.read_exact(&mut request).await.is_err() || request[0] != 5 {
        return;
    }
    let host = match request[3] {
        1 => {
            let mut ip = [0; 4];
            client
                .read_exact(&mut ip)
                .await
                .ok()
                .map(|_| std::net::Ipv4Addr::from(ip).to_string())
        }
        3 => {
            let mut name = vec![0; usize::from(client.read_u8().await.unwrap_or(0))];
            match client.read_exact(&mut name).await {
                Ok(_) => String::from_utf8(name).ok().filter(|name| !name.is_empty()),
                Err(_) => return,
            }
            .map(|name| name.to_ascii_lowercase())
        }
        4 => {
            let mut ip = [0; 16];
            client
                .read_exact(&mut ip)
                .await
                .ok()
                .map(|_| format!("[{}]", std::net::Ipv6Addr::from(ip)))
        }
        _ => None,
    };
    let Some(host) = host else {
        let _ = socks_reply(client.get_mut(), 8).await;
        return;
    };
    let Ok(port) = client.read_u16().await else {
        return;
    };
    if request[1] != 1 {
        let _ = socks_reply(client.get_mut(), 7).await;
        return;
    }
    let reached = reach(domains, &host, port).await;
    if let Some(recorder) = recorder {
        recorder.tell(
            "socks5_tcp",
            &host,
            port,
            reached.as_ref().map(drop).map_err(|b| *b),
        );
    }
    let Ok(addresses) = reached else {
        let _ = socks_reply(client.get_mut(), 2).await;
        return;
    };
    let Ok(mut upstream) = tokio::net::TcpStream::connect(&addresses[..]).await else {
        let _ = socks_reply(client.get_mut(), 4).await;
        return;
    };
    if socks_reply(client.get_mut(), 0).await.is_err() {
        return;
    }
    let early = client.buffer().to_vec();
    if !early.is_empty() && upstream.write_all(&early).await.is_err() {
        return;
    }
    relay(client.into_inner(), upstream).await;
}

/// A SOCKS5 reply with `code`: 0 connected, 2 not allowed, 4 host
/// unreachable, 7 command not supported, 8 address type not supported. The
/// bound address it names is none, as a client needs none of it.
async fn socks_reply<S: AsyncWrite + Unpin>(client: &mut S, code: u8) -> std::io::Result<()> {
    client.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]).await
}

/// How long an upstream may stay silent once its client has sent all it
/// will: a client gone, its command ended or its fetch given up, is never
/// waited on past it.
const DRAINING: std::time::Duration = std::time::Duration::from_secs(60);

/// Bytes both ways until either end is done: the upstream closing or taking
/// nothing sent to it for [`DRAINING`], or the client done sending and the
/// upstream then silent for [`DRAINING`].
async fn relay<C, U>(client: C, upstream: U)
where
    C: AsyncRead + AsyncWrite + Unpin,
    U: AsyncRead + AsyncWrite + Unpin,
{
    use std::sync::atomic::Ordering::Relaxed;
    let (mut from_client, mut to_client) = tokio::io::split(client);
    let (mut from_upstream, mut to_upstream) = tokio::io::split(upstream);
    // When the upstream was last heard, as milliseconds from `since`.
    let since = tokio::time::Instant::now();
    let heard = std::sync::atomic::AtomicU64::new(0);
    let last = || since + std::time::Duration::from_millis(heard.load(Relaxed));
    // Whether the client's bytes all went: an upstream that takes none of
    // them for [`DRAINING`] is let go, so a stalled upload never holds the
    // connection past its client.
    let sending = async {
        let mut chunk = vec![0; 16 * 1024];
        loop {
            let read = match from_client.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            let mut sent = 0;
            while sent < read {
                match tokio::time::timeout(DRAINING, to_upstream.write(&chunk[sent..read])).await {
                    Ok(Ok(written)) if written > 0 => sent += written,
                    _ => return false,
                }
            }
        }
        let _ = to_upstream.shutdown().await;
        true
    };
    let answering = async {
        let mut chunk = vec![0; 16 * 1024];
        loop {
            match from_upstream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let now = since.elapsed().as_millis();
                    heard.store(u64::try_from(now).unwrap_or(u64::MAX), Relaxed);
                    if to_client.write_all(&chunk[..read]).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = to_client.shutdown().await;
    };
    tokio::pin!(sending, answering);
    tokio::select! {
        () = &mut answering => return,
        whole = &mut sending => if !whole {
            return;
        }
    }
    // Its grace starts when the client is done, not before.
    let now = u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX);
    heard.fetch_max(now, Relaxed);
    loop {
        tokio::select! {
            () = &mut answering => return,
            () = tokio::time::sleep_until(last() + DRAINING) => {
                if last() + DRAINING <= tokio::time::Instant::now() {
                    return;
                }
            }
        }
    }
}

/// The request's head up to its blank line, or none past [`HEAD_BYTES`].
async fn read_head<S: AsyncRead + Unpin>(client: &mut BufReader<S>) -> Option<String> {
    let mut head = Vec::new();
    loop {
        // Never more than the head may hold, a line without its end too.
        let left = (HEAD_BYTES + 1).saturating_sub(head.len()) as u64;
        let read = (&mut *client)
            .take(left)
            .read_until(b'\n', &mut head)
            .await
            .ok()?;
        if read == 0 || head.len() > HEAD_BYTES {
            return None;
        }
        if head.ends_with(b"\r\n\r\n") || head == b"\r\n" {
            break;
        }
    }
    let head = String::from_utf8(head).ok()?;
    Some(head.trim_end_matches("\r\n").to_owned())
}

/// `host:port`, `host` or `[v6]:port`, lowercase.
fn split_authority(authority: &str, default: u16) -> Option<(String, u16)> {
    let authority = authority.rsplit_once('@').map_or(authority, |(_, at)| at);
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port))
            if !port.contains(']') && (!host.contains(':') || host.ends_with(']')) =>
        {
            (host, port.parse().ok()?)
        }
        _ => (authority, default),
    };
    (!host.is_empty()).then(|| (host.to_ascii_lowercase(), port))
}

async fn refuse<S: AsyncWrite + Unpin>(
    client: &mut S,
    status: &str,
    blocked: Option<Blocked>,
    why: &str,
) -> std::io::Result<()> {
    let header = blocked.map_or(String::new(), |blocked| {
        format!("x-proxy-error: {}\r\n", blocked.header())
    });
    let body = format!("agent: {why}\n");
    let answer = format!(
        "HTTP/1.1 {status}\r\n{header}Content-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    client.write_all(answer.as_bytes()).await?;
    client.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    thread_local! {
        /// Cells of `glob`'s rows filled on this thread: its work, counted
        /// the same on any machine.
        pub(super) static CELLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// The cells filled since the last call.
    fn cells() -> usize {
        CELLS.with(|cells| cells.replace(0))
    }

    fn domains(given: &[(&str, Access)]) -> BTreeMap<String, Access> {
        given.iter().map(|(p, a)| (p.to_string(), *a)).collect()
    }

    #[test]
    fn patterns_match_as_codex_s_do() {
        assert!(matches("github.com", "github.com"));
        assert!(!matches("github.com", "api.github.com"));
        assert!(matches("*.github.com", "api.github.com"));
        assert!(matches("*.github.com", "a.b.github.com"));
        assert!(!matches("*.github.com", "github.com"));
        assert!(matches("**.github.com", "github.com"));
        assert!(matches("**.github.com", "api.github.com"));
        assert!(!matches("**.github.com", "evilgithub.com"));
        assert!(matches("api?.example.com", "api1.example.com"));
        assert!(!matches("api?.example.com", "api.example.com"));
        assert!(!matches("api?.example.com", "api12.example.com"));
        assert!(matches("GitHub.COM", "github.com"));
        assert!(matches("api-*.example.com", "api-eu.example.com"));
        assert!(!matches("api-*.example.com", "api-eu.x.example.com"));
        for bad in ["", "*.", "**.", "a b.com", "a/b"] {
            assert!(check(bad, Access::Allow).is_err(), "{bad}");
        }
        for good in [
            "github.com",
            "*.github.com",
            "**.github.com",
            "127.0.0.1",
            "[::1]",
            "localhost",
        ] {
            assert!(check(good, Access::Allow).is_ok(), "{good}");
            assert!(check(good, Access::Deny).is_ok(), "{good}");
        }
    }

    #[test]
    fn a_deny_wins_and_no_allow_lets_nothing_through() {
        let given = domains(&[
            ("**.example.com", Access::Allow),
            ("evil.example.com", Access::Deny),
        ]);
        assert_eq!(decide(&given, "api.example.com"), Ok(()));
        assert_eq!(decide(&given, "evil.example.com"), Err(Blocked::Denied));
        assert_eq!(decide(&given, "other.com"), Err(Blocked::NotAllowed));
        assert_eq!(
            decide(&domains(&[("x.com", Access::Deny)]), "y.com"),
            Err(Blocked::NotAllowed)
        );
    }

    #[test]
    fn a_pattern_of_many_stars_matches_in_time_bounded_by_its_length() {
        let pattern = "*a*a*a*a*a*a*a*a*a*a*a*a*ab.example.com";
        let host = format!("{}.example.com", "a".repeat(60));
        let longer = format!("{}b.example.com", "a".repeat(60));
        assert!(!matches(pattern, &host));
        assert!(matches(pattern, &longer));
        assert!(cells() <= pattern.len() * (host.len() + 1 + longer.len() + 1));
    }

    #[test]
    fn a_long_policy_of_wildcards_over_the_longest_name_matches_quickly() {
        let mut given: BTreeMap<String, Access> = (0..60)
            .map(|n| (format!("*.{}{n:03}", "a".repeat(244)), Access::Deny))
            .collect();
        let host = format!("{}x", "a.".repeat(126));
        given.insert(host.clone(), Access::Allow);
        let bound: usize =
            given.keys().map(|pattern| pattern.len()).sum::<usize>() * (host.len() + 1);
        cells();
        assert_eq!(allowed(&given, &host), Ok(()));
        assert!(cells() <= bound);
    }

    /// A client gone while its upload waits on an upstream that reads
    /// nothing is let go, not held writing for good.
    #[tokio::test(start_paused = true)]
    async fn an_upload_an_upstream_never_reads_is_let_go() {
        let (client, mut far_client) = tokio::io::duplex(1024);
        let (upstream, _deaf) = tokio::io::duplex(1024);
        let relaying = tokio::spawn(relay(client, upstream));
        // As much as both buffers hold: the upstream takes half, then none.
        far_client.write_all(&[0; 2048]).await.unwrap();
        drop(far_client);
        tokio::time::sleep(DRAINING + std::time::Duration::from_secs(1)).await;
        assert!(relaying.is_finished());
    }

    /// A client done sending whose upstream then says nothing is let go
    /// after a while, not held for good.
    #[tokio::test(start_paused = true)]
    async fn a_silent_upstream_is_let_go_once_its_client_is_done() {
        let (client, mut far_client) = tokio::io::duplex(1024);
        let (upstream, _silent) = tokio::io::duplex(1024);
        let relaying = tokio::spawn(relay(client, upstream));
        far_client.shutdown().await.unwrap();
        tokio::time::sleep(DRAINING + std::time::Duration::from_secs(1)).await;
        assert!(relaying.is_finished());
        // A client that sent for longer than the grace still gets it whole
        // once done.
        let (client, mut far_client) = tokio::io::duplex(1024);
        let (upstream, mut far_upstream) = tokio::io::duplex(1024);
        let relaying = tokio::spawn(relay(client, upstream));
        far_client.write_all(b"up").await.unwrap();
        tokio::time::sleep(DRAINING * 2).await;
        far_client.shutdown().await.unwrap();
        tokio::time::sleep(DRAINING / 2).await;
        assert!(!relaying.is_finished());
        let mut sent = [0; 2];
        far_upstream.read_exact(&mut sent).await.unwrap();
        far_upstream.write_all(b"ok").await.unwrap();
        drop(far_upstream);
        let mut heard = Vec::new();
        far_client.read_to_end(&mut heard).await.unwrap();
        assert_eq!(heard, b"ok");
        relaying.await.unwrap();
        // An upstream still talking is heard out.
        let (client, mut far_client) = tokio::io::duplex(1024);
        let (upstream, mut far_upstream) = tokio::io::duplex(1024);
        let relaying = tokio::spawn(relay(client, upstream));
        far_client.shutdown().await.unwrap();
        for _ in 0..3 {
            tokio::time::sleep(DRAINING / 2).await;
            far_upstream.write_all(b"more").await.unwrap();
        }
        assert!(!relaying.is_finished());
        drop(far_upstream);
        let mut heard = Vec::new();
        far_client.read_to_end(&mut heard).await.unwrap();
        assert_eq!(heard, b"moremoremore");
        relaying.await.unwrap();
    }

    #[test]
    fn a_host_longer_than_any_name_is_refused_without_matching() {
        let given = domains(&[("*.example.com", Access::Allow)]);
        let host = format!("{}example.com", "a.".repeat(30_000));
        let started = std::time::Instant::now();
        assert_eq!(allowed(&given, &host), Err(Blocked::NotAllowed));
        assert!(started.elapsed() < std::time::Duration::from_millis(50));
        assert_eq!(allowed(&given, "a.example.com"), Ok(()));
    }

    #[test]
    fn a_deny_of_either_spelling_of_a_v6_address_wins() {
        let bare_allowed = domains(&[("::1", Access::Allow), ("[::1]", Access::Deny)]);
        assert_eq!(allowed(&bare_allowed, "[::1]"), Err(Blocked::Denied));
        let bracket_allowed = domains(&[("[::1]", Access::Allow), ("::1", Access::Deny)]);
        assert_eq!(allowed(&bracket_allowed, "[::1]"), Err(Blocked::Denied));
        assert_eq!(
            allowed(&domains(&[("::1", Access::Allow)]), "[::1]"),
            Ok(())
        );
        assert_eq!(
            allowed(&domains(&[("[::1]", Access::Allow)]), "[::1]"),
            Ok(())
        );
    }

    #[tokio::test]
    async fn a_head_without_a_line_end_is_never_read_past_its_bound() {
        let (mut sender, receiver) = tokio::io::duplex(1 << 20);
        // A line with no end, longer than any head, and the sender still open.
        sender
            .write_all(&vec![b'x'; HEAD_BYTES + 4096])
            .await
            .unwrap();
        let mut client = BufReader::new(receiver);
        let read = tokio::time::timeout(std::time::Duration::from_secs(5), read_head(&mut client));
        assert_eq!(read.await.unwrap(), None);
        drop(sender);
    }

    #[tokio::test]
    async fn a_local_address_is_reached_only_by_its_own_allowed_name() {
        let every = domains(&[
            ("**.localhost", Access::Allow),
            ("127.0.0.1", Access::Allow),
        ]);
        assert_eq!(
            reach(&every, "127.0.0.1", 80).await,
            Ok(vec!["127.0.0.1:80".parse().unwrap()])
        );
        assert_eq!(
            reach(&every, "10.0.0.1", 80).await,
            Err(Blocked::NotAllowed)
        );
        let named = domains(&[("localhost", Access::Allow)]);
        assert!(reach(&named, "localhost", 80).await.is_ok());
        // A pattern that matches an address is not its own name.
        let any = domains(&[("*.*.*.*", Access::Allow), ("**.localhost", Access::Allow)]);
        assert_eq!(reach(&any, "127.0.0.1", 80).await, Err(Blocked::Local));
        assert_eq!(
            reach(&any, "169.254.169.254", 80).await,
            Err(Blocked::Local)
        );
        assert_eq!(reach(&any, "localhost", 80).await, Err(Blocked::Local));
        assert_eq!(
            reach(&any, "8.8.8.8", 443).await,
            Ok(vec!["8.8.8.8:443".parse().unwrap()])
        );
        let v6 = domains(&[("::1", Access::Allow)]);
        assert_eq!(
            reach(&v6, "[::1]", 80).await,
            Ok(vec!["[::1]:80".parse().unwrap()])
        );
        assert!(local("192.168.1.2".parse().unwrap()));
        assert!(local("100.100.1.1".parse().unwrap()));
        assert!(local("fd00::1".parse().unwrap()));
        assert!(local("::ffff:10.0.0.1".parse().unwrap()));
        assert!(!local("8.8.8.8".parse().unwrap()));
        assert!(!local("2606:4700::1111".parse().unwrap()));
    }

    #[test]
    fn an_authority_is_split_into_its_host_and_port() {
        assert_eq!(
            split_authority("Example.com:8443", 443),
            Some(("example.com".into(), 8443))
        );
        assert_eq!(
            split_authority("example.com", 80),
            Some(("example.com".into(), 80))
        );
        assert_eq!(
            split_authority("[::1]:8080", 80),
            Some(("[::1]".into(), 8080))
        );
        assert_eq!(split_authority("[::1]", 80), Some(("[::1]".into(), 80)));
        assert_eq!(
            split_authority("user:pw@host:81", 80),
            Some(("host".into(), 81))
        );
        assert_eq!(split_authority(":80", 80), None);
    }

    /// One request through the proxy to a server on this machine, allowed
    /// by its literal; another host refused with the proxy's reason.
    #[tokio::test]
    async fn a_request_goes_to_an_allowed_host_and_another_is_refused() {
        use tokio::io::AsyncReadExt;
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut stream, _) = server.accept().await.unwrap();
            let mut seen = vec![0; 4096];
            let n = stream.read(&mut seen).await.unwrap();
            let seen = String::from_utf8_lossy(&seen[..n]).to_string();
            let body = seen.lines().next().unwrap_or_default().to_owned();
            let answer = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(answer.as_bytes()).await.unwrap();
        });
        let allowed = std::sync::Arc::new(domains(&[("127.0.0.1", Access::Allow)]));
        let (recorder, heard) = recorder();
        let ask = |request: String| {
            let (allowed, recorder) = (allowed.clone(), recorder.clone());
            async move {
                let (mut ours, theirs) = tokio::io::duplex(1 << 16);
                tokio::spawn(serve(theirs, allowed, Some(recorder)));
                ours.write_all(request.as_bytes()).await.unwrap();
                let mut answer = String::new();
                ours.read_to_string(&mut answer).await.unwrap();
                answer
            }
        };
        let answer = ask(format!(
            "GET http://127.0.0.1:{port}/a?b HTTP/1.1\r\nHost: 127.0.0.1\r\nProxy-Connection: keep-alive\r\n\r\n"
        ))
        .await;
        assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
        assert!(answer.ends_with("GET /a?b HTTP/1.1"), "{answer}");
        let refused =
            ask("CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n".into()).await;
        assert!(refused.starts_with("HTTP/1.1 403 Forbidden"), "{refused}");
        assert!(
            refused.contains("x-proxy-error: blocked-by-allowlist"),
            "{refused}"
        );
        let https = ask("GET https://example.com/ HTTP/1.1\r\n\r\n".into()).await;
        assert!(https.starts_with("HTTP/1.1 400"), "{https}");
        // Both hosts asked for are told, as Codex's audit events name them;
        // a request naming no host it could reach tells nothing.
        assert_eq!(
            said(&heard),
            [
                ("http", "127.0.0.1".to_owned(), port, "allow"),
                (
                    "https_connect",
                    "example.com".to_owned(),
                    443,
                    "not_allowed"
                ),
            ]
        );
    }

    /// What a recorder heard, and the recorder.
    fn recorder() -> (Recorder, std::sync::Arc<std::sync::Mutex<Vec<Reached>>>) {
        let heard = std::sync::Arc::<std::sync::Mutex<Vec<Reached>>>::default();
        let kept = heard.clone();
        let recorder = Recorder(std::sync::Arc::new(move |reached| {
            kept.lock().unwrap().push(reached);
        }));
        (recorder, heard)
    }

    /// What was heard, by protocol, host, port and reason.
    fn said(
        heard: &std::sync::Mutex<Vec<Reached>>,
    ) -> Vec<(&'static str, String, u16, &'static str)> {
        let heard = heard.lock().unwrap();
        (heard.iter())
            .map(|r| (r.protocol, r.host.clone(), r.port, r.reason))
            .collect()
    }

    /// Two calls' recorders leave their sandboxes equal, so a terminal one
    /// call started is not cut by the next call that writes to it.
    #[test]
    fn who_hears_is_no_part_of_a_sandbox() {
        assert_eq!(recorder().0, recorder().0);
    }

    /// A lone `*` lets every host through, as Codex's allowlist takes it,
    /// but no local address, which only its own name reaches; as a deny it
    /// is refused.
    #[tokio::test]
    async fn a_lone_star_allows_every_host_but_a_local_one() {
        assert!(check("*", Access::Allow).is_ok());
        assert!(check("*", Access::Deny).is_err());
        assert_eq!(flag("*"), Ok(("*".to_owned(), Access::Allow)));
        assert!(flag("*=deny").is_err());
        let every = domains(&[("*", Access::Allow)]);
        for host in [
            "example.com",
            "a.b.example.org",
            "8.8.8.8",
            "[2606:4700::1111]",
        ] {
            assert_eq!(allowed(&every, host), Ok(()), "{host}");
        }
        assert_eq!(
            reach(&every, "8.8.8.8", 443).await,
            Ok(vec!["8.8.8.8:443".parse().unwrap()])
        );
        assert_eq!(reach(&every, "127.0.0.1", 80).await, Err(Blocked::Local));
        assert_eq!(reach(&every, "localhost", 80).await, Err(Blocked::Local));
        // A deny still wins over it.
        let but = domains(&[("*", Access::Allow), ("evil.example", Access::Deny)]);
        assert_eq!(allowed(&but, "evil.example"), Err(Blocked::Denied));
        assert_eq!(allowed(&but, "fine.example"), Ok(()));
    }

    /// The proxy's port answers SOCKS5 too: a `CONNECT` to an allowed host
    /// is joined to it, one to another refused (`2`), `UDP ASSOCIATE`
    /// refused (`7`), and each host asked for told as `socks5_tcp`.
    #[tokio::test]
    async fn a_socks5_connect_goes_to_an_allowed_host_and_another_is_refused() {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut stream, _) = server.accept().await.unwrap();
            let mut hello = [0; 5];
            stream.read_exact(&mut hello).await.unwrap();
            stream.write_all(b"SSH-2.0-synthetic\r\n").await.unwrap();
        });
        let allowed = std::sync::Arc::new(domains(&[("127.0.0.1", Access::Allow)]));
        let (recorder, heard) = recorder();
        let open = |request: Vec<u8>| {
            let (allowed, recorder) = (allowed.clone(), recorder.clone());
            async move {
                let (mut ours, theirs) = tokio::io::duplex(1 << 16);
                tokio::spawn(serve(theirs, allowed, Some(recorder)));
                // No authentication offered alongside another method.
                ours.write_all(&[5, 2, 2, 0]).await.unwrap();
                let mut chosen = [0; 2];
                ours.read_exact(&mut chosen).await.unwrap();
                assert_eq!(chosen, [5, 0]);
                ours.write_all(&request).await.unwrap();
                let mut reply = [0; 10];
                ours.read_exact(&mut reply).await.unwrap();
                (reply[1], ours)
            }
        };
        let mut to = vec![5, 1, 0, 1, 127, 0, 0, 1];
        to.extend(port.to_be_bytes());
        let (code, mut tunnel) = open(to).await;
        assert_eq!(code, 0);
        tunnel.write_all(b"hello").await.unwrap();
        let mut banner = String::new();
        tunnel.read_to_string(&mut banner).await.unwrap();
        assert_eq!(banner, "SSH-2.0-synthetic\r\n");
        let mut named = vec![5, 1, 0, 3, 11];
        named.extend(b"Git.Example");
        named.extend(22u16.to_be_bytes());
        assert_eq!(open(named).await.0, 2);
        let mut datagrams = vec![5, 3, 0, 1, 0, 0, 0, 0];
        datagrams.extend(0u16.to_be_bytes());
        assert_eq!(open(datagrams).await.0, 7);
        assert_eq!(
            said(&heard),
            [
                ("socks5_tcp", "127.0.0.1".to_owned(), port, "allow"),
                ("socks5_tcp", "git.example".to_owned(), 22, "not_allowed"),
            ]
        );
        // A client that offers no method without authentication is told so.
        let (mut ours, theirs) = tokio::io::duplex(1 << 10);
        tokio::spawn(serve(theirs, allowed.clone(), None));
        ours.write_all(&[5, 1, 2]).await.unwrap();
        let mut chosen = Vec::new();
        ours.read_to_end(&mut chosen).await.unwrap();
        assert_eq!(chosen, [5, 0xff]);
    }
}
