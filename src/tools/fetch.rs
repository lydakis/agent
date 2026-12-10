//! `web_fetch`: a public page as text, fetched by the daemon, so a bot on
//! any provider can read a URL it was given. HTML comes back as Markdown,
//! as fx's and Claude Code's fetch tools return it; other text as it is.
use crate::{Error, Result, fail_with};
use reqwest::Url;
use std::{sync::OnceLock, time::Duration};

/// Body bytes read from the server; a longer page is cut there.
const BODY_BYTES: usize = 4 * 1024 * 1024;
/// Markdown made from a page; past it the page is cut. Links resolved to
/// long absolute URLs can make Markdown longer than the page.
const MARKDOWN_BYTES: usize = 2 * BODY_BYTES;
/// The deepest a nested list indents.
const INDENTS: usize = 8;
const TIMEOUT: Duration = Duration::from_secs(30);

/// The page at `url`: its final address, status, type, title and text.
pub struct Page {
    pub url: String,
    pub status: u16,
    pub content_type: String,
    pub title: Option<String>,
    pub text: String,
    /// The body passed `BODY_BYTES` and was cut there.
    pub cut: bool,
}

/// A URL the tool may fetch: absolute, http or https.
pub fn parse(url: &str) -> Result<Url> {
    let parsed = Url::parse(url).map_err(|e| Error::with("invalid_url", e.to_string()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return fail_with("invalid_url", "only http and https URLs are fetched");
    }
    Ok(parsed)
}

fn client() -> Result<&'static reqwest::Client> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let client = reqwest::Client::builder()
        .user_agent(concat!("agent-runtime/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::limited(10))
        .connect_timeout(Duration::from_secs(10))
        .timeout(TIMEOUT)
        .pool_max_idle_per_host(4)
        .build()
        .map_err(|_| Error::new("http_client_init"))?;
    Ok(CLIENT.get_or_init(|| client))
}

/// The client that reaches only what `domains` let through, by the proxy
/// a sandboxed command with them reaches it by, so a redirect, and a name
/// that resolves to a local address, are held to them too.
/// The proxy is held while its fetch runs, and goes with its client once
/// nothing holds it.
fn proxied(
    domains: &std::collections::BTreeMap<String, crate::sandbox::proxy::Access>,
) -> Result<(reqwest::Client, std::sync::Arc<crate::sandbox::Loopback>)> {
    let loopback = crate::sandbox::loopback_proxy(domains)?;
    if let Some(client) = loopback.client.get() {
        return Ok((client.clone(), loopback));
    }
    let port = loopback.port;
    let proxy = reqwest::Proxy::all(format!("http://127.0.0.1:{port}"))
        .map_err(|_| Error::new("http_client_init"))?;
    let client = reqwest::Client::builder()
        .user_agent(concat!("agent-runtime/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::limited(10))
        .proxy(proxy)
        .connect_timeout(Duration::from_secs(10))
        .timeout(TIMEOUT)
        .pool_max_idle_per_host(4)
        .build()
        .map_err(|_| Error::new("http_client_init"))?;
    let client = loopback.client.get_or_init(|| client).clone();
    Ok((client, loopback))
}

/// `url`'s page, reaching only what `domains` let through when it names
/// any, as its bot's commands do.
pub async fn fetch(
    url: Url,
    domains: &std::collections::BTreeMap<String, crate::sandbox::proxy::Access>,
) -> Result<Page> {
    let (client, _held) = match domains.is_empty() {
        true => (client()?.clone(), None),
        false => {
            let host = url.host_str().unwrap_or_default();
            if let Err(blocked) = crate::sandbox::proxy::allowed(domains, host) {
                return fail_with("domain_blocked", blocked.why(host));
            }
            let (client, held) = proxied(domains)?;
            (client, Some(held))
        }
    };
    let mut response = client
        .get(url)
        .header(
            reqwest::header::ACCEPT,
            "text/html, text/markdown, text/plain, application/json;q=0.9, */*;q=0.5",
        )
        .send()
        .await
        .map_err(|e| Error::with("web_fetch_failed", without_url(e)))?;
    let status = response.status().as_u16();
    let url = response.url().to_string();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let textual = mime.is_empty()
        || mime.starts_with("text/")
        || mime.ends_with("+xml")
        || mime.ends_with("+json")
        || matches!(
            mime.as_str(),
            "application/json" | "application/xml" | "application/javascript"
        );
    if !textual {
        return fail_with(
            "web_fetch_not_text",
            format!("{mime} from {url}; web_fetch returns text"),
        );
    }
    let mut body = Vec::new();
    let mut cut = false;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| Error::with("web_fetch_failed", without_url(e)))?
    {
        let room = BODY_BYTES - body.len();
        if chunk.len() > room {
            body.extend_from_slice(&chunk[..room]);
            cut = true;
            break;
        }
        body.extend_from_slice(&chunk);
    }
    let sniffed =
        mime.is_empty() && looks_like_html(&String::from_utf8_lossy(&body[..body.len().min(1024)]));
    let html = mime == "text/html" || mime == "application/xhtml+xml" || sniffed;
    let named = charset(&content_type, html.then_some(&body));
    // Decoding and converting a large page take a while: off the runtime's
    // thread.
    let base = Url::parse(&url).ok();
    let (title, text, over) = tokio::task::spawn_blocking(move || {
        let body = decoded(body, named)?;
        Ok::<_, Error>(match html {
            true => markdown(&body, base.as_ref()),
            false => (None, body, false),
        })
    })
    .await
    .map_err(|_| Error::new("web_fetch_failed"))??;
    cut |= over;
    Ok(Page {
        url,
        status,
        content_type,
        title,
        text,
        cut,
    })
}

/// The charset a response names in its type, or else an HTML page in a
/// `meta` tag near its start, lowercased.
fn charset(content_type: &str, html: Option<&Vec<u8>>) -> Option<String> {
    let named = |text: &str| {
        let lower = text.to_ascii_lowercase();
        let at = lower.find("charset=")? + "charset=".len();
        let value: String = lower[at..]
            .trim_start_matches(['"', '\''])
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
            .collect();
        (!value.is_empty()).then_some(value)
    };
    // A page's own declaration is in a `meta` tag, never in its text.
    named(content_type).or_else(|| {
        let head = String::from_utf8_lossy(&html?[..html?.len().min(1024)]).to_ascii_lowercase();
        head.match_indices("<meta")
            .find_map(|(at, _)| named(head[at..].split('>').next().unwrap_or("")))
    })
}

/// A body as text in its charset: UTF-8 or Latin-1, which browsers read
/// as windows-1252; any other is refused rather than misread.
fn decoded(body: Vec<u8>, charset: Option<String>) -> Result<String> {
    // windows-1252's characters at 0x80 to 0x9F; the rest are Latin-1's.
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž',
        '\u{8f}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}',
        'ž', 'Ÿ',
    ];
    match charset.as_deref() {
        None | Some("utf-8" | "utf8" | "us-ascii" | "ascii") => Ok(String::from_utf8(body)
            .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())),
        Some(
            "iso-8859-1" | "iso8859-1" | "latin1" | "latin-1" | "l1" | "windows-1252" | "cp1252",
        ) => Ok(body
            .into_iter()
            .map(|b| match b {
                0x80..=0x9f => HIGH[usize::from(b - 0x80)],
                b => char::from(b),
            })
            .collect()),
        Some(other) => fail_with(
            "web_fetch_charset",
            format!("{other} text is not decoded; web_fetch reads UTF-8 and Latin-1"),
        ),
    }
}

/// reqwest's message, which repeats the URL the model already has.
fn without_url(error: reqwest::Error) -> String {
    error.without_url().to_string()
}

fn looks_like_html(start: &str) -> bool {
    let start = start.trim_start();
    let start = start.get(..64).unwrap_or(start).to_ascii_lowercase();
    start.starts_with("<!doctype html") || start.starts_with("<html")
}

/// Elements whose content is never shown.
const HIDDEN: [&str; 8] = [
    "script", "style", "noscript", "svg", "template", "iframe", "object", "canvas",
];
/// Elements that start and end a block of text.
const BLOCKS: [&str; 22] = [
    "p",
    "div",
    "section",
    "article",
    "header",
    "footer",
    "main",
    "nav",
    "aside",
    "form",
    "figure",
    "figcaption",
    "table",
    "thead",
    "tbody",
    "ul",
    "ol",
    "dl",
    "dt",
    "dd",
    "details",
    "summary",
];

/// An HTML page's title and its text as Markdown: headings, links, lists,
/// code, quotes and tables kept as Markdown writes them; scripts, styles
/// and markup dropped. `base` resolves relative links. The flag says the
/// Markdown passed `MARKDOWN_BYTES` and was cut there.
pub fn markdown(html: &str, base: Option<&Url>) -> (Option<String>, String, bool) {
    let mut out = Markdown::default();
    let mut title = None;
    let mut rest = html;
    // A page's `base` element moves where its relative links lead.
    let mut base = base.cloned();
    while let Some(at) = rest.find('<') {
        if out.out.len() > MARKDOWN_BYTES {
            return (title, out.finish(), true);
        }
        out.text(&rest[..at]);
        rest = &rest[at..];
        // A `<` that opens no tag, as in `x < 10`, is text.
        let opens = rest[1..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, '/' | '!' | '?'));
        if !opens {
            out.text("<");
            rest = &rest[1..];
            continue;
        }
        if let Some(comment) = rest.strip_prefix("<!--") {
            rest = comment.find("-->").map_or("", |end| &comment[end + 3..]);
            continue;
        }
        let Some(end) = tag_end(rest) else {
            out.text(rest);
            rest = "";
            break;
        };
        let tag = &rest[1..end];
        rest = &rest[end + 1..];
        let closing = tag.starts_with('/');
        let tag = tag.trim_start_matches('/');
        let name_end = tag
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(tag.len());
        let name = tag[..name_end].to_ascii_lowercase();
        if name.is_empty() || name.starts_with('!') || name.starts_with('?') {
            continue;
        }
        if !closing && (HIDDEN.contains(&name.as_str()) || name == "title") {
            // Skip to the matching close tag; its content is not markup.
            let content_end = rest
                .match_indices("</")
                .map(|(at, _)| at)
                .find(|at| {
                    rest.as_bytes()[at + 2..]
                        .get(..name.len())
                        .is_some_and(|close| close.eq_ignore_ascii_case(name.as_bytes()))
                })
                .unwrap_or(rest.len());
            if name == "title" && title.is_none() {
                let text = collapse(&decode(&rest[..content_end]));
                if !text.is_empty() {
                    title = Some(text);
                }
            }
            rest = &rest[content_end..];
            rest = rest.find('>').map_or("", |end| &rest[end + 1..]);
            continue;
        }
        if name == "base"
            && let Some(href) = attribute(tag, "href")
        {
            base = base.and_then(|base| base.join(&href).ok());
            continue;
        }
        out.tag(&name, closing, tag, base.as_ref());
    }
    out.text(rest);
    let over = out.out.len() > MARKDOWN_BYTES;
    (title, out.finish(), over)
}

