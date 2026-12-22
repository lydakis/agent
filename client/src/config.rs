//! `~/.agent/config.toml`: the person's settings, kept for every client
//! and the CLI, as Codex keeps its own. Provider keys stay in
//! `~/.agent/keys/env`. A missing file is the defaults; any key the file does
//! not know is a mistake, refused by name, not ignored. A client that
//! keeps settings of its own in the file, as Sonny keeps `[sonny]`, names
//! that one table in `AGENT_CLIENT_TABLE` for the processes it starts, and
//! agent leaves the table to it.
//!
//! ```toml
//! model = "anthropic/claude-opus-5-5"  # a new agent's, with none named
//! provider = "chatgpt"          # the daemon's, with no AGENT_PROVIDER; an edit applies to its next turns
//! web_search = "disabled"       # "live", the default, lets new agents search and fetch
//! web_search_off = ["bedrock-openai/xai.*"]  # models a new agent gets no search on, * and ? wildcards
//! trailer = ["sender", "time"]  # what the line after each message names for a new agent's model; [] none
//! attach_wait = "1d"            # how long an attached note waits for a call, the default; "0" as long as it takes
//! hold = "5d"                   # how long a new agent's turn waits on a cause you can fix before it fails, the default; "0" fails at once
//! prices = "~/sheets/llm.toml"  # the price sheet /usage costs from, ~/.agent/prices.toml by default; see `prices`
//!
//! [daemon]                      # what the agent CLI starts the daemon with; restart it to apply
//! processes = "cpus * 64"       # commands running at once, the default
//! load = "cpus * 2"             # new commands wait while the load average is this, the default; 0 no gate
//! input_bytes = "memory / 16"   # also lasting, active, connecting, pending, pending_bytes, readers
//! stall_timeout = "5m"          # a provider stream with no content this long is retried, the default
//! depth = 3                     # generations a new agent may be below the one that starts its line, 2 by default; 0 no end
//! durability = "normal"         # commits sync at checkpoints, faster on a busy disk; a machine crash can lose the last ones; "full", the default, syncs each
//! restarts = 3                  # times in a row the daemon may stop unplanned under a turn, nothing recorded between, before it ends that turn rather than going on; 5 by default, 0 no end
//!
//! [fallbacks]                   # the model a declined request goes to, for every agent that names none; each agent's next turn takes a change where the providers come from this file
//! "anthropic/claude-opus-5-5" = "anthropic/claude-opus-4-8"  # by PROVIDER/MODEL, * and ? wildcards; the most specific pattern wins
//!
//! [context_windows]             # tokens a model's context holds, over its provider's listing; each agent's next turn takes a change
//! "bedrock/*" = 400000          # by PROVIDER/MODEL, * and ? wildcards; the most specific pattern wins
//! "bedrock/*openai.*" = 1000000 # every OpenAI model on Bedrock
//! "anthropic/claude-opus-5-5" = 500000  # lower than the model's own on purpose
//!
//! [speeds]                      # the tiers past standard a model serves, over the daemon's own list; each agent's next turn takes a change
//! "openrouter/openai/gpt-6.1-sol" = ["fast"]  # by PROVIDER/MODEL, * and ? wildcards; the most specific pattern wins
//! "anthropic/claude-opus-5" = []  # standard only: a bot's fast runs this model at standard
//!
//! [reviewer]
//! model = "openai/gpt-6-luna"   # the model that reviews calls in auto, `sonny reviewer`
//! effort = "low"                # the reviewer's effort
//! speed = "fast"                # the reviewer's speed where its model serves it; standard by default
//! timeout_ms = 90000            # how long a round's evidence may take to read, and again how long judging it may take, every attempt included; 0 for as long as it takes
//!
//! [shell_environment_policy]    # what tool shells leave out, as in Codex
//! ignore_default_excludes = false  # also *KEY*, *SECRET* and *TOKEN*; true, the default, keeps them
//! exclude = ["AWS_*"]           # names to leave out, * and ? wildcards, any case
//! ```
//!
//! Each unset value is the model's own, or, for a task, its lead's.
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

/// The largest file the reader takes.
pub const LIMIT: u64 = 64 * 1024;

/// The least context window `[context_windows]` sets, as the daemon takes it.
pub const MIN_WINDOW: u64 = 1024;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Config {
    /// `provider/model` for a new agent that names none.
    pub model: Option<String>,
    /// The daemon's `--provider` specs, as AGENT_PROVIDER takes them.
    pub provider: Option<String>,
    /// Whether a new agent gets web search where its provider offers it,
    /// and `web_fetch`, as Codex's `web_search` key says: `"live"`, the
    /// default, or `"disabled"`.
    pub web_search: WebSearch,
    /// `web_search_off`: `PROVIDER/MODEL` patterns, `*` and `?` wildcards,
    /// of models a new agent gets no search on though their provider
    /// offers it, for a model the provider's hosted search refuses (Grok
    /// on Bedrock Mantle). It still fetches pages.
    pub web_search_off: Vec<String>,
    /// `trailer`: what the line after each message's words names for a
    /// new agent's model, `sender` and `time`, as the bot setting of that
    /// name; unset leaves each client's own (the CLI the daemon's, the
    /// sender alone; Sonny both), and an empty list adds no line.
    pub trailer: Option<Vec<String>>,
    /// `attach_wait`: how long a message sent with delivery attach waits
    /// for a call to take it in before it goes as a steer, in
    /// milliseconds; unset is `ATTACH_WAIT_MS`, and 0 waits as long as it
    /// takes. See `attach_wait`.
    pub attach_wait_ms: Option<u64>,
    /// `hold`: how long a new agent's turn is held on a cause the person
    /// can fix (a sign-in, a usage limit, a provider down) before it fails
    /// with it, in milliseconds, as the bot setting `hold_ms`; unset leaves
    /// the daemon's five days, and 0 fails at once.
    pub hold_ms: Option<u64>,
    /// `[fallbacks]`: the fallback, as `provider/model` in its family, of
    /// each model whose `PROVIDER/MODEL` path a pattern matches, `*` and
    /// `?` wildcards, the most specific pattern winning: an agent on that
    /// model that names none of its own sends a request a safety
    /// classifier declined to it, that request alone. The agent CLI starts
    /// the daemon with them, which gives them to every bot, old or new.
    pub fallbacks: BTreeMap<String, String>,
    /// `[context_windows]`: the context window, in tokens, of each model
    /// whose `PROVIDER/MODEL` path a pattern matches, `*` and `?` wildcards,
    /// the most specific pattern winning, over what its provider lists.
    /// Unset, the provider's listing, else the daemon's own default. Sent
    /// with each agent as its `context_windows` setting ([`model_tables`]).
    pub context_windows: BTreeMap<String, u64>,
    /// `[speeds]`: the tiers past standard (`fast`, `ultrafast`) each model
    /// whose `PROVIDER/MODEL` path a pattern matches serves, `*` and `?`
    /// wildcards, the most specific pattern winning, over the daemon's own
    /// list; an empty list says standard only. Sent with each agent as
    /// its `speeds` setting ([`model_tables`]).
    pub speeds: BTreeMap<String, Vec<String>>,
    /// `prices`: the price sheet's file, from `/` or `~/`; unset,
    /// `~/.agent/prices.toml`. See `prices`.
    pub prices: Option<String>,
    pub reviewer: ReviewerModel,
    pub shell_environment_policy: ShellEnvironmentPolicy,
    /// The client's own table, as the file has it, when the reader was
    /// told its name ([`CLIENT_TABLE`]); agent reads none of it.
    pub client: Option<toml::Value>,
    /// `[sandbox] unreadable`: folders, from `/` or `~/`, that no sandboxed
    /// command reads, writes, links or renames, and the `read` tool
    /// refuses, besides `~/.agent/keys`, which is always one. Empty by
    /// default, so an agent may use what the person keeps in their home
    /// (session cookies, a cloud CLI's sign-in) unless they list it. The
    /// agent CLI starts the daemon with each as `--unreadable`. See
    /// `unreadable`.
    pub unreadable: Vec<String>,
    /// `[daemon]`: each limit the agent CLI starts a daemon with, by key,
    /// as the formula the file gives; see `DAEMON_LIMITS` and `formula`.
    pub daemon: BTreeMap<String, String>,
}

/// How long an attached message waits when the file says nothing: a day,
/// long enough for a quiet agent's next turn, short enough that nobody
/// sends one wondering whether it will ever be read.
pub const ATTACH_WAIT_MS: u64 = 86_400_000;
/// The longest the daemon lets an attached message wait: a year.
pub const MAX_ATTACH_WAIT_MS: u64 = 365 * ATTACH_WAIT_MS;

/// What a million tokens cost on a model, in the person's currency.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Price {
    /// Input read fresh.
    pub input: f64,
    /// Input read from the provider's prompt cache.
    pub cached: f64,
    /// Input written to the cache for five minutes.
    pub cache_write: f64,
    /// Input written to the cache for an hour.
    pub cache_write_1h: f64,
    pub output: f64,
}

/// A price sheet's entry: what a million tokens cost at standard speed,
/// and at each faster tier that has a price of its own; and, where the
/// provider prices a request whose input is past a threshold higher as a
/// whole, what they cost then.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Prices {
    pub standard: Price,
    pub fast: Option<Price>,
    pub ultrafast: Option<Price>,
    pub long: Option<Long>,
}

