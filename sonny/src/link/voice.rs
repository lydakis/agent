//! Voice over a link. A window reached over SSH hears the person through
//! the mic of the machine they type from, and speaks through its speaker,
//! when that machine is linked here: Sonny's voice helper on that machine
//! runs its audio half (`sonny-voice audio`), and the helper on this one
//! runs `sonny link voice MACHINE` as that half, which carries the audio
//! pipe's frames down the link and back as binary-attached `{"audio": true}`
//! frames of the call it makes.
//!
//! On the lending machine the audio half starts responsible for itself, as
//! agent-desktop does, so on a Mac the mic is granted to the helper, which
//! carries its own reason for it, whatever started Sonny's tool host.
use super::{
    ACK, Behind, Failed, LINE_BYTES, Machine, Message, Out, behind, build, connect, ended, here,
    in_turn, lines, machines, send, shown, ssh_client, this_machine, up,
};
use serde_json::{Value, json};
use std::path::Path;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

/// The name of the call that lends a machine's mic and speaker.
pub const NAME: &str = "voice";
/// How the helper's audio half is told what it opens with, each carried
/// down the link under its key: the name of the window's agent, for the
/// mic lock to say whose window took the mic, and the mic and speaker to
/// open by name.
const OPENING: [(&str, &str); 3] = [
    ("name", "SONNY_VOICE_NAME"),
    ("microphone", "SONNY_VOICE_MICROPHONE"),
    ("speaker", "SONNY_VOICE_SPEAKER"),
];
/// The longest of those carried.
const OPENING_BYTES: usize = 256;
/// The longest audio frame carried, as the helper reads one.
const MOST: usize = 1 << 20;
/// The mic's audio queued for a link and not yet written, at most: about
/// a second and a half of it. Past that a frame is dropped, as the helper
/// drops one its session falls behind on, so a slow link costs words but
/// never memory or lag, and the link's other frames wait behind no more.
const LIVE_BYTES: usize = 64 << 10;
/// The kind byte of a frame of sound; any other frame says something.
const SOUND: u8 = 1;

/// Where `/voice` in a window here hears and speaks, as the helper's
/// `start` names it: this machine's mic and speaker (`"local"`); or, for a
/// window reached over SSH, those of the machine linked here from where
/// that SSH session comes, through `sonny link voice`. Why there are none
/// when there are none.
pub fn audio() -> Result<Value, String> {
    let Some(client) = ssh_client() else {
        return Ok(json!("local"));
    };
    let sonny = std::env::current_exe().map_err(|e| e.to_string())?;
    lender(machines(), &client, &build(), up)
        .map(|machine| json!({"command": [sonny.to_string_lossy(), "link", NAME, machine]}))
}

/// The machine of `machines` that lends its voice to a window whose SSH
/// session comes from `client`, or why none does, this machine running
/// `mine`. As a dropped file is asked for: the machine whose link comes
/// from where that session does, else another connected one, since a
/// link may reach here by another way than the person's terminal (a
/// proxy, a VPN) and come from another address.
fn lender(
    machines: Vec<Machine>,
    client: &str,
    mine: &Value,
    up: impl Fn(&str) -> bool,
) -> Result<String, String> {
    let lending = (machines.iter())
        .filter(|machine| machine.voice && up(&machine.name))
        .cloned();
    if let Some(lends) = in_turn(lending.collect(), Some(client), true)
        .into_iter()
        .next()
    {
        return Ok(lends);
    }
    // Why none lends: the person's machine, else any linked here.
    let theirs: Vec<&Machine> = (machines.iter())
        .filter(|machine| machine.from.as_deref() == Some(client))
        .collect();
    let asked = match theirs.is_empty() {
        true => machines.iter().collect(),
        false => theirs,
    };
    // As the Rulebook's Voice page words a failure.
    Err(match asked.iter().find(|machine| up(&machine.name)) {
        // A Sonny from before it lent its voice says nothing of a helper.
        Some(old) if behind(mine, &old.build) == Behind::There => format!(
            "✗ voice stopped: {} runs Sonny {}: upgrade it there to lend its mic",
            old.name,
            shown(&old.build)
        ),
        Some(old) => format!("✗ voice stopped: {} has no voice helper", old.name),
        None => match asked.first() {
            Some(away) => format!(
                "✗ voice stopped: {} is linked here but not connected",
                away.name
            ),
            None => format!(
                "✗ no microphone here: run sonny link {} on the machine you type from",
                this_machine()
            ),
        },
    })
}

/// The next frame of the audio pipe from `reader`, its kind byte first,
/// as the helper writes one; none at its end or past [`MOST`].
async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Option<Vec<u8>> {
    let mut len = [0u8; 4];
    reader.read_exact(&mut len).await.ok()?;
    let len = u32::from_be_bytes(len) as usize;
    if len == 0 || len > MOST {
        return None;
    }
    let mut frame = vec![0u8; len];
    reader.read_exact(&mut frame).await.ok()?;
    Some(frame)
}

