//! The helper as the window runs it: `sonny-voice session` over its stdin
//! and stdout, for what it refuses before it touches a device or AWS.
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::process::{Command, Stdio};

fn frame(value: &Value) -> Vec<u8> {
    let body = value.to_string().into_bytes();
    let mut out = (body.len() as u32).to_be_bytes().to_vec();
    out.extend(body);
    out
}

fn frames(mut bytes: &[u8]) -> Vec<Value> {
    let mut out = Vec::new();
    while bytes.len() >= 4 {
        let len = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
        out.push(serde_json::from_slice(&bytes[4..4 + len]).unwrap());
        bytes = &bytes[4 + len..];
    }
    out
}

/// What the helper says to `sent`, and how it exits.
fn session(sent: &[Value], env: &[(&str, &str)]) -> (Vec<Value>, i32) {
    session_bytes(&sent.iter().flat_map(frame).collect::<Vec<_>>(), env)
}

fn session_bytes(sent: &[u8], env: &[(&str, &str)]) -> (Vec<Value>, i32) {
    let home = std::env::temp_dir().join(format!("sonny-voice-helper-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_sonny-voice"));
    command
        .arg("session")
        .env_clear()
        .env("HOME", &home)
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in env {
        command.env(name, value);
    }
    let mut child = agent_client::process::spawn(&mut command).unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(sent).unwrap();
    drop(stdin);
    let mut out = Vec::new();
    child.stdout.take().unwrap().read_to_end(&mut out).unwrap();
    let mut err = Vec::new();
    child.stderr.take().unwrap().read_to_end(&mut err).unwrap();
    assert!(
        err.is_empty(),
        "the helper wrote to stderr: {}",
        String::from_utf8_lossy(&err)
    );
    let status = child.wait().unwrap();
    (frames(&out), status.code().unwrap_or(-1))
}

fn start(protocol: u64, region: Value) -> Value {
    json!({
        "type": "start", "protocol": protocol, "model": "bedrock/amazon.nova-2-5-sonic",
        "region": region, "voice": "matthew", "silence": "medium", "name": "lead",
        "instructions": "x", "tools": [], "audio": "local",
    })
}

#[test]
fn another_protocol_is_refused_with_its_code() {
    let (said, code) = session(&[start(99, json!("us-east-1"))], &[]);
    assert_eq!(said[0]["type"], "error");
    assert_eq!(said[0]["code"], "protocol");
    assert_eq!(said[1], json!({"type": "ended", "reason": "error"}));
    assert_eq!(code, 1);
}

#[test]
fn the_model_s_provider_picks_the_voice_model_and_gpt_live_needs_an_openai_key() {
    let with = |model: &str| {
        let mut start = start(5, json!("us-east-1"));
        start["model"] = json!(model);
        start
    };
    let (said, code) = session(&[with("openai/gpt-live-1.1")], &[]);
    assert_eq!(
        said[0],
        json!({"type": "error", "code": "no_credentials", "detail": "no OPENAI_API_KEY here"})
    );
    assert_eq!(said[1], json!({"type": "ended", "reason": "error"}));
    assert_eq!(code, 1);
    for model in ["amazon.nova-2-5-sonic", "azure/gpt-live-1"] {
        let (said, _) = session(&[with(model)], &[]);
        assert_eq!(said[0]["code"], "model_unavailable", "{model}");
    }
}

#[test]
fn a_region_sonic_is_not_in_is_refused_by_name_whether_named_or_the_chain_s() {
    let (said, _) = session(&[start(5, json!("eu-west-1"))], &[]);
    assert_eq!(
        said[0],
        json!({"type": "error", "code": "region_unsupported", "detail": "eu-west-1"})
    );
    let (said, _) = session(&[start(5, Value::Null)], &[("AWS_REGION", "ap-south-1")]);
    assert_eq!(
        said[0],
        json!({"type": "error", "code": "region_unsupported", "detail": "ap-south-1"})
    );
}

