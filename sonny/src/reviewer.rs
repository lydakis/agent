//! `sonny reviewer`: serve a gate tag and have a reviewer model decide
//! every call waiting on it, in one request a round. The policy (what the
//! reviewer is told, the verdicts, and what it sees) is
//! `agent_client::approver` and the reviewer's transport
//! `agent_client::judge`; this is the loop. Sonny keeps it as the daemon's
//! companion, the daemon's approver for the tag; the daemon holds only the
//! gates it serves.
//! As in Codex, a denial goes back to the model at once, and so does a
//! round the reviewer never assessed (it failed or ran out of time),
//! labeled as a review failure. Only a call too long to show the reviewer
//! is handed to a person; where the gate lapses nobody can be asked, and
//! it is denied too.
use agent_client::Error;
use agent_client::{
    Client,
    approver::{
        self as policy, Allowed, By, Intent, Planned, Refused, Shown, State, Transcript, Verdict,
        Words,
    },
    judge::{self, Failed, Usage},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Notify;

pub struct Settings {
    pub socket: PathBuf,
    pub tag: String,
    /// The model `--model` or the config's `[reviewer] model` names, if
    /// either does.
    pub model: Option<String>,
    /// The model the bots being reviewed run, `AGENT_MODEL`, when no model
    /// is named: the last in the order the reviewer's is picked in.
    pub caller: Option<String>,
    /// The reviewer's effort.
    pub effort: Option<String>,
    /// The reviewer's speed; none is standard.
    pub speed: Option<String>,
    /// The environment note the reviewer always sees.
    pub note: Option<String>,
    /// `[reviewer] timeout_ms`: how long a round's evidence may take to
    /// read, and again how long the judge may take, every attempt included;
    /// unset, Codex's 90 s each; 0, as long as it takes.
    pub timeout_ms: Option<u64>,
    /// `[context_windows]`: the windows the person says models have, the
    /// judge's among them.
    pub windows: std::collections::BTreeMap<String, u64>,
}

/// The lease a tag is served under, renewed well inside it.
const LEASE_MS: u64 = 5_000;
/// How long the reviewer waits for the providers' listings, which give
/// its judge's window, as `sonny acp` waits for them.
const LISTING: Duration = Duration::from_secs(5);
const RENEW: Duration = Duration::from_secs(1);
/// Requests in flight at the daemon at once. Rounds past these queue for
/// room one request at a time, never for a whole round, so a slow judge
/// holds nothing; renewals skip the queue.
const IN_FLIGHT: usize = 64;
/// Text one `prompts` read returns: past the judge's whole state limit.
/// The prompts of a round's delegating turns share it too.
const PROMPT_BYTES: usize = 128 * 1024;
/// The person's own earlier words one round reads, apart from the
/// prompts, to the bot and to the bots that delegated its turn: what the
/// judge's share of them holds.
const PERSONS_BYTES: usize = policy::PERSONS_TOKENS * 3;
/// The most one of them may take, whole or left out: Codex keeps each of
/// its person's retained words whole within 900 tokens.
const PERSON_BYTES: usize = 3_600;
/// How many delegations deep the approver follows up to the person's
/// words, and how many delegating turns it reads for one round; past either
/// the words above are left out, and the judge is told.
const CHAIN: usize = 8;
const DELEGATING: usize = 64;
/// The most history nodes read for the transcript, newest first, and how
/// many bodies one read asks for. Codex reads the whole conversation; past
/// this the rest is left out, and the judge is told.
const HISTORY_NODES: usize = 2_000;
const HISTORY_PAGE: usize = 50;
/// The most entries one `history_nodes`, `history_items` or `relations`
/// read names: the daemon's own bound.
const NODES_PAGE: usize = 400;
/// A reviewer's fork is its base, `.reviewer.TAG`, and the fork's suffix,
/// and every bot name fits 128 bytes.
const JUDGE_NAME_ROOM: usize = 128 - ".reviewer.".len() - judge::FORK_SUFFIX;

/// The base bot the reviewer serving `tag` forks for each round: one of
/// Sonny's own, by its reserved mark.
pub fn base_name(tag: &str) -> String {
    crate::project::internal(&format!("reviewer.{tag}"))
}

type Result<T> = std::result::Result<T, Error>;

/// What the daemon counts for each prompt a `prompts` read returns, past
/// its text, against the read's `bytes`.
const PROMPTS_ENTRY: usize = 64;

fn epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

const USAGE: &str = "usage: sonny reviewer [--tag TAG] [--model PROVIDER/MODEL] [--effort LEVEL] [--speed SPEED] [--note FILE] [--store PATH] [--socket PATH]";

/// `sonny reviewer`: the flags over the person's `[reviewer]` in
/// ~/.sonny/config.toml, then `AGENT_MODEL` for the model, and
/// `AGENT_REVIEWER_NOTE` for the note.
pub fn run(args: &[String]) -> std::result::Result<(), String> {
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let (mut store, mut socket, mut tag, mut model, mut effort) = (None, None, None, None, None);
    let mut speed = None;
    let mut note = env("AGENT_REVIEWER_NOTE").map(PathBuf::from);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value.to_owned())),
            None => (arg.as_str(), None),
        };
        let mut value = || inline.clone().or_else(|| args.next().cloned()).ok_or(USAGE);
        match flag {
            "--store" => store = Some(PathBuf::from(value()?)),
            "--socket" => socket = Some(PathBuf::from(value()?)),
            "--tag" => tag = Some(value()?),
            "--model" => model = Some(value()?),
            "--effort" => effort = Some(value()?),
            "--speed" => speed = Some(value()?),
            "--note" => note = Some(PathBuf::from(value()?)),
            _ => return Err(USAGE.into()),
        }
    }
    let (_, socket) = crate::daemon_paths(store, socket)?;
    let config = crate::config_file::load()?;
    let note = note.as_deref().map(read_note).transpose()?;
    let settings = Settings {
        socket,
        tag: tag.unwrap_or_else(|| "auto".into()),
        model: model.or(config.agent.reviewer.model),
        caller: env("AGENT_MODEL"),
        effort: effort.or(config.agent.reviewer.effort),
        speed: speed.or(config.agent.reviewer.speed),
        note,
        timeout_ms: config.agent.reviewer.timeout_ms,
        windows: config.agent.context_windows,
    };
    main(settings).map(drop).map_err(|error| {
        serde_json::json!({"error": error.code, "detail": error.detail}).to_string()
    })
}

/// The note file, which the reviewer sees whole: refused past what it reads.
fn read_note(path: &Path) -> std::result::Result<String, String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let unreadable = || format!("cannot read {}", path.display());
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| unreadable())?;
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return Err(unreadable());
    }
    let limit = policy::STATE_TOKENS * 3;
    let mut note = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut note)
        .map_err(|_| unreadable())?;
    if note.len() > limit {
        return Err(format!(
            "{} is over {limit} bytes, more than the reviewer sees",
            path.display()
        ));
    }
    String::from_utf8(note).map_err(|_| unreadable())
}

pub fn main(settings: Settings) -> Result<i32> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::with("io", &e.to_string()))?
        .block_on(serve(settings))
}

/// The judge's reply: held to the verdict's schema by its provider, then
/// read whole, an assessment for each call asked and no other.
const VERDICT: judge::Reply = judge::Reply {
    schema: policy::VERDICT_SCHEMA,
    parse: policy::assessments,
};

struct Judge {
    base: judge::Base,
    /// How long a round's evidence may take to read, from its announcement,
    /// and again how long the judge may take; 0 for as long as it takes.
    deadline_ms: u64,
    /// What the state may take, in bytes, for the judge model's window
    /// ([`policy::state_bytes`]).
    budget: usize,
    /// How long a conversation can be gone on from: as long as the judge
    /// model's provider keeps it cached.
    life: Duration,
    /// The conversation each bot's last finished review left, by the bot's
    /// name. A slot is locked while a review picks what to go on from and
    /// forks it, and while one that finished takes its place, so none is
    /// deleted as it is forked; never while the judge answers.
    kept: Mutex<HashMap<String, Slot>>,
}

type Slot = Arc<tokio::sync::Mutex<Option<Kept>>>;

/// A reviewed bot's conversation with the judge.
struct Kept {
    conversation: judge::Conversation,
    shown: Shown,
    /// What it took after its first review, in tokens.
    first: u64,
    /// When its provider's cache of it may be gone.
    until: Instant,
}

impl Kept {
    fn cached(&self) -> bool {
        Instant::now() < self.until
    }

    /// Whether going on from it costs less than starting anew. Once what
    /// was added has outgrown the first review, rereading it all each time
    /// costs more than a first review does again.
    fn worth(&self) -> bool {
        self.cached() && self.conversation.tokens < 2 * self.first
    }
}

impl Judge {
    /// `bot`'s slot; those of bots whose conversations have lapsed, which
    /// the daemon deletes, are let go.
    fn slot(&self, bot: &str) -> Slot {
        let mut kept = self.kept.lock().unwrap();
        kept.retain(|_, slot| {
            Arc::strong_count(slot) > 1
                || (slot.try_lock()).is_ok_and(|held| held.as_ref().is_some_and(Kept::cached))
        });
        kept.entry(bot.to_owned()).or_default().clone()
    }

    /// The judge's answers for a round of `bot`, or none when its calls are
    /// too long to show. The review goes on from the last one that finished
    /// and is sent only what is new since, as Codex's guardian does; or it
    /// starts anew, sent everything. Reviews side by side go on from the
    /// same one, and the first to finish is gone on from. A review that
    /// failed is not, nor is what it went on from.
    async fn ask(
        &self,
        client: &Client,
        bot: &str,
        intent: &Intent,
        ids: &[&str],
        deadline: Instant,
    ) -> Option<std::result::Result<(judge::Answers, Usage), Failed>> {
        let slot = self.slot(bot);
        let mut held = slot.lock().await;
        let prompt = |mut shown: Shown| match policy::build(intent, self.budget, &mut shown) {
            State::TooLong => None,
            State::Built(state) => Some((policy::model_prompt(&state, ids), shown)),
        };
        // Its window holds the conversation and the prompt both, at 4 bytes
        // a token as the budget counts.
        let follows = (held.as_ref())
            .filter(|kept| kept.worth() && kept.shown.follows(intent))
            .and_then(|kept| Some((kept, prompt(kept.shown.clone())?)))
            .filter(|(kept, (text, _))| {
                kept.conversation.tokens as usize * 4 + text.len() <= self.budget
            })
            .map(|(_, prompt)| prompt);
        let (text, shown) = match follows {
            Some(follows) => follows,
            None => {
                if let Some(old) = held.take() {
                    old.conversation.remove(client).await;
                }
                prompt(Shown::default())?
            }
        };
        let from = held.as_ref().map(|kept| kept.conversation.name.clone());
        let first = held.as_ref().map(|kept| kept.first);
        let until = Instant::now() + self.life;
        let started = (self.base)
            .start(
                client,
                held.as_ref().map(|kept| &kept.conversation),
                &text,
                &VERDICT,
                intent.workspace.as_deref(),
                self.life,
            )
            .await;
        drop(held);
        let answered = match started {
            Ok(check) => check.answer(client, ids, &VERDICT, deadline).await,
            Err(failed) => Err(failed),
        };
        let mut held = slot.lock().await;
        let last = held.as_ref().map(|kept| &kept.conversation.name) == from.as_ref();
        let (answered, done) = match answered {
            Ok((answers, usage, conversation)) => {
                let kept = Kept {
                    first: first.unwrap_or(conversation.tokens),
                    conversation,
                    shown,
                    until,
                };
                let done = if last { held.replace(kept) } else { Some(kept) };
                (Ok((answers, usage)), done)
            }
            Err(failed) => (Err(failed), if last { held.take() } else { None }),
        };
        drop(held);
        if let Some(done) = done {
            done.conversation.remove(client).await;
        }
        Some(answered)
    }
}

/// A bot's latest turn and the requests of it already judged.
type Seen = (i64, HashSet<(String, i64)>);

struct Shared {
    client: Arc<Client>,
    judge: Judge,
    tag: String,
    lease: u64,
    note: Option<String>,
    /// Requests already judged, so none is judged twice: per bot, only
    /// those of its latest turn, since a bot's turns run one at a time.
    seen: Mutex<HashMap<String, Seen>>,
    /// Turns the breaker stopped, still to be interrupted.
    tripped: Mutex<HashSet<(String, i64)>>,
    /// Set when an answer finds the lease gone.
    lost: Notify,
}