/// What a million tokens cost in a request whose input is past `above`
/// tokens, at standard speed and at each faster tier that has a long price
/// of its own, as the daemon files those calls under the `long` tier.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Long {
    pub above: u64,
    pub standard: Price,
    pub fast: Option<Price>,
    pub ultrafast: Option<Price>,
}

impl Prices {
    /// The price at `speed` and `tier`, as the daemon names them: the
    /// speed's own, else standard's; at the `long` tier, the speed's long
    /// price, else its own. A speed with no price of its own is priced as
    /// standard, at its tier.
    pub fn at(&self, speed: &str, tier: &str) -> Price {
        let own = |fast: Option<Price>, ultrafast: Option<Price>| match speed {
            "fast" => fast,
            "ultrafast" => ultrafast,
            _ => None,
        };
        let speed_own = own(self.fast, self.ultrafast);
        match (tier, &self.long) {
            ("long", Some(long)) => match speed_own {
                None => long.standard,
                Some(price) => own(long.fast, long.ultrafast).unwrap_or(price),
            },
            _ => speed_own.unwrap_or(self.standard),
        }
    }
}

impl Price {
    /// What a call or a sum of them cost: `input` holds the `cached` reads
    /// and the cache writes, `written` of them, `written_1h` of those for
    /// an hour, each at its own rate.
    pub fn cost(&self, input: u64, cached: u64, written: u64, written_1h: u64, output: u64) -> f64 {
        let hour = written_1h.min(written);
        let fresh = input.saturating_sub(cached).saturating_sub(written);
        (fresh as f64 * self.input
            + cached as f64 * self.cached
            + (written - hour) as f64 * self.cache_write
            + hour as f64 * self.cache_write_1h
            + output as f64 * self.output)
            / 1e6
    }
}

impl Config {
    /// The `wait_ms` a client sends with delivery attach: none when
    /// `attach_wait` is 0, which waits as long as it takes.
    pub fn attach_wait(&self) -> Option<u64> {
        Some(self.attach_wait_ms.unwrap_or(ATTACH_WAIT_MS)).filter(|&ms| ms > 0)
    }
}

/// A duration in milliseconds: digits and a unit (`ms`, `s`, `m`, `h` or
/// `d`), or a bare `0`. Any other bare number is none, so nothing guesses
/// its unit.
pub fn duration_ms(value: &str) -> Option<u64> {
    if value == "0" {
        return Some(0);
    }
    let unit = value.find(|c: char| !c.is_ascii_digit())?;
    let scale = match &value[unit..] {
        "ms" => 1,
        "s" => 1000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return None,
    };
    value[..unit].parse::<u64>().ok()?.checked_mul(scale)
}

/// The `[daemon]` keys, the `agent serve` flag each sets, and the formula
/// the agent CLI starts a daemon with when the file gives none: none is
/// the daemon's own default. A count rounds down; `load` keeps its
/// fraction.
pub const DAEMON_LIMITS: [(&str, &str, Option<&str>); 11] = [
    ("processes", "--max-processes", None),
    ("lasting", "--max-lasting", None),
    ("active", "--max-active", None),
    ("connecting", "--max-connecting", None),
    ("pending", "--max-pending", None),
    ("pending_bytes", "--max-pending-bytes", None),
    ("input_bytes", "--max-input-bytes", None),
    ("readers", "--max-readers", None),
    // As make -l: a busy machine's new commands wait while one runs.
    ("load", "--max-load", Some("cpus * 2")),
    // As Codex's agents.max_depth: an agent's helpers may start their own,
    // which start none.
    ("depth", "--max-depth", Some("2")),
    // As Pi Durable's restartLimit, the daemon's own default.
    ("restarts", "--restarts", None),
];

/// The machine a formula is worked out for: its logical CPUs and its
/// physical memory in bytes.
pub fn machine() -> (f64, f64) {
    let cpus = std::thread::available_parallelism().map_or(4, |n| n.get());
    // SAFETY: sysconf reads system constants.
    let (pages, size) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    let memory = (pages.max(0) as f64) * (size.max(0) as f64);
    (cpus as f64, memory)
}

/// The `[daemon]` keys that are durations, as the `agent serve` flag each
/// sets takes them, with the least and most it takes in milliseconds: none
/// given is the daemon's own default.
pub const DAEMON_DURATIONS: [(&str, &str, u64, u64); 1] =
    [("stall_timeout", "--stall-timeout", 1000, 86_400_000)];

/// The `[daemon]` keys that name one of a few words, as the `agent serve`
/// flag each sets takes them: none given is the daemon's own default.
pub const DAEMON_CHOICES: [(&str, &str, &[&str]); 1] =
    [("durability", "--durability", &["full", "normal"])];

/// A `[daemon]` value worked out: a number, or `cpus` and `memory` (bytes)
/// with numbers, `KiB` `MiB` `GiB`, `+ - * /`, parentheses, and
/// `min(a, b)` and `max(a, b)`, as `"cpus * 64"` or `"max(memory / 16,
/// 64 MiB)"`. `key` names it in the error. The result is 0 or more.
pub fn formula(key: &str, text: &str, cpus: f64, memory: f64) -> Result<f64, String> {
    struct Parser<'a> {
        text: &'a [u8],
        at: usize,
        cpus: f64,
        memory: f64,
    }
    impl Parser<'_> {
        fn space(&mut self) {
            while self.text.get(self.at).is_some_and(u8::is_ascii_whitespace) {
                self.at += 1;
            }
        }
        fn eat(&mut self, byte: u8) -> bool {
            self.space();
            let found = self.text.get(self.at) == Some(&byte);
            self.at += usize::from(found);
            found
        }
        fn word(&mut self) -> &str {
            self.space();
            let start = self.at;
            while self.text.get(self.at).is_some_and(u8::is_ascii_alphabetic) {
                self.at += 1;
            }
            std::str::from_utf8(&self.text[start..self.at]).unwrap_or("")
        }
        fn sum(&mut self) -> Option<f64> {
            let mut value = self.product()?;
            loop {
                if self.eat(b'+') {
                    value += self.product()?;
                } else if self.eat(b'-') {
                    value -= self.product()?;
                } else {
                    return Some(value);
                }
            }
        }
        fn product(&mut self) -> Option<f64> {
            let mut value = self.term()?;
            loop {
                if self.eat(b'*') {
                    value *= self.term()?;
                } else if self.eat(b'/') {
                    let by = self.term()?;
                    value = (by != 0.0).then(|| value / by)?;
                } else {
                    return Some(value);
                }
            }
        }
        fn term(&mut self) -> Option<f64> {
            if self.eat(b'(') {
                let value = self.sum()?;
                return self.eat(b')').then_some(value);
            }
            self.space();
            let start = self.at;
            while self
                .text
                .get(self.at)
                .is_some_and(|b| b.is_ascii_digit() || *b == b'.')
            {
                self.at += 1;
            }
            if self.at > start {
                let number: f64 = std::str::from_utf8(&self.text[start..self.at])
                    .ok()?
                    .parse()
                    .ok()?;
                let mark = self.at;
                let scale = match self.word() {
                    "KiB" => 1024.0,
                    "MiB" => 1024.0 * 1024.0,
                    "GiB" => 1024.0 * 1024.0 * 1024.0,
                    "" => 1.0,
                    _ => {
                        self.at = mark;
                        return None;
                    }
                };
                return Some(number * scale);
            }
            match self.word() {
                "cpus" => Some(self.cpus),
                "memory" => Some(self.memory),
                pick @ ("min" | "max") => {
                    let pick = pick == "min";
                    if !self.eat(b'(') {
                        return None;
                    }
                    let a = self.sum()?;
                    if !self.eat(b',') {
                        return None;
                    }
                    let b = self.sum()?;
                    self.eat(b')')
                        .then(|| if pick { a.min(b) } else { a.max(b) })
                }
                _ => None,
            }
        }
    }
    let mut parser = Parser {
        text: text.as_bytes(),
        at: 0,
        cpus,
        memory,
    };
    let value = parser.sum();
    parser.space();
    match value {
        Some(value) if parser.at == text.len() && value.is_finite() && value >= 0.0 => Ok(value),
        _ => Err(format!(
            "daemon.{key} is a number or a formula of cpus and memory, as \"cpus * 64\", 0 or more, not {text:?}"
        )),
    }
}

/// Each `[daemon]` limit as the `agent serve` flag and value it starts a
/// daemon with, worked out for this machine, the defaults included.
/// `[speeds]` and `[context_windows]` as the bot settings that carry
/// them, `speeds` and `context_windows`, and the price sheet's long-context
/// thresholds ([`long_context`]) as `long_context`, each `null` when the
/// file sets none: a client gives them to each agent it makes and sends
/// them again as they change, and each turn reads them as it starts, so an
/// edit needs no daemon restart. With no sheet read (`prices` none, as one
/// that does not parse), `long_context` is left out, so an agent keeps
/// the thresholds it has.
pub fn model_tables(
    config: &Config,
    prices: Option<&[(String, Prices)]>,
) -> Vec<(&'static str, serde_json::Value)> {
    let table = |set: serde_json::Value, empty: bool| match empty {
        true => serde_json::Value::Null,
        false => set,
    };
    let mut tables = vec![
        (
            "speeds",
            table(
                // Each list as the daemon keeps it, fastest last.
                (config.speeds.iter())
                    .map(|(pattern, tiers)| {
                        let tiers = ["fast", "ultrafast"]
                            .into_iter()
                            .filter(|tier| tiers.iter().any(|given| given == tier));
                        (
                            pattern.clone(),
                            serde_json::json!(tiers.collect::<Vec<_>>()),
                        )
                    })
                    .collect(),
                config.speeds.is_empty(),
            ),
        ),
        (
            "context_windows",
            table(
                serde_json::json!(config.context_windows),
                config.context_windows.is_empty(),
            ),
        ),
    ];
    if let Some(prices) = prices {
        let thresholds = long_context(prices);
        tables.push((
            "long_context",
            table(serde_json::json!(thresholds), thresholds.is_empty()),
        ));
    }
    tables
}

