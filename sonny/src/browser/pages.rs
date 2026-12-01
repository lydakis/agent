//! File pages for a confined agent's browser, served on this machine's
//! loopback address instead of opened as `file://`, as VS Code serves a
//! webview's local files from the roots it allows (`localResourceRoots`)
//! rather than let the page load `file://`. A `file://` page loads any
//! `file://` it names, in a frame or an image, which the browser reads as
//! the person, so a page the agent wrote showed a file kept from agents
//! (`~/.agent/keys`) in a screenshot; a page from a web address loads no
//! `file://` at all. Each file the server sends is judged as opened: a
//! file, anywhere the agent's sandbox reads, not in a folder kept from
//! agents ([`agent_client::hidden`]). The path after the server's secret
//! is the file's own, so a page's relative files load as from `file://`.
use std::path::PathBuf;
use std::sync::OnceLock;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The server of this tool host: its port and its secret.
struct Server {
    port: u16,
    secret: String,
}

static SERVER: OnceLock<Result<Server, String>> = OnceLock::new();

/// The most a request's head may be.
const HEAD_BYTES: usize = 16 << 10;

/// How long a request has to send its head.
const HEAD_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// How much of a file goes in one read.
const CHUNK: usize = 256 << 10;

fn server() -> Result<&'static Server, String> {
    let server = SERVER.get_or_init(|| {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
            .map_err(|e| format!("file pages are not served: {e}"))?;
        let port = (listener.local_addr())
            .map_err(|e| format!("file pages are not served: {e}"))?
            .port();
        let secret = format!("{}{}", crate::attach::nonce(), crate::attach::nonce());
        // On a thread of its own, so no call's wait holds a page up, and
        // the tool host's one thread is not where files are sent from.
        let runtime = (tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build())
        .map_err(|e| format!("file pages are not served: {e}"))?;
        let (port_, secret_) = (port, secret.clone());
        std::thread::Builder::new()
            .name("sonny-file-pages".into())
            .spawn(move || runtime.block_on(answer(listener, port_, secret_)))
            .map_err(|e| format!("file pages are not served: {e}"))?;
        Ok(Server { port, secret })
    });
    server.as_ref().map_err(Clone::clone)
}

/// What the browser opens for `file`, a file page: the same file, as this
/// tool host's server sends it.
pub(super) fn served(file: &url::Url) -> Result<String, String> {
    let server = server()?;
    let mut url = format!(
        "http://127.0.0.1:{}/{}{}",
        server.port,
        server.secret,
        file.path()
    );
    if let Some(query) = file.query() {
        url.push('?');
        url.push_str(query);
    }
    if let Some(fragment) = file.fragment() {
        url.push('#');
        url.push_str(fragment);
    }
    Ok(url)
}

/// How a served file page's address begins, which reads `file://` again
/// in what the browser says, once one was served.
pub(super) fn prefix() -> Option<String> {
    let server = SERVER.get()?.as_ref().ok()?;
    Some(format!(
        "http://127.0.0.1:{}/{}",
        server.port, server.secret
    ))
}

/// Answer each request to `listener`, the server's on `port`, whose
/// pages' addresses begin with `secret`.
async fn answer(listener: std::net::TcpListener, port: u16, secret: String) {
    let secret: &'static str = Box::leak(secret.into_boxed_str());
    let listener = match (listener.set_nonblocking(true))
        .and_then(|()| tokio::net::TcpListener::from_std(listener))
    {
        Ok(listener) => listener,
        Err(_) => return,
    };
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            // Out of descriptors, say: a moment for some to close.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            continue;
        };
        tokio::spawn(async move {
            let _ = request(stream, port, secret).await;
        });
    }
}

