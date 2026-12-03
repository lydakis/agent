//! PROTOTYPE, not for merge: grow a synthetic store at scale and measure
//! `history_search` with and without the word index.
//!
//!   history_index_bench grow STORE [raw_gb] [agents] [long_gb]
//!   history_index_bench build STORE
//!   history_index_bench search STORE BOT QUERY [scan|index] [runs] [cold]
//!   history_index_bench write STORE TURNS [index|plain]
//!   history_index_bench sample STORE MB OUT   (view text of MB of items, for size studies)
use agent_runtime::store::Database;
use rusqlite::{Connection, params};
use serde_json::json;
use std::time::Instant;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn chance(&mut self, p: f64) -> bool {
        self.unit() < p
    }
    fn exp(&mut self, mean: f64) -> f64 {
        -mean * (1.0 - self.unit()).ln()
    }
    fn lognormal(&mut self, median: f64, sigma: f64) -> f64 {
        let (u1, u2) = (self.unit().max(1e-12), self.unit());
        let z = (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos();
        median * (sigma * z).exp()
    }
}

const COMMON: &[&str] = &[
    "the", "of", "and", "to", "a", "in", "is", "it", "that", "for", "on", "with", "as", "this",
    "be", "at", "by", "not", "from", "or", "we", "an", "but", "are", "if", "can", "was", "now",
    "file", "test", "run", "error", "build", "fix", "check", "store", "turn", "bot", "history",
    "search", "read", "write", "line", "value", "return", "function", "change", "add", "remove",
    "update", "warning", "failed", "passed", "ok", "result", "output", "input", "config", "path",
    "message", "call", "tool", "shell", "command", "cargo", "git", "commit", "branch", "main",
    "src", "rs", "py", "json", "let", "fn", "pub", "use", "mut", "self", "struct", "impl", "match",
    "some", "none", "true", "false", "string", "vec", "option", "should", "will", "need", "next",
    "then", "also", "first", "after", "before", "because", "which", "when", "where", "what",
];
const SYLLABLES: &[&str] = &[
    "ka", "lo", "mi", "ren", "tor", "vel", "sa", "qu", "ex", "pli", "dra", "mon", "ste", "gar",
    "bin", "cul", "fen", "hu", "jor", "nix", "ob", "pra", "ri", "su", "tem", "ul", "vor", "wex",
    "yan", "zel", "ack", "ent", "ion", "ing", "er", "ly", "ate", "ize", "ous", "ful",
];

struct Words {
    vocab: Vec<String>,
    cdf: Vec<f64>,
}
impl Words {
    fn new(rng: &mut Rng) -> Self {
        let mut vocab: Vec<String> = COMMON.iter().map(|w| w.to_string()).collect();
        while vocab.len() < 40_000 {
            let n = 1 + rng.below(4);
            let w: String = (0..n).map(|_| SYLLABLES[rng.below(SYLLABLES.len() as u64) as usize]).collect();
            vocab.push(w);
        }
        let mut cdf = Vec::with_capacity(vocab.len());
        let mut total = 0.0;
        for i in 0..vocab.len() {
            total += 1.0 / ((i + 2) as f64).powf(1.05);
            cdf.push(total);
        }
        for c in &mut cdf {
            *c /= total;
        }
        Words { vocab, cdf }
    }
    fn word(&self, rng: &mut Rng) -> &str {
        let u = rng.unit();
        let i = self.cdf.partition_point(|c| *c < u).min(self.vocab.len() - 1);
        &self.vocab[i]
    }
}

const B62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
fn chars(rng: &mut Rng, n: usize, from: &[u8]) -> String {
    (0..n).map(|_| from[rng.below(from.len() as u64) as usize] as char).collect()
}
fn hex(rng: &mut Rng, n: usize) -> String {
    chars(rng, n, b"0123456789abcdef")
}