#[test]
fn a_first_frame_that_is_not_start_is_refused_and_a_window_gone_ends_it_quietly() {
    let (said, _) = session(&[json!({"type": "stop"})], &[]);
    assert_eq!(said[0]["code"], "invalid_frame");
    let (said, code) = session(&[], &[]);
    assert!(said.is_empty());
    assert_eq!(code, 0);
    let (said, code) = session_bytes(&[0, 0], &[]);
    assert_eq!(
        said[0],
        json!({"type": "error", "code": "invalid_frame",
        "detail": "the window closed in the middle of a voice frame"})
    );
    assert_eq!(said[1], json!({"type": "ended", "reason": "error"}));
    assert_eq!(code, 1);
}

#[test]
fn a_session_skips_bad_json_and_ends_on_an_unread_oversize_body() {
    for model in ["bedrock/amazon.nova-2-5-sonic", "openai/gpt-live-1.1"] {
        let mut start = start(5, json!("us-east-1"));
        start["model"] = json!(model);
        // An open, silent audio pipe: neither model connects until it hears audio.
        start["audio"] = json!({"command": ["/bin/cat"]});
        let mut bytes = frame(&start);
        bytes.extend_from_slice(&[0, 0, 0, 1, b'[']);
        bytes.extend_from_slice(&u32::MAX.to_be_bytes());
        let (said, code) = session_bytes(&bytes, &[("OPENAI_API_KEY", "test")]);
        let errors: Vec<_> = said.iter().filter(|word| word["type"] == "error").collect();
        assert_eq!(errors.len(), 2, "{said:?}");
        assert_eq!(errors[0]["code"], "skipped");
        assert_eq!(errors[1]["code"], "invalid_frame");
        assert!(
            errors[1]["detail"]
                .as_str()
                .unwrap()
                .contains("4294967295-byte voice frame")
        );
        assert_eq!(
            said.last(),
            Some(&json!({"type": "ended", "reason": "error"}))
        );
        assert_eq!(code, 1);
    }
}

#[test]
fn a_start_with_no_voice_model_must_ask_to_read_aloud() {
    let mut start = start(5, json!("us-east-1"));
    start["model"] = json!("");
    let (said, code) = session(&[start], &[]);
    assert_eq!(said[0]["code"], "invalid_frame", "{said:?}");
    assert_eq!(said[1], json!({"type": "ended", "reason": "error"}));
    assert_eq!(code, 1);
}

/// A home whose ALSA default is `pcm`: devices that work with no sound
/// card (`type null`), or one that is not there.
#[cfg(target_os = "linux")]
fn alsa_home(name: &str, pcm: &str) -> std::path::PathBuf {
    let home = std::env::temp_dir().join(format!("sonny-voice-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join(".asoundrc"),
        format!("pcm.!default {{ {pcm} }}\n"),
    )
    .unwrap();
    home
}

#[cfg(target_os = "linux")]
fn audio_start(home: &std::path::Path) -> Value {
    let mut start = start(5, json!("us-east-1"));
    start["audio"] = json!({"command": [env!("CARGO_BIN_EXE_sonny-voice"), "audio"]});
    let _ = home;
    start
}

#[cfg(target_os = "linux")]
#[test]
fn an_audio_half_run_as_a_command_serves_the_session_and_says_why_it_cannot() {
    use std::time::Duration;
    // Devices that open: the session goes on to Sonic, and this machine
    // gives it no keys.
    let home = alsa_home("null", "type null");
    let mut child = agent_client::process::spawn(
        Command::new(env!("CARGO_BIN_EXE_sonny-voice"))
            .arg("session")
            .env_clear()
            .env("HOME", &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )
    .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&frame(&audio_start(&home))).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    drop(stdin);
    let mut out = Vec::new();
    child.stdout.take().unwrap().read_to_end(&mut out).unwrap();
    child.wait().unwrap();
    let said = frames(&out);
    assert_eq!(said[0], json!({"type": "state", "state": "connecting"}));
    assert_eq!(said[1]["code"], "no_credentials", "{said:?}");
    // The mic lock is the audio half's, in its home.
    assert!(home.join(".agent/sonny/voice.lock").exists());
    // A device that is not there: the audio half says so, and the session
    // passes on its code.
    let home = alsa_home("none", "type hw card 9");
    let mut child = agent_client::process::spawn(
        Command::new(env!("CARGO_BIN_EXE_sonny-voice"))
            .arg("session")
            .env_clear()
            .env("HOME", &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )
    .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&frame(&audio_start(&home))).unwrap();
    let mut out = Vec::new();
    let mut stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        stdout.read_to_end(&mut out).unwrap();
        out
    });
    std::thread::sleep(Duration::from_millis(1500));
    drop(stdin);
    let said = frames(&reader.join().unwrap());
    child.wait().unwrap();
    assert!(
        said.iter()
            .any(|frame| frame["code"] == "no_mic" || frame["code"] == "no_speaker"),
        "{said:?}"
    );
}

