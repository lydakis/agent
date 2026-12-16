//! What the commons' calls cost as one thread grows, and how long the
//! lock is held with a long thread beside the rest. Run in release:
//!
//! `SONNY_COMMONS_SCALE=200,10000,100000,1000000 cargo test -p sonny --release commons::scale -- --ignored --nocapture --test-threads 1`
//!
//! `SONNY_COMMONS_POST` is each seeded post's text in bytes (200 when
//! unset), so 16384 measures posts at the most a post holds.
//! `TMPDIR=/dev/shm` keeps the disk's flushes of the commons' other files
//! out of the numbers.
use super::*;
use std::time::{Duration, Instant};

fn sizes() -> Vec<usize> {
    std::env::var("SONNY_COMMONS_SCALE")
        .unwrap_or_else(|_| "200,10000,100000,1000000".into())
        .split(',')
        .filter_map(|n| n.trim().parse().ok())
        .collect()
}

fn text_bytes() -> usize {
    std::env::var("SONNY_COMMONS_POST")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(200)
}

fn home(name: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("sonny-scale-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    home
}

/// `thread` written straight to its file with `count` posts by fifty
/// agents, as a long conversation leaves it: work on `a/b` when `work`.
fn seed(dir: &Path, thread: &str, count: usize, work: bool) {
    use std::io::Write;
    std::fs::create_dir_all(dir).unwrap();
    let words = "the cache misses after the upgrade and the lockfile drifts ";
    let text: String = words.chars().cycle().take(text_bytes()).collect();
    let file = std::fs::File::create(dir.join(format!("{thread}.jsonl"))).unwrap();
    let mut out = std::io::BufWriter::new(file);
    for n in 0..count {
        let mut post = json!({"by": format!("a.w{}", n % 50), "at": 1_700_000_000 + n,
            "text": text, "project": "a", "sonny": "0.0.0"});
        if n == 0 {
            post["title"] = json!(format!("Seeded {thread}"));
            if work {
                post["board"] = json!("a/b");
                post["do"] = json!("open");
            }
        }
        writeln!(out, "{post}").unwrap();
    }
    out.flush().unwrap();
}

fn call(home: &Path, by: &str, arguments: Value) -> Result<Value, String> {
    super::call(home, by, None, by, None, Some("a"), &arguments)
}

/// The median of `runs` timings of `f`.
fn median(runs: usize, mut f: impl FnMut(usize)) -> Duration {
    let mut took: Vec<Duration> = (0..runs)
        .map(|run| {
            let started = Instant::now();
            f(run);
            started.elapsed()
        })
        .collect();
    took.sort();
    took[runs / 2]
}

fn ms(d: Duration) -> String {
    format!("{:.2}", d.as_secs_f64() * 1000.0)
}

#[test]
#[ignore]
fn calls_as_a_thread_grows() {
    println!(
        "posts\tpost_bytes\tfirst_call\treply\treply_behind\tboard_set\ttake\tread_from_mid\tread_unseen\tread_last\tnews\tlist\t(ms, median)"
    );
    for count in sizes() {
        let home = home(&format!("calls-{count}"));
        let dir = dir(&home);
        seed(&dir, "big", count, false);
        seed(&dir, "work", count, true);
        let cursor = home.join("cursor");
        std::fs::create_dir_all(&cursor).unwrap();
        assert!(news(&home, &cursor).mark_read());
        // The first call after an upgrade, which may read the thread whole.
        let first = median(1, |_| {
            call(&home, "a.first", json!({"read": "big", "from": 0})).unwrap();
        });
        // The writers have read the threads they write in, as an agent
        // replying has; one that has not is shown the page it missed.
        let every: Vec<usize> = (0..count + 1).collect();
        for (by, thread) in [
            ("a.r", "big"),
            ("a.n", "big"),
            ("a.s", "work"),
            ("a.t", "work"),
        ] {
            super::told(&home, by, thread, &every);
        }
        let reply = median(15, |run| {
            let said = call(
                &home,
                "a.r",
                json!({"reply": {"thread": "big", "text": format!("reply {run}")}}),
            );
            said.unwrap();
        });
        // A writer shown none of it: its reply counts what it missed.
        let behind = median(15, |run| {
            let said = call(
                &home,
                &format!("a.b{run}"),
                json!({"reply": {"thread": "big", "text": format!("behind {run}")}}),
            );
            said.unwrap();
        });
        let set = median(15, |run| {
            let said = call(
                &home,
                "a.s",
                json!({"reply": {"thread": "work", "labels": {"k": format!("v{run}")}}}),
            );
            said.unwrap();
        });
        let mut takes = Vec::new();
        for _ in 0..9 {
            takes.push(median(1, |_| {
                call(
                    &home,
                    "a.t",
                    json!({"reply": {"thread": "work", "do": "take"}}),
                )
                .unwrap();
            }));
            call(
                &home,
                "a.t",
                json!({"reply": {"thread": "work", "do": "drop", "text": "back"}}),
            )
            .unwrap();
        }
        takes.sort();
        let take = takes[takes.len() / 2];
        let mid = median(15, |_| {
            call(&home, "a.m", json!({"read": "big", "from": count / 2})).unwrap();
        });
        let unseen = median(15, |run| {
            call(&home, &format!("a.u{run}"), json!({"read": "big"})).unwrap();
        });
        let last = median(15, |_| {
            call(&home, "a.k", json!({"read": "big", "last": 1})).unwrap();
        });
        let mut polls = Vec::new();
        for run in 0..15 {
            call(
                &home,
                "a.n",
                json!({"reply": {"thread": "big", "text": format!("news {run}")}}),
            )
            .unwrap();
            let started = Instant::now();
            let news = news(&home, &cursor);
            polls.push(started.elapsed());
            assert!(!news.lines.is_empty());
            assert!(news.mark_read());
        }
        polls.sort();
        let news_took = polls[polls.len() / 2];
        let list = median(15, |_| {
            call(&home, "a.l", json!({})).unwrap();
        });
        println!(
            "{count}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            text_bytes(),
            ms(first),
            ms(reply),
            ms(behind),
            ms(set),
            ms(take),
            ms(mid),
            ms(unseen),
            ms(last),
            ms(news_took),
            ms(list)
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}

/// How long each of `writers` agents' calls holds the lock, one after
/// another so each call's time is its hold, with and without a long
/// thread in the folder: a reply to one of twenty short threads, and
/// every fifth a step on short work, which reads every thread's summary.
#[test]
#[ignore]
fn lock_holds_beside_a_long_thread() {
    let long = std::env::var("SONNY_COMMONS_LONG")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(100_000);
    println!("writers\tlong_thread\tp50\tp99\tmax\t(ms)");
    for writers in [50usize, 5_000] {
        for with in [0, long] {
            let home = home(&format!("holds-{writers}-{with}"));
            let dir = dir(&home);
            for n in 0..20 {
                seed(&dir, &format!("short{n}"), 20, n % 5 == 0);
            }
            if with > 0 {
                seed(&dir, "long", with, true);
                // Read once, as any call after an upgrade does.
                call(&home, "a.first", json!({"read": "long", "from": 0})).unwrap();
            }
            let mut holds: Vec<Duration> = (0..writers)
                .map(|n| {
                    let by = format!("a.w{n}");
                    let arguments = match n % 5 {
                        0 => json!({"reply": {"thread": format!("short{}", (n / 5 % 4) * 5),
                            "labels": {"k": format!("v{n}")}}}),
                        _ => json!({"reply": {"thread": format!("short{}", n % 20),
                            "text": format!("post {n}")}}),
                    };
                    let started = Instant::now();
                    call(&home, &by, arguments).unwrap();
                    started.elapsed()
                })
                .collect();
            holds.sort();
            let at = |q: f64| holds[((holds.len() as f64 * q) as usize).min(holds.len() - 1)];
            println!(
                "{writers}\t{with}\t{}\t{}\t{}",
                ms(at(0.5)),
                ms(at(0.99)),
                ms(*holds.last().unwrap())
            );
            let _ = std::fs::remove_dir_all(&home);
        }
    }
}

#[test]
#[ignore]
fn the_thread_screen_as_a_thread_grows() {
    println!("posts\tpost_bytes\topen\tredraw\tnew_post\t(ms, median)");
    for count in sizes() {
        let home = home(&format!("screen-{count}"));
        let dir = dir(&home);
        seed(&dir, "big", count, false);
        // The first post after an upgrade reads the thread whole once.
        call(
            &home,
            "a.r",
            json!({"reply": {"thread": "big", "text": "first"}}),
        )
        .unwrap();
        let mut view = View::open(&home, "a".into());
        let open = median(5, |_| {
            view.pages.clear();
            view.open_thread_page("big".into());
            view.card(100);
        });
        let redraw = median(5, |_| {
            view.card(100);
        });
        let new_post = median(5, |run| {
            let said = call(
                &home,
                "a.r",
                json!({"reply": {"thread": "big", "text": format!("reply {run}")}}),
            );
            said.unwrap();
            view.reload();
            view.card(100);
        });
        println!(
            "{count}\t{}\t{}\t{}\t{}",
            text_bytes(),
            ms(open),
            ms(redraw),
            ms(new_post)
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}