/// Answer the one request on `stream`.
async fn request(
    mut stream: tokio::net::TcpStream,
    port: u16,
    secret: &str,
) -> std::io::Result<()> {
    let head = match tokio::time::timeout(HEAD_WAIT, head(&mut stream)).await {
        Ok(Ok(Some(head))) => head,
        _ => return reply(&mut stream, 400, "a request's head, whole").await,
    };
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let (method, target) = (
        first.next().unwrap_or_default(),
        first.next().unwrap_or_default(),
    );
    if !matches!(method, "GET" | "HEAD") {
        return reply(&mut stream, 405, "files are only read here").await;
    }
    // Only by the address it was given: a name made to lead here (DNS
    // rebinding) is not.
    let host = format!("127.0.0.1:{port}");
    let named = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("host"))
        .map(|(_, value)| value.trim());
    if named != Some(host.as_str()) {
        return reply(&mut stream, 403, "not by this address").await;
    }
    let Some(file) = file(target, secret) else {
        return reply(&mut stream, 404, "no such page").await;
    };
    let opened = tokio::task::spawn_blocking({
        let file = file.clone();
        move || opened(&file, &agent_client::hidden::known())
    })
    .await
    .unwrap_or_else(|e| Err((500, e.to_string())));
    let (opened, len) = match opened {
        Ok(opened) => opened,
        Err((status, why)) => return reply(&mut stream, status, &why).await,
    };
    let mut head = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nCache-Control: no-store\r\n\
         Referrer-Policy: no-referrer\r\nConnection: close\r\n"
    );
    // One not named here the browser reads as it reads a file page's.
    if let Some(kind) = kind(&file) {
        head.push_str(&format!("Content-Type: {kind}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    if method == "HEAD" {
        return stream.shutdown().await;
    }
    let mut opened = Some(opened);
    loop {
        let read = tokio::task::spawn_blocking(move || {
            use std::io::Read;
            let mut file = opened.take()?;
            let mut chunk = vec![0; CHUNK];
            match file.read(&mut chunk) {
                Ok(0) | Err(_) => None,
                Ok(n) => {
                    chunk.truncate(n);
                    Some((file, chunk))
                }
            }
        })
        .await
        .ok()
        .flatten();
        let Some((file, chunk)) = read else {
            break;
        };
        stream.write_all(&chunk).await?;
        opened = Some(file);
    }
    stream.shutdown().await
}

/// A request's head, up to its blank line, or `None` if it ends first or
/// is past [`HEAD_BYTES`].
async fn head(stream: &mut tokio::net::TcpStream) -> std::io::Result<Option<String>> {
    let mut head = Vec::new();
    let mut chunk = [0u8; 2048];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut chunk).await?;
        if n == 0 || head.len() + n > HEAD_BYTES {
            return Ok(None);
        }
        head.extend_from_slice(&chunk[..n]);
    }
    Ok(Some(String::from_utf8_lossy(&head).into_owned()))
}

/// The file a request's `target` names, after the server's `secret`.
fn file(target: &str, secret: &str) -> Option<PathBuf> {
    let rest = target.strip_prefix('/')?.strip_prefix(secret)?;
    let path = rest.split(['?', '#']).next()?;
    if !path.starts_with('/') {
        return None;
    }
    // Read as a file page's address is: `%2e%2e` and the like mean what
    // they mean there.
    url::Url::parse(&format!("file://{path}"))
        .ok()?
        .to_file_path()
        .ok()
}

/// `file` opened, with its length, if it is one the agent may see: a
/// file, not in one of `hidden`, judged as opened, or the status and why
/// not.
fn opened(
    file: &std::path::Path,
    hidden: &[PathBuf],
) -> Result<(std::fs::File, u64), (u16, String)> {
    use std::os::unix::fs::OpenOptionsExt;
    // A pipe opened without O_NONBLOCK would hold the request up.
    let opened = (std::fs::OpenOptions::new().read(true))
        .custom_flags(libc::O_NONBLOCK)
        .open(file)
        .map_err(|e| (404, format!("{}: {e}", file.display())))?;
    let meta = (opened.metadata()).map_err(|e| (404, format!("{}: {e}", file.display())))?;
    if !meta.is_file() {
        return Err((404, format!("{} is not a file", file.display())));
    }
    if agent_client::hidden::holds(hidden, &opened) {
        return Err((
            403,
            format!("{} is kept unreadable from agents", file.display()),
        ));
    }
    Ok((opened, meta.len()))
}

/// What a page's file is, by its extension, as a web server says it.
fn kind(file: &std::path::Path) -> Option<&'static str> {
    let extension = file.extension()?.to_str()?.to_ascii_lowercase();
    Some(match extension.as_str() {
        "html" | "htm" => "text/html",
        "xhtml" => "application/xhtml+xml",
        "css" => "text/css",
        "js" | "mjs" | "cjs" => "text/javascript",
        "json" | "map" => "application/json",
        "txt" | "md" | "log" => "text/plain",
        "csv" => "text/csv",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "pdf" => "application/pdf",
        "wasm" => "application/wasm",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        _ => return None,
    })
}