struct Gen {
    words: Words,
}
impl Gen {
    fn prose_between(&self, rng: &mut Rng, low: usize, span: u64) -> String {
        let n = low + rng.below(span) as usize;
        self.prose(rng, n)
    }
    fn prose(&self, rng: &mut Rng, bytes: usize) -> String {
        let mut s = String::with_capacity(bytes + 16);
        let mut sentence = 0;
        while s.len() < bytes {
            let w = self.words.word(rng);
            if sentence == 0 {
                let mut c = w.chars();
                if let Some(f) = c.next() {
                    s.extend(f.to_uppercase());
                    s.push_str(c.as_str());
                }
            } else {
                s.push_str(w);
            }
            sentence += 1;
            if sentence > 6 && rng.chance(0.12) {
                s.push_str(if rng.chance(0.1) { ".\n\n" } else { ". " });
                sentence = 0;
            } else if rng.chance(0.04) {
                s.push_str(&format!(" `{}` ", self.ident(rng)));
            } else {
                s.push(' ');
            }
        }
        s
    }
    fn ident(&self, rng: &mut Rng) -> String {
        match rng.below(6) {
            0 => format!("{}_{}", self.words.word(rng), self.words.word(rng)),
            1 => {
                let a = self.words.word(rng).to_string();
                let b = self.words.word(rng);
                let mut c = b.chars();
                let up: String = c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default();
                format!("{a}{up}")
            }
            2 => format!("src/{}/{}.rs", self.words.word(rng), self.words.word(rng)),
            3 => hex(rng, 7),
            4 => format!("{}::{}", self.words.word(rng), self.words.word(rng)),
            _ => self.words.word(rng).to_string(),
        }
    }
    fn output(&self, rng: &mut Rng, bytes: usize) -> String {
        let mut s = String::with_capacity(bytes + 128);
        while s.len() < bytes {
            let line = match rng.below(9) {
                0 => format!(
                    "2026-11-{:02}T{:02}:{:02}:{:02}.{:03}Z INFO {} {} id={}-{}-{}-{}-{} elapsed={}ms",
                    1 + rng.below(30), rng.below(24), rng.below(60), rng.below(60), rng.below(1000),
                    self.words.word(rng), self.words.word(rng), hex(rng, 8), hex(rng, 4), hex(rng, 4),
                    hex(rng, 4), hex(rng, 12), rng.below(5000)
                ),
                1 => format!(
                    "error[E{:04}]: {} {} `{}`\n  --> src/{}/{}.rs:{}:{}",
                    rng.below(800), self.words.word(rng), self.words.word(rng), self.ident(rng),
                    self.words.word(rng), self.words.word(rng), rng.below(30000), rng.below(120)
                ),
                2 => format!("test {}::{} ... {}", self.ident(rng), self.ident(rng),
                    if rng.chance(0.93) { "ok" } else { "FAILED" }),
                3 => format!("{} {} {}", hex(rng, 40), self.words.word(rng), self.prose(rng, 40)),
                4 => format!("    let {} = {}.{}({});", self.ident(rng), self.words.word(rng),
                    self.words.word(rng), rng.below(1000)),
                5 => format!("-rw-r--r--  1 user staff {:>8} Nov {:>2} {}.{}", rng.below(200000),
                    1 + rng.below(30), self.words.word(rng), ["rs", "py", "md", "json", "toml"][rng.below(5) as usize]),
                6 => format!("{}:{}: {}", format!("src/{}/{}.rs", self.words.word(rng), self.words.word(rng)),
                    rng.below(20000), self.prose(rng, 60)),
                7 => format!("warning: unused {} `{}` in {}", self.words.word(rng), self.ident(rng), self.ident(rng)),
                _ => self.prose(rng, 80),
            };
            s.push_str(&line);
            s.push('\n');
        }
        s
    }
}