/// [`read_frame`], owning `reader` and giving it back, so a read in
/// progress lives across a `select!`.
async fn next_frame<R: AsyncRead + Unpin>(mut reader: R) -> (R, Option<Vec<u8>>) {
    let frame = read_frame(&mut reader).await;
    (reader, frame)
}

async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, frame: &[u8]) -> std::io::Result<()> {
    let mut out = Vec::with_capacity(4 + frame.len());
    out.extend_from_slice(&(frame.len() as u32).to_be_bytes());
    out.extend_from_slice(frame);
    writer.write_all(&out).await?;
    writer.flush().await
}

/// The frame of the audio pipe that says the link failed it: `detail`.
fn link_failed(detail: &str) -> Vec<u8> {
    let mut frame = vec![0u8];
    let said = json!({"type": "device_error", "code": "link", "detail": detail});
    frame.extend_from_slice(said.to_string().as_bytes());
    frame
}

/// A frame carried as a binary-attached `audio` message, if it is one.
fn carried(said: &Message) -> Option<&[u8]> {
    (said.value["audio"] == true && !said.bin.is_empty() && said.bin.len() <= MOST)
        .then_some(said.bin.as_slice())
}

/// Lend this machine's mic and speaker to call `id`: the helper's audio
/// half run here, what it says sent up the link and what comes `down`
/// written to it, until it ends. The call taken back stops it, as the task
/// running this is aborted and the helper killed with it.
pub(super) async fn lend(
    id: u64,
    payload: &Value,
    down: mpsc::UnboundedReceiver<Message>,
    out: &Out,
) -> Result<Value, Failed> {
    let program = crate::voice::helper().ok_or((
        "voice_refused",
        format!("{} is not installed here", crate::voice::HELPER),
    ))?;
    lend_with(&program, id, payload, down, out).await
}

/// [`lend`], with the helper `program`.
pub(super) async fn lend_with(
    program: &Path,
    id: u64,
    payload: &Value,
    mut down: mpsc::UnboundedReceiver<Message>,
    out: &Out,
) -> Result<Value, Failed> {
    let changes = OPENING.map(|(key, var)| {
        let value = (payload[key].as_str()).filter(|value| value.len() <= OPENING_BYTES);
        (var, value.map(std::ffi::OsStr::new))
    });
    let args = ["audio".to_owned()];
    let mut running = crate::responsible::piped(program, &args, Path::new("/"), &changes)
        .map_err(|e| ("voice_refused", format!("{}: {e}", program.display())))?;
    let (stdin, stdout) = (&mut running.stdin, &mut running.stdout);
    let heard = async {
        let queued = std::sync::Arc::default();
        while let Some(frame) = read_frame(stdout).await {
            let is_sound = frame[0] == SOUND;
            let msg = Message::with_bin(json!({"id": id, "audio": true}), frame);
            let sent = if is_sound {
                out.stream(msg, &queued, LIVE_BYTES).map(drop)
            } else {
                out.send(msg).await
            };
            if sent.is_err() {
                return;
            }
        }
    };
    let spoken = async {
        while let Some(said) = down.recv().await {
            if let Some(frame) = carried(&said)
                && write_frame(stdin, frame).await.is_err()
            {
                return;
            }
        }
    };
    tokio::select! {
        () = heard => {}
        () = spoken => {}
    }
    Ok(json!({"ended": true}))
}

/// `sonny link voice MACHINE`: the audio half of the helper here, as the
/// helper runs it, carried to `machine`'s mic and speaker. Its stdin and
/// stdout are the audio pipe; what fails is said on it, as the `link`
/// device error, for the helper to tell the window.
pub(super) async fn borrow(machine: &str, pin: Option<&str>) -> Result<(), String> {
    let mut stdout = tokio::io::stdout();
    let Some(dir) = here() else {
        let _ = write_frame(&mut stdout, &link_failed("HOME is not set")).await;
        return Ok(());
    };
    let mut payload = opening();
    if let Some(pin) = pin {
        payload["pin"] = pin.into();
    }
    borrow_in(&dir, machine, payload, tokio::io::stdin(), stdout).await;
    Ok(())
}

/// What the helper here told its audio half to open with, as the lending
/// machine's is told it: only what is set.
fn opening() -> Value {
    let mut said = serde_json::Map::new();
    for (key, var) in OPENING {
        if let Ok(value) = std::env::var(var)
            && !value.is_empty()
        {
            said.insert(key.to_owned(), Value::String(value));
        }
    }
    Value::Object(said)
}

