//! The observation lane: reads that decide nothing (history, turns,
//! listings, usage) run beside the service loop instead of inside it, so a
//! deep history read never holds another session's submit, interrupt or
//! pause behind it. As Kubernetes' API Priority and Fairness does, reads
//! take seats by priority level ([`Priority`]): bots' reads take at most
//! all of the store's readers but one, so turns' own reads always find
//! one, and a person's reads, such as a window's, may take one seat more,
//! so they never wait for bots' reads to end. Reads wait for a seat in
//! the order they came. A session waits for its own read before its next
//! request is taken (the run loop parks it), so each session's requests
//! keep their order and every session has at most one read here. A read
//! whose session closes before it has a seat is dropped unread, as an
//! HTTP server drops a request whose client has gone.
use agent_runtime::{
    Error, Result,
    output::{Output, Reply},
    store::{Priority, carry},
};
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::{Id, JoinSet};

/// Who asked for a read, and where its answer goes.
pub struct Asker {
    pub session: u64,
    pub output: Output,
    pub id: Value,
}

/// Sends a read's answer to its asker, saying whether it was sent. It runs
/// in the read's own task: a page of history can be megabytes to write out,
/// which the service loop does not wait for either.
pub type Deliver = fn(u64, Output, Value, Result<Reply>) -> BoxFuture<'static, bool>;

/// Reader seats, shared by the lane's reads and follows' replay pages: a
/// read holds one while it reads, never while it delivers. There is one
/// seat more than bots' reads may take, so a person's read always finds
/// one.
pub struct Seats {
    all: Arc<Semaphore>,
    bots: Arc<Semaphore>,
}

/// A seat, given back as it drops.
pub struct Seat {
    _bots: Option<OwnedSemaphorePermit>,
    _all: OwnedSemaphorePermit,
}

impl Seats {
    pub fn new(bots: usize) -> Self {
        let bots = bots.max(1);
        Seats {
            all: Arc::new(Semaphore::new(bots + 1)),
            bots: Arc::new(Semaphore::new(bots)),
        }
    }

    /// A seat at the level of the reads queued now.
    pub async fn take(&self) -> Seat {
        let bots = match Priority::current() {
            Priority::Bots => Some(self.bots.clone().acquire_owned().await),
            Priority::Person => None,
        };
        let all = self.all.clone().acquire_owned().await;
        Seat {
            _bots: bots.map(|seat| seat.expect("seats are never closed")),
            _all: all.expect("seats are never closed"),
        }
    }

    /// Seats no read holds.
    #[cfg(test)]
    pub fn free(&self) -> usize {
        self.all.available_permits()
    }
}

pub struct Lane {
    seats: Arc<Seats>,
    running: JoinSet<bool>,
    askers: HashMap<Id, Asker>,
    /// Sessions given a read since the run loop last looked: it parks them.
    parked: Vec<u64>,
    deliver: Deliver,
}

impl Lane {
    /// A lane whose bots' reads take at most `bots` seats.
    pub fn new(bots: usize, deliver: Deliver) -> Self {
        Lane {
            seats: Arc::new(Seats::new(bots)),
            running: JoinSet::new(),
            askers: HashMap::new(),
            parked: Vec::new(),
            deliver,
        }
    }

    /// The lane's reader seats, for other observers to share.
    pub fn seats(&self) -> Arc<Seats> {
        self.seats.clone()
    }

    /// Run `read` for `asker` once a seat is free, and answer it; its
    /// session is parked until `next` says it was answered.
    pub fn observe<T: Into<Reply>>(
        &mut self,
        asker: Asker,
        read: impl Future<Output = Result<T>> + Send + 'static,
    ) {
        self.parked.push(asker.session);
        let (session, output, id) = (asker.session, asker.output.clone(), asker.id.clone());
        let (deliver, seats) = (self.deliver, self.seats.clone());
        let mut closed = output.subscribe_closed();
        let task = self.running.spawn(carry(async move {
            // A session that closed can take no answer: its read is
            // dropped where it is, waiting for a seat or for the store, and
            // what it had not yet asked of the store is never made.
            let answer = tokio::select! {
                biased;
                Ok(_) = closed.wait_for(|closed| *closed) => return false,
                answer = async {
                    let _seat = seats.take().await;
                    read.await.map(Into::into)
                } => answer,
            };
            deliver(session, output, id, answer).await
        }));
        self.askers.insert(task.id(), asker);
    }