/// One round's items: (item, starts a turn).
fn turn_items(g: &Gen, rng: &mut Rng, plant: Option<&str>) -> Vec<Vec<(Vec<u8>, bool)>> {
    let mut rounds = Vec::new();
    let mut prompt = { let n = 200 + rng.below(2800) as usize; g.prose(rng, n) };
    if let Some(p) = plant {
        prompt.push_str(&format!(" Remember marker {p} for later."));
    }
    let user = json!({"type":"message","role":"user","content":[{"type":"input_text","text":prompt}]});
    let n = [0, 1, 1, 2, 2, 3, 3, 4, 5, 6][rng.below(10) as usize];
    let mut first = vec![(serde_json::to_vec(&user).unwrap(), true)];
    let reasoning = |rng: &mut Rng| {
        let n = 800 + rng.below(2400) as usize;
        let enc = chars(rng, n, b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/");
        serde_json::to_vec(&json!({"type":"reasoning","id":format!("rs_{}", hex(rng, 32)),
            "summary":[{"type":"summary_text","text":(g.prose_between(rng, 80, 320))}],
            "encrypted_content":format!("gAAAAA{enc}")})).unwrap()
    };
    for r in 0..n {
        let mut round = if r == 0 { std::mem::take(&mut first) } else { Vec::new() };
        round.push((reasoning(rng), false));
        let call_id = format!("call_{}", chars(rng, 24, B62));
        let cmd = format!("{} {} {}", ["cargo test", "rg", "git log --oneline", "sed -n 1,80p", "ls -la", "cat"][rng.below(6) as usize], g.ident(rng), g.ident(rng));
        round.push((serde_json::to_vec(&json!({"type":"function_call","name":"shell","call_id":call_id,
            "arguments":json!({"command":["bash","-lc",cmd]}).to_string()})).unwrap(), false));
        let size = g_size(rng);
        round.push((serde_json::to_vec(&json!({"type":"function_call_output","call_id":call_id,
            "output":g.output(rng, size)})).unwrap(), false));
        rounds.push(round);
    }
    let mut last = std::mem::take(&mut first);
    last.push((reasoning(rng), false));
    last.push((serde_json::to_vec(&json!({"type":"message","role":"assistant",
        "content":[{"type":"output_text","text":(g.prose_between(rng, 300, 1700))}]})).unwrap(), false));
    rounds.push(last);
    rounds
}
fn g_size(rng: &mut Rng) -> usize {
    (rng.lognormal(2500.0, 1.1) as usize).clamp(60, 120_000)
}

struct Agent {
    name: String,
    id: i64,
    head: Option<i64>,
    turns_left: u64,
    rounds: Vec<Vec<(Vec<u8>, bool)>>,
    packed: bool,
    long: bool,
    turns_done: u64,
}

fn grow(path: &str, raw_gb: f64, agents: usize, long_gb: f64) {
    let conn = Connection::open(path).unwrap();
    let db = Database::initialize(conn).unwrap();
    let conn = db.proto_conn();
    conn.execute_batch("PRAGMA synchronous=OFF; PRAGMA cache_size=-262144;").unwrap();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    let g = Gen { words: Words::new(&mut rng) };
    // Mean raw bytes of a turn, sampled.
    let mut sample = Rng(7);
    let per_turn: f64 = (0..400)
        .map(|_| turn_items(&g, &mut sample, None).iter().flatten().map(|i| i.0.len()).sum::<usize>() as f64)
        .sum::<f64>() / 400.0;
    let long_turns = (long_gb * 1e9 / per_turn) as u64;
    let rest_turns = ((raw_gb - long_gb) * 1e9 / per_turn) as u64;
    // Per agent: 1% leads with 20x the mean, the rest geometric.
    let mean = rest_turns as f64 / (agents as f64 - 1.0) / (0.99 + 0.01 * 20.0);
    eprintln!("turn ~{per_turn:.0} B; long agent {long_turns} turns; others mean {mean:.1} turns");
    let mut plan: Vec<Agent> = Vec::new();
    for i in 0..agents {
        let long = i == 0;
        let name = if long { "long-lived".to_string() } else if i % 100 == 0 { format!("lead-{i:05}") } else { format!("task-{i:05}") };
        let turns = if long { long_turns } else if i % 100 == 0 { 1 + rng.exp(mean * 20.0) as u64 } else { 1 + rng.exp(mean) as u64 };
        conn.execute("INSERT INTO bots(name,id,status,provider,family,model) VALUES (?,?,'idle','openai','responses','m')",
            params![name, i as i64 + 1]).unwrap();
        plan.push(Agent { name, id: i as i64 + 1, head: None, turns_left: turns, rounds: Vec::new(),
            packed: !long && (i as f64) < agents as f64 * 0.85, long, turns_done: 0 });
    }
    let total_turns: u64 = plan.iter().map(|a| a.turns_left).sum();
    let long_share = long_turns as f64 / total_turns as f64;
    eprintln!("{total_turns} turns; long share {long_share:.3}");
    // Planted ids in the long agent and in a typical one.
    let plants: Vec<(u64, String)> = [0.995, 0.9, 0.5, 0.1, 0.01]
        .iter()
        .map(|f| ((long_turns as f64 * f) as u64, format!("zq{}", hex(&mut Rng((f * 1e6) as u64 + 1), 10))))
        .collect();
    for (t, p) in &plants {
        eprintln!("plant long-lived turn {t} (of {long_turns}): {p}");
    }
    let mut packer = zstd::bulk::Compressor::new(3).unwrap();
    let mut pool: Vec<usize> = Vec::new();
    let mut next = 1;
    let mut turn_id: i64 = 0;
    let t0 = Instant::now();
    let (mut raw, mut steps) = (0u64, 0u64);
    conn.execute_batch("BEGIN").unwrap();
    let mut last_commit = 0u64;
    loop {
        while pool.len() < 48 && next < plan.len() {
            pool.push(next);
            next += 1;
        }
        let pick = if plan[0].turns_left > 0 && (pool.is_empty() || rng.chance(long_share * 1.02)) {
            0
        } else if pool.is_empty() {
            break;
        } else {
            pool[rng.below(pool.len() as u64) as usize]
        };
        let a = &mut plan[pick];
        if a.rounds.is_empty() {
            let plant = if a.long {
                plants.iter().find(|(t, _)| *t == a.turns_done).map(|(_, p)| p.as_str())
            } else if a.name == "task-00777" && a.turns_done == 0 {
                Some("zqtypical0777")
            } else {
                None
            };
            a.rounds = turn_items(&g, &mut rng, plant);
            a.rounds.reverse();
        }
        let round = a.rounds.pop().unwrap();
        for (item, is_prompt) in round {
            let turn = if is_prompt { turn_id += 1; Some(turn_id) } else { None };
            raw += item.len() as u64;
            let id = db.proto_insert(a.head, &item, turn).unwrap();
            if a.packed {
                if let Ok(p) = packer.compress(&item) {
                    if p.len() < item.len() {
                        conn.prepare_cached("UPDATE nodes SET item=?,packed=? WHERE id=?").unwrap()
                            .execute(params![p, item.len() as i64, id]).unwrap();
                    }
                }
            }
            a.head = Some(id);
        }
        if a.rounds.is_empty() {
            a.turns_done += 1;
            a.turns_left -= 1;
            if a.turns_left == 0 && !a.long {
                pool.retain(|&p| p != pick);
            }
        }
        steps += 1;
        if raw - last_commit > 256 << 20 {
            last_commit = raw;
            conn.execute_batch("COMMIT; PRAGMA wal_checkpoint(TRUNCATE); BEGIN").unwrap();
            eprintln!("{:.1} GB raw, {steps} rounds, {:.0} s, long turns {}", raw as f64 / 1e9, t0.elapsed().as_secs_f64(), plan[0].turns_done);
        }
        if pool.is_empty() && plan[0].turns_left == 0 {
            break;
        }
    }
    for a in &plan {
        conn.execute("UPDATE bots SET head=? WHERE id=?", params![a.head, a.id]).unwrap();
    }
    conn.execute_batch("COMMIT; PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    eprintln!("done: {:.2} GB raw in {:.0} s", raw as f64 / 1e9, t0.elapsed().as_secs_f64());
}

fn drop_cache(path: &str) {
    for p in [path.to_string(), format!("{path}-wal")] {
        if let Ok(f) = std::fs::File::open(&p) {
            use std::os::fd::AsRawFd;
            unsafe { libc_fadvise(f.as_raw_fd()) };
        }
    }
}
unsafe extern "C" {
    fn posix_fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> i32;
}
unsafe fn libc_fadvise(fd: i32) {
    unsafe { posix_fadvise(fd, 0, 0, 4) }; // POSIX_FADV_DONTNEED
}

fn open(path: &str) -> Database {
    let conn = Connection::open(path).unwrap();
    let db = Database::initialize(conn).unwrap();
    db.proto_attach().unwrap();
    db
}

fn search(path: &str, bot: &str, query: &str, mode: &str, runs: usize, cold: bool) {
    Database::proto_scan_only(mode == "scan");
    let mut times = Vec::new();
    let mut last = serde_json::Value::Null;
    for _ in 0..runs {
        if cold {
            drop_cache(path);
        }
        let db = open(path);
        let t = Instant::now();
        last = db.history_search(bot, query, None, false).unwrap();
        times.push(t.elapsed().as_secs_f64());
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p = |q: f64| times[((times.len() - 1) as f64 * q).round() as usize];
    let turns: Vec<_> = last["matches"].as_array().unwrap().iter().map(|m| m["turn"].clone()).collect();
    println!(
        "{}",
        json!({"bot":bot,"query":query,"mode":mode,"cold":cold,"runs":runs,"p50_s":p(0.5),"p99_s":p(0.99),"max_s":p(1.0),
            "matches":turns.len(),"turns":turns,"done":last["done"],"next_before":last["next_before"]})
    );
}

/// Page through a history with `before` until a match or the end, as an
/// agent looking for an old id must: the pages, and the time in all.
fn walk(path: &str, bot: &str, query: &str, mode: &str, cold: bool) {
    Database::proto_scan_only(mode == "scan");
    if cold {
        drop_cache(path);
    }
    let db = open(path);
    let t = Instant::now();
    let mut before = None;
    let mut pages = 0;
    let found = loop {
        let r = db.history_search(bot, query, before, false).unwrap();
        pages += 1;
        if let Some(m) = r["matches"].as_array().and_then(|m| m.first()) {
            break m["turn"].clone();
        }
        if r["done"] == true {
            break serde_json::Value::Null;
        }
        before = r["next_before"].as_i64();
    };
    println!("{}", json!({"walk":true,"bot":bot,"query":query,"mode":mode,"cold":cold,"pages":pages,
        "found_turn":found,"total_s":t.elapsed().as_secs_f64()}));
}

fn write(path: &str, turns: usize, mode: &str) {
    let db = open(path);
    let _ = mode;
    let conn = db.proto_conn();
    let head: Option<i64> = conn.query_row("SELECT head FROM bots WHERE name='long-lived'", [], |r| r.get(0)).unwrap();
    let mut rng = Rng(0xabcdef ^ turns as u64 ^ mode.len() as u64);
    let g = Gen { words: Words::new(&mut Rng(0x9e3779b97f4a7c15)) };
    let mut turn_id: i64 = conn.query_row("SELECT COALESCE(MAX(turn),0)+1000000 FROM nodes", [], |r| r.get(0)).unwrap();
    let io = || -> (u64, u64) {
        let s = std::fs::read_to_string("/proc/self/io").unwrap();
        let get = |k: &str| s.lines().find(|l| l.starts_with(k)).unwrap().split_whitespace().nth(1).unwrap().parse::<u64>().unwrap();
        (get("wchar:"), get("write_bytes:"))
    };
    let mut head = head;
    let mut per_turn = Vec::new();
    let (w0, b0) = io();
    let mut raw = 0;
    for _ in 0..turns {
        let rounds = turn_items(&g, &mut rng, None);
        let t = Instant::now();
        for round in rounds {
            // One commit a round, as a turn's rounds commit.
            conn.execute_batch("BEGIN").unwrap();
            for (item, is_prompt) in round {
                let turn = if is_prompt { turn_id += 1; Some(turn_id) } else { None };
                raw += item.len();
                head = Some(db.proto_insert(head, &item, turn).unwrap());
            }
            conn.execute_batch("COMMIT").unwrap();
        }
        per_turn.push(t.elapsed().as_secs_f64());
    }
    let (w1, b1) = io();
    conn.execute("UPDATE bots SET head=? WHERE name='long-lived'", [head]).unwrap();
    per_turn.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p = |q: f64| per_turn[((per_turn.len() - 1) as f64 * q).round() as usize];
    println!("{}", json!({"mode":mode,"turns":turns,"raw_bytes_per_turn":raw / turns,
        "turn_p50_ms":p(0.5)*1e3,"turn_p99_ms":p(0.99)*1e3,"mean_ms":per_turn.iter().sum::<f64>()/turns as f64*1e3,
        "wchar_per_turn":(w1-w0)/turns as u64,"write_bytes_per_turn":(b1-b0)/turns as u64}));
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |i: usize, d: &str| args.get(i).cloned().unwrap_or_else(|| d.to_string());
    match args[1].as_str() {
        "grow" => grow(&args[2], arg(3, "37").parse().unwrap(), arg(4, "12700").parse().unwrap(), arg(5, "3").parse().unwrap()),
        "build" => {
            // The indexer as the daemon runs it, to the end.
            let conn = agent_runtime::store::history_indexer(std::path::Path::new(&args[2])).unwrap();
            let bytes: usize = arg(3, "4194304").parse().unwrap();
            let t = Instant::now();
            let (mut n, mut next) = (0usize, 1_000_000usize);
            loop {
                let done = agent_runtime::store::history_index_step(&conn, bytes).unwrap();
                if done == 0 {
                    break;
                }
                n += done;
                if n >= next {
                    next += 1_000_000;
                    eprintln!("{n} nodes {:.0} s", t.elapsed().as_secs_f64());
                }
            }
            println!("{}", json!({"build_s":t.elapsed().as_secs_f64(),"nodes":n}));
        }
        "merge" => {
            // Merge the index's segments into one, a step at a time.
            let conn = agent_runtime::store::history_indexer(std::path::Path::new(&args[2])).unwrap();
            let pages: i64 = arg(3, "-4000").parse().unwrap();
            let segments = |c: &Connection| -> i64 {
                c.query_row("SELECT count(DISTINCT segid) FROM search.history_trigrams_idx", [], |r| r.get(0)).unwrap()
            };
            eprintln!("segments before {}", segments(&conn));
            let t = Instant::now();
            let mut steps = 0;
            loop {
                let before = conn.total_changes();
                conn.execute("INSERT INTO search.history_trigrams(history_trigrams, rank) VALUES('merge', ?)", [pages]).unwrap();
                steps += 1;
                if steps % 50 == 0 {
                    conn.execute_batch("PRAGMA search.wal_checkpoint(TRUNCATE)").unwrap();
                    eprintln!("{steps} steps {:.0} s", t.elapsed().as_secs_f64());
                }
                if conn.total_changes() - before < 2 {
                    break;
                }
            }
            conn.execute_batch("PRAGMA search.wal_checkpoint(TRUNCATE)").unwrap();
            println!("{}", json!({"merge_s":t.elapsed().as_secs_f64(),"steps":steps,"segments":segments(&conn)}));
        }
        "search" => search(&args[2], &args[3], &args[4], &arg(5, "index"), arg(6, "5").parse().unwrap(), arg(7, "warm") == "cold"),
        "walk" => walk(&args[2], &args[3], &args[4], &arg(5, "index"), arg(6, "warm") == "cold"),
        "write" => write(&args[2], arg(3, "200").parse().unwrap(), &arg(4, "index")),
        _ => panic!("unknown"),
    }
}
