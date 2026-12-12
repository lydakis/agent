//! `agent serve` with the work of every SQLite statement it runs counted,
//! for the store growth check (bench/store_growth.py). Ignored, so `cargo
//! test` passes it by; the check starts this test as its daemon:
//!
//!     AGENT_COUNTED_SERVE='["--store","S","--socket","D","--provider","openai=responses,URL"]' \
//!     AGENT_COUNTED_COUNTS=C target/debug/deps/agent-HASH --ignored --exact counted::serve
//!
//! Every connection the daemon opens has SQLite report each statement as
//! it finishes, with the virtual machine steps it took, but the history
//! index's: its thread indexes new nodes in the background whenever the
//! store commits, work a step of the window neither asks for nor waits on. Each connection to
//! the socket C is sent the counts since the last one, as one JSON object:
//! a statement's text to `[runs, steps, most steps in one run]`. Counted
//! steps do not move with the machine, so a read whose steps grow with the
//! store grows on every run.

use rusqlite::ffi;
use std::{
    collections::HashMap,
    ffi::{CStr, c_char, c_int, c_uint, c_void},
    io::Write,
    sync::Mutex,
};

static COUNTS: Mutex<Option<HashMap<String, [u64; 3]>>> = Mutex::new(None);

unsafe extern "C" fn finished(
    _: c_uint,
    _: *mut c_void,
    statement: *mut c_void,
    _: *mut c_void,
) -> c_int {
    let statement = statement.cast::<ffi::sqlite3_stmt>();
    // Read and reset: the next run of a cached statement starts from zero.
    // SAFETY: SQLITE_TRACE_PROFILE passes the statement that just finished.
    let steps =
        unsafe { ffi::sqlite3_stmt_status(statement, ffi::SQLITE_STMTSTATUS_VM_STEP, 1) } as u64;
    // SAFETY: the same statement; its text lives as long as it does.
    let sql = unsafe { CStr::from_ptr(ffi::sqlite3_sql(statement)) }.to_string_lossy();
    let mut counts = COUNTS.lock().unwrap();
    let count = (counts.get_or_insert_default())
        .entry(sql.into_owned())
        .or_default();
    *count = [count[0] + 1, count[1] + steps, count[2].max(steps)];
    0
}

unsafe extern "C" fn opened(
    db: *mut ffi::sqlite3,
    _: *mut *mut c_char,
    _: *const ffi::sqlite3_api_routines,
) -> c_int {
    if std::thread::current().name() == Some("agent-history-index") {
        return 0;
    }
    // SAFETY: SQLite hands the auto extension the connection it opened.
    unsafe {
        ffi::sqlite3_trace_v2(
            db,
            ffi::SQLITE_TRACE_PROFILE,
            Some(finished),
            std::ptr::null_mut(),
        )
    }
}

#[test]
#[ignore]
fn serve() {
    let args: Vec<String> =
        serde_json::from_str(&std::env::var("AGENT_COUNTED_SERVE").unwrap()).unwrap();
    // SAFETY: `opened` only sets a trace on the connection it is given.
    unsafe { rusqlite::auto_extension::register_auto_extension(opened) }.unwrap();
    let listener =
        std::os::unix::net::UnixListener::bind(std::env::var("AGENT_COUNTED_COUNTS").unwrap())
            .unwrap();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let counts = COUNTS.lock().unwrap().take().unwrap_or_default();
            let _ = stream.write_all(serde_json::to_string(&counts).unwrap().as_bytes());
        }
    });
    agent_runtime::open_files::raise();
    let config = super::configuration(&args).unwrap();
    super::runtime()
        .unwrap()
        .block_on(super::server::run(config))
        .unwrap();
}
