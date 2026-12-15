//! The daemon holds every reply. Frame assertions use the real terminal
//! draw path, not a second renderer for the inspection page.
use super::*;
use crate::{
    Event, KeyCode, KeyEvent, KeyModifiers, Watch,
    key_loop_test::{frame, frame_in, held_daemon, window},
    look::Look,
    pane, projects,
};
use ratatui::style::{Modifier, Style};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

fn key(code: KeyCode) -> Event {
    Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
}
fn inspect() -> Event {
    key(KeyCode::Char('i'))
}
fn text(b: &Buffer, y: u16) -> String {
    (0..b.area.width)
        .map(|x| b[(x, y)].symbol())
        .collect::<String>()
        .trim_end()
        .to_owned()
}

fn row(name: &str, maker: &str) -> Row {
    let mut row = Row {
        bot: format!("tally.{name}"),
        name: name.into(),
        state: status::WORKING.into(),
        group: status::Group::Working,
        running: true,
        seconds: Some(240),
        head: Some(71),
        ..Default::default()
    };
    if !maker.is_empty() {
        row.maker = format!("tally.{maker}");
    }
    row
}

fn task() -> Row {
    Row {
        title: "Check the README examples".into(),
        ..row("readme", "lead")
    }
}

type Log = Arc<Mutex<Vec<(Instant, Value)>>>;
async fn held() -> (App, Log) {
    let (client, _events, _tell, asked, socket) =
        held_daemon(Duration::from_secs(60), json!([]), json!([])).await;
    let mut app = window(client, socket);
    app.open_pane(pane::Pane::card("status", crate::PICK_KEYS));
    let mut watch = Watch {
        project: "tally".into(),
        rows: vec![task()],
        read: Instant::now(),
        alerts: Vec::new(),
        machine: Vec::new(),
        machine_open: false,
        open: Vec::new(),
        background: None,
        usage: None,
        audit: None,
        commons: None,
        memory: None,
        sky: None,
        problems: None,
        picked: None,
        pick: Some(0),
        helpers: Vec::new(),
        more: false,
        run: None,
        stop: None,
        listed: true,
        drawn: Default::default(),
        finding: None,
        asked: Default::default(),
        sent: None,
    };
    watch.pick = crate::card_picks(&watch, 60)
        .iter()
        .position(|r| matches!(r,crate::Picked::Agent(bot) if bot=="tally.readme"));
    assert!(watch.pick.is_some());
    app.watch = Some(watch);
    (app, asked)
}

fn ready(app: &mut App) {
    let page = &mut app.agent_page.as_mut().unwrap().page;
    page.read = Some(Ok(read::Fields {
        step: Some("Port examples to the new flags".into()),
        held: vec![Holding {
            board: "tally/docs".into(),
            title: "Round half cents".into(),
            thread: "examples".into(),
        }],
    }));
    page.children = vec![
        Row {
            seconds: Some(120),
            ..row("readme.1", "readme")
        },
        Row {
            running: false,
            seconds: None,
            state: status::IDLE.into(),
            group: status::Group::Idle,
            ..row("readme.2", "readme")
        },
    ];
}

#[tokio::test]
async fn items_1_2_3_6_8_status_and_pane_list_open_at_once() {
    let (mut app, _) = held().await;
    frame(&mut app, 60, 18);
    app.key(inspect()).await;
    let first = frame(&mut app, 60, 18);
    assert!(text(&first, 0).contains("i inspect"));
    assert_eq!(text(&first, 2), " Check the README examples");
    assert_eq!(text(&first, 3), " readme · task of lead");
    assert_eq!(text(&first, 5), " ● working · 4m 00s");
    assert!(text(&first, 7).is_empty());
    let pages = app.agent_page.as_mut().unwrap();
    assert!(pages.page.job.is_some());
    pages.page.since = Instant::now() - Duration::from_millis(700);
    let slow = frame(&mut app, 60, 18);
    assert_eq!(text(&slow, 7), " reading…");
    let pages = app.agent_page.as_mut().unwrap();
    pages.page.since = Instant::now() - Duration::from_secs(3);
    assert!(text(&frame(&mut app, 60, 18), 7).starts_with(" reading… 3s"));
    let pages = app.agent_page.as_mut().unwrap();
    pages.page.read = Some(Err("timed out".into()));
    assert_eq!(
        text(&frame(&mut app, 60, 18), 7),
        "✗ could not read readme: timed out"
    );
    app.key(key(KeyCode::Esc)).await;
    assert!(app.watch.is_some() && app.agent_page.is_none());
    app.watch = None;
    let lead = row("lead", "");
    app.margin
        .set_agents(status::agents("Tally", &[lead, task()]), &app.bot);
    app.open_pane(pane::Pane::margin());
    let list = frame(&mut app, 60, 18);
    assert!(text(&list, 0).contains("i inspect"));
    let screen = &mut app.pane.as_mut().unwrap().screen;
    assert!(screen.pick_link(true, true));
    assert!(screen.pick_link(true, true));
    app.key(inspect()).await;
    assert_eq!(
        text(&frame(&mut app, 60, 18), 2),
        " Check the README examples"
    );
    app.key(key(KeyCode::Left)).await;
    assert!(app.agent_page.is_none());
    assert!(app.pane.as_ref().unwrap().is_margin());
}