/// A reply with no file: `status` and why.
async fn reply(stream: &mut tokio::net::TcpStream, status: u16, why: &str) -> std::io::Result<()> {
    let reason = match status {
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Internal Server Error",
    };
    let body = format!("{why}\n");
    let text = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(text.as_bytes()).await?;
    stream.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::path::Path;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sonny-pages-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(dir).unwrap()
    }

    /// What the server answers to a GET of `target` by `host`.
    fn get(target: &str, host: &str) -> String {
        let port = server().unwrap().port;
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(stream, "GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    }

    #[test]
    fn a_file_page_is_served_with_the_files_beside_it() {
        let dir = scratch("served");
        std::fs::write(dir.join("index.html"), "<script src=app.js></script>").unwrap();
        std::fs::write(dir.join("app.js"), "let x = 1;").unwrap();
        std::fs::write(dir.join("a b.txt"), "spaced").unwrap();
        let page = url::Url::from_file_path(dir.join("index.html")).unwrap();
        let served = served(&page).unwrap();
        let prefix = prefix().unwrap();
        assert_eq!(served, format!("{prefix}{}/index.html", dir.display()));
        let host = served
            .strip_prefix("http://")
            .and_then(|rest| rest.split('/').next())
            .unwrap()
            .to_owned();
        let secret = prefix.rsplit('/').next().unwrap();
        let target = |file: &str| format!("/{secret}{}/{file}", dir.display());
        let index = get(&target("index.html"), &host);
        assert!(index.starts_with("HTTP/1.1 200 OK\r\n"), "{index}");
        assert!(index.contains("Content-Type: text/html\r\n"), "{index}");
        assert!(index.ends_with("<script src=app.js></script>"), "{index}");
        // What the page loads beside it, as from file://.
        let script = get(&target("app.js?v=2"), &host);
        assert!(
            script.contains("Content-Type: text/javascript\r\n"),
            "{script}"
        );
        assert!(script.ends_with("let x = 1;"), "{script}");
        assert!(get(&target("a%20b.txt"), &host).ends_with("spaced"));
        // Not a folder, nor what is not there.
        assert!(get(&target(""), &host).starts_with("HTTP/1.1 404"));
        assert!(get(&target("gone.html"), &host).starts_with("HTTP/1.1 404"));
        // Only with its secret, and only by its own address.
        let secretless = format!("{}/index.html", dir.display());
        assert!(get(&secretless, &host).starts_with("HTTP/1.1 404"));
        let rebound = get(&target("index.html"), "evil.example:80");
        assert!(rebound.starts_with("HTTP/1.1 403"), "{rebound}");
        // Files are only read.
        let port = server().unwrap().port;
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            stream,
            "POST {} HTTP/1.1\r\nHost: {host}\r\n\r\n",
            target("app.js")
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 405"), "{answer}");
    }

    #[test]
    fn a_file_kept_from_agents_is_judged_as_opened() {
        let dir = scratch("kept");
        let kept = dir.join("kept");
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(kept.join("key"), "secret").unwrap();
        std::fs::write(dir.join("page.html"), "page").unwrap();
        std::os::unix::fs::symlink(kept.join("key"), dir.join("key.txt")).unwrap();
        let hidden = std::slice::from_ref(&kept);
        assert!(opened(&dir.join("page.html"), hidden).is_ok());
        // Named, or reached through a link, it is refused.
        for file in [kept.join("key"), dir.join("key.txt")] {
            let (status, why) = opened(&file, hidden).unwrap_err();
            assert_eq!(status, 403, "{why}");
            assert!(why.contains("kept unreadable from agents"), "{why}");
        }
        // Anywhere else it is read, as the agent's sandbox reads.
        assert!(opened(Path::new("/etc/passwd"), hidden).is_ok());
        assert_eq!(opened(&dir, hidden).unwrap_err().0, 404);
        // Read as a file page's address is.
        let secret = "s3cret";
        assert_eq!(
            file(
                &format!("/{secret}{}/a/%2e%2e/page.html?x#y", dir.display()),
                secret
            ),
            Some(dir.join("page.html"))
        );
        assert_eq!(file("/other/etc/passwd", secret), None);
        assert_eq!(file(&format!("/{secret}etc/passwd"), secret), None);
    }
}
