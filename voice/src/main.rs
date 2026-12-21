//! `sonny-voice`: Sonny's voice helper, in two roles. A window's `/voice`
//! runs `sonny-voice session` and trades frames with it over stdin and
//! stdout (frames.rs); the session holds the connection to the voice
//! model, `start`'s PROVIDER/MODEL: Amazon Nova Sonic on Bedrock Runtime
//! (`bedrock/`: sonic.rs, session.rs) or OpenAI's GPT-Live (`openai/`:
//! live.rs), and, on this machine, the mic and speaker
//! (devices.rs). `sonny-voice audio` is the audio half alone, serving the
//! audio pipe's frames on stdin and stdout (audio.rs), for a session that
//! reaches it through another command, such as one on a linked machine.
//! Neither writes to the terminal: every failure goes as a typed frame,
//! and each keeps a log (log.rs).
mod audio;
mod devices;
mod events;
mod eventstream;
mod frames;
mod levels;
mod listen;
mod live;
mod lock;
mod log;
mod polly;
mod session;
mod sonic;

#[cfg(test)]
mod listen_tests;
#[cfg(test)]
mod tests;

use agent_client::aws::{self, Aws};
use frames::{Ended, FromWindow, ReadError, Start, ToWindow};
use log::note;
use std::sync::Arc;
use tokio::sync::mpsc;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let audio_only = match args.first().map(String::as_str) {
        Some("session") if args.len() == 1 => false,
        Some("audio") if args.len() == 1 => true,
        Some("--version") => {
            println!("sonny-voice {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        _ => {
            eprintln!("usage: sonny-voice session|audio  (run by Sonny's /voice)");
            std::process::exit(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => std::process::exit(1),
    };
    let code = match audio_only {
        true => runtime.block_on(serve_audio()),
        false => runtime.block_on(serve()),
    };
    // The audio threads end with the process.
    std::process::exit(code);
}

async fn serve() -> i32 {
    log::open("session");
    let (out_tx, out_rx) = mpsc::unbounded_channel::<ToWindow>();
    let writer = tokio::spawn(write_frames(out_rx));
    let mut stdin = tokio::io::stdin();
    let failed = |code: &str, detail: String| {
        let _ = out_tx.send(ToWindow::error(code, detail));
        let _ = out_tx.send(ToWindow::Ended {
            reason: Ended::Error,
            to: None,
        });
    };
    let start: Start = match frames::read(&mut stdin).await {
        Ok(FromWindow::Start(start)) => *start,
        Ok(_) => {
            failed("invalid_frame", "the first frame was not start".into());
            return finish(out_tx, writer, 1).await;
        }
        Err(ReadError::Closed) => return 0,
        Err(e) => {
            failed("invalid_frame", e.to_string());
            return finish(out_tx, writer, 1).await;
        }
    };
    // Every setting, and the sizes of what the voice model is told, never
    // the words.
    note!(
        "started: sonny-voice {}, protocol {}, model {}, region {}, voice {}, silence {:?}, window {}, mic {}, speaker {}, audio {}, instructions {} bytes, context {} bytes, {} tools ({} bytes), listen {}",
        env!("CARGO_PKG_VERSION"),
        start.protocol,
        if start.model.is_empty() {
            "(none)"
        } else {
            &start.model
        },
        start.region.as_deref().unwrap_or("(the AWS chain's)"),
        start.voice,
        start.silence,
        start.name.as_deref().unwrap_or("-"),
        start.microphone.as_deref().unwrap_or("(the system's)"),
        start.speaker.as_deref().unwrap_or("(the system's)"),
        start.audio,
        start.instructions.len(),
        start.context.len(),
        start.tools.len(),
        serde_json::to_vec(&start.tools).map_or(0, |tools| tools.len()),
        start
            .listen
            .as_ref()
            .map_or("off".to_owned(), |listen| format!(
                "{} in {}",
                listen.voice,
                listen
                    .region
                    .as_deref()
                    .unwrap_or("(the AWS chain's region)")
            )),
    );
    if start.protocol != frames::PROTOCOL {
        let detail = format!(
            "the window speaks protocol {} and this helper {}",
            start.protocol,
            frames::PROTOCOL
        );
        failed("protocol", detail);
        return finish(out_tx, writer, 1).await;
    }
    // No voice model: only reading aloud, which `listen` must then ask for.
    let model = match (start.model.is_empty(), &start.listen) {
        (true, Some(_)) => Ok(None),
        (true, None) => Err((
            "invalid_frame",
            "a start with no voice model and nothing to read aloud".to_owned(),
        )),
        (false, _) => Model::of(&start).map(Some),
    };
    let listen = match &start.listen {
        Some(listen) => {
            polly_endpoint(listen).map(|endpoint| Some((endpoint, listen.voice.clone())))
        }
        None => Ok(None),
    };
    let (model, listen) = match model.and_then(|model| Ok((model, listen?))) {
        Ok(both) => both,
        Err((code, detail)) => {
            failed(code, detail);
            return finish(out_tx, writer, 1).await;
        }
    };
    // Start reading window frames before opening devices so buffered messages
    // (early Stop/Mute or malformed frames) are observed even if device open
    // or credential lookup finishes immediately.
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let errors = out_tx.clone();
    tokio::spawn(async move {
        loop {
            let end = match frames::read(&mut stdin).await {
                Ok(frame) => {
                    if in_tx.send(frame).is_err() {
                        return;
                    }
                    continue;
                }
                // A complete body was consumed, so the next frame can still be read.
                Err(ReadError::Json(e)) => {
                    note!("a frame from the window could not be read: {e}");
                    let detail = "a message from this window sonny-voice can't read";
                    let _ = errors.send(ToWindow::error("skipped", detail));
                    continue;
                }
                Err(ReadError::Closed) => FromWindow::Stop,
                Err(ReadError::Io(e)) if e.kind() != std::io::ErrorKind::UnexpectedEof => {
                    FromWindow::Stop
                }
                Err(e) => FromWindow::InputError(e.to_string()),
            };
            let _ = in_tx.send(end);
            return;
        }
    });
    // The mic and speaker here, or a command that serves the audio pipe
    // (`sonny-voice audio`, here or through a link to another machine).
    let command: Option<Vec<String>> =
        (start.audio.get("command")).and_then(|argv| serde_json::from_value(argv.clone()).ok());
    let opening = audio::Opening {
        name: start.name.clone(),
        microphone: start.microphone.clone(),
        speaker: start.speaker.clone(),
        speaker_only: model.is_none(),
    };
    let audio = match (start.audio.as_str(), command) {
        (Some("local"), _) => tokio::task::spawn_blocking(move || devices::open(&opening))
            .await
            .unwrap_or_else(|e| Err(("audio", format!("opening audio panicked: {e}")))),
        (None, Some(argv)) => audio::AudioLink::spawn(&argv, &opening),
        _ => Err((
            "invalid_frame",
            format!("audio {} is not one this helper knows", start.audio),
        )),
    };
    let audio = match audio {
        Ok(audio) => audio,
        Err((code, detail)) => {
            failed(code, detail);
            return finish(out_tx, writer, 1).await;
        }
    };
    let reader = listen.map(|(endpoint, voice)| {
        listen::Reader::new(Arc::new(endpoint), voice, out_tx.clone(), audio.to.clone())
    });
    let outcome = match model {
        None => {
            let reader = reader.expect("listen is set when no model is");
            listen::run(reader, audio, out_tx.clone(), in_rx).await
        }
        Some(Model::Sonic(endpoint, name)) => {
            let start = Start {
                model: name,
                ..start
            };
            let session = session::Session::new(
                start,
                Arc::new(endpoint),
                session::Timing::default(),
                out_tx.clone(),
                audio,
                reader,
            );
            session.run(in_rx).await
        }
        Some(Model::Live(endpoint, name)) => {
            let live = live::Live::new(
                start,
                name,
                Arc::new(endpoint),
                out_tx.clone(),
                audio,
                reader,
            );
            live.run(in_rx).await
        }
    };
    let code = match outcome {
        session::Outcome::Failed(_) => 1,
        _ => 0,
    };
    finish(out_tx, writer, code).await
}

/// The audio half alone: this machine's mic and speaker, served over stdin
/// and stdout until the session's side closes.
async fn serve_audio() -> i32 {
    log::open("audio");
    let mut stdout = tokio::io::stdout();
    let opening = audio::Opening::from_env();
    note!("the audio half started: {opening:?}");
    match devices::open(&opening) {
        Ok(link) => {
            audio::serve(link, tokio::io::stdin(), stdout).await;
            note!("the audio half ended");
            0
        }
        Err((code, detail)) => {
            note!("the audio half failed: {code}: {detail}");
            let failed = audio::FromAudio::DeviceError(code, detail);
            let _ = audio::pipe::write(&mut stdout, &audio::pipe::encode_from(&failed)).await;
            1
        }
    }
}

async fn finish(
    out_tx: mpsc::UnboundedSender<ToWindow>,
    writer: tokio::task::JoinHandle<()>,
    code: i32,
) -> i32 {
    drop(out_tx);
    let _ = writer.await;
    code
}

async fn write_frames(mut rx: mpsc::UnboundedReceiver<ToWindow>) {
    let mut stdout = tokio::io::stdout();
    while let Some(frame) = rx.recv().await {
        match &frame {
            ToWindow::Error { code, detail } => note!("told the window {code}: {detail}"),
            ToWindow::Ended { reason, to } => match to {
                Some(to) => note!("ended: {reason:?}, to {to}"),
                None => note!("ended: {reason:?}"),
            },
            _ => {}
        }
        let last = matches!(frame, ToWindow::Ended { .. });
        if frames::write(&mut stdout, &frame).await.is_err() || last {
            return;
        }
    }
}

/// The voice model `start` names, PROVIDER/MODEL, and where it is.
enum Model {
    /// Nova Sonic, and the model's id on Bedrock.
    Sonic(sonic::Endpoint, String),
    /// GPT-Live, and the model's name there.
    Live(live::Endpoint, String),
}

impl Model {
    fn of(start: &Start) -> Result<Model, (&'static str, String)> {
        match start.model.split_once('/') {
            Some(("bedrock", model)) => {
                endpoint(start).map(|endpoint| Model::Sonic(endpoint, model.to_owned()))
            }
            Some(("openai", model)) => {
                let key = openai_key()
                    .ok_or_else(|| ("no_credentials", "no OPENAI_API_KEY here".to_owned()))?;
                let endpoint = live::Endpoint::openai(key).map_err(|why| ("network", why))?;
                Ok(Model::Live(endpoint, model.to_owned()))
            }
            _ => Err((
                "model_unavailable",
                format!("{} is no voice model this helper knows", start.model),
            )),
        }
    }
}

/// The OpenAI API key, as the runtime finds it: ~/.agent/keys/env over this
/// process's own.
fn openai_key() -> Option<String> {
    const NAME: &str = "OPENAI_API_KEY";
    let kept = agent_client::env_file::path()
        .and_then(|file| agent_client::env_file::read(&file).ok())
        .unwrap_or_default();
    match kept.into_iter().rev().find(|(key, _)| key == NAME) {
        Some((_, value)) => Some(value),
        None => std::env::var(NAME).ok(),
    }
    .filter(|key| !key.is_empty())
}

/// Bedrock Runtime in the region `start` names, else the AWS chain's, with
/// keys from the AWS chain.
fn endpoint(start: &Start) -> Result<sonic::Endpoint, (&'static str, String)> {
    let kept = aws_env();
    let region = region(&start.region, &kept)?;
    if !sonic::REGIONS.contains(&region.as_str()) {
        return Err(("region_unsupported", region));
    }
    let aws = Arc::new(Aws::new(region.clone(), "bedrock", None, None, kept));
    sonic::Endpoint::bedrock(&region, aws).map_err(|why| ("network", why))
}

/// Polly in the region `listen` names, else the AWS chain's, with keys
/// from the AWS chain: the same whichever Bedrock API the agent uses, and
/// out of reach of a Bedrock API key alone.
fn polly_endpoint(listen: &frames::Listen) -> Result<polly::Endpoint, (&'static str, String)> {
    let kept = aws_env();
    let region = region(&listen.region, &kept)?;
    let aws = Arc::new(Aws::new(region.clone(), "polly", None, None, kept));
    polly::Endpoint::new(&region, aws).map_err(|why| ("network", why))
}

/// The AWS variables Sonny keeps in ~/.agent/keys/env (where setup keeps
/// `AWS_PROFILE`): they stand over this process's own, as when Sonny signs
/// its MCP servers.
fn aws_env() -> Vec<(String, String)> {
    agent_client::env_file::path()
        .and_then(|file| agent_client::env_file::read(&file).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|(name, _)| name.starts_with("AWS_"))
        .collect()
}

/// `named`, else the AWS chain's region.
fn region(
    named: &Option<String>,
    kept: &[(String, String)],
) -> Result<String, (&'static str, String)> {
    if let Some(region) = named {
        return Ok(region.clone());
    }
    let env = |name: &str| match kept.iter().rev().find(|(key, _)| key == name) {
        Some((_, value)) => Some(value.clone()).filter(|v| !v.is_empty()),
        None => std::env::var(name).ok().filter(|v| !v.is_empty()),
    };
    let read = |path: &str| std::fs::read_to_string(path).ok();
    Ok(aws::region(None, &env, &read)
        .map_err(|why| ("region_unsupported", why))?
        .unwrap_or_else(|| aws::DEFAULT_REGION.to_owned()))
}