/// The `configure` settings that bring a bot whose settings are `had`, as
/// `inspect` gives them, to `config`'s [`model_tables`]; empty when it has
/// them.
pub fn model_tables_changed(
    config: &Config,
    prices: Option<&[(String, Prices)]>,
    had: &serde_json::Value,
) -> serde_json::Map<String, serde_json::Value> {
    // `inspect` gives an unset table as `{}`.
    let had = |key: &str| match had.get(key) {
        Some(serde_json::Value::Object(set)) if set.is_empty() => &serde_json::Value::Null,
        Some(table) => table,
        None => &serde_json::Value::Null,
    };
    (model_tables(config, prices).into_iter())
        .filter(|(key, value)| had(key) != value)
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

pub fn daemon_flags(daemon: &BTreeMap<String, String>) -> Result<Vec<(String, String)>, String> {
    let (cpus, memory) = machine();
    let mut flags = Vec::new();
    for (key, flag, ..) in DAEMON_DURATIONS {
        if let Some(text) = daemon.get(key) {
            flags.push((flag.to_owned(), text.clone()));
        }
    }
    for (key, flag, _) in DAEMON_CHOICES {
        if let Some(text) = daemon.get(key) {
            flags.push((flag.to_owned(), text.clone()));
        }
    }
    for (key, flag, default) in DAEMON_LIMITS {
        let Some(text) = daemon.get(key).map(String::as_str).or(default) else {
            continue;
        };
        let value = formula(key, text, cpus, memory)?;
        flags.push((
            flag.to_owned(),
            match key {
                // Kept whole: a small positive limit is still a limit.
                "load" => format!("{value}"),
                _ => format!("{}", value.floor() as u64),
            },
        ));
    }
    Ok(flags)
}

/// What Codex's default excludes leave out when they apply.
pub const DEFAULT_EXCLUDES: [&str; 3] = ["*KEY*", "*SECRET*", "*TOKEN*"];

/// Codex's `[shell_environment_policy]` excludes: variables of the daemon's
/// environment that no tool shell gets, past the provider keys it always
/// withholds. A daemon takes them when it starts.
#[derive(Clone, Debug, PartialEq)]
pub struct ShellEnvironmentPolicy {
    /// False also leaves out `DEFAULT_EXCLUDES`; true, Codex's default,
    /// keeps them.
    pub ignore_default_excludes: bool,
    /// Names to leave out, with `*` and `?` wildcards, in any case.
    pub exclude: Vec<String>,
}

impl Default for ShellEnvironmentPolicy {
    fn default() -> Self {
        ShellEnvironmentPolicy {
            ignore_default_excludes: true,
            exclude: Vec::new(),
        }
    }
}

impl ShellEnvironmentPolicy {
    /// Every pattern a daemon leaves out of tool shells.
    pub fn excludes(&self) -> Vec<String> {
        let defaults = DEFAULT_EXCLUDES
            .iter()
            .filter(|_| !self.ignore_default_excludes)
            .map(|pattern| (*pattern).to_owned());
        defaults.chain(self.exclude.iter().cloned()).collect()
    }
}

/// Whether `path` matches `pattern`: `*` any run of characters and `?`
/// any one, in any ASCII case.
pub fn matches(pattern: &str, path: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().map(|c| c.to_ascii_lowercase()).collect();
    let path: Vec<char> = path.chars().map(|c| c.to_ascii_lowercase()).collect();
    let (mut p, mut n) = (0, 0);
    // The last `*` seen, and where in the path its run ends so far.
    let mut star: Option<(usize, usize)> = None;
    while n < path.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, n));
                p += 1;
            }
            Some(&c) if c == '?' || c == path[n] => {
                p += 1;
                n += 1;
            }
            _ => match star {
                Some((at, end)) => {
                    star = Some((at, end + 1));
                    p = at + 1;
                    n = end + 1;
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

/// Codex's `web_search` modes this runtime serves. Codex's `cached`, an
/// index without the live web, is not one: Anthropic's search has no such
/// mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WebSearch {
    #[default]
    Live,
    Disabled,
}

/// `[reviewer]`: the model `sonny reviewer` asks about each call in auto.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReviewerModel {
    /// `provider/model`; unset, the reviewed bot's own model.
    pub model: Option<String>,
    pub effort: Option<String>,
    /// `standard`, `fast` or `ultrafast`; unset, standard.
    pub speed: Option<String>,
    /// How long a round's evidence may take to read, and again how long
    /// judging it may take; unset, 90 s each; 0, as long as it takes.
    pub timeout_ms: Option<u64>,
}

/// The speeds a task may be given: the daemon's tiers by name.
pub const SPEEDS: [&str; 3] = ["standard", "fast", "ultrafast"];

/// The person's settings file, `config.toml` in the agent's [`home`].
pub fn path() -> Option<PathBuf> {
    home().map(|home| home.join("config.toml"))
}

/// The agent's own home: its settings, keys, models, rules, store and
/// schedules, and its clients' files, read as the person's and some run
/// outside the sandbox. `$AGENT_HOME` when set (`~/` read as `$HOME`, a
/// relative path from the current folder), else `~/.agent`; none when
/// neither can be named. A bot whose folder holds it (Sonny opened in
/// HOME) may write there only what it is given by name, as Codex keeps
/// `~/.codex`.
pub fn home() -> Option<PathBuf> {
    let home = (std::env::var_os("HOME").filter(|home| !home.is_empty())).map(PathBuf::from);
    match std::env::var_os("AGENT_HOME").filter(|given| !given.is_empty()) {
        Some(given) => named_home(&given, home.as_deref()),
        None => home.map(|home| home.join(".agent")),
    }
}

/// [`home`] for a person whose `$HOME` is `home`.
pub fn home_in(home: &Path) -> PathBuf {
    std::env::var_os("AGENT_HOME")
        .filter(|given| !given.is_empty())
        .and_then(|given| named_home(&given, Some(home)))
        .unwrap_or_else(|| home.join(".agent"))
}

/// The folder `$AGENT_HOME` names, `~` read as `home`.
fn named_home(given: &std::ffi::OsStr, home: Option<&Path>) -> Option<PathBuf> {
    match Path::new(given).strip_prefix("~") {
        Ok(rest) => home.map(|home| home.join(rest)),
        Err(_) => std::path::absolute(given).ok(),
    }
}

/// The agent's home, then the other of `~/.agent` and `~/.sonny` where it
/// is there: a person who runs agent alone and Sonny too has both, and no
/// agent of either reaches into the other's, whichever daemon runs.
pub fn homes() -> Vec<PathBuf> {
    match std::env::var_os("HOME").filter(|home| !home.is_empty()) {
        Some(person) => homes_in(Path::new(&person)),
        None => home().into_iter().collect(),
    }
}

/// [`homes`] for a person whose `$HOME` is `person`.
pub fn homes_in(person: &Path) -> Vec<PathBuf> {
    let mut homes = vec![home_in(person)];
    for other in [".agent", ".sonny"].map(|name| person.join(name)) {
        if !homes.contains(&other) && other.is_dir() {
            homes.push(other);
        }
    }
    homes
}

/// Where Sonny installs the pinned programs its tool host runs as the
/// person, outside every sandbox, `programs` in the agent's home:
/// kept from agents ([`crate::hidden`]), so no bot, even one given the
/// folder by name, replaces what runs next as the person.
pub fn programs() -> Option<PathBuf> {
    home().map(|home| home.join("programs"))
}

/// Where Sonny keeps the secrets the person gives agents, `secrets` in the
/// agent's home: kept from agents ([`crate::hidden`]), each of which reads
/// its own part of it again by its `readable` setting.
pub fn secrets() -> Option<PathBuf> {
    home().map(|home| home.join("secrets"))
}

/// Where the agent's clients keep the sockets of programs they run outside
/// the sandbox for bots, `run` in the agent's home, such as Sonny's
/// agent-desktop host and agent-browser sessions: the daemon walls it off
/// from every sandboxed command, as each does what it is asked as the
/// person.
pub fn run() -> Option<PathBuf> {
    home().map(|home| home.join("run"))
}

/// Where every daemon of the person's lists itself, so each keeps the
/// others' stores, sockets and kept folders from its sandboxes as it keeps
/// its own: a sandboxed command reaches no daemon but through its own
/// bot's socket, writes no daemon's store and reads no daemon's keys. One
/// place per person, outside any daemon's home, so daemons with different
/// homes share it: `~/.local/state/agent/daemons` on Linux and
/// `~/Library/Application Support/agent/daemons` on macOS.
pub fn daemons() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    Some(match cfg!(target_os = "macos") {
        true => home.join("Library/Application Support/agent/daemons"),
        false => home.join(".local/state/agent/daemons"),
    })
}

/// The person's command rules, `rules` in the agent's home: each `*.rules`
/// file in it holds Codex's `prefix_rule` calls, which every agent's
/// commands follow.
pub fn rules() -> Option<PathBuf> {
    home().map(|home| home.join("rules"))
}