    /// The sessions given a read since the last call.
    pub fn parked(&mut self) -> std::vec::Drain<'_, u64> {
        self.parked.drain(..)
    }

    /// No read running or waiting.
    pub fn is_empty(&self) -> bool {
        self.running.is_empty()
    }

    /// The next read answered, who asked for it, and whether the answer
    /// reached them. Cancel-safe.
    pub async fn next(&mut self) -> Option<(Asker, bool)> {
        let joined = self.running.join_next_with_id().await?;
        let (task, sent) = match joined {
            Ok((task, sent)) => (task, Some(sent)),
            Err(error) => (error.id(), None),
        };
        let asker = self.askers.remove(&task).expect("every read has its asker");
        // A task that failed answered nothing: a small refusal says so.
        let sent = sent.unwrap_or_else(|| {
            let failed = Err(Error::new("observation_failed"));
            asker
                .output
                .try_respond_reply(asker.id.clone(), failed)
                .is_ok()
        });
        Some((asker, sent))
    }

    /// Stop every read: at shutdown, answering is no longer owed, and the
    /// outputs they hold must go before stdout joins.
    pub async fn stop(&mut self) {
        self.running.abort_all();
        while self.running.join_next().await.is_some() {}
        self.askers.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::sync::oneshot;

    /// What each test's reads answered, by session.
    static ANSWERED: Mutex<Vec<(u64, std::result::Result<Value, String>)>> = Mutex::new(Vec::new());

    fn noted(session: u64, _: Output, _: Value, result: Result<Reply>) -> BoxFuture<'static, bool> {
        let result = result.map(|reply| match reply {
            Reply::Value(value) => value,
            Reply::Json(json) => serde_json::from_slice(&json).unwrap(),
        });
        ANSWERED
            .lock()
            .unwrap()
            .push((session, result.map_err(|e| e.code)));
        Box::pin(async { true })
    }

    fn asker(session: u64) -> Asker {
        Asker {
            session,
            output: Output::writer(tokio::io::sink()),
            id: Value::from(session),
        }
    }

    fn answered(session: u64) -> Vec<std::result::Result<Value, String>> {
        let answered = ANSWERED.lock().unwrap();
        (answered.iter())
            .filter(|(asked, _)| *asked == session)
            .map(|(_, answer)| answer.clone())
            .collect()
    }

    #[tokio::test]
    async fn reads_past_the_seats_wait_in_order_and_each_answer_names_its_asker() {
        let mut lane = Lane::new(1, noted);
        let (first, held) = oneshot::channel::<()>();
        lane.observe(asker(1), async move {
            let _ = held.await;
            Ok(Value::from("one"))
        });
        lane.observe(asker(2), async { Ok(Value::from("two")) });
        assert_eq!(lane.parked().collect::<Vec<_>>(), [1, 2]);
        // The second waits for the first's seat.
        let early = tokio::time::timeout(Duration::from_millis(20), lane.next()).await;
        assert!(early.is_err(), "a read ran past the lane's seats");
        assert!(answered(2).is_empty());
        first.send(()).unwrap();
        let (asker, sent) = lane.next().await.unwrap();
        assert_eq!((asker.session, sent), (1, true));
        assert_eq!(answered(1), [Ok(Value::from("one"))]);
        let (asker, sent) = lane.next().await.unwrap();
        assert_eq!((asker.session, sent), (2, true));
        assert_eq!(answered(2), [Ok(Value::from("two"))]);
        assert!(lane.is_empty());
        assert!(lane.next().await.is_none());
    }

    #[tokio::test]
    async fn a_read_whose_session_closed_before_it_had_a_seat_is_dropped_unread() {
        let mut lane = Lane::new(1, noted);
        let (first, held) = oneshot::channel::<()>();
        lane.observe(asker(51), async move {
            let _ = held.await;
            Ok(Value::from("one"))
        });
        // Waiting behind the first for the only seat, its session closes.
        let gone = asker(52);
        let output = gone.output.clone();
        let read = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reading = read.clone();
        lane.observe(gone, async move {
            reading.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(Value::from("two"))
        });
        output.close();
        let (asker, sent) = lane.next().await.unwrap();
        assert_eq!((asker.session, sent), (52, false));
        first.send(()).unwrap();
        let (asker, sent) = lane.next().await.unwrap();
        assert_eq!((asker.session, sent), (51, true));
        assert!(
            !read.load(std::sync::atomic::Ordering::SeqCst),
            "a read nobody takes was made"
        );
        assert!(answered(52).is_empty());
    }

    #[tokio::test]
    async fn a_read_whose_session_closed_while_it_waited_on_the_store_lets_go() {
        let mut lane = Lane::new(1, noted);
        let seats = lane.seats();
        let gone = asker(61);
        let output = gone.output.clone();
        let (asked, waits) = oneshot::channel::<()>();
        let (_store, answers) = oneshot::channel::<()>();
        lane.observe(gone, async move {
            // Seated, it waits on the store, as for a reader to take it.
            let _ = asked.send(());
            let _ = answers.await;
            Ok(Value::from("late"))
        });
        waits.await.unwrap();
        output.close();
        let next = tokio::time::timeout(Duration::from_secs(1), lane.next()).await;
        let (closed, sent) = next
            .expect("a closed session's read must not wait on the store")
            .unwrap();
        assert_eq!((closed.session, sent), (61, false));
        // Its seat is free for the next read.
        lane.observe(asker(62), async { Ok(Value::from("next")) });
        let (asker, sent) = lane.next().await.unwrap();
        assert_eq!((asker.session, sent), (62, true));
        assert_eq!(seats.free(), 2);
        assert!(answered(61).is_empty());
    }

    #[tokio::test]
    async fn a_seat_another_observer_holds_is_not_the_lane_s_to_take() {
        let mut lane = Lane::new(2, noted);
        let seats = lane.seats();
        // Replay pages hold both seats bots' reads may take: the lane's
        // read, a bot's too, waits for one.
        let held = (seats.take().await, seats.take().await);
        lane.observe(asker(31), async { Ok(Value::from("read")) });
        let early = tokio::time::timeout(Duration::from_millis(20), lane.next()).await;
        assert!(early.is_err(), "a read took a seat a replay held");
        drop(held);
        let (asker, sent) = lane.next().await.unwrap();
        assert_eq!((asker.session, sent), (31, true));
        assert_eq!(seats.free(), 3);
    }

    #[tokio::test]
    async fn a_person_s_read_never_waits_for_bots_reads() {
        let mut lane = Lane::new(2, noted);
        let (first, held) = oneshot::channel::<()>();
        let (second, also_held) = oneshot::channel::<()>();
        // Bots' reads hold every seat they may.
        lane.observe(asker(41), async move {
            let _ = held.await;
            Ok(Value::from("bots"))
        });
        lane.observe(asker(42), async move {
            let _ = also_held.await;
            Ok(Value::from("bots"))
        });
        lane.observe(asker(43), async { Ok(Value::from("bots waiting")) });
        // A window's read takes the seat kept for a person.
        let window = agent_runtime::store::Who::default();
        agent_runtime::store::asked_by(window, async {
            lane.observe(asker(44), async { Ok(Value::from("person")) });
        })
        .await;
        let (asker, sent) = lane.next().await.unwrap();
        assert_eq!((asker.session, sent), (44, true));
        assert!(
            answered(43).is_empty(),
            "a bot's read took the person's seat"
        );
        first.send(()).unwrap();
        second.send(()).unwrap();
        let mut rest: Vec<u64> = Vec::new();
        while let Some((asker, _)) = lane.next().await {
            rest.push(asker.session);
        }
        rest.sort();
        assert_eq!(rest, [41, 42, 43]);
    }

    #[tokio::test]
    async fn a_read_that_panics_still_answers_its_asker() {
        let mut lane = Lane::new(2, noted);
        let (daemon, client) = tokio::io::duplex(4096);
        let asked = Asker {
            session: 7,
            output: Output::writer(daemon),
            id: Value::from(70),
        };
        lane.observe::<Value>(asked, async { panic!("a broken read") });
        let (asker, sent) = lane.next().await.unwrap();
        assert_eq!((asker.session, sent), (7, true));
        let mut lines = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(client));
        let line = lines.next_line().await.unwrap().unwrap();
        let answer: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            (&answer["id"], &answer["error"]),
            (&Value::from(70), &Value::from("observation_failed"))
        );
    }
}