/// [`borrow`], with the machines linked here kept in `dir`, opening with
/// `payload` ([`opening`]), over `stdin` and `stdout`.
pub(super) async fn borrow_in<R, W>(
    dir: &Path,
    machine: &str,
    payload: Value,
    stdin: R,
    mut stdout: W,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let failed = |detail: String| link_failed(&detail);
    let tool = if payload.get("pin").is_some() {
        super::destination::BOUND
    } else {
        NAME
    };
    let (read, mut write) = match connect(dir, machine, tool, Message::json(payload), None).await {
        Ok(connected) => connected,
        Err((_, detail)) => {
            let _ = write_frame(&mut stdout, &failed(detail)).await;
            return;
        }
    };
    let mut said = lines(read, LINE_BYTES, None);
    // A frame half read when a message comes in is kept, not dropped: its
    // read goes on where it was.
    let reading = next_frame(stdin);
    tokio::pin!(reading);
    // The machine's session answers at once, queued or refused.
    let mut answered = false;
    let ack = tokio::time::sleep(ACK);
    tokio::pin!(ack);
    loop {
        tokio::select! {
            msg = said.recv() => {
                let Some(Ok((mut msg, _slot))) = msg else {
                    let detail = format!("{machine}'s link closed");
                    let _ = write_frame(&mut stdout, &failed(detail)).await;
                    return;
                };
                answered = true;
                if let Some(frame) = carried(&msg) {
                    if write_frame(&mut stdout, frame).await.is_err() {
                        return;
                    }
                } else if let Some(done) = msg.value.get_mut("done") {
                    if let Err((_, detail)) = ended(done) {
                        let _ = write_frame(&mut stdout, &failed(detail)).await;
                    }
                    return;
                }
            }
            (stdin, frame) = &mut reading => {
                // The helper gone: closing the connection takes the call
                // back, which stops the audio half there.
                let Some(frame) = frame else { return };
                reading.set(next_frame(stdin));
                let msg = Message::with_bin(json!({"audio": true}), frame);
                if send(&mut write, msg).await.is_err() {
                    let detail = format!("{machine}'s link closed");
                    let _ = write_frame(&mut stdout, &failed(detail)).await;
                    return;
                }
            }
            () = &mut ack, if !answered => {
                let detail = format!("{machine} is not connected");
                let _ = write_frame(&mut stdout, &failed(detail)).await;
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(name: &str, from: &str, voice: bool) -> Machine {
        Machine {
            name: name.into(),
            from: Some(from.into()),
            voice,
            ..Machine::default()
        }
    }

    #[test]
    fn the_machine_typed_from_lends_its_voice_else_another_connected_one() {
        let mine = json!({"version": "0.12.3", "installed": "tarball"});
        let lender = |machines, client| lender(machines, client, &mine, |_: &str| true);
        let machines = vec![
            machine("desk", "10.0.0.9", true),
            machine("laptop", "10.0.0.5", true),
        ];
        assert_eq!(lender(machines.clone(), "10.0.0.5"), Ok("laptop".into()));
        // A link through a proxy comes from another address than the
        // person's terminal: a connected machine lends all the same.
        let mac = vec![machine("mac", "172.16.120.36", true)];
        assert_eq!(lender(mac.clone(), "172.16.109.129"), Ok("mac".into()));
        assert_eq!(lender(machines.clone(), "10.0.0.7"), Ok("desk".into()));
        let none = super::lender(mac, "172.16.109.129", &mine, |_| false).unwrap_err();
        assert_eq!(
            none,
            "✗ voice stopped: mac is linked here but not connected"
        );
        let none = lender(Vec::new(), "10.0.0.7").unwrap_err();
        assert!(
            none.starts_with("✗ no microphone here: run sonny link "),
            "{none}"
        );
        assert!(none.ends_with(" on the machine you type from"), "{none}");
        // The person's machine away, another lends.
        let away = super::lender(machines, "10.0.0.5", &mine, |name| name != "laptop");
        assert_eq!(away, Ok("desk".into()));
        let mut old = machine("laptop", "10.0.0.5", false);
        old.build = json!({"version": "0.12.3", "installed": "tarball"});
        assert_eq!(
            lender(vec![old.clone()], "10.0.0.5").unwrap_err(),
            "✗ voice stopped: laptop has no voice helper"
        );
        // A Sonny from before voice over a link, not yet upgraded to match.
        old.build = json!({"version": "0.12.2", "installed": "tarball"});
        assert_eq!(
            lender(vec![old], "10.0.0.5").unwrap_err(),
            "✗ voice stopped: laptop runs Sonny 0.12.2: upgrade it there to lend its mic"
        );
    }

    #[tokio::test]
    async fn frames_go_as_binary_messages_and_come_back_whole() {
        let frame = [1u8, 7, 0, 250];
        let mut piped = Vec::new();
        write_frame(&mut piped, &frame).await.unwrap();
        assert_eq!(&piped[..4], &4u32.to_be_bytes());
        let back = read_frame(&mut piped.as_slice()).await.unwrap();
        let msg = Message::with_bin(json!({"audio": true}), back);
        assert_eq!(carried(&msg), Some(&frame[..]));
        assert_eq!(carried(&Message::json(json!({"audio": true}))), None);
        assert_eq!(carried(&Message::json(json!({"done": {}}))), None);
        let mut too_long = ((MOST + 1) as u32).to_be_bytes().to_vec();
        too_long.push(0);
        assert_eq!(read_frame(&mut too_long.as_slice()).await, None);
        let failed = link_failed("gone");
        assert_eq!(failed[0], 0);
        let said: Value = serde_json::from_slice(&failed[1..]).unwrap();
        assert_eq!(
            said,
            json!({"type": "device_error", "code": "link", "detail": "gone"})
        );
    }
}