/// Allows every command that starts with `words`, in `folder`'s
/// `default.rules`, as Codex's "don't ask again" appends its rule: one
/// line, `prefix_rule(pattern=[...], decision="allow")`. False when the
/// file holds that rule already.
pub fn allow_rule(folder: &Path, words: &[String]) -> Result<bool, String> {
    use std::io::Write;
    if words.is_empty() || words.iter().any(|word| word.is_empty()) {
        return Err("a rule needs words".into());
    }
    let pattern = serde_json::to_string(words).map_err(|e| e.to_string())?;
    let rule = format!("prefix_rule(pattern={pattern}, decision=\"allow\")");
    let path = folder.join("default.rules");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    if text.lines().any(|line| line.trim() == rule) {
        return Ok(false);
    }
    std::fs::create_dir_all(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    // One write, so a line another writer appends lands whole beside it.
    let line = match text.is_empty() || text.ends_with('\n') {
        true => format!("{rule}\n"),
        false => format!("\n{rule}\n"),
    };
    file.write_all(line.as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(true)
}

/// The variable that names the client's own table in the file: the one
/// top-level table agent leaves alone, for the client that started it to
/// read and check, as Sonny sets `sonny`. Every other table and key is
/// still agent's, and one it does not know is refused.
pub const CLIENT_TABLE: &str = "AGENT_CLIENT_TABLE";

/// The person's settings: the defaults with no HOME or no file.
pub fn load() -> Result<Config, String> {
    path().map_or(Ok(Config::default()), |path| read(&path))
}

/// The settings in the file at `path`, leaving alone the table
/// [`CLIENT_TABLE`] names.
pub fn read(path: &Path) -> Result<Config, String> {
    let client = std::env::var(CLIENT_TABLE).ok();
    read_as(path, client.as_deref().filter(|name| !name.is_empty()))
}

/// The settings in the file at `path`, leaving alone the top-level table
/// `client`, which [`Config::client`] holds as written.
pub fn read_as(path: &Path, client: Option<&str>) -> Result<Config, String> {
    let invalid = |reason: &str| format!("config_invalid: {}: {reason}", path.display());
    let file = match std::fs::File::open(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Config::default());
        }
        Err(error) => return Err(format!("config_unreadable: {}: {error}", path.display())),
        Ok(file) => file,
    };
    if !file
        .metadata()
        .map_err(|e| invalid(&e.to_string()))?
        .is_file()
    {
        return Err(invalid("not a regular file"));
    }
    let mut text = String::new();
    file.take(LIMIT + 1)
        .read_to_string(&mut text)
        .map_err(|e| format!("config_unreadable: {}: {e}", path.display()))?;
    if text.len() as u64 > LIMIT {
        return Err(invalid("larger than 64 KiB"));
    }
    parse(&text, client).map_err(|reason| invalid(&reason))
}

