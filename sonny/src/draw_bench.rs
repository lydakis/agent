//! What the window itself spends to lay out a page at 50, 5,000 and
//! 10,000 agents, with no daemon and no terminal: the part of a load the
//! end-to-end bench (`bench/ui_loads.py`) cannot tell from its reads.
//! Ignored, so `cargo test` passes them by; run them on a release build:
//!
//!     cargo test --release -p sonny draw_bench -- --ignored --nocapture --test-threads 1
//!
//! Each prints, per size, the median and the slowest of its repeats in
//! microseconds, one line each, as `draw_bench NAME AGENTS p50_us max_us`.
use crate::{projects, status, switch};
use serde_json::{Value, json};
use std::time::Instant;

/// The sizes, as projects of agents: a lead and its tasks.
const SIZES: [(usize, usize); 3] = [(5, 10), (50, 100), (100, 100)];
const REPEATS: usize = 21;
const NOW: u64 = 1_800_000_000_000;

/// The rows `/status` reads for project `p`: its lead and its tasks,
/// every third closed, three working.
fn rows(p: usize, per: usize) -> Vec<status::Row> {
    (0..per)
        .map(|k| {
            let (name, bot) = match k {
                0 => ("lead".to_owned(), format!("p{p}.lead")),
                k => (format!("t{}", k - 1), format!("p{p}.t{}", k - 1)),
            };
            let state = match k {
                0 => status::IDLE,
                k if (k - 1) % 3 == 0 => status::DONE,
                1..=4 => status::WORKING,
                _ => status::IDLE,
            };
            let running = state == status::WORKING;
            status::Row {
                name,
                bot,
                title: if k == 0 {
                    String::new()
                } else {
                    format!("Task {k} of project {p}")
                },
                state: state.to_owned(),
                running,
                seconds: Some(42),
                at: Some(NOW - k as u64 * 1000),
                model: "Synthetic Model".to_owned(),
                profile: if k == 0 {
                    "lead".to_owned()
                } else {
                    "task".to_owned()
                },
                latest: "done".to_owned(),
                maker: if k == 0 {
                    String::new()
                } else {
                    format!("p{p}.lead")
                },
                group: status::State::of(state).group,
                ..Default::default()
            }
        })
        .collect()
}

/// The daemon's `bots` rows for every agent, as `/switch` reads them.
fn bots(projects: usize, per: usize) -> Vec<Value> {
    let mut out = Vec::with_capacity(projects * per);
    for p in 0..projects {
        for k in 0..per {
            let name = match k {
                0 => format!("p{p}.lead"),
                k => format!("p{p}.t{}", k - 1),
            };
            out.push(json!({
                "name": name,
                "workspace": format!("/tmp/w/p{p}"),
                "status": "idle",
                "running_turn": if (1..=4).contains(&k) { json!({"turn": 2}) } else { Value::Null },
                "last": {"turn": 1, "status": "completed"},
                "created_by": if k == 0 { Value::Null } else { json!(format!("p{p}.lead")) },
            }));
        }
    }
    out
}

/// Each run of `f`, timed; prints the line and gives the median.
fn timed(name: &str, agents: usize, mut f: impl FnMut()) -> u128 {
    let mut took: Vec<u128> = (0..REPEATS)
        .map(|_| {
            let began = Instant::now();
            f();
            began.elapsed().as_micros()
        })
        .collect();
    took.sort_unstable();
    let p50 = took[took.len() / 2];
    println!("draw_bench {name} {agents} {p50} {}", took[took.len() - 1]);
    p50
}