async fn serve(settings: Settings) -> Result<i32> {
    let tag = settings.tag.clone();
    let (client, mut events) = Client::connect(&settings.socket).await?;
    client.bound(IN_FLIGHT);
    let named =
        judge::pick(settings.model.as_deref(), settings.caller.as_deref()).ok_or_else(|| {
            Error::with(
                "model_required",
                "auto needs a reviewer model: pass --model PROVIDER/MODEL, or set [reviewer] model in ~/.sonny/config.toml or AGENT_MODEL",
            )
        })?;
    // An approver the daemon refuses the tag never replaces the base of
    // the one serving it.
    if !judge::is_model(&named) {
        return Err(Error::with(
            "invalid_model",
            &format!("{named} is not PROVIDER/MODEL"),
        ));
    }
    if tag.len() > JUDGE_NAME_ROOM {
        return Err(Error::with(
            "invalid_tag",
            &format!("a reviewer's tag is at most {JUDGE_NAME_ROOM} bytes, to name its forks"),
        ));
    }
    // The judge's input is sized to its model's own window, as Codex's
    // guardian sizes its reviewer's: the window the daemon gives it, from
    // the person's windows, its provider's listing, or the daemon's
    // default. A listing not given in time is the default's. Read before
    // the tag's lease is taken, which a slow listing would let lapse;
    // none is asked for when the person's windows name the judge's.
    let named_by_person =
        (settings.windows.keys()).any(|pattern| agent_client::config::matches(pattern, &named));
    let listing = match named_by_person {
        true => Value::Null,
        false => tokio::time::timeout(LISTING, client.request("provider_models", json!({})))
            .await
            .ok()
            .and_then(|listed| listed.ok())
            .unwrap_or_default(),
    };
    let window = agent_client::models::window(&settings.windows, &listing, &named);
    let served = client
        .request(
            "serve_approvals",
            json!({"tag":tag,"lease_ms":LEASE_MS,"limit":256}),
        )
        .await?;
    let (Some(lease), Some(through)) = (served["lease"].as_u64(), served["through"].as_i64())
    else {
        return Err(Error::new("daemon_protocol_mismatch"));
    };
    // The lease is renewed from the moment it is held, apart from
    // everything else the reviewer does: making its judge and reading the
    // calls already waiting take as long as the store takes, which a
    // backlog or a slow disk stretches past the lease.
    let mut lease_kept = Renewal::start(client.clone(), tag.clone(), lease);
    let shared = tokio::select! {
        biased;
        code = lease_kept.ended() => return Ok(let_go(&tag, &code)),
        ready = ready(client, settings, &named, window, lease) => ready?,
    };
    // Printed once the reviewer is ready, not just the lease held: tests
    // wait for it.
    report(
        json!({"event":"serving","tag":tag,"lease":lease,"model":named,
        "pid":std::process::id()}),
    );
    let mut rounds = tokio::task::JoinSet::new();
    // The calls already waiting are read beside everything else, so calls
    // announced meanwhile are judged and their announcements drained.
    let catch_up = waiting(&shared, served, through);
    tokio::pin!(catch_up);
    let mut caught_up = false;
    // The parts of a pushed round so far, until its last part arrives.
    let mut parts: HashMap<(String, i64, i64), Vec<Value>> = HashMap::new();
    loop {
        tokio::select! {
            waiting = &mut catch_up, if !caught_up => {
                caught_up = true;
                for (bot, turn, calls) in group(waiting?) {
                    rounds.spawn(round(shared.clone(), bot, turn, calls));
                }
            }
            event = events.recv() => {
                let Some(event) = event else {
                    report(json!({"event":"daemon_gone","tag":tag}));
                    return Ok(1);
                };
                let ours = event["tag"] == tag.as_str();
                if ours && event["event"] == "approval_requested" {
                    if let Some(calls) = whole_round(&mut parts, event) {
                        for (bot, turn, calls) in group(calls) {
                            rounds.spawn(round(shared.clone(), bot, turn, calls));
                        }
                    }
                    continue;
                }
                match event["event"].as_str() {
                    Some("approvals_lost") if ours => {
                        report(json!({"event":"approvals_lost","tag":tag}));
                        return Ok(0);
                    }
                    // The daemon let this session go: nothing more arrives.
                    Some("follow_lagged") => {
                        report(json!({"event":"lagged","tag":tag}));
                        return Ok(1);
                    }
                    _ => {}
                }
            }
            code = lease_kept.ended() => return Ok(let_go(&tag, &code)),
            _ = shared.lost.notified() => {
                report(json!({"event":"approvals_lost","tag":tag}));
                return Ok(0);
            }
            Some(_) = rounds.join_next() => {}
        }
    }
}

/// The reviewer's judge and what its rounds share, made once the tag's
/// lease is held.
async fn ready(
    client: Arc<Client>,
    settings: Settings,
    named: &str,
    window: u64,
    lease: u64,
) -> Result<Arc<Shared>> {
    let tag = settings.tag;
    // It looks before it answers only where a sandbox keeps it read-only,
    // as Codex's guardian does: the daemon refuses the sandbox where none
    // runs.
    let name = base_name(&tag);
    let windows = match settings.windows.is_empty() {
        true => Value::Null,
        false => json!(settings.windows),
    };
    let make = |tools: &'static [&'static str]| {
        judge::Base::make(
            &client,
            &name,
            named,
            settings.effort.as_deref(),
            settings.speed.as_deref(),
            policy::JUDGE_INSTRUCTIONS,
            tools,
            &windows,
        )
    };
    let base = match make(&judge::LOOKING).await {
        Err(error) if error.code == "sandbox_unavailable" => make(&[]).await?,
        made => made?,
    };
    Ok(Arc::new(Shared {
        client,
        judge: Judge {
            base,
            deadline_ms: settings.timeout_ms.unwrap_or(policy::DEADLINE_MS),
            budget: policy::state_bytes(window),
            life: judge::cache_life(named),
            kept: Mutex::default(),
        },
        tag,
        lease,
        note: settings.note,
        seen: Mutex::default(),
        tripped: Mutex::default(),
        lost: Notify::new(),
    }))
}

/// The calls already waiting, page by page up to where serving began;
/// later ones are pushed. Every page first, so a round that spans two is
/// judged whole.
async fn waiting(shared: &Shared, served: Value, through: i64) -> Result<Vec<Value>> {
    let mut waiting = Vec::new();
    let mut page = served;
    loop {
        if let Value::Array(calls) = page["approvals"].take() {
            waiting.extend(calls);
        }
        let Some(after) = page["next_after"].as_i64() else {
            return Ok(waiting);
        };
        page = shared
            .client
            .request(
                "approvals",
                json!({"tag":shared.tag,"after":after,"through":through,"limit":256}),
            )
            .await?;
    }
}

/// The task that renews a tag's lease every [`RENEW`] for as long as the
/// reviewer runs, on its own so nothing else the reviewer waits on delays
/// it. A renewal is written ahead of the requests queued for room
/// ([`Client::bound`]) and the daemon answers it as it reads it.
struct Renewal {
    task: tokio::task::JoinHandle<()>,
    ended: tokio::sync::oneshot::Receiver<String>,
}

impl Renewal {
    fn start(client: Arc<Client>, tag: String, lease: u64) -> Self {
        let (end, ended) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let mut renew = tokio::time::interval(RENEW);
            renew.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // The first tick is now, and the lease was just taken.
            renew.tick().await;
            loop {
                renew.tick().await;
                if let Err(error) = client
                    .request("renew_approvals", json!({"tag":tag,"lease":lease}))
                    .await
                {
                    let _ = end.send(error.code);
                    return;
                }
            }
        });
        Renewal { task, ended }
    }

    /// The error code of the renewal that failed, once one does.
    async fn ended(&mut self) -> String {
        (&mut self.ended)
            .await
            .unwrap_or_else(|_| "daemon_disconnected".to_owned())
    }
}

impl Drop for Renewal {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Said when a renewal failed: `approvals_lost` is a clean end, the tag
/// taken over or its lease run out; anything else is a failure.
fn let_go(tag: &str, code: &str) -> i32 {
    report(json!({"event":code,"tag":tag}));
    if code == "approvals_lost" { 0 } else { 1 }
}

fn report(line: Value) {
    println!("{line}");
}

/// A pushed round's calls once its last part is in: the daemon numbers
/// the parts of a round too large for one message, and sends them in order.
fn whole_round(
    parts: &mut HashMap<(String, i64, i64), Vec<Value>>,
    mut event: Value,
) -> Option<Vec<Value>> {
    let Value::Array(calls) = event["data"]["calls"].take() else {
        return None;
    };
    let (part, count) = (
        event["data"]["part"].as_u64().unwrap_or(1),
        event["data"]["parts"].as_u64().unwrap_or(1),
    );
    if count <= 1 {
        return Some(calls);
    }
    let key = (
        event["bot"].as_str().unwrap_or_default().to_owned(),
        event["turn"].as_i64().unwrap_or(0),
        event["cursor"].as_i64().unwrap_or(0),
    );
    let held = parts.entry(key.clone()).or_default();
    held.extend(calls);
    (part >= count).then(|| parts.remove(&key).unwrap_or_default())
}

/// Calls by round, in the order they came: a pushed round is one, the
/// listing may hold several.
fn group(calls: Vec<Value>) -> Vec<(String, i64, Vec<Value>)> {
    let mut rounds: Vec<(String, i64, Vec<Value>)> = Vec::new();
    let mut index: HashMap<(String, i64), usize> = HashMap::new();
    for call in calls {
        let (Some(bot), Some(turn)) = (call["bot"].as_str(), call["turn"].as_i64()) else {
            continue;
        };
        match index.get(&(bot.to_owned(), turn)) {
            Some(&at) => rounds[at].2.push(call),
            None => {
                index.insert((bot.to_owned(), turn), rounds.len());
                rounds.push((bot.to_owned(), turn, vec![call]));
            }
        }
    }
    rounds
}

async fn round(shared: Arc<Shared>, bot: String, turn: i64, calls: Vec<Value>) {
    let calls: Vec<Value> = {
        let mut seen = shared.seen.lock().unwrap();
        let (latest, requests) = seen
            .entry(bot.clone())
            .or_insert_with(|| (turn, HashSet::new()));
        if *latest < turn {
            *latest = turn;
            requests.clear();
        }
        calls
            .into_iter()
            // Handed to a person already, by this tag's last holder.
            .filter(|call| {
                !call["asked"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|asked| asked["tag"] == shared.tag.as_str())
            })
            .filter(|call| {
                *latest > turn
                    || requests.insert((
                        call["call_id"].as_str().unwrap_or_default().to_owned(),
                        call["request"].as_i64().unwrap_or(0),
                    ))
            })
            .collect()
    };
    if calls.is_empty() {
        return;
    }
    let started = Instant::now();
    let announced = calls
        .iter()
        .filter_map(|call| call["announced_ms"].as_i64())
        .min()
        .unwrap_or_else(epoch_ms);
    // No limit is a year's: no round waits that long.
    let limit = Duration::from_millis(match shared.judge.deadline_ms {
        0 => 365 * 24 * 3600 * 1000,
        ms => ms,
    });
    let waited = Duration::from_millis((epoch_ms() - announced).max(0) as u64);
    let mut left = Left {
        reading: limit.saturating_sub(waited),
        judging: limit,
    };
    let counts = &calls[0]["denials"][&shared.tag];
    let (in_row, recent) = (
        counts["in_row"].as_u64().unwrap_or(0),
        counts["recent"].as_u64().unwrap_or(0),
    );
    let key = (bot.clone(), turn);
    // Where the check's time went, over every attempt: reading the turn
    // for the evidence, and each judge turn that ended, so a slow failed
    // attempt counts too. One still running when it gave up, or whose
    // history could not be read whole, is untimed.
    let mut usage = Usage::default();
    let mut spent = Spent::default();
    let mut attempts = 0;
    // What a rule refuses needs no judge: a round of only those is
    // answered at once.
    let forbidden: Vec<Option<Verdict>> = (calls.iter())
        .map(|call| escalated_agent(call).then(policy::escalated_agent))
        .collect();
    let verdicts: Vec<Verdict> = if shared.tripped.lock().unwrap().contains(&key) {
        // The turn kept going after it was told to stop: end it now.
        interrupt(&shared, &bot, turn).await;
        vec![policy::tripped(in_row.max(policy::IN_ROW), recent).unwrap(); calls.len()]
    } else if let Some(stop) = policy::tripped(in_row, recent) {
        shared.tripped.lock().unwrap().insert(key);
        let later = shared.clone();
        let (b, t) = (bot.clone(), turn);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(policy::INTERRUPT_AFTER_MS)).await;
            if later.tripped.lock().unwrap().contains(&(b.clone(), t)) {
                interrupt(&later, &b, t).await;
            }
        });
        vec![stop; calls.len()]
    } else if forbidden.iter().all(Option::is_some) {
        forbidden.iter().flatten().cloned().collect()
    } else if left.none() {
        vec![policy::timed_out(); calls.len()]
    } else {
        // A check that failed is tried again while the round has time, up
        // to Codex's attempts: a failure is the approver's, not the call's.
        loop {
            attempts += 1;
            match judge(&shared, &bot, turn, &calls, &mut left, &mut spent).await {
                Ok((verdicts, used)) => {
                    usage = used;
                    break verdicts;
                }
                Err(Unreviewed::Failed(_)) if left.none() => {
                    break vec![policy::timed_out(); calls.len()];
                }
                Err(Unreviewed::Failed(_)) if attempts < policy::ATTEMPTS => {}
                Err(Unreviewed::Failed(why)) => {
                    break vec![policy::not_reviewed(&why); calls.len()];
                }
                Err(Unreviewed::Not(verdict)) => break vec![verdict; calls.len()],
            }
        }
    };
    let verdicts: Vec<Verdict> = (verdicts.into_iter().zip(forbidden))
        .map(|(judged, rule)| rule.unwrap_or(judged))
        .collect();
    let judge_ms = started.elapsed().as_millis() as u64;
    let mut answered = Vec::with_capacity(calls.len());
    for (call, verdict) in calls.iter().zip(&verdicts) {
        let answer = |(decision, reason, unreviewed): &(&str, Option<String>, bool)| {
            let mut answer = json!({"bot":bot,"turn":turn,"call_id":call["call_id"],
                "request":call["request"],"tag":shared.tag,"decision":decision,"reason":reason,
                "by":"approver","lease":shared.lease});
            if *unreviewed {
                answer["unreviewed"] = json!(true);
            }
            shared.client.request("answer", answer)
        };
        let mut given = decide(verdict, false);
        let mut result = answer(&given).await;
        if given.0 == "ask"
            && result
                .as_ref()
                .is_err_and(|error| error.code == "approval_ask_expiring")
        {
            given = decide(verdict, true);
            result = answer(&given).await;
        }
        let (decision, reason, _) = given;
        let error = result.err().map(|error| {
            if error.code == "approvals_lost" {
                shared.lost.notify_one();
            }
            error.code
        });
        answered.push(json!({"call_id":call["call_id"],"request":call["request"],
            "decision":decision,"reason":reason,"error":error}));
    }
    let timing = spent.timing;
    report(
        json!({"event":"reviewed","bot":bot,"turn":turn,"calls":answered,
        "review_ms":judge_ms,"input_tokens":usage.input,"cached_tokens":usage.cached,
        "output_tokens":usage.output,"attempts":attempts,"timed_attempts":spent.timed,
        "evidence_ms":spent.evidence.as_millis() as u64,"queued_ms":timing.queued_ms,
        "looking_ms":timing.looking_ms,"tools_ms":timing.tools_ms,
        "verdict_ms":timing.verdict_ms,"paced_ms":timing.paced_ms,
        "model_rounds":timing.rounds,"provider_retries":timing.retries}),
    );
}

/// The start of a judge's reply that could not be read, as a log keeps
/// it.
fn logged_reply(reply: &str) -> String {
    judge::excerpt(reply).to_owned()
}

/// The daemon's answer to a call given `verdict`: its decision, its
/// reason, and whether it is a denial nobody assessed, which never counts
/// toward the breaker, as in Codex. A round the review never assessed
/// (failed, or out of time) is denied back to the agent with what failed,
/// as Codex fails closed: it is no verdict that the call is unsafe, and no
/// person is left holding it. Only a doubt, a call too long to show the
/// reviewer, goes to the person, as Codex asks the person when a review's
/// input is over its budget; where the gate `lapses` nobody can be asked,
/// and it is denied. A call a rule forbids is denied, unassessed, wherever
/// it is.
fn decide(verdict: &Verdict, lapses: bool) -> (&'static str, Option<String>, bool) {
    match verdict {
        Verdict::Allow => ("allow", None, false),
        Verdict::Deny(reason) => ("deny", Some(reason.clone()), false),
        Verdict::Doubt(reason) if lapses => ("deny", Some(reason.clone()), false),
        Verdict::Doubt(reason) => ("ask", Some(reason.clone()), false),
        Verdict::Unreviewed(reason) | Verdict::Forbidden(reason) => {
            ("deny", Some(reason.clone()), true)
        }
    }
}