/// The settings `text` gives, leaving alone the top-level table `client`,
/// which [`Config::client`] holds as written.
pub fn parse(text: &str, client: Option<&str>) -> Result<Config, String> {
    let mut table: toml::Table = text
        .parse()
        .map_err(|e: toml::de::Error| e.message().to_owned())?;
    let mut config = Config {
        client: client.and_then(|name| table.remove(name)),
        ..Config::default()
    };
    for (name, value) in &table {
        if name == "web_search" {
            config.web_search = match string(name, value)?.as_str() {
                "live" => WebSearch::Live,
                "disabled" => WebSearch::Disabled,
                other => return Err(format!("web_search is live or disabled, not {other}")),
            };
            continue;
        }
        if name == "web_search_off" {
            let patterns = value
                .as_array()
                .ok_or("web_search_off is a list of PROVIDER/MODEL patterns")?;
            for pattern in patterns {
                let pattern = pattern
                    .as_str()
                    .filter(|p| p.contains('/') && !p.contains(char::is_whitespace))
                    .ok_or_else(|| {
                        format!("web_search_off holds PROVIDER/MODEL patterns, * and ? wildcards, as \"bedrock-openai/xai.*\", not {pattern}")
                    })?;
                config.web_search_off.push(pattern.to_owned());
            }
            continue;
        }
        if name == "trailer" {
            let parts = value
                .as_array()
                .ok_or("trailer is a list of sender and time")?;
            let mut trailer = Vec::new();
            for part in parts {
                match part.as_str() {
                    Some(part @ ("sender" | "time")) => trailer.push(part.to_owned()),
                    Some(other) => {
                        return Err(format!("trailer lists sender and time, not {other}"));
                    }
                    None => return Err("trailer is a list of sender and time".into()),
                }
            }
            config.trailer = Some(trailer);
            continue;
        }
        if name == "hold" {
            let text = string(name, value)?;
            let ms = duration_ms(&text)
                .filter(|&ms| ms <= MAX_ATTACH_WAIT_MS)
                .ok_or_else(|| {
                    format!("hold is a duration such as 1h or 5d, up to 365d, or \"0\", not {text}")
                })?;
            config.hold_ms = Some(ms);
            continue;
        }
        if name == "attach_wait" {
            let text = string(name, value)?;
            let ms = duration_ms(&text)
                .filter(|&ms| ms <= MAX_ATTACH_WAIT_MS)
                .ok_or_else(|| {
                    format!("attach_wait is a duration such as 1h or 1d, up to 365d, or \"0\", not {text}")
                })?;
            config.attach_wait_ms = Some(ms);
            continue;
        }
        if name == "context_windows" {
            let models = value.as_table().ok_or("context_windows must be a table")?;
            for (pattern, tokens) in models {
                let tokens = tokens
                    .as_integer()
                    .filter(|tokens| *tokens >= MIN_WINDOW as i64)
                    .ok_or_else(|| {
                        format!(
                            "context_windows.{pattern} is a number of tokens, at least {MIN_WINDOW}"
                        )
                    })?;
                if !pattern.contains('/') || pattern.contains(char::is_whitespace) {
                    return Err(format!(
                        "context_windows keys are PROVIDER/MODEL, * and ? wildcards, as \"bedrock/*\", not {pattern:?}"
                    ));
                }
                config
                    .context_windows
                    .insert(pattern.clone(), tokens as u64);
            }
            continue;
        }
        if name == "speeds" {
            let models = value.as_table().ok_or("speeds must be a table")?;
            for (pattern, tiers) in models {
                let shape = || {
                    format!(
                        "speeds.{pattern} is a list of \"fast\" and \"ultrafast\", or [] for standard only"
                    )
                };
                let tiers = (tiers.as_array().ok_or_else(shape)?.iter())
                    .map(|tier| {
                        tier.as_str()
                            .filter(|tier| ["fast", "ultrafast"].contains(tier))
                            .map(str::to_owned)
                            .ok_or_else(shape)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                if !pattern.contains('/') || pattern.contains(char::is_whitespace) {
                    return Err(format!(
                        "speeds keys are PROVIDER/MODEL, * and ? wildcards, as \"bedrock/*\", not {pattern:?}"
                    ));
                }
                config.speeds.insert(pattern.clone(), tiers);
            }
            continue;
        }
        if name == "prices" {
            let file = string(name, value)?;
            if !(file.starts_with('/') || file.starts_with("~/")) {
                return Err(format!("prices is a file from / or ~/, not {file:?}"));
            }
            config.prices = Some(file);
            continue;
        }
        if name == "fallbacks" {
            let models = value.as_table().ok_or("fallbacks must be a table")?;
            for (pattern, fallback) in models {
                let fallback = string(&format!("fallbacks.{pattern}"), fallback)?;
                if !pattern.contains('/') || pattern.contains(char::is_whitespace) {
                    return Err(format!(
                        "fallbacks keys are PROVIDER/MODEL, * and ? wildcards, as \"anthropic/claude-opus-5*\", not {pattern:?}"
                    ));
                }
                let named = fallback
                    .split_once('/')
                    .is_some_and(|(provider, model)| !provider.is_empty() && !model.is_empty());
                if !named || fallback.contains(['*', '?', '=']) {
                    return Err(format!(
                        "fallbacks.{pattern} is one PROVIDER/MODEL, as \"anthropic/claude-opus-4-8\", not {fallback:?}"
                    ));
                }
                config.fallbacks.insert(pattern.clone(), fallback);
            }
            continue;
        }
        if let Some(top) = match name.as_str() {
            "model" => Some(&mut config.model),
            "provider" => Some(&mut config.provider),
            _ => None,
        } {
            *top = Some(string(name, value)?);
            continue;
        }
        let section = value
            .as_table()
            .ok_or_else(|| format!("unknown key {name}"))?;
        if name == "daemon" {
            for (key, value) in section {
                if let Some((_, _, least, most)) =
                    DAEMON_DURATIONS.iter().find(|(known, ..)| known == key)
                {
                    let refuse = || {
                        format!(
                            "daemon.{key} is a duration in whole seconds from {}s to {}s, as \"10m\"",
                            least / 1000,
                            most / 1000
                        )
                    };
                    let text = value.as_str().ok_or_else(refuse)?;
                    match duration_ms(text) {
                        Some(ms) if ms % 1000 == 0 && (*least..=*most).contains(&ms) => {}
                        _ => return Err(refuse()),
                    }
                    config.daemon.insert(key.clone(), text.to_owned());
                    continue;
                }
                if let Some((_, _, words)) = DAEMON_CHOICES.iter().find(|(known, ..)| known == key)
                {
                    match value.as_str() {
                        Some(word) if words.contains(&word) => {
                            config.daemon.insert(key.clone(), word.to_owned());
                        }
                        _ => {
                            return Err(format!(
                                "daemon.{key} is one of \"{}\"",
                                words.join("\", \"")
                            ));
                        }
                    }
                    continue;
                }
                if !DAEMON_LIMITS.iter().any(|(known, ..)| known == key) {
                    return Err(format!("unknown key daemon.{key}"));
                }
                let text = match value {
                    toml::Value::Integer(n) if *n >= 0 => n.to_string(),
                    toml::Value::Float(n) if *n >= 0.0 && n.is_finite() => n.to_string(),
                    toml::Value::String(text) => text.clone(),
                    _ => {
                        return Err(format!(
                            "daemon.{key} must be a number 0 or more, or a formula as \"cpus * 64\""
                        ));
                    }
                };
                // Worked out here for this machine, as the agent CLI will
                // start the daemon, so a mistake is refused by name now.
                let (cpus, memory) = machine();
                formula(key, &text, cpus, memory)?;
                config.daemon.insert(key.clone(), text);
            }
            continue;
        }
        if name == "sandbox" {
            for (key, value) in section {
                if key != "unreadable" {
                    return Err(format!("unknown key sandbox.{key}"));
                }
                let invalid =
                    || "sandbox.unreadable is a list of folders from / or ~/, as [\"~/.aws\"]";
                let folders = value.as_array().ok_or_else(invalid)?;
                for folder in folders {
                    let folder = folder.as_str().ok_or_else(invalid)?;
                    let rooted = folder.starts_with('/')
                        || folder
                            .strip_prefix("~/")
                            .is_some_and(|rest| !rest.is_empty());
                    if !rooted {
                        return Err(format!(
                            "sandbox.unreadable holds folders from / or ~/, not {folder:?}"
                        ));
                    }
                    if !config.unreadable.iter().any(|known| known == folder) {
                        config.unreadable.push(folder.to_owned());
                    }
                }
            }
            continue;
        }
        let keys: &[&str] = match name.as_str() {
            "reviewer" => &["model", "effort", "speed", "timeout_ms"],
            "shell_environment_policy" => &["ignore_default_excludes", "exclude"],
            _ => return Err(format!("unknown table [{name}]")),
        };
        for (key, value) in section {
            if (name.as_str(), key.as_str()) == ("reviewer", "timeout_ms") {
                config.reviewer.timeout_ms = Some(
                    (value.as_integer())
                        .and_then(|n| u64::try_from(n).ok())
                        .ok_or("reviewer.timeout_ms must be a whole number, 0 or more")?,
                );
                continue;
            }
            if !keys.contains(&key.as_str()) {
                return Err(format!("unknown key {name}.{key}"));
            }
            if name == "shell_environment_policy" {
                let policy = &mut config.shell_environment_policy;
                if key == "ignore_default_excludes" {
                    policy.ignore_default_excludes = value
                        .as_bool()
                        .ok_or_else(|| format!("{name}.{key} must be true or false"))?;
                    continue;
                }
                let invalid = || format!("{name}.{key} must be a list of names");
                let patterns = value.as_array().ok_or_else(invalid)?;
                policy.exclude = patterns
                    .iter()
                    .map(|pattern| match pattern.as_str() {
                        Some(pattern) if !pattern.trim().is_empty() => Ok(pattern.to_owned()),
                        _ => Err(invalid()),
                    })
                    .collect::<Result<_, _>>()?;
                continue;
            }
            let value = string(&format!("{name}.{key}"), value)?;
            if key == "speed" {
                if !SPEEDS.contains(&value.as_str()) {
                    return Err(format!(
                        "{name}.{key} is standard, fast or ultrafast, not {value}"
                    ));
                }
                config.reviewer.speed = Some(value);
                continue;
            }
            // The daemon checks models and levels when the agents are made.
            *match key.as_str() {
                "model" => &mut config.reviewer.model,
                _ => &mut config.reviewer.effort,
            } = Some(value);
        }
    }
    Ok(config)
}

/// The largest price sheet the reader takes.
pub const SHEET_LIMIT: u64 = 1024 * 1024;

/// The folders `[sandbox] unreadable` lists, each from `/` or with `~/` read
/// as `$HOME`: none that names `~/` when `HOME` is unset, as `prices` does.
pub fn unreadable(config: &Config) -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    (config.unreadable.iter())
        .filter_map(|folder| match folder.strip_prefix("~/") {
            Some(rest) => home.as_ref().map(|home| home.join(rest)),
            None => Some(PathBuf::from(folder)),
        })
        .collect()
}

/// Where the person's price sheet is: the file config's `prices` names,
/// else `~/.agent/prices.toml`; none when neither can be named.
pub fn prices_path(config: &Config) -> Option<PathBuf> {
    match &config.prices {
        Some(file) => match file.strip_prefix("~/") {
            Some(rest) => std::env::var_os("HOME").map(|home| PathBuf::from(home).join(rest)),
            None => Some(PathBuf::from(file)),
        },
        None => home().map(|home| home.join("prices.toml")),
    }
}

/// The person's price sheet: the file config's `prices` names, else
/// `~/.agent/prices.toml`; none when there is no such file. Each key is a
/// `PROVIDER/MODEL` pattern, `*` and `?` wildcards, and each value what a
/// million tokens cost on the models it matches:
///
/// ```toml
/// "anthropic/claude-opus-5*" = { input = 5, cached = 0.5, cache_write = 6.25, cache_write_1h = 10, output = 25, fast = { input = 10, output = 50 } }
/// "openai/gpt-6.1-sol" = { input = 2, cached = 0.2, output = 10, long = { above = 272000, input = 4, cached = 0.4, output = 15 }, ultrafast = { input = 12, cached = 1.2, output = 60, long = { input = 24, cached = 2.4, output = 90 } } }
/// ```
///
/// `input` and `output` are required; `cached` and `cache_write` are
/// `input`'s when unset, and `cache_write_1h` is `cache_write`'s. `fast`
/// and `ultrafast` price the tokens a faster tier served, each the same
/// shape; a tier with none is priced at standard. `long` prices a request
/// whose input, cache reads and writes included, is past `above` tokens,
/// as a whole, the same shape with `above`: GPT-5.4 and later past
/// 272,000, Claude Haiku 5.5 past 100,000. A faster tier's own `long` takes
/// the model's `above`; a faster tier with none prices such a request at
/// its own rates. The patterns come most specific first, as `price` looks
/// them up. Nothing is priced unless the person says.
pub fn prices(config: &Config) -> Result<Vec<(String, Prices)>, String> {
    let Some(file) = prices_path(config) else {
        return Ok(Vec::new());
    };
    let text = match std::fs::File::open(&file) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("prices_unreadable: {}: {error}", file.display())),
        Ok(opened) => {
            let mut text = String::new();
            (opened.take(SHEET_LIMIT + 1).read_to_string(&mut text))
                .map_err(|e| format!("prices_unreadable: {}: {e}", file.display()))?;
            if text.len() as u64 > SHEET_LIMIT {
                return Err(format!(
                    "prices_invalid: {}: larger than 1 MiB",
                    file.display()
                ));
            }
            text
        }
    };
    sheet(&text).map_err(|reason| format!("prices_invalid: {}: {reason}", file.display()))
}

/// A price sheet's text, its patterns most specific first.
fn sheet(text: &str) -> Result<Vec<(String, Prices)>, String> {
    let table: toml::Table = text
        .parse()
        .map_err(|e: toml::de::Error| e.message().to_owned())?;
    let mut prices = Vec::new();
    for (pattern, price) in &table {
        if !pattern.contains('/') || pattern.contains(char::is_whitespace) {
            return Err(format!(
                "keys are PROVIDER/MODEL, * and ? wildcards, as \"anthropic/claude-opus-5*\", not {pattern:?}"
            ));
        }
        prices.push((pattern.clone(), prices_of(pattern, price)?));
    }
    Ok(ranked(prices))
}

/// `set` by `PROVIDER/MODEL` pattern, most specific first, as the daemon
/// ranks `[context_windows]` and `[speeds]`: literal paths first, then
/// the patterns with the most literal characters, then by name.
pub fn ranked<T>(mut set: Vec<(String, T)>) -> Vec<(String, T)> {
    let wild = |c: char| matches!(c, '*' | '?');
    let rank = |pattern: &str| {
        let literal = pattern.chars().filter(|c| !wild(*c)).count();
        (pattern.chars().any(wild), std::cmp::Reverse(literal))
    };
    set.sort_by(|(a, _), (b, _)| rank(a).cmp(&rank(b)).then_with(|| a.cmp(b)));
    set
}

/// The price for `path`, `PROVIDER/MODEL`, at `speed` and `tier`, in
/// `prices` as `prices` reads them: the first, most specific, pattern that
/// matches it.
pub fn price(prices: &[(String, Prices)], path: &str, speed: &str, tier: &str) -> Option<Price> {
    (prices.iter())
        .find(|(pattern, _)| matches(pattern, path))
        .map(|(_, prices)| prices.at(speed, tier))
}

/// Each pattern's `long.above`, as the bot setting `long_context` takes
/// them: the daemon files a call past its model's under the `long` tier.
pub fn long_context(prices: &[(String, Prices)]) -> BTreeMap<String, u64> {
    (prices.iter())
        .filter_map(|(pattern, prices)| Some((pattern.clone(), prices.long?.above)))
        .collect()
}