/// The `>` that ends the tag at the start of `text`, past quoted values.
fn tag_end(text: &str) -> Option<usize> {
    let mut quote = None;
    for (index, c) in text.char_indices().skip(1) {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '>') => return Some(index),
            _ => {}
        }
    }
    None
}

/// The value of attribute `name` in a tag's text. Attributes are read
/// one by one, so another attribute's value is never taken for a name.
fn attribute(tag: &str, name: &str) -> Option<String> {
    let mut rest = tag
        .trim_start_matches('/')
        .trim_start_matches(|c: char| !c.is_ascii_whitespace() && c != '/');
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '/');
        if rest.is_empty() {
            return None;
        }
        let end = rest
            .find(|c: char| c.is_ascii_whitespace() || matches!(c, '=' | '/'))
            .unwrap_or(rest.len());
        let (key, after) = rest.split_at(end);
        let after = after.trim_start();
        let (value, next) = match after.strip_prefix('=').map(str::trim_start) {
            Some(quoted) if quoted.starts_with(['"', '\'']) => {
                let quote = &quoted[..1];
                let inner = &quoted[1..];
                let close = inner.find(quote).unwrap_or(inner.len());
                (&inner[..close], inner.get(close + 1..).unwrap_or(""))
            }
            Some(bare) => {
                let close = bare
                    .find(|c: char| c.is_ascii_whitespace())
                    .unwrap_or(bare.len());
                bare.split_at(close)
            }
            None => ("", after),
        };
        if key.eq_ignore_ascii_case(name) {
            return Some(decode(value));
        }
        rest = next;
    }
}

