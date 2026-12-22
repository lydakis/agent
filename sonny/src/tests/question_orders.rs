//! An agent's questions asked, answered, taken back and closed in random
//! orders, while its window hears of it late, reads beside itself,
//! reconnects and is drawn again. Once all of it is heard and read, every
//! card and pin says what the store does. A failure names its seed and
//! the steps that led there.

use std::collections::VecDeque;

use super::*;

/// Each agent's runs, a seed each.
const RUNS: u64 = 300;

/// What the store holds of `bot`'s questions, and the events of it that
/// no window heard yet.
struct Store {
    bot: &'static str,
    /// `(node, turn, item)`, newest first.
    history: Vec<(i64, i64, Value)>,
    relations: Vec<Value>,
    line: Vec<Value>,
    /// The messages that left the line, by number.
    left: HashMap<i64, Value>,
    /// Each question's node, turn and call.
    asked: Vec<(i64, i64, String)>,
    events: VecDeque<Value>,
    next: i64,
}

impl Store {
    fn new(bot: &'static str) -> Arc<std::sync::Mutex<Self>> {
        Arc::new(std::sync::Mutex::new(Self {
            bot,
            history: Vec::new(),
            relations: Vec::new(),
            line: Vec::new(),
            left: HashMap::new(),
            asked: Vec::new(),
            events: VecDeque::new(),
            next: 100,
        }))
    }

    fn number(&mut self) -> i64 {
        self.next += 1;
        self.next
    }

    fn event(&mut self, kind: &str, message: Option<i64>, data: Value) {
        self.events
            .push_back(json!({"event": kind, "bot": self.bot, "turn": null,
            "message": message, "data": data}));
    }

    fn relate(&mut self, kind: &str, question: usize, body: Value) {
        let (node, turn, call) = self.asked[question].clone();
        let id = self.number();
        let relation = json!({"id": id, "bot": self.bot, "kind": kind, "node": node,
            "call_id": call, "at": id, "by": {"from": {"bot": self.bot, "turn": turn}},
            "body": body});
        self.relations.push(relation.clone());
        self.event("related", None, relation);
        self.events.back_mut().unwrap()["turn"] = json!(turn);
    }

    fn ask(&mut self) {
        let question = self.asked.len();
        let (turn, call) = (question as i64 + 1, format!("c{question}"));
        let arguments = two_options(&format!("Question {question}?"));
        let node = self.number();
        let asked = json!({"type": "function_call", "name": asks::TOOL, "call_id": call,
            "arguments": arguments.to_string()});
        self.history.insert(0, (node, turn, asked));
        let result = self.number();
        let taken = json!({"type": "function_call_output", "call_id": call, "output": "{}"});
        self.history.insert(0, (result, turn, taken));
        self.asked.push((node, turn, call.clone()));
        self.events
            .push_back(json!({"event": "asked", "node": result, "turn": turn,
            "call": call, "arguments": arguments}));
        self.relate(asks::OPENED, question, json!({}));
    }

    /// An answer in line, as `relates_to` says it, unless its question
    /// takes none: its message.
    fn answer(&mut self, relates_to: &Value) -> Option<i64> {
        let question = self.about(relates_to);
        if !self.stands(question).takes_a_pick() {
            return None;
        }
        let message = self.number();
        let row = json!({"message": message, "bot": self.bot, "status": "queued",
            "delivery": "steer", "relates_to": relates_to});
        self.line.push(row.clone());
        self.event("queued", Some(message), row);
        Some(message)
    }

    /// The oldest answer in line `taken` in by a turn, or back unread.
    fn leave(&mut self, taken: bool) {
        if self.line.is_empty() {
            return;
        }
        let row = self.line.remove(0);
        let message = row["message"].as_i64().unwrap();
        let ended = match taken {
            true => {
                let question = self.about(&row["relates_to"]);
                self.relate(asks::ANSWERED, question, row["relates_to"]["body"].clone());
                self.event("accepted", Some(message), json!({}));
                json!({"message": message, "status": "completed", "turn": message})
            }
            false => {
                let ended = json!({"message": message, "status": "withdrawn", "turn": null});
                self.event("message_ended", Some(message), ended.clone());
                ended
            }
        };
        self.left.insert(message, ended);
    }

    fn about(&self, relates_to: &Value) -> usize {
        let node = &relates_to["target"]["node"];
        (self.asked.iter())
            .position(|(asked, ..)| node == asked)
            .unwrap()
    }

    /// Where a question stands: answered, else waiting in line, else
    /// closed, else open.
    fn stands(&self, question: usize) -> asks::State {
        let node = self.asked[question].0;
        let states: Vec<asks::State> = (self.relations.iter())
            .filter(|relation| relation["node"] == node)
            .filter_map(asks::state_of)
            .collect();
        let answered = |state: &&asks::State| matches!(state, asks::State::Answered(_));
        let waits = (self.line.iter())
            .find(|row| row["relates_to"]["target"]["node"] == node)
            .and_then(|row| row["relates_to"]["body"]["words"].as_str())
            .map(|words| asks::State::InLine(words.to_owned()));
        (states.iter().find(answered).cloned())
            .or(waits)
            .or(states.first().cloned())
            .unwrap_or(asks::State::Open)
    }