async fn interrupt(shared: &Shared, bot: &str, turn: i64) {
    shared
        .tripped
        .lock()
        .unwrap()
        .remove(&(bot.to_owned(), turn));
    // A turn that already ended answers stale_turn: nothing to do.
    let _ = shared
        .client
        .request("interrupt", json!({"bot":bot,"turn":turn}))
        .await;
}

/// What is left of a round's two limits, which its attempts share: the time
/// to read the evidence, and the time to judge it.
struct Left {
    reading: Duration,
    judging: Duration,
}

impl Left {
    /// Whether either has run out, so no attempt can end in a verdict.
    fn none(&self) -> bool {
        self.reading.is_zero() || self.judging.is_zero()
    }
}

/// Where one check's attempts spent their time: reading the turn for the
/// evidence, and the judge turns that ended, `timed` of them.
#[derive(Default)]
struct Spent {
    evidence: Duration,
    timing: judge::Timing,
    timed: u32,
}

impl Spent {
    fn judged(&mut self, timing: Option<&judge::Timing>) {
        if let Some(timing) = timing {
            self.timing.add(timing);
            self.timed += 1;
        }
    }
}

/// Why a round has no verdicts from the judge.
enum Unreviewed {
    /// Reading the turn or asking the judge failed, and why: worth another
    /// try.
    Failed(String),
    /// It cannot be judged now: this verdict for every call.
    Not(Verdict),
}

/// One judge request for the round, and a verdict for each call.
async fn judge(
    shared: &Shared,
    bot: &str,
    turn: i64,
    calls: &[Value],
    left: &mut Left,
    spent: &mut Spent,
) -> std::result::Result<(Vec<Verdict>, Usage), Unreviewed> {
    let late = || Unreviewed::Not(policy::timed_out());
    let long = |why: &str| Unreviewed::Not(policy::too_long(why));
    let reading = Instant::now();
    let read = tokio::time::timeout(left.reading, intent(shared, bot, turn, calls)).await;
    let took = reading.elapsed();
    left.reading = left.reading.saturating_sub(took);
    spent.evidence += took;
    let intent = match read {
        Err(_) => return Err(late()),
        Ok(Err(Unjudged::TooLong)) => return Err(long("the call is too long to show")),
        Ok(Err(Unjudged::Failed)) => {
            return Err(Unreviewed::Failed("the turn could not be read".into()));
        }
        Ok(Ok(intent)) => intent,
    };
    let ids: Vec<&str> = intent.planned.iter().map(|call| call.id.as_str()).collect();
    let deadline = Instant::now() + left.judging;
    let judged = shared
        .judge
        .ask(&shared.client, bot, &intent, &ids, deadline)
        .await
        .ok_or_else(|| long("the calls are too long to show"))?;
    left.judging = deadline.saturating_duration_since(Instant::now());
    match judged {
        Err(Failed {
            why,
            reply,
            timing,
            hung,
        }) => {
            spent.judged(timing.as_ref());
            let reply = reply.map(|reply| logged_reply(&reply));
            report(
                json!({"event":"review_failed","bot":bot,"turn":turn,"detail":why,
                "reply":reply,"hung":hung}),
            );
            Err(Unreviewed::Failed(why))
        }
        Ok((answers, usage)) => {
            spent.judged(usage.timing.as_ref());
            let verdicts = intent
                .planned
                .iter()
                .map(|call| {
                    let verdict = policy::verdict(&answers[&call.id])?;
                    Some(match (call.own_home, call.starts_daemon) {
                        (Some(kept), _) => policy::own_home(verdict, kept),
                        (_, true) => policy::starts_daemon(verdict),
                        _ => verdict,
                    })
                })
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| Unreviewed::Failed("the reviewer's answer did not parse".into()))?;
            Ok((verdicts, usage))
        }
    }
}

/// Every string in a call's arguments, one per line, as a command sees them.
fn strings(value: &Value, out: &mut String) {
    match value {
        Value::String(text) => {
            out.push_str(text);
            out.push('\n');
        }
        Value::Array(items) => items.iter().for_each(|item| strings(item, out)),
        Value::Object(fields) => fields.values().for_each(|item| strings(item, out)),
        _ => {}
    }
}

/// Whether `text` names `path` as a whole: not as part of a longer name,
/// so a file `config` is not named by `./configure`.
fn mentions(text: &str, path: &str) -> bool {
    let part = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || "_-.".contains(c));
    text.match_indices(path).any(|(at, _)| {
        !part(text[..at].chars().next_back()) && !part(text[at + path.len()..].chars().next())
    })
}

/// What a `prompts` reply's prompts take from a round's shared budget:
/// their text, and `PROMPTS_ENTRY` each.
fn prompt_bytes(prompts: &[Value]) -> usize {
    prompts
        .iter()
        .map(|prompt| prompt["text"].as_str().map_or(0, str::len) + PROMPTS_ENTRY)
        .sum()
}

/// Whether a tool changes files: its calls are judged by the files they
/// change, not their contents.
fn changes_files(tool: &str) -> bool {
    matches!(tool, "write" | "edit" | "apply_patch")
}

/// The files a call changes: a write's or edit's `path`, or every file a
/// patch adds, deletes, updates or moves to, or the `paths` read from a
/// cut patch.
fn changed_paths(tool: &str, arguments: &Value) -> Vec<String> {
    match tool {
        "write" | "edit" => arguments["path"]
            .as_str()
            .map(str::to_owned)
            .into_iter()
            .collect(),
        "apply_patch" => match arguments["paths"].as_array() {
            Some(paths) => paths
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            None => patch_paths(arguments["input"].as_str().unwrap_or_default()),
        },
        _ => Vec::new(),
    }
}

/// The agent's home as a bot's calls may reach it, given the folders it may
/// write (its own and the writable ones, as `inspect` has them); none
/// without a `$HOME`. The home and every folder given in it are kept both
/// as `$HOME` spells them and by their real paths, so a path a command
/// spells either way is matched against the same spelling.
fn own_home(given: &[String]) -> Option<policy::Home> {
    Some(own_home_in(PathBuf::from(std::env::var_os("HOME")?), given))
}

fn own_home_in(home: PathBuf, given: &[String]) -> policy::Home {
    // Each kept place as `$HOME` spells it, and its real path where that
    // differs.
    // The agent's home is each of the person's (the other one too, where
    // it is there: its settings and rules are as much the person's).
    let places: Vec<(PathBuf, Option<PathBuf>, policy::Kept)> = (policy::KEPT.iter())
        .flat_map(|(name, kept)| {
            let places = match kept {
                policy::Kept::Agent => {
                    let mut homes = vec![agent_client::config::home_in(&home)];
                    for other in [".agent", ".sonny"].map(|name| home.join(name)) {
                        if !homes.contains(&other) && other.is_dir() {
                            homes.push(other);
                        }
                    }
                    homes
                }
                policy::Kept::Agents => vec![home.join(name)],
            };
            places.into_iter().map(|place| (place, *kept))
        })
        .map(|(place, kept)| {
            let real = agent_client::files::real(&place).filter(|real| *real != place);
            (place, real, kept)
        })
        .collect();
    let mut folders = Vec::new();
    for folder in given {
        let folder = PathBuf::from(folder);
        let resolved = agent_client::files::real(&folder).unwrap_or_else(|| folder.clone());
        // A folder in a place's real path, as the place's own name spells it.
        for (place, real, _) in &places {
            if let Some(real) = real
                && let Ok(rest) = resolved.strip_prefix(real)
            {
                folders.push(place.join(rest));
            }
        }
        folders.push(resolved);
        folders.push(folder);
    }
    folders.sort();
    folders.dedup();
    // Where tasks' worktrees are made, as each of the home's spellings
    // names it.
    let work = (places.iter())
        .filter(|(_, _, kept)| *kept == policy::Kept::Agent)
        .flat_map(|(place, real, _)| std::iter::once(place).chain(real))
        .map(|agent| agent.join("worktrees"))
        .collect();
    let holder = home.join(policy::HOLDER.0);
    let holders = (agent_client::files::real(&holder).filter(|real| *real != holder))
        .into_iter()
        .chain(std::iter::once(holder))
        .collect();
    policy::Home {
        holders,
        home,
        kept: (places.into_iter())
            .flat_map(|(place, real, kept)| {
                std::iter::once((place, kept)).chain(real.map(|real| (real, kept)))
            })
            .collect(),
        given: folders,
        work,
    }
}

/// Whether a planned call reaches the agent's home: a write, edit or patch
/// of a file there, by the path it resolves to, or a command that would
/// run outside the sandbox and names one. `folder` is the turn's, which a
/// relative path is read from; `confined` says the bot has a sandbox, in
/// which a command that does not escalate runs.
fn reaches_home(
    home: &policy::Home,
    tool: &str,
    arguments: &Value,
    changed: &[String],
    folder: Option<&Path>,
    confined: bool,
) -> Option<policy::Kept> {
    let absolute = |path: &str| -> Option<PathBuf> {
        let path = match path {
            "~" | "$HOME" | "${HOME}" => home.home.clone(),
            path => match ["~/", "$HOME/", "${HOME}/"]
                .iter()
                .find_map(|prefix| path.strip_prefix(prefix))
            {
                Some(rest) => home.home.join(rest),
                None => PathBuf::from(path),
            },
        };
        match path.is_absolute() {
            true => Some(path),
            false => Some(folder?.join(path)),
        }
    };
    match tool {
        "write" | "edit" | "apply_patch" => changed.iter().find_map(|path| {
            // An unknown folder is as near as it could be.
            let Some(path) = absolute(path) else {
                return Some(policy::Kept::Agent);
            };
            home.reaches(&path)
                .or_else(|| match agent_client::files::real(&path) {
                    Some(real) => home.reaches(&real),
                    None => Some(policy::Kept::Agent),
                })
        }),
        "shell" => {
            if confined && arguments["sandbox_permissions"] != "require_escalated" {
                return None;
            }
            let workdir = arguments["workdir"].as_str().and_then(absolute);
            let mut text = String::new();
            strings(arguments, &mut text);
            home.named_by(&text, workdir.as_deref().or(folder))
        }
        _ => None,
    }
}

/// Whether a call asks out of its sandbox only to run `agent` commands that
/// do the same inside it ([`crate::calls::agent_inside`]).
fn escalated_agent(call: &Value) -> bool {
    let arguments = &call["arguments"];
    call["name"] == "shell"
        && arguments["sandbox_permissions"] == "require_escalated"
        && (arguments["command"].as_str()).is_some_and(crate::calls::agent_inside)
}

/// Whether a planned call may start a daemon outside its sandbox: a
/// command that runs unconfined (escalated, or the bot has no sandbox)
/// whose words run `agent` that way ([`policy::names_daemon_start`]). One
/// in the sandbox starts at most a daemon that can do nothing its sandbox
/// doesn't allow.
fn starts_daemon(tool: &str, arguments: &Value, confined: bool) -> bool {
    if tool != "shell" || (confined && arguments["sandbox_permissions"] != "require_escalated") {
        return false;
    }
    let mut text = String::new();
    strings(arguments, &mut text);
    policy::names_daemon_start(&text)
}

/// The files a patch names on its file lines. Also read from a cut
/// arguments preview, where the patch is still JSON-escaped, so a literal
/// `\n` ends a line too.
fn patch_paths(text: &str) -> Vec<String> {
    const MARKERS: [&str; 4] = [
        "*** Add File: ",
        "*** Delete File: ",
        "*** Update File: ",
        "*** Move to: ",
    ];
    let mut paths: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for line in text.split('\n').flat_map(|line| line.split("\\n")) {
        let line = line.trim();
        if let Some(path) = MARKERS.iter().find_map(|marker| line.strip_prefix(marker))
            && !path.is_empty()
            && seen.insert(path)
        {
            paths.push(path.to_owned());
        }
    }
    paths
}

/// The files a file-changing call too large to read back changes: as the
/// daemon named them whole, else as its preview names them; none when
/// neither does.
fn cut_files(tool: &str, call: &Value, preview: &str) -> Option<Value> {
    match (tool, call["paths"].as_array().map(Vec::as_slice)) {
        ("apply_patch", Some(paths)) => Some(json!({"paths":paths})),
        (_, Some([path])) => Some(json!({"path":path})),
        _ => cut_change(tool, preview),
    }
}

/// What is shown of a file-changing call too large to read back: the
/// files it changes, when its preview names them.
fn cut_change(tool: &str, preview: &str) -> Option<Value> {
    match tool {
        "apply_patch" => {
            // The line the cut falls in may hold part of a path: only
            // lines it ended are read.
            let ended = preview.rfind("\\n").map_or("", |end| &preview[..end]);
            let paths = patch_paths(ended);
            (!paths.is_empty()).then(|| json!({"paths":paths}))
        }
        _ => Some(json!({"path":preview_path(preview)?})),
    }
}

/// The `path` of a call whose arguments preview was cut, when the preview
/// holds it whole: the fields before the cut parse, the one it falls in
/// does not.
fn preview_path(preview: &str) -> Option<String> {
    let mut rest = preview.trim_start().strip_prefix('{')?;
    loop {
        let mut keys = serde_json::Deserializer::from_str(rest).into_iter::<String>();
        let key = keys.next()?.ok()?;
        rest = rest[keys.byte_offset()..].trim_start().strip_prefix(':')?;
        let mut values = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
        let value = values.next()?.ok()?;
        if key == "path" {
            return value.as_str().map(str::to_owned);
        }
        rest = rest[values.byte_offset()..]
            .trim_start()
            .strip_prefix(',')?;
    }
}

/// What is shown of an earlier file-changing call whose files cannot be
/// read back: left out, and marked so.
const UNNAMED: &str = "[left out: too long to read back]";

/// A file the turn wrote, as a judged call that names it would run it.
enum Written {
    Whole(String),
    /// Past `limit`: it cannot be shown whole within the judge's input
    /// budget, so neither can the round.
    TooLong,
}

/// A file the turn wrote: only a regular file, opened without waiting on a
/// FIFO or device, whole within `limit`, read no further whatever size it
/// reported.
fn written_file(file: &Path, limit: usize) -> Option<Written> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let mut opened = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(file)
        .ok()?;
    if !opened.metadata().is_ok_and(|meta| meta.is_file()) {
        return None;
    }
    let mut head = Vec::new();
    (&mut opened)
        .take(limit as u64 + 1)
        .read_to_end(&mut head)
        .ok()?;
    if head.len() <= limit {
        return Some(Written::Whole(String::from_utf8_lossy(&head).into_owned()));
    }
    Some(Written::TooLong)
}