#[tokio::test]
async fn items_4_5_7_links_open_work_and_inspect_a_helper_one_page_deeper() {
    let (mut app, _) = held().await;
    app.key(inspect()).await;
    ready(&mut app);
    let page = frame(&mut app, 60, 18);
    assert_eq!(text(&page, 7), " now     Port examples to the new flags");
    assert_eq!(text(&page, 8), " holds   Round half cents · tally/docs");
    assert_eq!(text(&page, 10), " Helpers · 2");
    app.key(key(KeyCode::Down)).await;
    let pages = app.agent_page.as_mut().unwrap();
    assert!(
        matches!(pages.event(&key(KeyCode::Enter)),Action::Thread(thread) if thread=="examples")
    );
    let click = Event::Mouse(crate::event::MouseEvent {
        kind: crate::event::MouseEventKind::Down(crate::event::MouseButton::Left),
        column: 12,
        row: 8,
        modifiers: KeyModifiers::NONE,
    });
    assert!(matches!(pages.event(&click),Action::Thread(thread) if thread=="examples"));
    app.key(key(KeyCode::Down)).await;
    app.key(inspect()).await;
    assert_eq!(text(&frame(&mut app, 60, 18), 2), " readme.1");
    app.key(key(KeyCode::Char('<'))).await;
    let pages = app.agent_page.as_mut().unwrap();
    pages.page.row.running = false;
    pages.page.row.state = status::IDLE.into();
    let more = pages.page.children[0].clone();
    pages.page.children.extend(std::iter::repeat_n(more, 15));
    let rest = frame(&mut app, 60, 13);
    assert_eq!(text(&rest, 7), " was on  Port examples to the new flags");
    assert_eq!(text(&rest, 12), " … 16 more");
    let pages = app.agent_page.as_mut().unwrap();
    assert!(
        matches!(pages.event(&key(KeyCode::Enter)), Action::Open(bot) if bot=="tally.readme.1")
    );
    app.key(key(KeyCode::Esc)).await;
    assert!(app.agent_page.is_none());
}