/// Replace character references with the characters they name.
fn decode(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest[1..]
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '#')
            .map(|end| end + 1);
        let decoded = end
            .filter(|end| rest[*end..].starts_with(';'))
            .and_then(|end| {
                let name = &rest[1..end];
                let c = match name {
                    "amp" => '&',
                    "lt" => '<',
                    "gt" => '>',
                    "quot" => '"',
                    "apos" => '\'',
                    "nbsp" => ' ',
                    "mdash" => '—',
                    "ndash" => '–',
                    "hellip" => '…',
                    "copy" => '©',
                    "rsquo" => '’',
                    "lsquo" => '‘',
                    "rdquo" => '”',
                    "ldquo" => '“',
                    _ => {
                        let number = name.strip_prefix('#')?;
                        let code = match number.strip_prefix(['x', 'X']) {
                            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                            None => number.parse().ok()?,
                        };
                        char::from_u32(code)?
                    }
                };
                Some((c, end + 1))
            });
        match decoded {
            Some((c, length)) => {
                out.push(c);
                rest = &rest[length..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Default)]
struct Markdown {
    out: String,
    /// Inside `pre`, where whitespace is kept.
    pre: usize,
    /// Open lists: `None` for bullets, else the next number.
    lists: Vec<Option<u32>>,
    /// Open links' targets, `None` for one shown as plain text.
    links: Vec<Option<String>>,
    /// The text since the last tag ended in whitespace.
    space: bool,
}

impl Markdown {
    fn text(&mut self, raw: &str) {
        if raw.is_empty() {
            return;
        }
        let text = decode(raw);
        if self.pre > 0 {
            self.out.push_str(&text);
            return;
        }
        let starts = text.starts_with(|c: char| c.is_whitespace());
        let ends = text.ends_with(|c: char| c.is_whitespace());
        let words = collapse(&text);
        if words.is_empty() {
            self.space |= starts;
            return;
        }
        if (starts || self.space) && !self.at_line_start() {
            self.out.push(' ');
        }
        self.out.push_str(&words);
        self.space = ends;
    }

    fn at_line_start(&self) -> bool {
        self.out.is_empty() || self.out.ends_with('\n') || self.out.ends_with(' ')
    }

    /// End the current line, and with `blank` leave an empty one after it.
    fn line(&mut self, blank: bool) {
        self.space = false;
        if self.out.is_empty() {
            return;
        }
        while self.out.ends_with(' ') {
            self.out.pop();
        }
        if !self.out.ends_with('\n') {
            self.out.push('\n');
        }
        if blank && !self.out.ends_with("\n\n") {
            self.out.push('\n');
        }
    }

    fn inline(&mut self, mark: &str) {
        if self.space && !self.at_line_start() {
            self.out.push(' ');
        }
        self.space = false;
        self.out.push_str(mark);
    }

    fn tag(&mut self, name: &str, closing: bool, tag: &str, base: Option<&Url>) {
        match (name, closing) {
            ("br", _) => {
                if self.pre > 0 {
                    self.out.push('\n');
                } else {
                    self.line(false);
                }
            }
            ("hr", false) => {
                self.line(true);
                self.out.push_str("---\n\n");
            }
            ("h1" | "h2" | "h3" | "h4" | "h5" | "h6", false) => {
                self.line(true);
                let level = name[1..].parse().unwrap_or(1);
                self.out.push_str(&"#".repeat(level));
                self.out.push(' ');
            }
            ("h1" | "h2" | "h3" | "h4" | "h5" | "h6", true) => self.line(true),
            ("pre", false) => {
                self.line(true);
                self.out.push_str("```\n");
                self.pre += 1;
            }
            ("pre", true) => {
                self.pre = self.pre.saturating_sub(1);
                if !self.out.ends_with('\n') {
                    self.out.push('\n');
                }
                self.out.push_str("```\n\n");
            }
            ("code" | "kbd" | "samp", _) if self.pre == 0 => {
                if closing {
                    self.out.push('`');
                } else {
                    self.inline("`");
                }
            }
            ("strong" | "b", _) if self.pre == 0 => {
                if closing {
                    self.out.push_str("**");
                } else {
                    self.inline("**");
                }
            }
            ("em" | "i", _) if self.pre == 0 => {
                if closing {
                    self.out.push('_');
                } else {
                    self.inline("_");
                }
            }
            ("blockquote", false) => {
                self.line(true);
                self.out.push_str("> ");
            }
            ("blockquote", true) => self.line(true),
            ("ul", false) => {
                self.line(self.lists.is_empty());
                self.lists.push(None);
            }
            ("ol", false) => {
                self.line(self.lists.is_empty());
                let start = attribute(tag, "start").and_then(|s| s.parse().ok());
                self.lists.push(Some(start.unwrap_or(1)));
            }
            ("ul" | "ol", true) => {
                self.lists.pop();
                self.line(self.lists.is_empty());
            }
            ("li", false) => {
                self.line(false);
                let depth = self.lists.len().saturating_sub(1).min(INDENTS);
                self.out.push_str(&"  ".repeat(depth));
                match self.lists.last_mut() {
                    Some(Some(number)) => {
                        self.out.push_str(&format!("{number}. "));
                        *number += 1;
                    }
                    _ => self.out.push_str("- "),
                }
            }
            ("li", true) => self.line(false),
            ("tr", _) => self.line(false),
            ("td" | "th", false) => {
                if self.out.is_empty() || self.out.ends_with('\n') {
                    self.out.push('|');
                }
                self.out.push(' ');
                self.space = false;
            }
            ("td" | "th", true) => self.out.push_str(" |"),
            ("a", false) => {
                // Links don't nest: one opening ends the one still open.
                self.tag("a", true, "", base);
                let href = attribute(tag, "href").and_then(|href| link(&href, base));
                if href.is_some() {
                    self.inline("[");
                }
                self.links.push(href);
            }
            ("a", true) => {
                if let Some(Some(href)) = self.links.pop() {
                    if self.out.ends_with('[') {
                        self.out.pop();
                    } else {
                        self.out.push_str(&format!("]({href})"));
                    }
                }
            }
            ("img", false) => {
                let alt = attribute(tag, "alt").map(|alt| collapse(&alt));
                let src = attribute(tag, "src").and_then(|src| link(&src, base));
                if let (Some(alt), Some(src)) = (alt.filter(|alt| !alt.is_empty()), src) {
                    self.inline(&format!("![{alt}]({src})"));
                }
            }
            (name, _) if BLOCKS.contains(&name) => self.line(true),
            _ => {}
        }
    }

    fn finish(mut self) -> String {
        self.line(false);
        let mut out = String::with_capacity(self.out.len());
        let mut blank = 0;
        // A code block's lines are kept as they are, blank ones included.
        let mut code = false;
        for line in self.out.lines() {
            if line.starts_with("```") {
                code = !code;
            } else if code {
                out.push_str(line);
                out.push('\n');
                continue;
            }
            let line = line.trim_end();
            if line.is_empty() {
                blank += 1;
                if blank > 1 || out.is_empty() {
                    continue;
                }
            } else {
                blank = 0;
            }
            out.push_str(line);
            out.push('\n');
        }
        while out.ends_with("\n\n") {
            out.pop();
        }
        out
    }
}

/// A link's target as the page means it, or `None` for one that leads
/// nowhere a fetch could follow.
fn link(href: &str, base: Option<&Url>) -> Option<String> {
    let href = href.trim();
    if href.is_empty() || href.starts_with('#') || href.starts_with("javascript:") {
        return None;
    }
    match base {
        Some(base) => base.join(href).ok().map(String::from),
        None => Some(href.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_reads_as_markdown() {
        let base = Url::parse("https://example.com/docs/page").unwrap();
        let (title, text, cut) = markdown(
            r#"<!doctype html><html><head><title>The &amp; Page</title>
            <style>body { color: red }</style><script>let x = "<p>";</script></head>
            <body><nav><a href="/">Home</a></nav>
            <h1>Heading <em>one</em></h1>
            <p>Some   text with a <a href="other#part">relative link</a>,
            <code>code</code> and &lt;tags&gt;&#33;</p>
            <ul><li>first</li><li>second<ol start="3"><li>nested</li></ol></li></ul>
            <pre><code>fn main() {
    println!("hi");
}</code></pre>
            <table><tr><th>a</th><th>b</th></tr><tr><td>1</td><td>2</td></tr></table>
            <img src="pic.png" alt="A picture"><a href="javascript:void(0)">no link</a>
            <!-- hidden <p>comment</p> --></body></html>"#,
            Some(&base),
        );
        assert!(!cut);
        assert_eq!(title.as_deref(), Some("The & Page"));
        assert_eq!(
            text,
            "[Home](https://example.com/)\n\n\
             # Heading _one_\n\n\
             Some text with a [relative link](https://example.com/docs/other#part), `code` and <tags>!\n\n\
             - first\n\
             - second\n  \
             3. nested\n\n\
             ```\nfn main() {\n    println!(\"hi\");\n}\n```\n\n\
             | a | b |\n\
             | 1 | 2 |\n\n\
             ![A picture](https://example.com/docs/pic.png)no link\n"
        );
    }

    #[test]
    fn broken_markup_keeps_its_text() {
        let (title, text, _) = markdown("plain <b>bold</b> & more <unclosed", None);
        assert_eq!(title, None);
        assert_eq!(text, "plain **bold** & more <unclosed\n");
        assert_eq!(decode("&#x1F980; &bogus; &#xZZ; &"), "🦀 &bogus; &#xZZ; &");
        assert_eq!(
            attribute(r#"a data-href="x" href='y'"#, "href").as_deref(),
            Some("y")
        );
        assert_eq!(
            attribute(r#"a title="see href=wrong" HREF=/right/"#, "href").as_deref(),
            Some("/right/")
        );
        assert_eq!(attribute("a hidden href", "href").as_deref(), Some(""));
        assert_eq!(attribute("a", "href"), None);
    }

    #[test]
    fn text_a_page_holds_comes_through_whole() {
        // A `<` that opens no tag is text.
        let (_, text, _) = markdown("<p>Use x < 10 and y > 0, or a <3.</p>", None);
        assert_eq!(text, "Use x < 10 and y > 0, or a <3.\n");
        // A code block keeps its blank lines and trailing spaces.
        let (_, text, _) = markdown("<pre>a = \"\"\"\n\n\nend  \n\"\"\"</pre>", None);
        assert_eq!(text, "```\na = \"\"\"\n\n\nend  \n\"\"\"\n```\n");
        // Latin-1 reads as windows-1252, as browsers read it; another
        // charset is refused rather than misread.
        assert_eq!(
            decoded(
                b"caf\xe9 \x80".to_vec(),
                charset("text/plain; charset=ISO-8859-1", None)
            )
            .unwrap(),
            "café €"
        );
        let page = br#"<html><head><meta charset="windows-1252"></head>caf\xe9</html>"#.to_vec();
        assert_eq!(
            charset("text/html", Some(&page)).as_deref(),
            Some("windows-1252")
        );
        // Text that names a charset is not a declaration.
        let page = b"<html><p>Use charset=windows-1252 for old files</p></html>".to_vec();
        assert_eq!(charset("text/html", Some(&page)), None);
        assert_eq!(
            decoded(Vec::new(), Some("utf-16".into())).unwrap_err().code,
            "web_fetch_charset"
        );
    }

    #[test]
    fn links_follow_the_pages_base_and_never_nest() {
        let base = Url::parse("https://example.com/view/page").unwrap();
        let (_, text, _) = markdown(
            r#"<base href="/docs/"><a href="api">API</a> <a href="a">one <a href="b">two</a>"#,
            Some(&base),
        );
        assert_eq!(
            text,
            "[API](https://example.com/docs/api) [one](https://example.com/docs/a) [two](https://example.com/docs/b)\n"
        );
    }

    #[test]
    fn a_hostile_page_converts_in_bounded_time_and_space() {
        let hidden = "<script></script>".repeat(10_000) + &"x".repeat(1 << 20);
        let started = std::time::Instant::now();
        let (_, text, _) = markdown(&hidden, None);
        assert_eq!(text.len(), (1 << 20) + 1);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        // Nested lists indent only so deep.
        let (_, text, _) = markdown(&"<ul><li>x".repeat(10_000), None);
        assert!(text.len() < 10_000 * (2 * INDENTS + 8), "{}", text.len());
        // Links resolved long are cut at the Markdown bound.
        let base = Url::parse(&format!("https://example.com/{}/", "a".repeat(4000))).unwrap();
        let (_, text, cut) = markdown(&"<a href=x>y</a>".repeat(10_000), Some(&base));
        assert!(cut);
        assert!(text.len() < MARKDOWN_BYTES + 8192);
    }

    #[test]
    fn only_http_urls_are_fetched() {
        assert!(parse("https://example.com/").is_ok());
        assert_eq!(parse("file:///etc/passwd").unwrap_err().code, "invalid_url");
        assert_eq!(parse("example.com").unwrap_err().code, "invalid_url");
    }

    #[tokio::test]
    async fn web_fetch_decompresses_gzip_zstd_and_brotli_responses() {
        use std::io::Write;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let raw_html = format!(
            "<html><head><title>Compressed</title></head><body><p>{}</p></body></html>",
            "hello compressed world ".repeat(40)
        );
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(raw_html.as_bytes()).unwrap();
        let gzip_bytes = gz.finish().unwrap();
        assert!(gzip_bytes.len() < raw_html.len());

        let zstd_bytes = zstd::stream::encode_all(raw_html.as_bytes(), 3).unwrap();
        assert!(zstd_bytes.len() < raw_html.len());

        // Real Brotli-compressed `raw_html` (991 bytes -> 62 bytes).
        let br_bytes: Vec<u8> = vec![
            27, 222, 3, 64, 140, 148, 170, 211, 171, 30, 26, 123, 131, 83, 62, 109, 58, 57, 96,
            253, 254, 206, 65, 28, 249, 151, 176, 231, 54, 54, 29, 83, 107, 133, 118, 34, 63, 162,
            241, 84, 84, 217, 82, 91, 141, 211, 129, 236, 9, 204, 98, 176, 85, 106, 149, 248, 157,
            4, 195, 226, 112, 25,
        ];
        assert!(br_bytes.len() < raw_html.len());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let gz_serve = gzip_bytes.clone();
        let zstd_serve = zstd_bytes.clone();
        let br_serve = br_bytes.clone();
        tokio::spawn(async move {
            for _ in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                loop {
                    let mut tmp = [0u8; 4096];
                    let n = socket.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&buf);
                let lower = head.to_ascii_lowercase();
                let accept = lower
                    .lines()
                    .find_map(|l| l.strip_prefix("accept-encoding:"))
                    .expect("Accept-Encoding header");
                assert!(accept.contains("gzip"), "{accept}");
                assert!(accept.contains("br"), "{accept}");
                assert!(accept.contains("zstd"), "{accept}");

                let first = head.lines().next().unwrap_or("");
                let (enc, body): (&str, &[u8]) = if first.contains(" /gzip ") {
                    ("gzip", &gz_serve)
                } else if first.contains(" /zstd ") {
                    ("zstd", &zstd_serve)
                } else {
                    ("br", &br_serve)
                };
                let resp_head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\ncontent-encoding: {enc}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(resp_head.as_bytes()).await.unwrap();
                socket.write_all(body).await.unwrap();
            }
        });

        let domains = std::collections::BTreeMap::new();
        for path in ["/gzip", "/zstd", "/br"] {
            let page = fetch(
                Url::parse(&format!("http://{addr}{path}")).unwrap(),
                &domains,
            )
            .await
            .unwrap();
            assert_eq!(page.title.as_deref(), Some("Compressed"), "{path}");
            assert!(page.text.contains("hello compressed world"), "{path}");
        }
    }
}