#[test]
#[ignore]
fn draw_bench_projects() {
    for (count, per) in SIZES {
        let listed: Vec<projects::Project> = (0..count)
            .map(|p| {
                let rows = rows(p, per);
                let counts = status::counts(&rows);
                projects::Project {
                    lead: format!("p{p}.lead"),
                    name: format!("p{p}"),
                    title: format!("Proj {p:03}"),
                    folder: format!("/tmp/w/p{p}"),
                    counts,
                    state: status::WORKING.to_owned(),
                    last: NOW,
                    agents: status::agents(&format!("Proj {p:03}"), &rows),
                    ..Default::default()
                }
            })
            .collect();
        // The page set from a read and drawn, as an open does.
        timed("projects_open", count * per, || {
            let mut view = projects::View::new("p0.lead");
            view.set(listed.clone(), NOW);
            std::hint::black_box(view.lines(150, 40, NOW));
        });
        // The pick moved and the page drawn again.
        let mut view = projects::View::new("p0.lead");
        view.set(listed.clone(), NOW);
        let down =
            ratatui::crossterm::event::KeyEvent::from(ratatui::crossterm::event::KeyCode::Down);
        timed("projects_pick", count * per, || {
            view.key(&down, NOW);
            std::hint::black_box(view.lines(150, 40, NOW));
        });
    }
}

#[test]
#[ignore]
fn draw_bench_status() {
    for (count, per) in SIZES {
        let project = rows(0, per);
        timed("status_card", count * per, || {
            std::hint::black_box(status::card(
                "Proj 000",
                &project,
                45,
                &[],
                status::Details::Quiet,
                &[],
            ));
        });
        // Every project's rows counted, as the footer and Projects' head
        // count them.
        let every: Vec<Vec<status::Row>> = (0..count).map(|p| rows(p, per)).collect();
        timed("status_count_every", count * per, || {
            for rows in &every {
                std::hint::black_box(status::counts(rows));
            }
        });
    }
}

#[test]
#[ignore]
fn draw_bench_switch() {
    for (count, per) in SIZES {
        let bots = bots(count, per);
        let open = || {
            switch::Picker::new(
                &bots,
                |_| false,
                |_| None,
                "p0.lead",
                Some("p0"),
                "/tmp/w/p0",
                None,
                crate::fuzzy::Picks::default(),
            )
        };
        timed("switch_open", count * per, || {
            std::hint::black_box(open());
        });
        let mut picker = open();
        let typed = ["p", "p1", "p1.", "p1.t", "p1.t2"];
        timed("switch_type", count * per, || {
            for filter in typed {
                picker.narrow(filter.to_owned());
                std::hint::black_box(picker.rows().len());
            }
        });
    }
}

/// A tab of `count` rows, long ones wrapping, a lead's task list tagged
/// at `tasks`, drawn once at 100 columns.
fn tab(count: usize, tasks: usize) -> crate::screen::Screen {
    use ratatui::text::Line;
    let lines: Vec<Line<'static>> = (0..count)
        .map(|i| match i % 3 {
            0 => Line::from(format!("• Row {i} of the lead's long day, ").repeat(3)),
            1 => Line::from(format!("  row {i}")),
            _ => Line::default(),
        })
        .collect();
    let mut screen = crate::screen::Screen::default();
    let tag = crate::screen::Mark::Tag(crate::screen::Tag::Tasks(1));
    screen.push_marked(lines, vec![(tasks, tag)]);
    drawn(&mut screen);
    screen
}

fn drawn(screen: &mut crate::screen::Screen) {
    let area = ratatui::layout::Rect::new(0, 0, 100, 30);
    let mut buf = ratatui::buffer::Buffer::empty(area);
    screen.render(area, &mut buf, |_| None);
    std::hint::black_box(buf);
}

/// A tagged row's change in a tab of 50, 2,000 and 12,000 rows, as a
/// lead's task states read again every 3 s change it, then the frame:
/// near the top of the tab, and at its newest rows. The column says rows.
#[test]
#[ignore]
fn draw_bench_relay() {
    use ratatui::text::Line;
    for count in [50, 2_000, 12_000] {
        for (name, at) in [("relay_far_up", 4), ("relay_newest", count - 2)] {
            let mut screen = tab(count, at);
            let mut open = false;
            timed(name, count, || {
                open = !open;
                let lines = match open {
                    true => vec![
                        Line::from("• Started 2 tasks ▾"),
                        Line::from("  a: working on the tallies"),
                        Line::from("  b: done"),
                    ],
                    false => vec![Line::from("• Started 2 tasks ▸")],
                };
                let tag = crate::screen::Tag::Tasks(1);
                assert!(screen.replace_tagged(tag, lines, Vec::new()));
                drawn(&mut screen);
            });
        }
    }
}