/// A price sheet's entry: its standard price, with any of `fast` and
/// `ultrafast`, each a price of the same shape, and `long` with its
/// `above`, each faster tier with a `long` of its own.
fn prices_of(pattern: &str, value: &toml::Value) -> Result<Prices, String> {
    let mut fields = value.as_table().cloned().unwrap_or_default();
    let long = (fields.remove("long"))
        .map(|long| long_of(&format!("{pattern}.long"), &long))
        .transpose()?;
    let mut tier = |name: &str| -> Result<(Option<Price>, Option<Price>), String> {
        let Some(price) = fields.remove(name) else {
            return Ok((None, None));
        };
        let key = format!("{pattern}.{name}");
        let mut price = price;
        let own_long = match price.as_table_mut().and_then(|table| table.remove("long")) {
            None => None,
            Some(_) if long.is_none() => {
                return Err(format!(
                    "{key:?}.long needs {pattern:?}.long, which says above how many input tokens"
                ));
            }
            Some(own) => match own.as_table().is_some_and(|own| own.contains_key("above")) {
                true => {
                    return Err(format!(
                        "{key:?}.long takes {pattern:?}.long's above: give above there alone"
                    ));
                }
                false => Some(price_of(&format!("{key}.long"), &own)?),
            },
        };
        Ok((Some(price_of(&key, &price)?), own_long))
    };
    let ((fast, fast_long), (ultrafast, ultrafast_long)) = (tier("fast")?, tier("ultrafast")?);
    let standard = match value.is_table() {
        true => price_of(pattern, &toml::Value::Table(fields))?,
        false => price_of(pattern, value)?,
    };
    Ok(Prices {
        standard,
        fast,
        ultrafast,
        long: long.map(|(above, standard)| Long {
            above,
            standard,
            fast: fast_long,
            ultrafast: ultrafast_long,
        }),
    })
}

/// A `long` price: `above`, a whole number of input tokens of 1 or more,
/// and a price.
fn long_of(key: &str, value: &toml::Value) -> Result<(u64, Price), String> {
    let mut fields = value.as_table().cloned().unwrap_or_default();
    let above = match fields.remove("above") {
        Some(toml::Value::Integer(n)) if n >= 1 => n as u64,
        _ => {
            return Err(format!(
                "{key:?} is {{ above = 272000, input = 4, output = 15 }}: above is the input tokens past which a request is priced so, a whole number of 1 or more"
            ));
        }
    };
    Ok((above, price_of(key, &toml::Value::Table(fields))?))
}

/// A price: input and output, and any of cached, cache_write and
/// cache_write_1h, each a number of 0 or more; an unset one is the rate it
/// would fall back to without a cache.
fn price_of(pattern: &str, value: &toml::Value) -> Result<Price, String> {
    let shape = || {
        format!(
            "{pattern:?} is {{ input = 5, output = 25 }} with any of cached, cache_write and cache_write_1h, each per million tokens, and fast, ultrafast or long priced the same way"
        )
    };
    let fields = value.as_table().ok_or_else(shape)?;
    let mut rates: [Option<f64>; 5] = [None; 5];
    for (key, rate) in fields {
        let at = ["input", "cached", "cache_write", "cache_write_1h", "output"]
            .iter()
            .position(|known| known == key)
            .ok_or_else(|| format!("{pattern:?} has no key {key}: {}", shape()))?;
        let rate = match rate {
            toml::Value::Integer(n) => *n as f64,
            toml::Value::Float(n) => *n,
            _ => f64::NAN,
        };
        if !(rate.is_finite() && rate >= 0.0) {
            return Err(format!("{pattern:?}.{key} is a number of 0 or more"));
        }
        rates[at] = Some(rate);
    }
    let [
        Some(input),
        cached,
        cache_write,
        cache_write_1h,
        Some(output),
    ] = rates
    else {
        return Err(shape());
    };
    let cache_write = cache_write.unwrap_or(input);
    Ok(Price {
        input,
        cached: cached.unwrap_or(input),
        cache_write,
        cache_write_1h: cache_write_1h.unwrap_or(cache_write),
        output,
    })
}