/// The JSON frames an audio half wrote, its mic's PCM left out: the
/// length counts the kind byte, 0 for JSON.
#[cfg(target_os = "linux")]
fn audio_words(mut bytes: &[u8]) -> Vec<Value> {
    let mut out = Vec::new();
    while bytes.len() >= 5 {
        let len = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
        if bytes.len() < 4 + len {
            break;
        }
        if bytes[4] == 0 {
            out.push(serde_json::from_slice(&bytes[5..4 + len]).unwrap());
        }
        bytes = &bytes[4 + len..];
    }
    out
}

#[cfg(target_os = "linux")]
#[test]
fn a_newer_audio_half_takes_the_mic_and_the_older_one_says_whose_window_took_it() {
    use std::time::Duration;
    let home = alsa_home("moved", "type null");
    let audio = |name: &str| {
        agent_client::process::spawn(
            Command::new(env!("CARGO_BIN_EXE_sonny-voice"))
                .arg("audio")
                .env_clear()
                .env("HOME", &home)
                .env("SONNY_VOICE_NAME", name)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
        )
        .unwrap()
    };
    let mut older = audio("lead");
    let older_in = older.stdin.take().unwrap();
    let mut older_out = older.stdout.take().unwrap();
    let heard = std::thread::spawn(move || {
        let mut out = Vec::new();
        older_out.read_to_end(&mut out).unwrap();
        out
    });
    // Each half writes its pid once it holds the lock. Started before the
    // older one holds it, the newer would take it first and then be the one
    // to move, and the older never end.
    let lock = home.join(".agent/sonny/voice.lock");
    let holds = |pid: u32| {
        let until = std::time::Instant::now() + Duration::from_secs(30);
        while std::fs::read_to_string(&lock).unwrap_or_default() != pid.to_string() {
            assert!(std::time::Instant::now() < until, "{pid} holds the lock");
            std::thread::sleep(Duration::from_millis(25));
        }
    };
    holds(older.id());
    let mut newer = audio("planner");
    let newer_in = newer.stdin.take().unwrap();
    // The older one lets go and ends by itself, its pipe still open.
    let status = older.wait().unwrap();
    assert!(status.success(), "{status:?}");
    let words = audio_words(&heard.join().unwrap());
    assert_eq!(words, vec![json!({"type": "moved", "to": "planner"})]);
    holds(newer.id());
    drop(older_in);
    drop(newer_in);
    newer.wait().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn a_microphone_named_that_isn_t_there_stops_the_audio_half_saying_so() {
    let home = alsa_home("named", "type null");
    let out = agent_client::process::output(
        Command::new(env!("CARGO_BIN_EXE_sonny-voice"))
            .arg("audio")
            .env_clear()
            .env("HOME", &home)
            .env("SONNY_VOICE_MICROPHONE", "USB Mic")
            .stdin(Stdio::null()),
    )
    .unwrap();
    let words = audio_words(&out.stdout);
    assert_eq!(words.len(), 1, "{words:?}");
    assert_eq!(words[0]["type"], "device_error");
    assert_eq!(words[0]["code"], "no_device");
    let detail = words[0]["detail"].as_str().unwrap();
    assert!(
        detail.starts_with("no microphone named \"USB Mic\" here"),
        "{detail}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_frame_the_helper_can_t_read_is_passed_over_and_each_voice_keeps_a_private_log() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;
    let home = alsa_home("log", "type null");
    let mut start = start(5, json!("us-east-1"));
    start["context"] = json!("User: the secret plan");
    let mut child = agent_client::process::spawn(
        Command::new(env!("CARGO_BIN_EXE_sonny-voice"))
            .arg("session")
            .env_clear()
            .env("HOME", &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )
    .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&frame(&start)).unwrap();
    let garbled = b"{not json";
    stdin
        .write_all(&(garbled.len() as u32).to_be_bytes())
        .unwrap();
    stdin.write_all(garbled).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    drop(stdin);
    let mut out = Vec::new();
    child.stdout.take().unwrap().read_to_end(&mut out).unwrap();
    child.wait().unwrap();
    let skipped = json!({"type": "error", "code": "skipped",
        "detail": "a message from this window sonny-voice can't read"});
    assert!(frames(&out).contains(&skipped), "{:?}", frames(&out));
    // The log: one for this voice, the person's alone, with what it was
    // asked to start and the sizes of what it was told, not the words.
    let dir = home.join(".agent/sonny/voice");
    let logs: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
    assert_eq!(logs.len(), 1);
    let name = logs[0].file_name().into_string().unwrap();
    assert!(
        name.contains("-session-") && name.ends_with(".log"),
        "{name}"
    );
    let mode =
        |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&logs[0].path()), 0o600);
    let log = std::fs::read_to_string(logs[0].path()).unwrap();
    assert!(
        log.contains("model bedrock/amazon.nova-2-5-sonic, region us-east-1"),
        "{log}"
    );
    assert!(log.contains("context 21 bytes"), "{log}");
    assert!(!log.contains("secret plan"), "{log}");
    assert!(
        log.contains("a frame from the window could not be read"),
        "{log}"
    );
    assert!(log.contains("told the window no_credentials: "), "{log}");
    assert!(log.contains("ended: Error"), "{log}");
}