    fn read(&mut self, asked: &Value) -> Value {
        match asked["op"].as_str().unwrap() {
            "bots" => json!({"bots": [{"name": "calc.lead", "bot_id": 1, "head": 1},
                {"name": self.bot, "bot_id": 2, "created_by": "calc.lead", "head": self.next}]}),
            "inspect" => json!({"name": asked["bot"], "head": self.next}),
            _ if asked["bot"] == "calc.lead" => json!({}),
            "relations" => {
                let listed: Vec<&Value> = (self.relations.iter().rev())
                    .filter(|relation| {
                        let named = |by: &str, of: &str| {
                            (asked[by].as_array()).is_none_or(|named| named.contains(&relation[of]))
                        };
                        named("kinds", "kind") && named("nodes", "node")
                    })
                    .collect();
                json!({"relations": listed, "next_before": null})
            }
            "messages" if asked["waiting"] == true => json!({"messages": self.line}),
            "messages" => {
                let row = (asked["after"].as_i64()).and_then(|after| self.left.get(&(after + 1)));
                json!({"messages": row.into_iter().collect::<Vec<_>>()})
            }
            "submit" => match self.answer(&asked["relates_to"]) {
                Some(message) => json!({"message": message, "turn": null, "status": "queued"}),
                None => json!({"error": "idempotency_conflict", "detail": "answered already"}),
            },
            "history_items" => {
                let mut read = history_read(&self.history, asked).unwrap();
                for entry in read["items"].as_array_mut().unwrap() {
                    let related: Vec<&Value> = (self.relations.iter())
                        .filter(|relation| relation["node"] == entry["node"])
                        .collect();
                    entry["relations"] = json!(related);
                }
                read
            }
            _ => history_read(&self.history, asked).unwrap_or_else(|| json!({})),
        }
    }
}

/// Numbers that look random, the same for the same seed (xorshift).
struct Dice(u64);

impl Dice {
    fn under(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % sides as u64) as usize
    }
}

type Shared = Arc<std::sync::Mutex<Store>>;

/// One step in the store alone: a question asked, answered in its agent's
/// own window, closed, or an answer leaving the line.
fn step(store: &Shared, dice: &mut Dice) -> String {
    let mut store = store.lock().unwrap();
    let asked = store.asked.len();
    match dice.under(8) {
        0 | 1 if asked < 2 => {
            store.ask();
            format!("ask {asked}")
        }
        2 | 3 if asked > 0 => {
            let question = dice.under(asked);
            let (node, _, call) = store.asked[question].clone();
            let words = format!("words {}", store.next);
            let answer = json!({"kind": asks::ANSWERED, "body": {"words": words},
                "target": {"node": node, "call_id": call}});
            store.answer(&answer);
            format!("answer {question}")
        }
        4 if asked > 0 => {
            let question = dice.under(asked);
            if store.stands(question) == asks::State::Open {
                let body = json!({"outcome": "withdrawn", "note": "moot"});
                store.relate(asks::CLOSED, question, body);
            }
            format!("close {question}")
        }
        5 => {
            store.leave(true);
            "take".into()
        }
        _ => {
            store.leave(false);
            "take back".into()
        }
    }
}

/// Every question's card and pin against the store.
fn check(app: &App, store: &Shared, key: impl Fn(&str) -> String, seed: u64, steps: &[String]) {
    let store = store.lock().unwrap();
    for (question, (node, turn, call)) in store.asked.iter().enumerate() {
        let key = key(&asks::id(*turn, call));
        let stands = store.stands(question);
        let of = || format!("question {question}, seed {seed}: {}", steps.join(", "));
        let pinned = app.asks.iter().filter(|ask| ask.key() == key).count();
        assert_eq!(
            pinned,
            usize::from(stands == asks::State::Open),
            "pins of {}",
            of()
        );
        // A task's question that never was open here has no card. One its
        // agent closed says so until an answer given late is read.
        let closed = (store.relations.iter())
            .any(|relation| relation["node"] == *node && relation["kind"] == asks::CLOSED);
        let late = closed && matches!(stands, asks::State::InLine(_));
        match app.cards.get(&key) {
            Some((_, ask, _)) if !late => assert_eq!(app.card_state(ask), stands, "{}", of()),
            Some(_) => {}
            None => assert!(app.fleet.is_some(), "no card of {}", of()),
        }
    }
}