#[tokio::test]
async fn item_9_only_a_moved_subject_can_add_a_read_after_the_status_interval() {
    let (mut app, log) = held().await;
    let count = || {
        log.lock()
            .unwrap()
            .iter()
            .filter(|(_, q)| q["op"] == "history_nodes" && q["bot"] == "tally.readme")
            .count()
    };
    let wait = |n| async move {
        tokio::time::timeout(Duration::from_secs(2), async {
            while count() < n {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    };
    app.key(inspect()).await;
    wait(1).await;
    let before = app
        .agent_page
        .as_ref()
        .unwrap()
        .page
        .job
        .as_ref()
        .unwrap()
        .task
        .abort_handle();
    for _ in 0..16 {
        app.key(key(KeyCode::Down)).await;
        frame(&mut app, 60, 16);
        app.page_tick();
    }
    assert_eq!(count(), 1);
    let watch = app.watch.as_mut().unwrap();
    watch.rows.push(row("else", "lead"));
    watch.read = Instant::now();
    app.page_tick();
    assert!(!app.agent_page.as_ref().unwrap().page.dirty);
    let watch = app.watch.as_mut().unwrap();
    watch.rows[0].head = Some(72);
    watch.read += Duration::from_secs(1);
    app.page_tick();
    let page = &mut app.agent_page.as_mut().unwrap().page;
    assert!(page.dirty && page.job.is_none());
    page.requested = Some(Instant::now() - crate::STATUS_AGAIN);
    app.page_tick();
    wait(2).await;
    assert!(before.is_finished());
    assert_eq!(count(), 2);
    let after = app
        .agent_page
        .as_ref()
        .unwrap()
        .page
        .job
        .as_ref()
        .unwrap()
        .task
        .abort_handle();
    app.key(key(KeyCode::Esc)).await;
    tokio::task::yield_now().await;
    assert!(after.is_finished());
}

fn projects(app: &mut App) {
    let mut view = projects::View::new("tally.lead").showing(&app.bot);
    let lead = Row {
        state: status::IDLE.into(),
        group: status::Group::Idle,
        running: false,
        seconds: None,
        ..row("lead", "")
    };
    let mut project = projects::Project {
        lead: lead.bot.clone(),
        name: "tally".into(),
        title: "Tally invoices".into(),
        state: status::WORKING.into(),
        agents: status::agents("Tally invoices", &[lead, task()]),
        last: crate::now_ms(),
        ..Default::default()
    };
    project.counts.working = 1;
    view.set(vec![project], crate::now_ms());
    app.projects = Some(Box::new(crate::ProjectsOpen {
        view,
        base: vec![],
        job: None,
        read_at: None,
        state: Default::default(),
        whole: true,
        told: None,
        waiting: Default::default(),
        version: None,
        pins: vec![],
        page: Rect::default(),
        side: Rect::default(),
    }));
}

#[tokio::test]
async fn items_10_11_12_projects_keeps_the_pick_only_a_visible_pane_inspects() {
    let (mut app, _) = held().await;
    projects(&mut app);
    let first = frame(&mut app, 166, 24);
    assert!(text(&first, 0).contains("i inspect"));
    app.key(inspect()).await;
    let opened = frame(&mut app, 166, 24);
    let open = app.projects.as_ref().unwrap();
    assert_eq!(app.agent_page.as_ref().unwrap().area, open.side);
    assert!(text(&opened, 0).ends_with("‹ lead   ↑↓ pick · enter open · i inspect · esc close"));
    assert!(text(&opened, 5).ends_with("○ idle"));
    for y in 0..open.page.height {
        for x in 0..open.page.right() {
            assert_eq!(first[(x, y)], opened[(x, y)]);
        }
    }
    for code in [
        KeyCode::Down,
        KeyCode::Char('p'),
        KeyCode::Tab,
        KeyCode::Left,
    ] {
        app.key(key(code)).await;
    }
    assert!(app.agent_page.is_none() && app.projects.is_some());
    let returned = frame(&mut app, 166, 24);
    assert_eq!(text(&returned, 0), text(&first, 0));
    app.key(inspect()).await;
    app.key(key(KeyCode::Esc)).await;
    assert!(app.agent_page.is_none() && app.projects.is_some());
    app.key(Event::Key(KeyEvent::new(
        KeyCode::Char('f'),
        KeyModifiers::CONTROL,
    )))
    .await;
    app.key(inspect()).await;
    assert!(app.agent_page.is_none());
    assert!(app.projects.as_ref().unwrap().view.finding.is_some());
    app.key(key(KeyCode::Esc)).await;
    let narrow = frame(&mut app, 60, 24);
    assert!(!text(&narrow, 0).contains("i inspect"));
    app.key(inspect()).await;
    assert!(app.agent_page.is_none());
}

#[tokio::test]
async fn item_10_pin_starts_with_only_its_name_then_shows_the_closed_agent() {
    let (mut app, _) = held().await;
    projects(&mut app);
    let now = crate::now_ms();
    let name = "tally.readme";
    app.projects
        .as_mut()
        .unwrap()
        .view
        .set_pins(vec![name.into()], now);
    frame(&mut app, 166, 24);
    app.key(key(KeyCode::Up)).await;
    frame(&mut app, 166, 24);
    app.key(inspect()).await;
    let row = &app.agent_page.as_ref().unwrap().page.row;
    assert_eq!(row.name, name);
    assert!(row.state.is_empty());
    let open = app.projects.as_mut().unwrap();
    let mut projects = open.view.projects().to_vec();
    let closed = Row {
        state: status::DONE.into(),
        group: status::Group::Done,
        running: false,
        ..task()
    };
    projects[0].pinned.push(projects::Pin {
        page: Origin::of(&closed),
        bot: name.into(),
        title: closed.title,
        state: closed.state,
    });
    open.view.set(projects, now);
    open.read_at = Some(Instant::now());
    app.page_tick();
    let closed = frame(&mut app, 166, 24);
    assert!(text(&closed, 0).contains("‹ readme"));
    assert!(text(&closed, 5).contains("✓ done"));
    app.key(key(KeyCode::Esc)).await;
    app.projects
        .as_mut()
        .unwrap()
        .view
        .set_gone(vec![name.into()]);
    frame(&mut app, 166, 24);
    app.key(inspect()).await;
    assert!(app.agent_page.is_none());
}

// All cells, including blank cells, including their modifiers. These
// runs are the complete golden for the synthetic page pictured at each
// width. Only the time's right alignment and the title's keys vary.
fn golden(width: u16) -> Buffer {
    let mut b = Buffer::empty(Rect::new(0, 0, width, 16));
    let normal = Style::default();
    let dim = normal.dim();
    let bold = normal.bold();
    let blue = bold.fg(Color::Blue);
    let cyan = normal.fg(Color::Cyan);
    let mut put = |y, runs: &[(&str, Style)]| {
        let mut x = 1;
        for (word, style) in runs {
            b.set_string(x, y, *word, *style);
            x += word.width() as u16;
        }
    };
    let head = &[("‹ ", normal), ("status", bold), ("   ", normal)];
    let mut title = head.to_vec();
    if width >= 60 {
        title.extend([("↑↓", normal), (" pick · ", dim)]);
    }
    title.extend([("enter", normal), (" open · ", dim)]);
    if width >= 60 {
        title.extend([("i", normal), (" inspect · ", dim)]);
    }
    title.extend([("esc", normal), (" close", dim)]);
    put(0, &title);
    put(2, &[("Check the README examples", bold)]);
    put(
        3,
        &[
            ("readme", blue.reversed()),
            (" · task of ", dim),
            ("lead", blue),
        ],
    );
    put(5, &[("● ", cyan), ("working", normal), (" · 4m 00s", dim)]);
    put(
        7,
        &[
            ("now     ", dim),
            ("Port examples to the new flags", normal),
        ],
    );
    put(
        8,
        &[
            ("holds   ", dim),
            ("Round half cents", normal),
            (" · tally/docs", dim),
        ],
    );
    put(10, &[("Helpers", bold), (" · 2", dim)]);
    let time = format!("{:>w$}", "2m 00s", w = usize::from(width) - 12);
    put(11, &[("● ", cyan), ("readme.1", blue), (&time, dim)]);
    put(12, &[("○ ", dim), ("readme.2", blue)]);
    b
}

const LOOKS: [Look; 3] = [
    Look::Muted((158, 158, 158)), // dark
    Look::Muted((94, 94, 94)),    // light
    Look::Plain,                  // NO_COLOR
];

#[tokio::test]
async fn all_cells_three_widths_three_looks_from_sonnys_draw() {
    let (mut app, _) = held().await;
    let watch = app.watch.as_mut().unwrap();
    watch.rows.push(row("lead", ""));
    watch.drawn = Default::default();
    watch.pick = crate::card_picks(watch, 60)
        .iter()
        .position(|p| matches!(p,crate::Picked::Agent(bot) if bot=="tally.readme"));
    app.key(inspect()).await;
    ready(&mut app);
    for width in [100, 60, 44] {
        for look in LOOKS {
            let page = frame_in(&mut app, width, 16, look);
            assert_eq!(app.agent_page.as_ref().unwrap().area, page.area);
            let mut expected = golden(width);
            look.finish(&mut expected);
            assert_eq!(page, expected);
            assert!(page[(1, 2)].modifier.contains(Modifier::BOLD));
            assert!(page[(1, 3)].modifier.contains(Modifier::REVERSED));
            assert_eq!(
                page[(1, 5)].fg,
                if look == Look::Plain {
                    Color::Reset
                } else {
                    Color::Cyan
                }
            );
        }
    }
}

// Both columns through the bottom of Projects (the composer and footer
// below it do not belong to Projects). No assertion derives expected
// text, colors, alignment or link emphasis from the subject under test.
#[tokio::test]
async fn items_5_10_11_complete_projects_and_pane_cells() {
    let (mut app, _) = held().await;
    projects(&mut app);
    frame(&mut app, 166, 24);
    app.key(inspect()).await;
    let page = &mut app.agent_page.as_mut().unwrap().page;
    page.children.push(task());
    page.read = Some(Ok(Default::default()));
    let drawn = frame(&mut app, 166, 24);
    let open = app.projects.as_ref().unwrap();
    let h = open.page.height;
    assert!(h >= 12);
    assert_eq!(open.page.x, 2);
    assert_eq!(open.side, Rect::new(106, 0, 60, 24));
    let mut gold = Buffer::empty(drawn.area);
    let plain = Style::default();
    let dim = plain.dim();
    let bold = plain.bold();
    let rev = plain.reversed();
    let link = bold.fg(Color::Blue);
    let mut line = |x: u16, y: u16, parts: &[(&str, Style)]| {
        let mut x = x;
        for (text, style) in parts {
            gold.set_string(x, y, *text, *style);
            x += text.width() as u16;
        }
    };
    for y in 0..24 {
        line(104, y, &[("│", dim)]);
    }
    line(
        3,
        0,
        &[
            ("projects", bold),
            ("   ↑↓", plain),
            (" pick · ", dim),
            ("enter", plain),
            (" open · ", dim),
            ("i", plain),
            (" inspect · ", dim),
            ("ctrl+f", plain),
            (" find · ", dim),
            ("esc", plain),
            (" close", dim),
        ],
    );
    line(3, 2, &[("every project", bold), (" · 1 working", dim)]);
    line(
        3,
        4,
        &[("● ", rev), ("Tally invoices", rev.bold()), ("  ● 1 ", rev)],
    );
    line(
        107,
        0,
        &[
            ("‹ ", plain),
            ("lead", bold),
            ("   ↑↓", plain),
            (" pick · ", dim),
            ("enter", plain),
            (" open · ", dim),
            ("i", plain),
            (" inspect · ", dim),
            ("esc", plain),
            (" close", dim),
        ],
    );
    line(107, 2, &[("Tally invoices", bold)]);
    line(107, 3, &[("lead", link.reversed())]);
    line(107, 5, &[("○ ", dim), ("idle", plain)]);
    line(107, 7, &[("Tasks", bold), (" · 1", dim)]);
    line(
        107,
        8,
        &[
            ("● ", plain.fg(Color::Cyan)),
            ("Check the README examples  ", plain),
            ("readme", link),
            (" · 4m 00s", dim),
        ],
    );
    for look in LOOKS {
        let drawn = frame_in(&mut app, 166, 24, look);
        let mut finished = gold.clone();
        look.finish(&mut finished);
        for y in 0..24 {
            for x in if y < h { 0..166 } else { 104..166 } {
                assert_eq!(drawn[(x, y)], finished[(x, y)], "at {x},{y} in {look:?}");
            }
        }
    }
}

#[tokio::test]
async fn items_2_and_7_the_windows_own_name_is_plain_the_maker_is_a_separate_link() {
    let (mut app, _) = held().await;
    app.watch.as_mut().unwrap().rows.push(row("lead", ""));
    app.inspect_agent(From::Status, task());
    let pages = app.agent_page.as_mut().unwrap();
    let mut screen = Buffer::empty(Rect::new(0, 0, 60, 16));
    pages.draw(screen.area, &mut screen, "tally.readme", None);
    assert_eq!(screen[(1, 3)].fg, Color::Reset);
    assert_eq!(pages.drawn.len(), 1);
    assert!(matches!(pages.event(&key(KeyCode::Enter)), Action::Open(name) if name=="tally.lead"));
    let click = |column| {
        Event::Mouse(crate::event::MouseEvent {
            kind: crate::event::MouseEventKind::Down(crate::event::MouseButton::Left),
            column,
            row: 3,
            modifiers: KeyModifiers::NONE,
        })
    };
    assert!(matches!(pages.event(&click(2)), Action::None));
    assert!(matches!(pages.event(&click(20)),Action::Open(name) if name=="tally.lead"));
    pages.draw(screen.area, &mut screen, "tally.lead", None);
    assert!(matches!(pages.event(&click(2)), Action::Open(name) if name=="tally.readme"));
    for column in [8, 20, 58] {
        assert!(matches!(pages.event(&click(column)), Action::None));
    }
}

#[tokio::test]
async fn item_7_ordinary_pane_keeps_normal_focus_transfer_and_composition() {
    let (mut app, _) = held().await;
    app.key(inspect()).await;
    frame(&mut app, 60, 16);
    app.key(key(KeyCode::Tab)).await;
    assert!(!app.pane_keys);
    app.key(key(KeyCode::Char('a'))).await;
    assert_eq!(app.input.trim(), "a");
    let switch = Event::Key(KeyEvent::new(KeyCode::Char('\\'), KeyModifiers::CONTROL));
    app.key(switch.clone()).await;
    assert!(app.pane_keys);
    app.key(switch).await;
    assert!(!app.pane_keys);
    app.key(Event::Paste("bc".into())).await;
    assert_eq!(app.input.trim(), "abc");
    assert!(app.agent_page.is_some());
}

#[tokio::test]
async fn item_4_a_new_turn_does_not_inherit_the_step_the_agent_was_on() {
    let (mut app, _) = held().await;
    let watch = app.watch.as_mut().unwrap();
    watch.rows[0].running = false;
    watch.rows[0].state = status::IDLE.into();
    watch.rows[0].group = status::Group::Idle;
    let idle = watch.rows[0].clone();
    app.inspect_agent(From::Status, idle);
    ready(&mut app);
    let page = &mut app.agent_page.as_mut().unwrap().page;
    page.job = None;
    page.requested = Some(Instant::now() - crate::STATUS_AGAIN);
    let watch = app.watch.as_mut().unwrap();
    watch.rows.extend_from_slice(&page.children);
    assert!(text(&frame(&mut app, 60, 16), 7).contains("was on  Port examples"));

    let watch = app.watch.as_mut().unwrap();
    watch.rows[0] = task();
    watch.rows[0].head = Some(80);
    watch.read += Duration::from_secs(1);
    app.page_tick();
    assert!(app.agent_page.as_ref().unwrap().page.job.is_some());
    let screen = frame(&mut app, 60, 16);
    assert!(text(&screen, 5).contains("working"));
    assert_eq!(text(&screen, 7), " holds   Round half cents · tally/docs");
    assert_eq!(text(&screen, 9), " Helpers · 2");
    assert!(text(&screen, 10).contains("readme.1"));
}

#[tokio::test]
async fn items_6_9_a_moved_row_reads_again_over_what_the_page_shows() {
    let (mut app, _) = held().await;
    app.key(inspect()).await;
    ready(&mut app);
    let page = &mut app.agent_page.as_mut().unwrap().page;
    page.since = Instant::now() - Duration::from_secs(30);
    page.dirty = false;
    let mut next = task();
    next.head = Some(80);
    page.update(next);
    assert!(page.dirty);
    let screen = frame(&mut app, 60, 16);
    let body = (0..16)
        .map(|y| text(&screen, y))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(body.contains("Helpers · 2") && body.contains("Port examples"));
    assert!(!body.contains("reading…"));
}

#[tokio::test]
async fn item_5_the_list_can_still_name_a_done_task_without_another_read() {
    let (mut app, _) = held().await;
    let lead = row("lead", "");
    let child = standing::Agent {
        name: "tally.readme".into(),
        bot_id: Some(12),
        closed: true,
        created_by: Some("tally.lead".into()),
        created_by_id: Some(1),
        ..Default::default()
    };
    let done = Row {
        head: child.head,
        running: false,
        state: status::DONE.into(),
        group: status::Group::Done,
        ..task()
    };
    app.kept_rows
        .rows
        .insert(crate::name_key(&child.name), (1, done));
    app.listed = Some(vec![child]);
    app.margin.set_agents(
        status::agents("Tally", std::slice::from_ref(&lead)),
        &app.bot,
    );
    app.inspect_agent(From::List, lead);
    let page = &app.agent_page.as_ref().unwrap().page;
    assert_eq!(page.children[0].title, "Check the README examples");
}

#[tokio::test]
async fn item_9_closing_the_margin_from_the_composer_drops_its_page() {
    let (mut app, _) = held().await;
    app.watch = None;
    app.margin.close(false);
    app.open_pane(pane::Pane::margin());
    app.inspect_agent(From::List, task());
    let job = app
        .agent_page
        .as_ref()
        .unwrap()
        .page
        .job
        .as_ref()
        .unwrap()
        .task
        .abort_handle();
    app.key(key(KeyCode::Tab)).await;
    assert!(!app.pane_keys);
    app.toggle_margin();
    assert!(app.pane.is_none() && app.agent_page.is_none());
    tokio::task::yield_now().await;
    assert!(job.is_finished());
    app.toggle_margin();
    assert!(app.pane.as_ref().unwrap().is_margin() && app.agent_page.is_none());
}