/// The string `value` holds, named `key` in the error; never empty.
pub fn string(key: &str, value: &toml::Value) -> Result<String, String> {
    match value.as_str() {
        Some("") => Err(format!("{key} must not be empty")),
        Some(value) => Ok(value.to_owned()),
        None => Err(format!("{key} must be a string")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agent_s_home_is_dot_agent_unless_agent_home_names_one() {
        // Unset, as this binary's tests run: `.agent` in the home.
        let person = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert_eq!(home(), Some(person.join(".agent")));
        assert_eq!(home_in(Path::new("/h")), Path::new("/h/.agent"));
        assert_eq!(path(), Some(person.join(".agent/config.toml")));
        assert_eq!(secrets(), Some(person.join(".agent/secrets")));
        // Named: `~` read as the home, a relative path from here.
        let named = |given: &str| named_home(std::ffi::OsStr::new(given), Some(Path::new("/h")));
        assert_eq!(named("~/apps/.sonny"), Some("/h/apps/.sonny".into()));
        assert_eq!(named("~"), Some("/h".into()));
        assert_eq!(named("/opt/agent"), Some("/opt/agent".into()));
        let here = std::env::current_dir().unwrap();
        assert_eq!(named(".sonny"), Some(here.join(".sonny")));
        assert_eq!(named_home(std::ffi::OsStr::new("~/x"), None), None);
    }

    /// The file as the agent CLI reads it with no client's table named.
    fn parse(text: &str) -> Result<Config, String> {
        super::parse(text, None)
    }

    #[test]
    fn the_client_s_table_is_left_to_it_and_the_rest_still_checked() {
        let text =
            "model = \"a/b\"\n[sonny]\nchime = \"loud\"\n[sonny.projects.calc]\ncolor = \"blue\"\n";
        assert_eq!(parse(text).unwrap_err(), "unknown table [sonny]");
        let config = super::parse(text, Some("sonny")).unwrap();
        assert_eq!(config.model.as_deref(), Some("a/b"));
        let client = config.client.unwrap();
        assert_eq!(client["chime"].as_str(), Some("loud"));
        assert_eq!(client["projects"]["calc"]["color"].as_str(), Some("blue"));
        // That table alone: a mistake anywhere else is still refused.
        let typo = format!("{text}[sandbx]\nunreadable = []\n");
        let error = super::parse(&typo, Some("sonny")).unwrap_err();
        assert_eq!(error, "unknown table [sandbx]");
        let error = super::parse("[sonny]\n[reviewer]\neffort = 3\n", Some("sonny"));
        assert_eq!(error.unwrap_err(), "reviewer.effort must be a string");
    }

    #[test]
    fn unreadable_folders_are_none_unless_listed_and_named_from_root_or_home() {
        assert!(parse("").unwrap().unreadable.is_empty());
        let config =
            parse("[sandbox]\nunreadable = [\"~/.aws\", \"/srv/keys\", \"~/.aws\"]\n").unwrap();
        assert_eq!(config.unreadable, ["~/.aws", "/srv/keys"]);
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap();
        assert_eq!(
            unreadable(&config),
            [home.join(".aws"), PathBuf::from("/srv/keys")]
        );
        for wrong in [
            "unreadable = \".aws\"",
            "unreadable = [\".aws\"]",
            "unreadable = [\"~\"]",
            "unreadable = [\"~/\"]",
            "unreadable = [1]",
            "hidden = [\"/srv\"]",
        ] {
            assert!(parse(&format!("[sandbox]\n{wrong}\n")).is_err(), "{wrong}");
        }
    }

    #[test]
    fn daemon_limits_are_numbers_or_formulas_of_the_machine() {
        let gib = 1024.0 * 1024.0 * 1024.0;
        let at = |text| formula("x", text, 8.0, 16.0 * gib);
        assert_eq!(at("64"), Ok(64.0));
        assert_eq!(at("cpus * 64"), Ok(512.0));
        assert_eq!(at("cpus*2 + 1"), Ok(17.0));
        assert_eq!(at("(cpus + 2) * 2"), Ok(20.0));
        assert_eq!(at("memory / 16"), Ok(gib));
        assert_eq!(at("max(memory / 1024, 64 MiB)"), Ok(64.0 * 1024.0 * 1024.0));
        assert_eq!(at("min(cpus, 4)"), Ok(4.0));
        assert_eq!(at("1.5"), Ok(1.5));
        for bad in [
            "",
            "cpus *",
            "cores * 2",
            "1 / 0",
            "4 - cpus",
            "64 MB",
            "(cpus",
            "cpus 2",
        ] {
            assert!(at(bad).unwrap_err().contains("daemon.x"), "{bad}");
        }
        let config = parse("[daemon]\nprocesses = \"cpus * 8\"\nload = 0\nreaders = 3\n").unwrap();
        assert_eq!(config.daemon["processes"], "cpus * 8");
        assert_eq!(config.daemon["load"], "0");
        let flags = daemon_flags(&config.daemon).unwrap();
        let cpus = machine().0 as u64;
        assert!(flags.contains(&("--max-processes".into(), (cpus * 8).to_string())));
        assert!(flags.contains(&("--max-readers".into(), "3".into())));
        assert!(flags.contains(&("--max-load".into(), "0".into())));
        // A small positive limit stays one, not 0 for none.
        let small = parse("[daemon]\nload = 0.001\n").unwrap();
        let flags = daemon_flags(&small.daemon).unwrap();
        assert!(flags.contains(&("--max-load".into(), "0.001".into())));
        // With none given, only the defaults are passed: the gate's, and
        // the depth's.
        let flags = daemon_flags(&BTreeMap::new()).unwrap();
        assert_eq!(
            flags,
            [
                ("--max-load".to_owned(), (cpus * 2).to_string()),
                ("--max-depth".to_owned(), "2".to_owned())
            ]
        );
        // Durability is a word, passed as given.
        let normal = parse("[daemon]\ndurability = \"normal\"\n").unwrap();
        let flags = daemon_flags(&normal.daemon).unwrap();
        assert!(flags.contains(&("--durability".into(), "normal".into())));
        assert_eq!(
            parse("[daemon]\ndurability = \"off\"\n").unwrap_err(),
            "daemon.durability is one of \"full\", \"normal\""
        );
        let deep = parse("[daemon]\ndepth = 0\n").unwrap();
        let flags = daemon_flags(&deep.daemon).unwrap();
        assert!(flags.contains(&("--max-depth".into(), "0".into())));
        assert_eq!(
            parse("[daemon]\nprocess = 4\n").unwrap_err(),
            "unknown key daemon.process"
        );
        assert!(
            parse("[daemon]\nprocesses = \"lots\"\n")
                .unwrap_err()
                .contains("daemon.processes")
        );
        assert!(
            parse("[daemon]\nprocesses = -1\n")
                .unwrap_err()
                .contains("daemon.processes")
        );
        // A duration goes to its flag as written, checked when read.
        let stall = parse("[daemon]\nstall_timeout = \"15m\"\n").unwrap();
        let flags = daemon_flags(&stall.daemon).unwrap();
        assert!(flags.contains(&("--stall-timeout".into(), "15m".into())));
        for bad in ["600", "1500ms", "0", "2d", "\"soon\""] {
            let text = match bad.starts_with('"') {
                true => bad.to_owned(),
                false if bad.chars().all(|c| c.is_ascii_digit()) => bad.to_owned(),
                false => format!("\"{bad}\""),
            };
            assert!(
                parse(&format!("[daemon]\nstall_timeout = {text}\n"))
                    .unwrap_err()
                    .contains("daemon.stall_timeout"),
                "{bad}"
            );
        }
        // A formula is checked for this machine: one below 0 here is refused
        // when the file is read, not when a daemon starts.
        let over = machine().0 as u64 + 1;
        assert!(
            parse(&format!("[daemon]\nprocesses = \"cpus - {over}\"\n"))
                .unwrap_err()
                .contains("daemon.processes")
        );
    }

    #[test]
    fn a_hold_is_the_daemon_s_unless_the_file_says_otherwise() {
        assert_eq!(Config::default().hold_ms, None);
        assert_eq!(parse("hold = \"2d\"").unwrap().hold_ms, Some(172_800_000));
        assert_eq!(parse("hold = \"0\"").unwrap().hold_ms, Some(0));
        for refused in ["\"366d\"", "\"30\"", "1"] {
            let error = parse(&format!("hold = {refused}")).unwrap_err();
            assert!(error.contains("hold"), "{refused}: {error}");
        }
    }

    #[test]
    fn an_attached_note_waits_a_day_unless_the_file_says_otherwise() {
        assert_eq!(Config::default().attach_wait(), Some(ATTACH_WAIT_MS));
        let hour = parse("attach_wait = \"1h\"").unwrap();
        assert_eq!(hour.attach_wait(), Some(3_600_000));
        let never = parse("attach_wait = \"0\"").unwrap();
        assert_eq!(never.attach_wait(), None, "0 waits as long as it takes");
        assert_eq!(
            parse("attach_wait = \"365d\"").unwrap().attach_wait(),
            Some(MAX_ATTACH_WAIT_MS)
        );
        for refused in ["\"366d\"", "\"30\"", "\"1w\"", "\"\"", "1"] {
            let error = parse(&format!("attach_wait = {refused}")).unwrap_err();
            assert!(error.contains("attach_wait"), "{refused}: {error}");
        }
    }

    #[test]
    fn the_file_sets_what_it_names_and_refuses_the_rest() {
        assert_eq!(parse("").unwrap(), Config::default());
        let config = parse("# mine\n[reviewer]\nmodel = \"openai/luna\"\n").unwrap();
        assert_eq!(config.reviewer.model.as_deref(), Some("openai/luna"));
        assert_eq!(config.reviewer.effort, None);
        assert_eq!(config.reviewer.timeout_ms, None);
        let timed = parse("[reviewer]\ntimeout_ms = 0\n").unwrap();
        assert_eq!(timed.reviewer.timeout_ms, Some(0));
        // A speed wherever an effort goes, one of the tiers.
        let fast = parse("[reviewer]\nspeed = \"fast\"\n").unwrap();
        assert_eq!(fast.reviewer.speed.as_deref(), Some("fast"));
        assert_eq!(config.reviewer.speed, None);
        let error = parse("[reviewer]\nspeed = \"warp\"").unwrap_err();
        assert!(
            error.contains("is standard, fast or ultrafast, not warp"),
            "{error}"
        );
        assert_eq!(config.web_search, WebSearch::Live);
        let off = parse("web_search = \"disabled\"").unwrap();
        assert_eq!(off.web_search, WebSearch::Disabled);
        let named = parse("web_search_off = [\"bedrock-openai/xai.*\"]").unwrap();
        assert_eq!(named.web_search_off, ["bedrock-openai/xai.*"]);
        assert!(matches(
            &named.web_search_off[0],
            "bedrock-openai/xai.grok-4.6"
        ));
        assert!(!matches(
            &named.web_search_off[0],
            "bedrock-openai/openai.gpt-6-astra"
        ));
        for bad in [
            "web_search_off = \"x/y\"",
            "web_search_off = [\"grok\"]",
            "web_search_off = [1]",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert_eq!(config.trailer, None);
        assert_eq!(
            parse("trailer = [\"sender\", \"time\"]").unwrap().trailer,
            Some(vec!["sender".to_owned(), "time".to_owned()])
        );
        assert_eq!(parse("trailer = []").unwrap().trailer, Some(Vec::new()));
        let fallbacks = parse("[fallbacks]\n\"a/big\" = \"a/other\"\n")
            .unwrap()
            .fallbacks;
        assert_eq!(fallbacks.get("a/big").map(String::as_str), Some("a/other"));
        assert!(parse("[fallbacks]\n\"a/big\" = 1\n").is_err());
        assert!(parse("fallbacks = \"a/other\"").is_err());
        // Keys are model paths with wildcards, as the daemon takes them;
        // each value is one model.
        let wild =
            parse("[fallbacks]\n\"anthropic/claude-opus-5*\" = \"anthropic/claude-opus-4-8\"\n");
        assert!(
            wild.unwrap()
                .fallbacks
                .contains_key("anthropic/claude-opus-5*")
        );
        for refused in [
            "[fallbacks]\n\"big\" = \"a/other\"\n",
            "[fallbacks]\n\"a/big\" = \"other\"\n",
            "[fallbacks]\n\"a/big\" = \"a/*\"\n",
        ] {
            assert!(parse(refused).is_err(), "{refused}");
        }
        let prices = sheet(
            "\"anthropic/*\" = { input = 3, output = 15 }\n\
             \"anthropic/claude-opus-5*\" = { input = 5, cached = 0.5, cache_write = 6.25, cache_write_1h = 10, output = 25 }\n",
        )
        .unwrap();
        let opus = price(&prices, "anthropic/claude-opus-5-5", "standard", "standard").unwrap();
        assert_eq!((opus.input, opus.cached, opus.output), (5.0, 0.5, 25.0));
        // A million fresh, a million read, a million written of which half
        // for an hour, and a million out.
        let cost = opus.cost(3_000_000, 1_000_000, 1_000_000, 500_000, 1_000_000);
        assert!(
            (cost - (5.0 + 0.5 + 3.125 + 5.0 + 25.0)).abs() < 1e-9,
            "{cost}"
        );
        let other = price(
            &prices,
            "anthropic/claude-haiku-4-5",
            "standard",
            "standard",
        )
        .unwrap();
        assert_eq!(
            (other.cached, other.cache_write, other.cache_write_1h),
            (3.0, 3.0, 3.0),
            "the cache's rates are input's when unset"
        );
        assert_eq!(price(&prices, "openai/gpt-6", "standard", "standard"), None);
        // A faster tier is priced at its own rates where the sheet gives
        // them, at standard's where it does not.
        let prices = sheet(
            "\"bedrock/*gpt-6.1-sol\" = { input = 2.2, cached = 0.11, output = 11, ultrafast = { input = 13.2, cached = 0.66, output = 66 } }\n",
        )
        .unwrap();
        let sol = "bedrock/us.openai.gpt-6.1-sol";
        let ultra = price(&prices, sol, "ultrafast", "standard").unwrap();
        assert_eq!(
            (ultra.input, ultra.cached, ultra.output),
            (13.2, 0.66, 66.0)
        );
        assert_eq!(ultra.cache_write, 13.2, "a tier's own input, as standard's");
        assert_eq!(price(&prices, sol, "fast", "standard").unwrap().input, 2.2);
        assert_eq!(
            price(&prices, sol, "standard", "standard").unwrap().output,
            11.0
        );
        // Past `long.above` input tokens a request is priced at the long
        // rates as a whole, at each speed its own: Bedrock's GPT-6.1 Sol
        // in us-east-1 (AWS price list, 2026-12-04).
        let prices = sheet(
            "\"bedrock/*gpt-6.1-sol\" = { input = 2.2, cached = 0.11, cache_write = 2.75, output = 11, \
               long = { above = 272000, input = 4.4, cached = 0.22, cache_write = 5.5, output = 16.5 }, \
               ultrafast = { input = 13.2, cached = 0.66, cache_write = 16.5, output = 66, \
                 long = { input = 26.4, cached = 1.32, cache_write = 33, output = 99 } } }\n\
             \"bedrock/*claude-haiku-5-5*\" = { input = 0.11, cached = 0.011, cache_write = 0.1375, cache_write_1h = 0.22, output = 0.55, \
               long = { above = 100000, input = 0.55, cached = 0.055, cache_write = 0.6875, cache_write_1h = 1.1, output = 2.75 } }\n\
             \"bedrock/*\" = { input = 1, output = 1 }\n",
        )
        .unwrap();
        let long = price(&prices, sol, "standard", "long").unwrap();
        assert_eq!((long.input, long.cached, long.output), (4.4, 0.22, 16.5));
        let ultra_long = price(&prices, sol, "ultrafast", "long").unwrap();
        assert_eq!((ultra_long.input, ultra_long.output), (26.4, 99.0));
        // A speed with no price of its own is standard's, at its tier.
        assert_eq!(price(&prices, sol, "fast", "long").unwrap().input, 4.4);
        assert_eq!(
            price(&prices, sol, "standard", "standard").unwrap().input,
            2.2
        );
        let haiku = "bedrock/global.anthropic.claude-haiku-5-5";
        let long = price(&prices, haiku, "standard", "long").unwrap();
        assert_eq!((long.cache_write, long.cache_write_1h), (0.6875, 1.1));
        // A model with no long price is priced flat, at either tier.
        let other = "bedrock/us.anthropic.claude-opus-5-5";
        assert_eq!(
            price(&prices, other, "standard", "long").unwrap().input,
            1.0
        );
        assert_eq!(
            long_context(&prices),
            BTreeMap::from([
                ("bedrock/*claude-haiku-5-5*".to_owned(), 100_000),
                ("bedrock/*gpt-6.1-sol".to_owned(), 272_000),
            ])
        );
        // A faster tier's own long price, with the standard long's, takes
        // its above; one with none prices a long request at its own rates.
        let prices = sheet(
            "\"a/b\" = { input = 1, output = 1, long = { above = 10, input = 2, output = 2 }, fast = { input = 3, output = 3 } }\n",
        )
        .unwrap();
        assert_eq!(price(&prices, "a/b", "fast", "long").unwrap().input, 3.0);
        for wrong in [
            "\"a/b\" = { input = 1, output = 1, long = { input = 2, output = 2 } }\n",
            "\"a/b\" = { input = 1, output = 1, long = { above = 0, input = 2, output = 2 } }\n",
            "\"a/b\" = { input = 1, output = 1, long = { above = 1.5, input = 2, output = 2 } }\n",
            "\"a/b\" = { input = 1, output = 1, long = { above = 10, input = 2 } }\n",
            "\"a/b\" = { input = 1, output = 1, fast = { input = 2, output = 2, long = { input = 3, output = 3 } } }\n",
            "\"a/b\" = { input = 1, output = 1, long = { above = 10, input = 2, output = 2 }, fast = { input = 2, output = 2, long = { above = 5, input = 3, output = 3 } } }\n",
            "\"a/b\" = { input = 1, output = 1, long = { above = 10, input = 2, output = 2, long = { input = 3, output = 3 } } }\n",
        ] {
            assert!(sheet(wrong).is_err(), "{wrong}");
        }
        for wrong in [
            "\"a/b\" = { input = 1, output = 1, fast = { input = 2 } }\n",
            "\"a/b\" = { input = 1, output = 1, fast = 2 }\n",
            "\"a/b\" = { input = 1, output = 1, fast = { input = 2, output = 2, fast = { input = 3, output = 3 } } }\n",
            "\"a/b\" = { fast = { input = 2, output = 2 } }\n",
            "\"anthropic\" = { input = 1, output = 1 }\n",
            "\"a/b\" = { input = 1 }\n",
            "\"a/b\" = { input = 1, output = -1 }\n",
            "\"a/b\" = { input = 1, output = \"$1\" }\n",
            "\"a/b\" = { input = 1, output = 1, reasoning = 1 }\n",
            "\"a/b\" = 5\n",
        ] {
            assert!(sheet(wrong).is_err(), "{wrong}");
        }
        // The sheet is a file of its own: the config may name one.
        assert_eq!(
            parse("prices = \"~/sheets/llm.toml\"")
                .unwrap()
                .prices
                .as_deref(),
            Some("~/sheets/llm.toml")
        );
        for wrong in [
            "prices = \"sheets/llm.toml\"",
            "[prices]\n\"a/b\" = { input = 1, output = 1 }\n",
        ] {
            assert!(parse(wrong).is_err(), "{wrong}");
        }
        let dir = std::env::temp_dir().join(format!("agent-prices-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("llm.toml");
        std::fs::write(&file, "\"a/*\" = { input = 1, output = 2 }\n").unwrap();
        let named = Config {
            prices: Some(file.display().to_string()),
            ..Config::default()
        };
        assert_eq!(super::prices(&named).unwrap().len(), 1);
        std::fs::remove_file(&file).unwrap();
        assert!(
            super::prices(&named).unwrap().is_empty(),
            "no file, no prices"
        );
        std::fs::remove_dir(&dir).unwrap();
        let windows = parse("[context_windows]\n\"bedrock/*\" = 400000\n\"a/b\" = 1024\n")
            .unwrap()
            .context_windows;
        assert_eq!(windows.get("bedrock/*"), Some(&400_000));
        assert_eq!(windows.get("a/b"), Some(&1024));
        for wrong in [
            "[context_windows]\n\"bedrock\" = 400000\n",
            "[context_windows]\n\"a/b\" = 1000\n",
            "[context_windows]\n\"a/b\" = \"1M\"\n",
            "context_windows = 400000\n",
        ] {
            assert!(parse(wrong).is_err(), "{wrong}");
        }
        let speeds = parse(
            "[speeds]\n\"work/*grok*\" = [\"ultrafast\"]\n\"anthropic/claude-opus-5\" = []\n",
        )
        .unwrap()
        .speeds;
        assert_eq!(speeds["work/*grok*"], ["ultrafast"]);
        assert!(speeds["anthropic/claude-opus-5"].is_empty());
        for wrong in [
            "[speeds]\n\"a/b\" = [\"standard\"]\n",
            "[speeds]\n\"a/b\" = \"fast\"\n",
            "[speeds]\n\"ab\" = [\"fast\"]\n",
            "speeds = [\"fast\"]\n",
        ] {
            assert!(parse(wrong).is_err(), "{wrong}");
        }
        for (text, error) in [
            (
                "web_search = \"cached\"",
                "web_search is live or disabled, not cached",
            ),
            ("web_search = false", "web_search must be a string"),
            (
                "trailer = [\"who\"]",
                "trailer lists sender and time, not who",
            ),
            ("trailer = \"time\"", "trailer is a list of sender and time"),
            ("colour = \"red\"", "unknown key colour"),
            ("model = 3", "model must be a string"),
            ("[web]\nsearch = true", "unknown table [web]"),
            ("[reviewer]\neffort = 3", "reviewer.effort must be a string"),
            (
                "[reviewer]\ntimeout_ms = -1",
                "reviewer.timeout_ms must be a whole number, 0 or more",
            ),
            (
                "[reviewer]\nmodel = \"\"",
                "reviewer.model must not be empty",
            ),
        ] {
            assert_eq!(parse(text).unwrap_err(), error, "{text}");
        }
        assert!(parse("[reviewer").is_err());
    }

    #[test]
    fn shell_excludes_are_codex_s_and_off_by_default() {
        assert!(
            Config::default()
                .shell_environment_policy
                .excludes()
                .is_empty()
        );
        let config = parse("[shell_environment_policy]\nexclude = [\"AWS_*\"]\n").unwrap();
        assert_eq!(config.shell_environment_policy.excludes(), ["AWS_*"]);
        let config = parse(
            "[shell_environment_policy]\nignore_default_excludes = false\nexclude = [\"AWS_*\"]\n",
        )
        .unwrap();
        assert_eq!(
            config.shell_environment_policy.excludes(),
            ["*KEY*", "*SECRET*", "*TOKEN*", "AWS_*"]
        );
        for (text, error) in [
            (
                "[shell_environment_policy]\nexclude = \"AWS_*\"",
                "shell_environment_policy.exclude must be a list of names",
            ),
            (
                "[shell_environment_policy]\nexclude = [\" \"]",
                "shell_environment_policy.exclude must be a list of names",
            ),
            (
                "[shell_environment_policy]\nignore_default_excludes = \"no\"",
                "shell_environment_policy.ignore_default_excludes must be true or false",
            ),
            (
                "[shell_environment_policy]\ninherit = \"core\"",
                "unknown key shell_environment_policy.inherit",
            ),
        ] {
            assert_eq!(parse(text).unwrap_err(), error, "{text}");
        }
    }

    #[test]
    fn a_missing_file_is_the_defaults() {
        let dir = std::env::temp_dir().join(format!("agent-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(read(&dir.join("config.toml")).unwrap(), Config::default());
        std::fs::create_dir_all(dir.join("config.toml")).unwrap();
        let error = read(&dir.join("config.toml")).unwrap_err();
        assert!(error.starts_with("config_"), "{error}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