#[cfg(target_os = "linux")]
#[test]
fn reading_aloud_with_no_voice_model_opens_the_speaker_alone() {
    use std::time::Duration;
    // Devices that open, mic and speaker: a read-only session asks for
    // the speaker alone, so the mic lock is never taken. This machine
    // gives Polly no keys, so the reading fails, and the session goes on.
    let home = alsa_home("listen", "type null");
    let mut child = agent_client::process::spawn(
        Command::new(env!("CARGO_BIN_EXE_sonny-voice"))
            .arg("session")
            .env_clear()
            .env("HOME", &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )
    .unwrap();
    let mut start = audio_start(&home);
    start["model"] = json!("");
    start["listen"] = json!({"voice": "Matthew", "region": "us-east-1"});
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&frame(&start)).unwrap();
    let read = json!({"type": "read", "id": "7", "text": "Hello there."});
    stdin.write_all(&frame(&read)).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    drop(stdin);
    let mut out = Vec::new();
    child.stdout.take().unwrap().read_to_end(&mut out).unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(0));
    let said = frames(&out);
    assert_eq!(said[0]["code"], "polly_no_credentials", "{said:?}");
    assert_eq!(
        said[1],
        json!({"type": "reading", "id": "7", "state": "failed"})
    );
    assert_eq!(said[2], json!({"type": "ended", "reason": "stopped"}));
    assert!(!home.join(".agent/sonny/voice.lock").exists());
}