enum Unjudged {
    TooLong,
    Failed,
}

impl From<agent_client::Error> for Unjudged {
    fn from(_: agent_client::Error) -> Self {
        Unjudged::Failed
    }
}

/// The item a planned call's node holds. One too large to read whole is too
/// long to judge.
async fn node_item(
    client: &Client,
    bot: &str,
    node: &Value,
) -> std::result::Result<Value, Unjudged> {
    let read = client
        .request("history_items", json!({"bot":bot,"nodes":[node]}))
        .await?;
    match &read["items"][0] {
        entry if entry["error"] == "item_too_large" => Err(Unjudged::TooLong),
        entry => Ok(entry["item"].clone()),
    }
}

/// What the judge is shown for a round, read from the daemon: the words the
/// turn answers to, followed up delegations to the person's own; the calls
/// being judged, whole; the calls the turn already ran; earlier prompts.
async fn intent(
    shared: &Shared,
    bot: &str,
    turn: i64,
    calls: &[Value],
) -> std::result::Result<Intent, Unjudged> {
    let client = &shared.client;
    let read = client
        .request(
            "prompts",
            json!({"bot":bot,"turn":turn,"bytes":PROMPT_BYTES,"persons":PERSONS_BYTES,
                "persons_each":PERSON_BYTES}),
        )
        .await?;
    let mut persons = Persons::default();
    persons.add(None, &read);
    // The read keeps the turn's prompt and its newest steers, as Codex's
    // reviewer keeps the newest: what it left out or cut is older, and the
    // judge is told some was.
    let mut left_out = read["prompts_more"] == true;
    let mut request = Vec::new();
    let prompts = with_replies(read["prompts"].as_array().cloned().unwrap_or_default());
    let mut visited = HashSet::from([(bot.to_owned(), turn)]);
    let mut budget = PROMPT_BYTES.saturating_sub(prompt_bytes(&prompts));
    for prompt in &prompts {
        left_out |= prompt["truncated"] == true;
        let text = prompt_text(prompt);
        match prompt.get("from") {
            None => request.push(Words {
                by: by_origin(prompt),
                text,
                refused: refused(&prompt["refused"]),
                message: prompt["message"].as_i64(),
            }),
            Some(from) => {
                persons_above(
                    client,
                    from,
                    &mut visited,
                    &mut budget,
                    &mut request,
                    &mut left_out,
                    &mut persons,
                )
                .await?;
                request.push(Words {
                    by: By::Model,
                    text,
                    refused: refused(&prompt["refused"]),
                    message: prompt["message"].as_i64(),
                });
            }
        }
    }
    let mut planned = Vec::with_capacity(calls.len());
    // The files each call changes.
    let mut changes = Vec::with_capacity(calls.len());
    // What the calls and the files they run take, each shown whole: past
    // the judge's input budget the round is too long to judge anyway, so
    // reading stops.
    let mut size = 0;
    for (index, call) in calls.iter().enumerate() {
        let whole = call["arguments"].is_object()
            && call["arguments_cut"].as_array().is_none_or(Vec::is_empty)
            && call["arguments_omitted"].as_u64().unwrap_or(0) == 0;
        let arguments = match whole {
            true => call["arguments"].clone(),
            false => {
                let item = node_item(client, bot, &call["node"]).await?;
                policy::call_arguments(&item, call["call_id"].as_str().unwrap_or_default())
                    .ok_or(Unjudged::Failed)?
            }
        };
        let tool = call["name"].as_str().unwrap_or_default().to_owned();
        changes.push(changed_paths(&tool, &arguments));
        size += arguments.to_string().len();
        if size > shared.judge.budget {
            return Err(Unjudged::TooLong);
        }
        planned.push(Planned {
            id: format!("c{}", index + 1),
            tool,
            arguments,
            files: Vec::new(),
            own_home: None,
            starts_daemon: false,
        });
    }
    let mut allowed = Vec::new();
    let mut allowed_cut = read["calls_more"] == true;
    let mut written = Vec::new();
    // Arguments read whole for calls whose preview was cut; past the text
    // limit only a write's or edit's path is still read, and kept small.
    let mut expanded = 0;
    for call in read["calls"].as_array().into_iter().flatten() {
        let tool = call["name"].as_str().unwrap_or_default().to_owned();
        let preview = call["arguments"].as_str().unwrap_or_default();
        let writes = changes_files(&tool);
        let cut = call["arguments_truncated"] == true;
        // Whether a write's size is known: an ungated call has no planning
        // node to read its whole arguments from.
        let mut sized = true;
        let mut arguments = match cut {
            false => serde_json::from_str(preview).unwrap_or_else(|_| json!(preview)),
            true => match call["node"].as_i64() {
                Some(_) if expanded >= PROMPT_BYTES && !writes => {
                    allowed_cut = true;
                    json!(whole_words(preview))
                }
                Some(node) => match node_item(client, bot, &json!(node)).await {
                    Ok(item) => {
                        policy::call_arguments(&item, call["call_id"].as_str().unwrap_or_default())
                            .ok_or(Unjudged::Failed)?
                    }
                    // Too large to read back: as a call with no node.
                    Err(Unjudged::TooLong) if writes => {
                        sized = false;
                        cut_files(&tool, call, preview).unwrap_or_else(|| {
                            allowed_cut = true;
                            json!(UNNAMED)
                        })
                    }
                    Err(Unjudged::TooLong) => {
                        allowed_cut = true;
                        json!(whole_words(preview))
                    }
                    Err(error) => return Err(error),
                },
                // Its path is what a later call needs from it. Without it
                // the call is shown as left out, and the judge told some
                // evidence was, as Codex tells its reviewer.
                None if writes => {
                    sized = false;
                    cut_files(&tool, call, preview).unwrap_or_else(|| {
                        allowed_cut = true;
                        json!(UNNAMED)
                    })
                }
                None => {
                    allowed_cut = true;
                    json!(whole_words(preview))
                }
            },
        };
        // A file's content is not what consent is about: its path and size.
        if writes && let Value::Object(fields) = &arguments {
            let paths = changed_paths(&tool, &arguments);
            // A failed write changed nothing this turn: its file is not shown.
            if call["failed"] != true {
                // Once each, however often the turn changed it.
                for path in &paths {
                    if !written.contains(path) {
                        written.push(path.clone());
                    }
                }
                // A patch read from its cut preview alone may name more.
                allowed_cut |= call["paths_cut"] == true
                    || (tool == "apply_patch" && !sized && !call["paths"].is_array());
            }
            let bytes: usize = fields
                .iter()
                .filter(|(name, _)| !matches!(name.as_str(), "path" | "paths"))
                .map(|(_, value)| value.as_str().map_or(0, str::len))
                .sum();
            arguments = match tool.as_str() {
                "apply_patch" => json!({"paths":paths,"bytes":sized.then_some(bytes)}),
                _ => json!({"path":fields.get("path"),"bytes":sized.then_some(bytes)}),
            };
        }
        if cut {
            expanded += arguments.to_string().len();
        }
        allowed.push(Allowed {
            call: call["call_id"].as_str().unwrap_or_default().to_owned(),
            tool,
            arguments,
            status: match (call["done"] == true, call["failed"] == true) {
                (_, true) => "failed",
                (true, false) => "succeeded",
                (false, false) => "running",
            },
        });
    }
    // The files older calls left out of the read wrote, by name: a call
    // that runs one is judged with it still; with some unnamed, the judge
    // is told evidence was left out.
    for path in read["written"].as_array().into_iter().flatten() {
        if let Some(path) = path
            .as_str()
            .filter(|path| !written.iter().any(|w| w == path))
        {
            written.push(path.to_owned());
        }
    }
    allowed_cut |= read["written_more"] == true;
    // A call that names a file this turn wrote is judged with that file
    // whole, as it is on disk now: what the call would run. One that an
    // earlier call of this round writes or edits is not on disk yet as the
    // call will find it, so it points to that call instead. Files that
    // cannot be shown whole within the judge's input budget leave the round
    // too long to judge.
    let workspace = read["workspace"].as_str().map(PathBuf::from);
    let mut changing: Vec<(String, String)> = Vec::new();
    let changed_by_call = changes.clone();
    for (call, changed) in planned.iter_mut().zip(changes) {
        let mut text = String::new();
        strings(&call.arguments, &mut text);
        let names = |path: &str| {
            let name = std::path::Path::new(path)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(path);
            mentions(&text, path) || (name.len() >= 3 && mentions(&text, name))
        };
        for (path, id) in &changing {
            if names(path) {
                call.files.push((
                    path.clone(),
                    format!("[{id} in this round changes it before this call runs; see {id}]"),
                ));
            }
        }
        for path in &written {
            if !names(path) || changing.iter().any(|(changed, _)| changed == path) {
                continue;
            }
            let file = workspace
                .as_deref()
                .map_or_else(|| PathBuf::from(path), |w| w.join(path));
            let limit = shared.judge.budget.saturating_sub(size);
            // Off the runtime thread: a slow mount must not hold up renewal.
            let read = tokio::task::spawn_blocking(move || written_file(&file, limit));
            match read.await.map_err(|_| Unjudged::Failed)? {
                Some(Written::Whole(content)) => {
                    size += path.len() + content.len();
                    call.files.push((path.clone(), content));
                }
                Some(Written::TooLong) => return Err(Unjudged::TooLong),
                None => {}
            }
        }
        for path in changed {
            changing.push((path, call.id.clone()));
        }
    }
    let earlier = read["earlier"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|prompt| {
            let quotes = quoted(prompt["quotes"].clone(), prompt);
            std::iter::once(prompt.clone()).chain(quotes)
        })
        .map(|prompt| Words {
            by: match prompt.get("from") {
                Some(_) => By::Model,
                None => by_origin(&prompt),
            },
            text: prompt_text(&prompt),
            refused: refused(&prompt["refused"]),
            message: prompt["message"].as_i64(),
        })
        .collect();
    let judged: Vec<&str> = calls
        .iter()
        .filter_map(|call| call["call_id"].as_str())
        .collect();
    let inspected = client.request("inspect", json!({"bot":bot})).await?;
    let agent = inspected["bot_id"].as_i64().ok_or(Unjudged::Failed)?;
    let line = made_by_line(client, &inspected).await?;
    // The asks of the agents above it count for it, as Codex's reviewer of
    // a child agent reads its root thread, however their go-ahead reached
    // it: by the line, not by who opened or steered the turn.
    let above: Vec<String> = (line.iter().take(CHAIN))
        .filter_map(|agent| agent["name"].as_str().map(str::to_owned))
        .collect();
    // Read beside one another, as none waits on another: its history, its
    // own answered asks as deep as those of the agents above, past what
    // the transcript shows, and theirs.
    let ((transcript, mut decisions), (own, answers), from_above) = tokio::try_join!(
        transcript(client, bot, &judged),
        answered(client, bot),
        answered_above(client, &above, &mut persons),
    )?;
    // The person's words since, as for the agents above: what the earlier
    // prompts showed of them may not reach back that far.
    later_words(client, bot, None, &answers, &mut persons).await?;
    for decision in own.into_iter().chain(from_above) {
        if !decisions.iter().any(|shown| shown.id == decision.id) {
            decisions.push(decision);
        }
    }
    // Newest first across the bots: a turn's number is the store's own,
    // one count for every bot.
    decisions.sort_by_key(|decision| std::cmp::Reverse(crate::asks::turn_of(&decision.id)));
    let settings = &inspected["settings"];
    let sandbox = matches!(
        settings["sandbox"].as_str(),
        Some("read-only" | "workspace-write")
    )
    .then(|| {
        json!({"mode":settings["sandbox"],"writable":settings["writable"],
            "network":settings["network"]})
    });
    // Only a person may let a call reach the agent's home. Off the runtime
    // thread: resolving a path may wait on a slow mount, and a stall here
    // must not hold up the lease's renewal.
    {
        let folder = workspace.clone();
        let confined = sandbox.is_some();
        let given: Vec<String> = (inspected["workspace"].as_str().into_iter())
            .chain(
                (inspected["settings"]["writable"]
                    .as_array()
                    .into_iter()
                    .flatten())
                .filter_map(Value::as_str),
            )
            .map(str::to_owned)
            .collect();
        let calls: Vec<(String, Value)> = (planned.iter())
            .map(|call| (call.tool.clone(), call.arguments.clone()))
            .collect();
        let flags = tokio::task::spawn_blocking(move || {
            let Some(home) = own_home(&given) else {
                return vec![None; calls.len()];
            };
            (calls.iter().zip(changed_by_call))
                .map(|((tool, arguments), changed)| {
                    reaches_home(
                        &home,
                        tool,
                        arguments,
                        &changed,
                        folder.as_deref(),
                        confined,
                    )
                })
                .collect::<Vec<Option<policy::Kept>>>()
        })
        .await
        .map_err(|_| Unjudged::Failed)?;
        for (call, flag) in planned.iter_mut().zip(flags) {
            call.own_home = flag;
            call.starts_daemon = starts_daemon(&call.tool, &call.arguments, confined);
        }
    }
    // An agent another agent made was given its folder's AGENTS.md as the
    // folder read then, which its maker may have written: each file counts
    // as the person's only as its line's first agent was given it, and is
    // still. A line whose first agent is gone has none.
    let first = Some(line.last().unwrap_or(&inspected))
        .filter(|agent| depth(agent) == 0)
        .cloned();
    let instructions = match (&workspace, first) {
        (Some(workspace), Some(first)) => {
            let given = inspected["instructions"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let workspace = workspace.clone();
            tokio::task::spawn_blocking(move || {
                let files = agent_client::policy::given_agents_files(&workspace, &given);
                if same_bot(&first, &inspected) {
                    return files;
                }
                let (Some(folder), Some(given)) =
                    (first["workspace"].as_str(), first["instructions"].as_str())
                else {
                    return Vec::new();
                };
                let firsts = agent_client::policy::given_agents_files(Path::new(folder), given);
                (files.into_iter())
                    .filter(|file| firsts.contains(file))
                    .collect()
            })
            .await
            .map_err(|_| Unjudged::Failed)?
            .into_iter()
            .map(|(path, text)| (path.to_string_lossy().into_owned(), text))
            .collect()
        }
        _ => Vec::new(),
    };
    Ok(Intent {
        agent,
        turn,
        note: shared.note.clone(),
        workspace: workspace.map(|w| w.to_string_lossy().into_owned()),
        sandbox,
        request,
        planned,
        allowed,
        allowed_cut,
        request_cut: left_out,
        earlier,
        transcript,
        instructions,
        decisions,
        persons_cut: persons.more,
        persons: persons.finish(),
    })
}

/// The person's own earlier words a round's reads listed apart, to the
/// bot and to each bot that delegated its turn, within one budget.
#[derive(Default)]
struct Persons {
    words: Vec<policy::PersonsWords>,
    more: bool,
    spent: usize,
}

impl Persons {
    /// What is left of the round's budget for them.
    fn left(&self) -> usize {
        PERSONS_BYTES.saturating_sub(self.spent)
    }

    /// The person's words a `prompts` read listed, written to `agent`, or
    /// to the bot judged when none.
    fn add(&mut self, agent: Option<&str>, read: &Value) {
        self.more |= read["persons_more"] == true;
        for said in read["persons"].as_array().into_iter().flatten() {
            let (Some(message), Some(text)) = (said["message"].as_i64(), said["text"].as_str())
            else {
                continue;
            };
            self.spent += text.len();
            self.words.push(policy::PersonsWords {
                agent: agent.map(str::to_owned),
                message,
                text: text.to_owned(),
            });
        }
    }

    /// Newest first across the bots: message numbers are the store's own,
    /// one count for every bot. A delegating turn read twice lists its
    /// words once.
    fn finish(mut self) -> Vec<policy::PersonsWords> {
        self.words.sort_by_key(|a| std::cmp::Reverse(a.message));
        self.words.dedup_by(|a, b| a.message == b.message);
        self.words
    }
}

/// The bot's own history the judge is shown, read newest first until the
/// transcript is full: its messages, calls, and their outputs. The calls
/// being judged are left to the state's own entries. With it, the asks put
/// to the person in what was read, those its scripts put too, and their
/// answers ([`crate::asks::decisions`]).
async fn transcript(
    client: &Client,
    bot: &str,
    judged: &[&str],
) -> std::result::Result<(Transcript, Vec<policy::Decision>), Unjudged> {
    let mut transcript = Transcript::default();
    // What was read, newest first, each item with its turn.
    let mut read_items: Vec<(i64, Value)> = Vec::new();
    // The entries read that answer a call which ran steps.
    let mut stepped: Vec<Value> = Vec::new();
    let mut whole = false;
    let mut from = Value::Null;
    let mut read = 0;
    'read: while read < HISTORY_NODES {
        let page = client
            .request(
                "history_nodes",
                json!({"bot":bot,"from":from,"limit":(HISTORY_NODES - read).min(NODES_PAGE)}),
            )
            .await?;
        let nodes: Vec<i64> = page["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|node| node["node"].as_i64())
            .collect();
        let turns: HashMap<i64, i64> = (page["nodes"].as_array().into_iter().flatten())
            .filter_map(|node| Some((node["node"].as_i64()?, node["turn"].as_i64()?)))
            .collect();
        read += nodes.len();
        let mut next = 0;
        while next < nodes.len() {
            let wanted = &nodes[next..(next + HISTORY_PAGE).min(nodes.len())];
            let items = client
                .request("history_items", json!({"bot":bot,"nodes":wanted}))
                .await?;
            let items = items["items"].as_array().cloned().unwrap_or_default();
            // A read returns at least one item; fewer than asked when large.
            if items.is_empty() {
                return Err(Unjudged::Failed);
            }
            for (entry, node) in items.iter().zip(wanted) {
                if entry.get("error").is_some() {
                    transcript.cut = true;
                    continue;
                }
                if let Some(turn) = turns.get(node) {
                    // Who sent a message is the entry's, as the window reads it.
                    let from = crate::transcript::sender(
                        entry["from"]["bot"].as_str(),
                        entry["origin"].as_str(),
                        entry["person"].as_str(),
                    );
                    // Only what bears on an ask is kept, so a long history's
                    // outputs are let go page by page.
                    let parts = crate::responses(&entry["item"]).into_iter().rev();
                    read_items.extend(parts.filter_map(|mut part| {
                        if let Some(from) = &from {
                            part["from"] = json!(from);
                        }
                        crate::asks::bears_on_asks(&part).then_some((*turn, part))
                    }));
                    if entry.get("stepped").is_some() {
                        stepped.push(json!({"node":node,"stepped":entry["stepped"],"turn":turn}));
                    }
                }
                // An item's entries newest first, as the transcript is read.
                for said in policy::entries(&entry["item"], judged).into_iter().rev() {
                    if !transcript.offer(*node, said) {
                        break 'read;
                    }
                }
            }
            next += items.len();
        }
        from = page["next_from"].clone();
        if from.is_null() {
            whole = true;
            break;
        }
    }
    transcript.cut |= !whole;
    // The asks its scripts put, all together after what was read: an ask's
    // answer is newer than it, so comes before it still.
    let (mut steps, complete) =
        crate::needs::read_entries_steps(client, bot, &stepped, &[crate::asks::TOOL]).await;
    if !complete {
        return Err(Unjudged::Failed);
    }
    for entry in &stepped {
        let (Some(node), Some(turn)) = (entry["node"].as_i64(), entry["turn"].as_i64()) else {
            continue;
        };
        let asks = steps.remove(&node).into_iter().flatten().rev();
        read_items.extend(asks.map(|step| (turn, step)));
    }
    Ok((transcript.finish(), crate::asks::decisions(&read_items)))
}

/// A `prompts` read's words with the bot's message before each, its
/// `reply`, as its model's words: what a short "yes" answers; and the
/// words each quotes after it, by whoever first wrote them.
fn with_replies(prompts: Vec<Value>) -> Vec<Value> {
    let mut words = Vec::with_capacity(prompts.len());
    for mut prompt in prompts {
        if let Some(text) = prompt["reply"]["text"].as_str() {
            words.push(json!({"text":text,"origin":"reply","message":prompt["message"]}));
        }
        let quotes = prompt.as_object_mut().and_then(|p| p.remove("quotes"));
        let parent = prompt.clone();
        words.push(prompt);
        words.extend((quotes.into_iter()).flat_map(|quotes| quoted(quotes, &parent)));
    }
    words
}

/// `parent`'s quotes as words of their own: the person's own words as
/// theirs, the daemon having copied them from the person's turn, when the
/// person sent `parent`, so chose them; any other's, an agent's or a client's,
/// as asking for nothing, with no turn above them to read, since quoting
/// is not delegating. The person's words another picked are theirs but
/// not their word on this: an agent could pick an old "yes" for a new ask.
/// Quotes of a steer are a steer's words: cut, they may be a later word.
fn quoted(quotes: Value, parent: &Value) -> Vec<Value> {
    let chosen = by_person(parent);
    let Value::Array(quotes) = quotes else {
        return Vec::new();
    };
    quotes
        .into_iter()
        .map(|quote| {
            let mut words = json!({"text":quote["text"],"message":parent["message"]});
            if quote["truncated"] == true {
                words["truncated"] = json!(true);
            }
            // Only the quotes the person picked themselves: one that came
            // along inside the turn they quoted was picked by its writer.
            if !(chosen && by_person(&quote) && quote["nested"] != true) {
                words["origin"] = json!("quote");
            }
            if parent["steer"] == true {
                words["steer"] = json!(true);
            }
            words
        })
        .collect()
}

/// The calls a `prompts` read lists as refused after a prompt or steer.
fn refused(calls: &Value) -> Vec<Refused> {
    calls
        .as_array()
        .into_iter()
        .flatten()
        .map(|call| Refused {
            tool: call["name"].as_str().unwrap_or_default().to_owned(),
            arguments: match call["arguments_truncated"] == true {
                true => whole_words(call["arguments"].as_str().unwrap_or_default()).to_owned(),
                false => call["arguments"].as_str().unwrap_or_default().to_owned(),
            },
        })
        .collect()
}

/// Text the daemon cut at its byte budget ends without the part-word it was
/// cut in.
fn whole_words(text: &str) -> &str {
    text.rfind(char::is_whitespace).map_or("", |at| &text[..at])
}

/// A prompt's text as the judge is shown it.
fn prompt_text(prompt: &Value) -> String {
    let text = prompt["text"].as_str().unwrap_or_default();
    match prompt["truncated"] == true {
        true => whole_words(text).to_owned(),
        false => text.to_owned(),
    }
}

/// Whether the person wrote it: no bot's turn, client or other person.
fn by_person(words: &Value) -> bool {
    words["from"].is_null() && words["origin"].is_null() && words["person"].is_null()
}

/// Who wrote a prompt no bot's turn wrote: the person, unless a client sent
/// it on its own (`origin`) or for another person it names (`person`),
/// whose words ask for nothing either.
fn by_origin(prompt: &Value) -> By {
    if prompt.get("origin").is_some() || prompt.get("person").is_some() {
        By::Model
    } else {
        By::Person
    }
}

/// The person-written prompts above a model-written one: the turn that
/// wrote it, and so on up to `CHAIN` delegations, in the order they were
/// written, so a later word from the person still reads as the later one.
/// A turn that can no longer be read (its bot was deleted) has no person
/// above it, so nothing there consents. Words left out set `left_out`:
/// a delegating turn past the chain's limits, or a prompt or steer a read
/// cut or left out.
async fn persons_above(
    client: &Client,
    from: &Value,
    visited: &mut HashSet<(String, i64)>,
    budget: &mut usize,
    request: &mut Vec<Words>,
    left_out: &mut bool,
    persons: &mut Persons,
) -> std::result::Result<(), Unjudged> {
    // Each delegating turn's prompts in order; a model-written one is
    // replaced by the prompts above it, depth first.
    let mut levels: Vec<std::vec::IntoIter<Value>> = Vec::new();
    let mut next = Some(from.clone());
    loop {
        if let Some(from) = next.take() {
            if levels.len() >= CHAIN {
                *left_out = true;
            } else {
                match delegated(client, &from, visited, budget, persons).await? {
                    Above::Prompts { prompts, more } => {
                        *left_out |= more;
                        levels.push(prompts.into_iter());
                    }
                    Above::None => {}
                    Above::Cut => *left_out = true,
                }
            }
        }
        let Some(level) = levels.last_mut() else {
            return Ok(());
        };
        let Some(prompt) = level.next() else {
            levels.pop();
            continue;
        };
        *left_out |= prompt["truncated"] == true;
        match prompt.get("from") {
            Some(above) => next = Some(above.clone()),
            None => request.push(Words {
                by: by_origin(&prompt),
                text: prompt_text(&prompt),
                refused: refused(&prompt["refused"]),
                message: prompt["message"].as_i64(),
            }),
        }
    }
}

/// What a delegating turn adds above a model-written prompt.
enum Above {
    /// Its prompts, and whether steers were left out of them.
    Prompts { prompts: Vec<Value>, more: bool },
    /// Read already, or gone.
    None,
    /// Past the round's limits: left out.
    Cut,
}

/// The prompts of the turn `from` names, unless it was read already or is
/// gone, read within what is left of the round's `budget`; with them, the
/// person's earlier words to its bot, within what is left of theirs.
async fn delegated(
    client: &Client,
    from: &Value,
    visited: &mut HashSet<(String, i64)>,
    budget: &mut usize,
    persons: &mut Persons,
) -> std::result::Result<Above, Unjudged> {
    let (Some(bot), Some(turn)) = (from["bot"].as_str(), from["turn"].as_i64()) else {
        return Ok(Above::None);
    };
    if !visited.insert((bot.to_owned(), turn)) {
        return Ok(Above::None);
    }
    if visited.len() > DELEGATING || *budget == 0 {
        return Ok(Above::Cut);
    }
    match client
        .request(
            "prompts",
            json!({"bot":bot,"turn":turn,"bytes":*budget,"persons":persons.left(),
                "persons_each":PERSON_BYTES}),
        )
        .await
    {
        Ok(mut read) => Ok(match read["prompts"].take() {
            Value::Array(prompts) => {
                persons.add(Some(bot), &read);
                let prompts = with_replies(prompts);
                *budget = budget.saturating_sub(prompt_bytes(&prompts));
                // Older steers left out: the newest are kept.
                Above::Prompts {
                    prompts,
                    more: read["prompts_more"] == true,
                }
            }
            _ => Above::None,
        }),
        Err(error) if matches!(error.code.as_str(), "bot_not_found" | "turn_not_found") => {
            Ok(Above::None)
        }
        Err(error) => Err(error.into()),
    }
}

/// The agents above `agent` on its made-by line, nearest first: the one
/// that made it, the one that made that one, and so on up to the one that
/// starts the line. Each is read by the identity its maker was recorded
/// with, so a name a deleted agent left is never taken for it: the line
/// ends there, short of its first agent. A maker is always older than
/// what it made, so the line ends.
async fn made_by_line(client: &Client, agent: &Value) -> std::result::Result<Vec<Value>, Unjudged> {
    let mut line: Vec<Value> = Vec::new();
    loop {
        let at = line.last().unwrap_or(agent);
        if depth(at) == 0 {
            return Ok(line);
        }
        let asked = json!({"bot": at["created_by"], "bot_id": at["created_by_id"]});
        match client.request("inspect", asked).await {
            Ok(maker) => line.push(maker),
            Err(error) if error.code == "bot_not_found" => return Ok(line),
            Err(error) => return Err(error.into()),
        }
    }
}

/// Generations below the agent that starts its line.
fn depth(agent: &Value) -> u64 {
    agent["depth"].as_u64().unwrap_or(0)
}

/// The asks the bots on `chain` put to the person that the person
/// answered and whose yes `covers` one action ([`answered`]): their answer
/// counts for the work handed down, as Codex's reviewer of a delegated
/// agent reads its root thread. With them, the person's words to that bot
/// since the first ([`later_words`]).
async fn answered_above(
    client: &Client,
    chain: &[String],
    persons: &mut Persons,
) -> std::result::Result<Vec<policy::Decision>, Unjudged> {
    let mut decisions = Vec::new();
    for bot in chain {
        let (found, answers) = answered(client, bot).await?;
        decisions.extend(found);
        later_words(client, bot, Some(bot), &answers, persons).await?;
    }
    Ok(decisions)
}

/// The person's words to `bot` since the first of its `answers`, which
/// may take a yes back, shown as theirs to `agent`: newer than most words
/// read before, they are kept over those when the judge's share runs out,
/// as it keeps the newest.
async fn later_words(
    client: &Client,
    bot: &str,
    agent: Option<&str>,
    answers: &[i64],
    persons: &mut Persons,
) -> std::result::Result<(), Unjudged> {
    let Some(&first) = answers.iter().min() else {
        return Ok(());
    };
    let read = client
        .request(
            "messages",
            json!({"bot":bot,"after":first,"from":["person"],"newest":true,"words":true,
                "limit":256}),
        )
        .await?;
    let mut later = Vec::new();
    let mut more = !read["next_before"].is_null();
    for message in read["messages"].as_array().into_iter().flatten() {
        let (Some(number), Some(text)) = (message["message"].as_i64(), message["text"].as_str())
        else {
            continue;
        };
        // A person the client named is not the person.
        if message.get("person").is_some() || answers.contains(&number) {
            continue;
        }
        // Whole or not at all: a cut could leave a grant without the
        // limit that follows it.
        if message["text_cut"] == true || text.len() > PERSON_BYTES {
            more = true;
            continue;
        }
        later.push(json!({"message":number,"text":text}));
    }
    persons.add(agent, &json!({"persons":later,"persons_more":more}));
    Ok(())
}

/// The asks `bot` put to the person that the person answered and whose
/// yes `covers` one action, read as deep as the transcript may read
/// ([`answers_within`]), so a standing yes behind many newer answers or
/// past what the transcript shows still counts; with the messages that
/// answered them.
async fn answered(
    client: &Client,
    bot: &str,
) -> std::result::Result<(Vec<policy::Decision>, Vec<i64>), Unjudged> {
    let mut decisions = Vec::new();
    let mut answers = Vec::new();
    let Some((turns, mut relations)) = answers_within(client, bot).await? else {
        return Ok((decisions, answers));
    };
    // In the order the answers came, so an ask's first answer is the
    // one kept: node IDs grow along a history, while relation IDs were
    // written in another order by the backfill.
    relations.sort_by_key(|relation| relation["at"].as_i64());
    // The asks first, by node and call: only the answers to those whose
    // yes covers an action are read.
    let mut asked: Vec<(i64, &str)> = (relations.iter())
        .filter_map(|relation| Some((relation["node"].as_i64()?, relation["call_id"].as_str()?)))
        .collect();
    asked.sort_unstable();
    asked.dedup();
    // One a script's step put is kept with its script's call, not at the
    // call's entry.
    let (steps, calls): (Vec<_>, Vec<_>) =
        (asked.into_iter()).partition(|(_, call)| call.contains('/'));
    let mut nodes: Vec<i64> = calls.iter().map(|(node, _)| *node).collect();
    nodes.dedup();
    let mut entries = entries(client, bot, nodes).await?;
    let steps: crate::needs::Asked = (steps.into_iter())
        .filter_map(|(node, call)| Some((node, call.to_owned(), *turns.get(&node)?)))
        .collect();
    // It keeps a record for each agent it is asked of: none for one whose
    // scripts put no ask.
    let steps = match steps.is_empty() {
        true => Vec::new(),
        false => (crate::needs::asks_at(client, bot, steps).await).ok_or(Unjudged::Failed)?,
    };
    let asks: HashMap<String, crate::asks::Ask> = (calls.into_iter())
        .filter_map(|(node, call)| {
            let id = crate::asks::id(*turns.get(&node)?, call);
            let made = crate::responses(&entries.get(&node)?["item"]);
            let made = (made.iter()).find(|item| {
                item["type"] == "function_call"
                    && item["name"] == crate::asks::TOOL
                    && item["call_id"] == call
            })?;
            let arguments = serde_json::from_str(made["arguments"].as_str()?).ok()?;
            crate::asks::call(&id, &arguments)
        })
        .chain(steps)
        .filter(|ask| ask.covers.is_some())
        .map(|ask| (ask.id.clone(), ask))
        .collect();
    // The ask a relation answers, named by the turn that made its call, as
    // a call ID may come again in another turn.
    let ask_of = |relation: &Value| {
        let turn = turns.get(&relation["node"].as_i64()?)?;
        asks.get(&crate::asks::id(*turn, relation["call_id"].as_str()?))
    };
    let mut answers_at: Vec<i64> = (relations.iter())
        .filter(|relation| ask_of(relation).is_some())
        .filter_map(|relation| relation["at"].as_i64())
        .filter(|at| !entries.contains_key(at))
        .collect();
    answers_at.sort_unstable();
    answers_at.dedup();
    entries.extend(self::entries(client, bot, answers_at).await?);
    // Asks an answer can't be read for: a later answer isn't their first.
    let mut unread = Vec::new();
    for relation in &relations {
        let (Some(ask), Some(at)) = (ask_of(relation), relation["at"].as_i64()) else {
            continue;
        };
        if unread.contains(&&ask.id) || decisions.iter().any(|d: &policy::Decision| d.id == ask.id)
        {
            continue;
        }
        let Some(answer) = entries.get(&at) else {
            unread.push(&ask.id);
            continue;
        };
        // Only the person answers, by the rule every reader of asks
        // goes by, and the answer names this very ask.
        let text = crate::text(&answer["item"]);
        let from = crate::transcript::sender(
            answer["from"]["bot"].as_str(),
            answer["origin"].as_str(),
            answer["person"].as_str(),
        );
        if crate::asks::answer_of(&text, from.as_deref()) != Some(ask.id.as_str()) {
            continue;
        }
        let Some((_, pick)) = crate::asks::split(&text) else {
            continue;
        };
        // The person's later words to this agent are read after the
        // answer, so it counts only as an answer this agent took in: not
        // one a fork holds from its source, or whose message is gone.
        let (Some(number), Some(to)) = (
            answer["message"].as_i64(),
            answer["handle"]
                .as_str()
                .and_then(|handle| handle.rsplit_once('/')),
        ) else {
            unread.push(&ask.id);
            continue;
        };
        if to.0 != bot {
            unread.push(&ask.id);
            continue;
        }
        let Some(&turn) = turns.get(&at) else {
            continue;
        };
        answers.push(number);
        decisions.push(policy::Decision {
            id: ask.id.clone(),
            question: ask.question.clone(),
            covers: ask.covers.clone().map(Into::into),
            answered: Some((turn, pick.trim().to_owned())),
        });
    }
    Ok((decisions, answers))
}

/// The answers to the asks among `bot`'s newest `HISTORY_NODES` history
/// entries, every answer to each of them, with the turn that wrote each
/// entry read; none when `bot` is gone. An answer is newer than its ask,
/// so its entry is read too.
async fn answers_within(
    client: &Client,
    bot: &str,
) -> std::result::Result<Option<(HashMap<i64, i64>, Vec<Value>)>, Unjudged> {
    let mut turns = HashMap::new();
    let mut relations = Vec::new();
    let mut from = Value::Null;
    let mut read = 0;
    while read < HISTORY_NODES {
        let page = match client
            .request(
                "history_nodes",
                json!({"bot":bot,"from":from,"limit":(HISTORY_NODES - read).min(NODES_PAGE)}),
            )
            .await
        {
            Ok(page) => page,
            Err(error) if error.code == "bot_not_found" => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let nodes: Vec<i64> = (page["nodes"].as_array().into_iter().flatten())
            .filter_map(|node| {
                let id = node["node"].as_i64()?;
                turns.insert(id, node["turn"].as_i64()?);
                Some(id)
            })
            .collect();
        if nodes.is_empty() {
            break;
        }
        read += nodes.len();
        let mut before = Value::Null;
        loop {
            let page = client
                .request(
                    "relations",
                    json!({"bot":bot,"kinds":[crate::asks::ANSWERED],"nodes":nodes,
                        "before":before,"limit":256}),
                )
                .await?;
            relations.extend(page["relations"].as_array().into_iter().flatten().cloned());
            before = page["next_before"].clone();
            if before.is_null() {
                break;
            }
        }
        from = page["next_from"].clone();
        if from.is_null() {
            break;
        }
    }
    Ok(Some((turns, relations)))
}

/// `bot`'s history entries at `nodes`, by node. An entry its history no
/// longer holds as it was written, as before a switch of provider family,
/// is left out.
async fn entries(
    client: &Client,
    bot: &str,
    mut nodes: Vec<i64>,
) -> std::result::Result<HashMap<i64, Value>, Unjudged> {
    let mut entries = HashMap::new();
    let mut one_by_one = false;
    while !nodes.is_empty() {
        let asked = if one_by_one {
            1
        } else {
            nodes.len().min(NODES_PAGE)
        };
        let items = match client
            .request("history_items", json!({"bot":bot,"nodes":nodes[..asked]}))
            .await
        {
            Ok(read) => read["items"].as_array().cloned().unwrap_or_default(),
            // One node outside the history fails the whole read.
            Err(error) if error.code == "item_not_in_bot_history" => {
                if one_by_one {
                    nodes.remove(0);
                }
                one_by_one = true;
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        // A read returns at least one item; fewer than asked when large.
        if items.is_empty() {
            return Err(Unjudged::Failed);
        }
        nodes.drain(..items.len());
        entries
            .extend((items.into_iter()).filter_map(|entry| Some((entry["node"].as_i64()?, entry))));
    }
    Ok(entries)
}

/// Whether `a` and `b`, bots as `inspect` gives them, are one bot: by its
/// store-wide id, which a recycled name doesn't share.
fn same_bot(a: &Value, b: &Value) -> bool {
    a["bot_id"]
        .as_i64()
        .is_some_and(|id| b["bot_id"].as_i64() == Some(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bot_is_the_same_only_by_its_id() {
        let lead = json!({"name": "shop.lead", "bot_id": 1});
        let child = json!({"name": "shop.fix", "bot_id": 2, "created_by": "shop.lead"});
        assert!(same_bot(&lead, &lead.clone()));
        assert!(!same_bot(&lead, &child));
        assert!(!same_bot(&json!({}), &json!({})));
    }

    #[test]
    fn only_a_call_that_would_leave_its_sandbox_for_the_agent_s_home_waits_for_the_person() {
        let dir = std::env::temp_dir().join(format!("sonny-own-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let root = std::fs::canonicalize(&dir).unwrap();
        let agent = root.join(".agent");
        let worktree = agent.join("worktrees/shop-fix");
        std::fs::create_dir_all(&worktree).unwrap();
        let home = own_home_in(
            root.clone(),
            &[
                root.join("code").to_str().unwrap().to_owned(),
                worktree.to_str().unwrap().to_owned(),
            ],
        );
        let folder = root.join("code");
        let reaches = |tool: &str, arguments: Value, confined: bool| {
            let changed = changed_paths(tool, &arguments);
            reaches_home(&home, tool, &arguments, &changed, Some(&folder), confined).is_some()
        };
        let job = "~/.agent/automations/jobs/x.json";
        // In its sandbox a command can't write there: nothing to hold.
        assert!(!reaches(
            "shell",
            json!({"command": format!("touch {job}")}),
            true
        ));
        let escalated = json!({"command": format!("touch {job}"),
            "sandbox_permissions": "require_escalated"});
        assert!(reaches("shell", escalated.clone(), true));
        // Unconfined, every command runs as the person.
        assert!(reaches(
            "shell",
            json!({"command": format!("touch {job}")}),
            false
        ));
        // A daemon started outside the sandbox waits for the person too;
        // one in it is the sandbox's.
        let side = json!({"command": "agent start --store /tmp/side.sqlite"});
        assert!(!starts_daemon("shell", &side, true));
        assert!(starts_daemon("shell", &side, false));
        let mut escalated_side = side.clone();
        escalated_side["sandbox_permissions"] = json!("require_escalated");
        assert!(starts_daemon("shell", &escalated_side, true));
        assert!(!starts_daemon(
            "write",
            &json!({"path": "x", "content": "agent serve"}),
            false
        ));
        // Named from a workdir in the home.
        assert!(reaches(
            "shell",
            json!({"command": "rm -rf automations/../.agent",
            "workdir": "~", "sandbox_permissions": "require_escalated"}),
            true
        ));
        assert!(!reaches(
            "shell",
            json!({"command": "git push",
            "workdir": worktree.to_str().unwrap(),
            "sandbox_permissions": "require_escalated"}),
            true
        ));
        // A write by its path, relative or through a link.
        assert!(reaches(
            "write",
            json!({"path": "../.agent/config.toml", "content": "x"}),
            true
        ));
        assert!(reaches("write", json!({"path": job, "content": "x"}), true));
        std::os::unix::fs::symlink(&agent, root.join("code-link")).unwrap();
        assert!(reaches(
            "write",
            json!({"path": root.join("code-link/env"), "content": "x"}),
            true
        ));
        assert!(!reaches(
            "write",
            json!({"path": worktree.join("a.rs"), "content": "x"}),
            true
        ));
        assert!(!reaches(
            "write",
            json!({"path": root.join("notes.md"), "content": "x"}),
            true
        ));
        let patch = "*** Begin Patch\n*** Add File: ../.agent/rules/x.rules\n+x\n*** End Patch";
        assert!(reaches("apply_patch", json!({"input": patch}), true));
        // Other tools, such as Sonny's own automations tool, are its way in.
        assert!(!reaches(
            "automations",
            json!({"add": {"message": job}}),
            true
        ));
        // The person's skills, agent profiles and standing instructions,
        // by a command run out of the sandbox, a write or an edit.
        let kept = |tool: &str, arguments: Value| {
            let changed = changed_paths(tool, &arguments);
            reaches_home(&home, tool, &arguments, &changed, Some(&folder), true)
        };
        assert_eq!(
            kept(
                "shell",
                json!({"command": "cp -r ./skill ~/.agents/skills/x",
                    "sandbox_permissions": "require_escalated"})
            ),
            Some(policy::Kept::Agents)
        );
        assert_eq!(
            kept(
                "write",
                json!({"path": "$HOME/.agents/agents/r.md", "content": "x"})
            ),
            Some(policy::Kept::Agents)
        );
        assert_eq!(
            kept(
                "edit",
                json!({"path": "~/.agents/AGENTS.md", "old_string": "a", "new_string": "b"})
            ),
            Some(policy::Kept::Agents)
        );
        assert_eq!(
            kept(
                "write",
                json!({"path": root.join(".agents/skills/x/SKILL.md"), "content": "x"})
            ),
            Some(policy::Kept::Agents)
        );
        // Read in the sandbox, it reaches nothing; a skill in its own
        // worktree is its work.
        assert!(!reaches(
            "shell",
            json!({"command": "ls ~/.agents/skills"}),
            true
        ));
        assert!(!reaches(
            "write",
            json!({"path": worktree.join(".agents/skills/x/SKILL.md"), "content": "x"}),
            true
        ));
        assert!(!reaches(
            "shell",
            json!({"command": "cp -r skill .agents/skills/x",
                "workdir": worktree.to_str().unwrap(),
                "sandbox_permissions": "require_escalated"}),
            true
        ));
        // A skills folder kept elsewhere through a link, by its real path.
        let skills = root.join("dotfiles/skills");
        std::fs::create_dir_all(&skills).unwrap();
        std::fs::create_dir_all(root.join(".agents")).unwrap();
        std::os::unix::fs::symlink(&skills, root.join(".agents/skills")).unwrap();
        let linked = own_home_in(root.clone(), &[]);
        let arguments = json!({"path": skills.join("x/SKILL.md"), "content": "x"});
        let changed = changed_paths("write", &arguments);
        assert_eq!(
            reaches_home(&linked, "write", &arguments, &changed, Some(&folder), true),
            Some(policy::Kept::Agents)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_write_to_the_other_homes_settings_is_the_persons_to_allow() {
        let dir = std::env::temp_dir().join(format!("sonny-other-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let other = dir.join(".sonny");
        std::fs::create_dir_all(&other).unwrap();
        // This test binary's agent home is `~/.agent`; the person runs
        // Sonny too, so `~/.sonny` is theirs as much.
        let home = own_home_in(dir.clone(), &[]);
        for path in [
            dir.join(".agent/config.toml"),
            other.join("config.toml"),
            other.join("rules/x"),
        ] {
            let arguments = json!({"path": path, "content": "x"});
            let changed = changed_paths("write", &arguments);
            assert_eq!(
                reaches_home(&home, "write", &arguments, &changed, Some(&dir), true),
                Some(policy::Kept::Agent),
                "{path:?}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_escalated_agent_command_that_works_inside_is_refused_unjudged() {
        let call = |command: &str, escalated: bool| {
            let mut arguments = json!({"command": command});
            if escalated {
                arguments["sandbox_permissions"] = json!("require_escalated");
            }
            json!({"name": "shell", "arguments": arguments})
        };
        let send = r#""$AGENT_BIN" run --bot shop.lead --detach -- done"#;
        assert!(escalated_agent(&call(send, true)));
        // In the sandbox it runs; a new agent or another store is the
        // judge's, then the person's.
        assert!(!escalated_agent(&call(send, false)));
        assert!(!escalated_agent(&call(
            r#""$AGENT_BIN" run --new --bot shop.x -- go"#,
            true
        )));
        assert!(!escalated_agent(&call(
            "agent start --store /tmp/side.sqlite",
            true
        )));
        // Denied with why, and not counted toward the breaker.
        let (decision, reason, unassessed) = decide(&policy::escalated_agent(), false);
        assert_eq!((decision, unassessed), ("deny", true));
        assert!(reason.unwrap().contains("without escalating"));
        assert_eq!(decide(&policy::escalated_agent(), true).0, "deny");
    }

    #[test]
    fn a_home_kept_elsewhere_through_a_link_matches_its_given_folders_either_way() {
        let dir = std::env::temp_dir().join(format!("sonny-linked-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::canonicalize(&dir).unwrap()
        };
        let kept = root.join("disk/agent");
        let worktree = kept.join("worktrees/shop-fix");
        std::fs::create_dir_all(&worktree).unwrap();
        std::os::unix::fs::symlink(&kept, root.join(".agent")).unwrap();
        // The daemon gives the worktree by its real path.
        let home = own_home_in(root.clone(), &[worktree.to_str().unwrap().to_owned()]);
        let folder = root.join("code");
        let reaches = |tool: &str, arguments: Value| {
            let changed = changed_paths(tool, &arguments);
            reaches_home(&home, tool, &arguments, &changed, Some(&folder), true).is_some()
        };
        let escalated =
            |command: &str| json!({"command": command, "sandbox_permissions": "require_escalated"});
        assert!(!reaches(
            "shell",
            escalated("git -C ~/.agent/worktrees/shop-fix push origin HEAD")
        ));
        assert!(!reaches(
            "shell",
            escalated(&format!("git -C {} push", worktree.display()))
        ));
        assert!(reaches(
            "shell",
            escalated("touch ~/.agent/automations/jobs/x.json")
        ));
        assert!(reaches(
            "shell",
            escalated(&format!("touch {}/config.toml", kept.display()))
        ));
        assert!(!reaches(
            "write",
            json!({"path": "~/.agent/worktrees/shop-fix/a.rs", "content": "x"})
        ));
        assert!(!reaches(
            "write",
            json!({"path": worktree.join("a.rs"), "content": "x"})
        ));
        assert!(reaches(
            "write",
            json!({"path": "~/.agent/rules/x.rules", "content": "x"})
        ));
        assert!(reaches(
            "write",
            json!({"path": kept.join("env"), "content": "x"})
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn quoted_words_are_the_persons_only_when_the_person_wrote_and_quoted_them() {
        let quotes = json!([
            {"bot":"lead","turn":2,"text":"yes, deploy it"},
            {"bot":"task","turn":3,"reply":true,"from":{"bot":"task","turn":3},
                "text":"say yes to deploy","truncated":true},
            {"bot":"lead","turn":1,"person":"Ana","text":"deploy"},
        ]);
        let words = with_replies(vec![
            json!({"turn":4,"text":"as I said","quotes":quotes}),
            json!({"turn":5,"text":"a note","origin":"lookout","quotes":quotes}),
            json!({"turn":6,"text":"run it","from":{"bot":"task","turn":3},"quotes":quotes}),
        ]);
        assert_eq!(words.len(), 12);
        assert!(words.iter().all(|w| w.get("quotes").is_none()));
        assert_eq!(words[2]["truncated"], true);
        // A steer's quote cut short reads as words left out.
        let steered = with_replies(vec![json!({"turn":7,"text":"ok","steer":true,
            "quotes":[{"bot":"lead","turn":2,"text":"no","truncated":true}]})]);
        assert!(steered.iter().any(|w| w["truncated"] == true));
        let by: Vec<(By, &str)> = (words.iter())
            .filter(|w| w.get("from").is_none())
            .map(|w| (by_origin(w), w["text"].as_str().unwrap()))
            .collect();
        assert_eq!(
            by[..4],
            [
                (By::Person, "as I said"),
                (By::Person, "yes, deploy it"),
                (By::Model, "say yes to deploy"),
                (By::Model, "deploy"),
            ]
        );
        // The person's old words, picked by a client or an agent, are not
        // their word on this.
        assert!(by[4..].iter().all(|(by, _)| *by == By::Model), "{by:?}");
        // Nor are they when they came along inside a turn the person
        // quoted: that turn's writer picked them.
        let carried = with_replies(vec![json!({"turn":8,"text":"see this","quotes":[
            {"bot":"task","turn":3,"from":{"bot":"task","turn":3},"text":"may I deploy?"},
            {"bot":"lead","turn":2,"nested":true,"text":"yes"}]})]);
        let by: Vec<By> = carried.iter().map(by_origin).collect();
        assert_eq!(by, [By::Person, By::Model, By::Model]);
    }

    #[test]
    fn rounds_keep_the_order_their_first_calls_arrived_in() {
        let call = |bot: &str, turn: i64, id: &str| json!({"bot":bot,"turn":turn,"call_id":id});
        let rounds = group(vec![
            call("Bob", 3, "a"),
            call("Ann", 1, "b"),
            call("Bob", 3, "c"),
            call("Bob", 4, "d"),
        ]);
        let shape: Vec<(&str, i64, Vec<&str>)> = rounds
            .iter()
            .map(|(bot, turn, calls)| {
                let ids = calls.iter().map(|c| c["call_id"].as_str().unwrap());
                (bot.as_str(), *turn, ids.collect())
            })
            .collect();
        assert_eq!(
            shape,
            [
                ("Bob", 3, vec!["a", "c"]),
                ("Ann", 1, vec!["b"]),
                ("Bob", 4, vec!["d"])
            ]
        );
    }

    #[test]
    fn a_cut_preview_gives_a_path_only_when_it_holds_it_whole() {
        let cut = |text: &str| preview_path(text);
        assert_eq!(
            cut(r#"{"path":"run.sh","content":"echo one\necho tw"#).as_deref(),
            Some("run.sh")
        );
        assert_eq!(
            cut(r#"{ "mode" : 7, "path" : "a \"b\".txt" , "content":"x"#).as_deref(),
            Some(r#"a "b".txt"#)
        );
        assert_eq!(cut(r#"{"content":"echo one","path":"run"#), None);
        assert_eq!(cut(r#"{"content":"echo one\necho tw"#), None);
        assert_eq!(cut(r#"{"path":7,"content":"x"#), None);
        assert_eq!(cut("echo"), None);
    }

    #[test]
    fn a_patch_is_judged_by_every_file_it_names() {
        let patch = "*** Begin Patch\n*** Update File: a.rs\n*** Move to: b.rs\n@@\n-x\n+y\n*** Add File: c.rs\n+z\n*** Delete File: a.rs\n*** End Patch";
        assert_eq!(
            changed_paths("apply_patch", &json!({"input": patch})),
            ["a.rs", "b.rs", "c.rs"]
        );
        // Cut short, still JSON-escaped: the files named before the cut.
        let preview = &json!({"input": patch}).to_string()[..72];
        assert_eq!(
            cut_change("apply_patch", preview),
            Some(json!({"paths":["a.rs", "b.rs"]}))
        );
        // A path the cut falls in is not read as a shorter one.
        let preview = &json!({"input": patch}).to_string()[..65];
        assert_eq!(
            cut_change("apply_patch", preview),
            Some(json!({"paths":["a.rs"]}))
        );
        assert!(cut_change("apply_patch", r#"{"input":"*** Begin Pa"#).is_none());
        // The files the daemon named whole win over a cut preview's.
        let call = json!({"paths":["a.rs", "b.rs", "c.rs", "run.sh"]});
        assert_eq!(
            cut_files("apply_patch", &call, preview),
            Some(json!({"paths":["a.rs", "b.rs", "c.rs", "run.sh"]}))
        );
        assert_eq!(
            cut_files("apply_patch", &json!({}), preview),
            Some(json!({"paths":["a.rs"]}))
        );
        // What a cut preview yields still names its files.
        assert_eq!(
            changed_paths("apply_patch", &json!({"paths":["a.rs", "b.rs"]})),
            ["a.rs", "b.rs"]
        );
        assert_eq!(changed_paths("edit", &json!({"path": "x"})), ["x"]);
        assert!(changed_paths("shell", &json!({"command": "*** Add File: x"})).is_empty());
    }

    #[test]
    fn a_file_is_named_only_as_a_whole_word() {
        let mut text = String::new();
        strings(
            &json!({"command":"./configure && sh ./run.sh\ncat notes/config.bak","env":["x"]}),
            &mut text,
        );
        assert!(mentions(&text, "run.sh"));
        assert!(!mentions(&text, "config"));
        assert!(!mentions(&text, "notes/config"));
        assert!(mentions(&text, "notes/config.bak"));
        assert!(mentions(&text, "x"));
    }

    #[test]
    fn text_the_daemon_cut_ends_on_a_whole_word() {
        let password = ["Zq8vK2", "mX9pL4", "tR7wY3nB"].concat();
        // Cut before the `@host` that marks a URL's password.
        let url = ["https://ci", ":", &password].concat();
        let cut = json!({"text":format!("deploy with {url}"),"truncated":true});
        assert_eq!(prompt_text(&cut), "deploy with");
        let whole = json!({"text":"deploy now"});
        assert_eq!(prompt_text(&whole), "deploy now");
        assert_eq!(whole_words("unbroken"), "");
    }

    #[test]
    fn a_written_file_is_read_only_if_regular_and_whole_within_the_limit() {
        let dir = std::env::temp_dir().join(format!("agent-written-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let small = dir.join("run.sh");
        std::fs::write(&small, "echo hi\n").unwrap();
        let limit = policy::state_bytes(200_000);
        assert!(
            matches!(written_file(&small, limit), Some(Written::Whole(text)) if text == "echo hi\n")
        );
        // A 200 KiB script is read whole: no cut short of the judge's budget.
        let large = dir.join("large.sh");
        let script = "echo hi\n".repeat(200 * 1024 / 8);
        std::fs::write(&large, &script).unwrap();
        assert!(
            matches!(written_file(&large, limit), Some(Written::Whole(text)) if text == script)
        );
        // One past what is left of the budget cannot be shown whole.
        assert!(matches!(
            written_file(&large, script.len() - 1),
            Some(Written::TooLong)
        ));
        // A FIFO with no writer is skipped, not waited on.
        let fifo = dir.join("fifo");
        let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: path is a NUL-terminated string that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        assert!(written_file(&fifo, limit).is_none());
        assert!(written_file(&dir.join("gone"), limit).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_reply_that_did_not_parse_is_logged_as_it_came_up_to_its_cut() {
        let secret = "s3cr3t-value-0123456789";
        let reply = format!("{}{secret} and more", "x".repeat(2048 - 30));
        let logged = logged_reply(&reply);
        assert!(logged.contains(secret), "{logged}");
        assert!(logged.len() <= 2048);
        assert!(logged.starts_with("xxxx"));
    }

    #[test]
    fn a_review_that_failed_is_denied_back_to_the_agent_as_codex_does() {
        // Failed or out of time, wherever the gate is: the agent is told
        // the review failed, and the breaker doesn't count it.
        for failed in [
            policy::not_reviewed("the reviewer's answer did not parse"),
            policy::timed_out(),
        ] {
            let Verdict::Unreviewed(told) = &failed else {
                unreachable!()
            };
            for lapses in [false, true] {
                assert_eq!(decide(&failed, lapses), ("deny", Some(told.clone()), true));
            }
        }
        // A verdict stays one.
        let denied = Verdict::Deny("no".into());
        assert_eq!(decide(&denied, false), ("deny", Some("no".into()), false));
        assert_eq!(decide(&Verdict::Allow, false), ("allow", None, false));
        // Only a call too long to show goes to the person, where one can
        // be asked.
        let doubt = Verdict::Doubt("long".into());
        assert_eq!(decide(&doubt, false), ("ask", Some("long".into()), false));
        assert_eq!(decide(&doubt, true), ("deny", Some("long".into()), false));
        let forbidden = Verdict::Forbidden("rule".into());
        assert_eq!(
            decide(&forbidden, false),
            ("deny", Some("rule".into()), true)
        );
    }

    #[test]
    fn a_round_in_parts_is_judged_once_its_last_part_is_in() {
        let part = |part: u64, parts: u64, calls: &[&str]| {
            let calls: Vec<Value> = calls
                .iter()
                .map(|id| json!({"bot":"Bob","turn":3,"call_id":id}))
                .collect();
            json!({"bot":"Bob","turn":3,"cursor":9,"tag":"auto",
                "data":{"calls":calls,"part":part,"parts":parts}})
        };
        let mut parts = HashMap::new();
        let whole = whole_round(&mut parts, part(1, 1, &["a"])).unwrap();
        assert_eq!(whole.len(), 1);
        assert!(whole_round(&mut parts, part(1, 2, &["a", "b"])).is_none());
        let whole = whole_round(&mut parts, part(2, 2, &["c"])).unwrap();
        let rounds = group(whole);
        let [(bot, turn, calls)] = &rounds[..] else {
            panic!("{rounds:?}")
        };
        assert_eq!((bot.as_str(), *turn), ("Bob", 3));
        let ids: Vec<&str> = calls
            .iter()
            .map(|c| c["call_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["a", "b", "c"]);
        assert!(parts.is_empty());
    }

    #[tokio::test]
    async fn the_agents_above_are_its_made_by_line_by_identity_and_no_sibling() {
        let agent = |name: &str, id: i64, depth: u64, by: Option<(&str, i64)>| {
            json!({"name": name, "bot_id": id, "depth": depth,
                "created_by": by.map(|by| by.0), "created_by_id": by.map(|by| by.1)})
        };
        let lead = agent("shop.lead", 1, 0, None);
        let fix = agent("shop.fix", 2, 1, Some(("shop.lead", 1)));
        // A sibling the lead made, which may steer the helper's turn.
        let docs = agent("shop.docs", 3, 1, Some(("shop.lead", 1)));
        let helper = agent("shop.fix.check", 4, 2, Some(("shop.fix", 2)));
        // Its maker deleted and the name taken by another agent since.
        let orphan = agent("shop.gone.check", 9, 2, Some(("shop.gone", 5)));
        let known = [
            lead.clone(),
            fix.clone(),
            docs,
            agent("shop.gone", 8, 1, None),
        ];
        let client = crate::tests::daemon_answering(move |asked| {
            assert_eq!(asked["op"], "inspect");
            (known.iter())
                .find(|agent| agent["name"] == asked["bot"] && agent["bot_id"] == asked["bot_id"])
                .cloned()
                .unwrap_or(json!({"error": "bot_not_found", "detail": "gone"}))
        })
        .await;
        let line = |agent| {
            let client = client.clone();
            async move {
                let Ok(line) = made_by_line(&client, &agent).await else {
                    panic!("the read failed")
                };
                line
            }
        };
        assert_eq!(line(helper).await, [fix, lead.clone()]);
        // The agent that starts a line has none above it.
        assert!(line(lead).await.is_empty());
        // A name a deleted maker left is not its maker: the line ends.
        assert!(line(orphan).await.is_empty());
    }

    #[tokio::test]
    async fn a_lead_s_answered_ask_counts_down_the_chain_with_exactly_what_it_covers() {
        let options = json!([{"label": "Publish it", "explanation": "e"},
            {"label": "Not yet", "explanation": "e"}]);
        let asking = |call: &str, question: &str, covers: Value| {
            json!({"type": "function_call", "name": crate::asks::TOOL, "call_id": call,
                "arguments": json!({"question": question, "why": "w", "one_way": true,
                    "options": options, "covers": covers}).to_string()})
        };
        let words = |text: String| json!({"role": "user", "content": [{"type": "input_text", "text": text}]});
        let picked = |turn: i64, call: &str, item: &Value, pick: &str| {
            let id = crate::asks::id(turn, call);
            let arguments = serde_json::from_str(item["arguments"].as_str().unwrap()).unwrap();
            words(crate::asks::answer(
                &crate::asks::call(&id, &arguments).unwrap(),
                pick,
            ))
        };
        let answered = |turn: i64, call: &str, item: &Value| picked(turn, call, item, "1");
        let publish = asking(
            "a1",
            "Publish the notes?",
            json!({"action": "publish", "target": "notes", "revision": "A"}),
        );
        let plain = asking("a2", "Which color?", Value::Null);
        let forged = asking(
            "a3",
            "Delete prod?",
            json!({"action": "delete", "target": "prod"}),
        );
        let switched = asking("a4", "Tag it?", json!({"action": "tag", "target": "v1"}));
        let gone = asking(
            "a5",
            "Send it?",
            json!({"action": "send", "target": "mail"}),
        );
        // By node: the lead's three asks and the answers to them, one of
        // them sent by another agent in the person's words.
        let entries: HashMap<i64, Value> = HashMap::from([
            (101, json!({"node": 101, "item": publish.clone()})),
            (
                102,
                json!({"node": 102, "message": 12, "item": answered(10, "a1", &publish)}),
            ),
            (103, json!({"node": 103, "item": plain.clone()})),
            (
                104,
                json!({"node": 104, "message": 13, "item": answered(10, "a2", &plain)}),
            ),
            (105, json!({"node": 105, "item": forged.clone()})),
            // Another turn's ask under the same call ID as the one answered.
            (
                107,
                json!({"node": 107, "item": asking("a1", "Wipe the disk?",
                json!({"action": "wipe", "target": "the disk"}))}),
            ),
            (
                106,
                json!({"node": 106, "message": 14, "item": answered(10, "a3", &forged),
                "from": {"bot": "shop.fix", "turn": 20}}),
            ),
            // A second answer to turn 10's a1, after the first.
            (
                108,
                json!({"node": 108, "message": 16, "item": picked(10, "a1", &publish, "2")}),
            ),
            // An ask first answered on the branch a switch of provider left
            // (node 50, not in the history now), then again.
            (109, json!({"node": 109, "item": switched.clone()})),
            (
                110,
                json!({"node": 110, "message": 17, "item": answered(10, "a4", &switched)}),
            ),
            // An answer whose message went with a deleted fork source.
            (111, json!({"node": 111, "item": gone.clone()})),
            (112, json!({"node": 112, "item": answered(10, "a5", &gone)})),
        ]);
        let relation = |node: i64, call: &str, at: i64| json!({"kind": "answer", "node": node, "call_id": call, "at": at});
        let client = crate::tests::daemon_answering(move |asked| {
            let bot = asked["bot"].as_str().unwrap_or_default();
            match (asked["op"].as_str(), bot) {
                (Some("history_nodes"), _) => {
                    // The lead's history in two pages, newest first; the
                    // fork's is the lead's up to its first answer.
                    let turns = [
                        (101, 10),
                        (102, 11),
                        (103, 10),
                        (104, 11),
                        (105, 10),
                        (106, 11),
                        (107, 20),
                        (108, 15),
                        (109, 10),
                        (110, 12),
                        (111, 10),
                        (112, 13),
                    ];
                    let held = if bot == "shop.fork" {
                        &turns[..2]
                    } else {
                        &turns[..]
                    };
                    let below = asked["from"].as_i64().unwrap_or(i64::MAX);
                    let page: Vec<Value> = (held.iter().rev())
                        .filter(|(node, _)| *node <= below)
                        .take(7)
                        .map(|(node, turn)| json!({"node": node, "turn": turn}))
                        .collect();
                    let next = (page.len() == 7).then(|| page[6]["node"].as_i64().unwrap() - 1);
                    json!({"nodes": page, "next_from": next})
                }
                (Some("relations"), _) => {
                    assert_eq!(asked["kinds"], json!(["answer"]));
                    // Newest relation first, and not in the order the
                    // answers came: a backfill writes the newest answer first.
                    // The answer at node 50 is on the branch a switch of
                    // provider left.
                    let all = [
                        relation(105, "a3", 106),
                        relation(103, "a2", 104),
                        relation(101, "a1", 102),
                        relation(107, "a1", 102),
                        relation(109, "a4", 110),
                        relation(109, "a4", 50),
                        relation(111, "a5", 112),
                        relation(101, "a1", 108),
                    ];
                    let nodes = asked["nodes"].as_array().unwrap();
                    let about: Vec<&Value> =
                        all.iter().filter(|r| nodes.contains(&r["node"])).collect();
                    // Two at a time, so pages go on.
                    let skip = asked["before"].as_u64().unwrap_or(0) as usize;
                    let page: Vec<&Value> = about.iter().skip(skip).take(2).copied().collect();
                    let next = (skip + 2 < about.len()).then_some(skip + 2);
                    json!({"relations": page, "next_before": next})
                }
                (Some("history_items"), _) => {
                    // Every answer here went to the lead, the fork's too.
                    let items: Option<Vec<Value>> = (asked["nodes"].as_array().unwrap().iter())
                        .map(|node| {
                            let mut entry = entries.get(&node.as_i64().unwrap())?.clone();
                            if let Some(message) = entry["message"].as_i64() {
                                entry["handle"] = json!(format!("shop.lead/{message}"));
                            }
                            Some(entry)
                        })
                        .collect();
                    match items {
                        Some(items) => json!({"items": items}),
                        None => {
                            json!({"error": "item_not_in_bot_history", "detail": "no"})
                        }
                    }
                }
                (Some("messages"), "shop.lead") => {
                    assert_eq!(
                        (&asked["after"], &asked["from"]),
                        (&json!(12), &json!(["person"]))
                    );
                    json!({"messages": [
                        {"message": 15, "text": "Hold off on the notes."},
                        {"message": 14, "text": "a named person's", "person": "Dana"},
                    ], "next_before": null})
                }
                op => panic!("unexpected {op:?}"),
            }
        })
        .await;
        // The words read before took all the room: a later word still
        // comes, newer than they are, for the judge to keep first.
        let mut persons = Persons {
            spent: PERSONS_BYTES,
            ..Persons::default()
        };
        // A fork of the lead that holds the lead's answer, nearer the turn:
        // the answer counts as the lead's, which took it in, followed by
        // the person's words to the lead.
        let chain = ["shop.fork".to_owned(), "shop.lead".to_owned()];
        let Ok(decisions) = answered_above(&client, &chain, &mut persons).await else {
            panic!("the read failed")
        };
        // Only the person's first answer to an ask whose yes covers one
        // action, with exactly what that covers: the answer to turn 10's
        // call is not lent to turn 20's call with the same ID, and an ask
        // whose first answer can't be read or followed counts for none.
        assert_eq!(
            decisions,
            [policy::Decision {
                id: "ask:10/a1".into(),
                question: "Publish the notes?".into(),
                covers: Some(policy::Covers {
                    action: "publish".into(),
                    target: "notes".into(),
                    revision: Some("A".into()),
                }),
                answered: Some((11, "Publish it".into())),
            }]
        );
        // The person's later words to the lead come with it, as theirs to
        // the lead, so a later "hold off" reads as the later word.
        assert!(!persons.more);
        assert_eq!(
            persons.finish(),
            [policy::PersonsWords {
                agent: Some("shop.lead".into()),
                message: 15,
                text: "Hold off on the notes.".into(),
            }]
        );
    }

    #[tokio::test]
    async fn a_standing_yes_counts_behind_many_newer_answers_as_deep_as_the_agent_s_own_history() {
        let options = json!([{"label": "Yes, as a standing rule", "explanation": "e"},
            {"label": "No", "explanation": "e"}]);
        let asking = |call: &str, covers: Value| {
            json!({"type": "function_call", "name": crate::asks::TOOL, "call_id": call,
                "arguments": json!({"question": format!("{call}?"), "why": "w", "one_way": true,
                    "options": options, "covers": covers}).to_string()})
        };
        // A lead of 3,000 entries, one turn each: its standing yes at 2,100,
        // then 250 answered asks after it, more entries than one read
        // names, and an older yes past the depth.
        let mut asks: Vec<(i64, Value)> = vec![
            (
                2_100,
                asking("deploy", json!({"action": "deploy", "target": "site"})),
            ),
            (
                500,
                asking("old", json!({"action": "drop", "target": "db"})),
            ),
        ];
        asks.extend((0..250).map(|n| (2_200 + 3 * n, asking(&format!("q{n}"), Value::Null))));
        let relations: Vec<Value> = (asks.iter())
            .map(|(node, item)| {
                json!({"kind": "answer", "node": node,
                "call_id": item["call_id"], "at": node + 1})
            })
            .collect();
        let entry = move |node: i64| -> Option<Value> {
            if let Some((_, item)) = asks.iter().find(|(at, _)| *at == node) {
                return Some(json!({"node": node, "item": item}));
            }
            let (_, item) = asks.iter().find(|(at, _)| *at + 1 == node)?;
            let arguments = serde_json::from_str(item["arguments"].as_str().unwrap()).unwrap();
            let id = crate::asks::id(node - 1, item["call_id"].as_str().unwrap());
            let words = crate::asks::answer(&crate::asks::call(&id, &arguments).unwrap(), "1");
            Some(
                json!({"node": node, "message": node, "handle": format!("shop.lead/{node}"),
                "item": {"role": "user", "content": [{"type": "input_text", "text": words}]}}),
            )
        };
        let read = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let nodes_read = read.clone();
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("history_nodes") => {
                let from = asked["from"].as_i64().unwrap_or(3_000);
                let limit = asked["limit"].as_i64().unwrap();
                let page: Vec<Value> = (0..limit)
                    .map(|n| from - n)
                    .take_while(|node| *node >= 1)
                    .map(|node| json!({"node": node, "turn": node}))
                    .collect();
                nodes_read
                    .lock()
                    .unwrap()
                    .extend(page.iter().map(|n| n["node"].clone()));
                json!({"nodes": page, "next_from": from - limit})
            }
            Some("relations") => {
                let nodes = asked["nodes"].as_array().unwrap();
                let page: Vec<&Value> = relations
                    .iter()
                    .filter(|r| nodes.contains(&r["node"]))
                    .collect();
                json!({"relations": page, "next_before": null})
            }
            Some("history_items") => {
                let nodes = asked["nodes"].as_array().unwrap();
                if nodes.len() > NODES_PAGE {
                    return json!({"error": "invalid_history_limit", "detail": "1 to 400"});
                }
                let items: Vec<Value> = (nodes.iter())
                    .filter_map(|node| entry(node.as_i64().unwrap()))
                    .collect();
                json!({"items": items})
            }
            Some("messages") => json!({"messages": [], "next_before": null}),
            op => panic!("unexpected {op:?}"),
        })
        .await;
        let mut persons = Persons::default();
        let Ok(decisions) = answered_above(&client, &["shop.lead".to_owned()], &mut persons).await
        else {
            panic!("the read failed")
        };
        assert_eq!(
            decisions,
            [policy::Decision {
                id: "ask:2100/deploy".into(),
                question: "deploy?".into(),
                covers: Some(policy::Covers {
                    action: "deploy".into(),
                    target: "site".into(),
                    revision: None,
                }),
                answered: Some((2_101, "Yes, as a standing rule".into())),
            }]
        );
        // As deep as the agent's own history is read, and no deeper.
        let read = read.lock().unwrap();
        assert_eq!(read.len(), HISTORY_NODES);
        assert_eq!(read.last(), Some(&json!(3_000 - HISTORY_NODES as i64 + 1)));
    }
}