/// One of the store's events, as the agent's own window hears it.
async fn hear(app: &mut App, event: Value) {
    if event["event"] != "asked" {
        return app.daemon(event).await;
    }
    // Drawn already by a page read since.
    let node = event["node"].as_i64().unwrap();
    if node > app.seen_node {
        app.seen_node = node;
        let (call, turn) = (event["call"].as_str().unwrap(), event["turn"].as_i64());
        app.commit_call(call, turn, asks::TOOL, &event["arguments"], "{}", false);
        app.asked(call, turn, &event["arguments"]);
    }
}

#[tokio::test]
async fn an_agents_own_questions_stand_as_the_store_says_in_any_order() {
    for seed in 1..=RUNS {
        let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let store = Store::new("b");
        let served = store.clone();
        let client = daemon_answering(move |asked| served.lock().unwrap().read(asked)).await;
        let mut app = app(client);
        app.width = 80;
        app.history().await;
        let mut steps = Vec::new();
        for _ in 0..24 {
            steps.push(match dice.under(12) {
                0..=4 => step(&store, &mut dice),
                // A lost connection: what it did not hear is read instead.
                5 => {
                    let (waiting, left) = {
                        let mut store = store.lock().unwrap();
                        store.events.clear();
                        (store.line.clone(), store.left.clone())
                    };
                    app.history_since(app.seen_node, true).await;
                    app.restaged(waiting, HashMap::new(), &left);
                    "reconnect".into()
                }
                6 => {
                    app.history().await;
                    "redraw".into()
                }
                7 => {
                    // Its reads beside it under way still, or done.
                    app.reread_own_asks();
                    match dice.under(2) {
                        0 => _ = app.asks_in().await,
                        _ => asks_read(&mut app).await,
                    }
                    "look".into()
                }
                8 => {
                    let asked = store.lock().unwrap().asked.last().cloned();
                    if let Some((_, turn, call)) = asked {
                        app.card_clicked(&asks::id(turn, &call));
                    }
                    "click".into()
                }
                _ => {
                    let event = store.lock().unwrap().events.pop_front();
                    let Some(event) = event else { continue };
                    let heard = format!("hear {}", event["event"].as_str().unwrap());
                    hear(&mut app, event).await;
                    heard
                }
            });
        }
        loop {
            let event = store.lock().unwrap().events.pop_front();
            let Some(event) = event else { break };
            hear(&mut app, event).await;
        }
        while app.own_asks_unread || app.asks_reading.is_some() {
            app.reread_own_asks();
            asks_read(&mut app).await;
        }
        check(&app, &store, str::to_owned, seed, &steps);
    }
}

/// One round of the loop's looks at the tasks, each read applied: it may
/// find what no event told yet.
async fn look(app: &mut App) {
    let fleet = app.fleet.as_mut().unwrap();
    // What an event of its question asks to read, then once more what
    // came while that was read.
    for _ in 0..3 {
        fleet.rescan_through().await;
    }
    let past = Instant::now().checked_sub(Duration::from_secs(5)).unwrap();
    (app.task_answers.iter_mut()).for_each(|answer| answer.checked = past);
    app.watched_at = None;
    app.recheck_task_answers_through().await;
    app.pin_task_asks();
    app.settle_task_asks_through().await;
}

#[tokio::test]
async fn a_tasks_questions_stand_as_the_store_says_in_any_order() {
    for seed in 1..=RUNS {
        let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let store = Store::new("calc.ask");
        let served = store.clone();
        let answer = move |asked: &Value| served.lock().unwrap().read(asked);
        let (client, events) = daemon_with_events(json!({}), answer).await;
        let mut fleet = Fleet::in_memory(client.clone(), events, "calc", "calc.lead");
        fleet.reconcile().await;
        let mut app = app(client);
        app.bot = "calc.lead".into();
        app.width = 80;
        app.fleet = Some(fleet);
        let mut steps = Vec::new();
        for _ in 0..24 {
            steps.push(match dice.under(12) {
                0..=4 => step(&store, &mut dice),
                5 | 6 => {
                    look(&mut app).await;
                    "look".into()
                }
                7 => {
                    let asked = store.lock().unwrap().asked.last().cloned();
                    if let Some((_, turn, call)) = asked {
                        app.card_clicked(&format!("@calc.ask/{}", asks::id(turn, &call)));
                    }
                    "click".into()
                }
                // Answered from the lead's window.
                8 if app.asking().is_some() => {
                    app.input.set("1");
                    app.submit().await;
                    app.beside_done().await;
                    "pick".into()
                }
                _ => {
                    let event = store.lock().unwrap().events.pop_front();
                    let Some(event) = event else { continue };
                    app.fleet.as_mut().unwrap().needs.event(&event);
                    app.pin_task_asks();
                    format!("hear {}", event["event"].as_str().unwrap())
                }
            });
        }
        for event in std::mem::take(&mut store.lock().unwrap().events) {
            app.fleet.as_mut().unwrap().needs.event(&event);
        }
        for _ in 0..4 {
            look(&mut app).await;
        }
        check(&app, &store, |id| format!("@calc.ask/{id}"), seed, &steps);
    }
}
