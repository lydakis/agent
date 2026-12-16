//! One framed stdio session per host. Subscribe before the first snapshot.
//! Never replay a request after losing a connection.
use super::*;
use std::io::{BufRead, Write};
use std::sync::atomic::Ordering;
use tokio::sync::mpsc;

#[derive(Deserialize)]
struct Frame {
    id: u64,
    request: Request,
}

pub(super) fn hosts() -> Result<(), String> {
    let config = agent_client::config::load()?;
    let hosts: Vec<_> = config
        .sonny
        .links
        .iter()
        .map(|(name, link)| json!({"name": name, "host":link.host, "command":link.command}))
        .collect();
    println!("{}", json!({"hosts":hosts}));
    Ok(())
}

// A blocked stdin must not hold up exit when the daemon disconnects.
fn input() -> mpsc::Receiver<Result<Frame, String>> {
    let (tx, rx) = mpsc::channel(8);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        loop {
            let mut bytes = Vec::new();
            match (&mut stdin).take(1_048_577).read_until(b'\n', &mut bytes) {
                Ok(0) | Err(_) => return,
                Ok(n) if n > 1_048_576 => {
                    let _ = tx.blocking_send(Err("Request exceeds 1 MiB".into()));
                    return;
                }
                _ => {}
            }
            if tx
                .blocking_send(serde_json::from_slice(&bytes).map_err(|e| e.to_string()))
                .is_err()
            {
                return;
            }
        }
    });
    rx
}

fn write(frame: &Value) -> Result<(), String> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{frame}")
        .and_then(|_| out.flush())
        .map_err(|e| e.to_string())
}

pub(super) async fn serve(socket: &std::path::Path) -> Result<(), String> {
    let (client, mut events) = Client::connect(socket)
        .await
        .map_err(|e| format!("Open Sonny on this host first. {e}"))?;
    PAUSED.store(client.paused().is_object(), Ordering::Relaxed);
    let mut kinds = crate::standing::KINDS.to_vec();
    kinds.extend([
        "tool_started",
        "tool_completed",
        "related",
        "message",
        "paused",
        "resumed",
    ]);
    client
        .request(
            "follow",
            json!({"bot":crate::EVERY_PROJECT,"since_ms":crate::now_ms(),"kinds":kinds}),
        )
        .await
        .map_err(|e| e.to_string())?;
    let mut input = input();
    let mut jobs = tokio::task::JoinSet::new();
    let mut live = false;
    let mut eof = false;
    let mut dirty = std::collections::BTreeSet::new();
    let mut flush = tokio::time::Instant::now();
    let mut full = false;
    let mut files = tokio::time::interval(std::time::Duration::from_secs(2));
    let mut previous = None;
    let mut watcher = tokio::task::JoinSet::new();
    let mut observer: Option<Target> = None;
    let mut last_notes = Value::Null;
    let mut generation = 0u64;
    let dir = commons::dir(&std::path::PathBuf::from(
        std::env::var_os("HOME").ok_or("Missing HOME")?,
    ));
    loop {
        if eof && jobs.is_empty() {
            return Ok(());
        }
        tokio::select! {
            event=events.recv()=>{
                let Some(event)=event else {return Err("Daemon disconnected".into())};
                match event["event"].as_str() {
                    Some("paused") => PAUSED.store(true, Ordering::Relaxed),
                    Some("resumed") => PAUSED.store(false, Ordering::Relaxed),
                    _ => {}
                }
                match event["event"].as_str() {
                    Some("follow_live") if !live => {
                        live=true;
                        write(&json!({"event":"ready","store":client.store(),"protocol":1}))?;
                    }
                    _ if !live => {}
                    _ => {
                        if dirty.is_empty() && !full {flush=tokio::time::Instant::now()+std::time::Duration::from_millis(100);}
                        if let Some(name)=event["bot"].as_str().filter(|s|*s!=crate::EVERY_PROJECT && dirty.len()<256){
                            dirty.insert(name.to_string());
                        }else{full=true;}
                    }
                }
            }
            _=tokio::time::sleep_until(flush), if full || !dirty.is_empty()=>{
                write(&json!({"event":"changed","bots":dirty,"all":full}))?;
                dirty.clear();full=false;
            }
            _=files.tick(), if live=>{
                let stamp=|path:std::path::PathBuf|std::fs::metadata(path).and_then(|m|m.modified()).ok();
                let threads=std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e|e.path())
                    .filter(|p|p.extension().is_some_and(|s|s=="jsonl")).filter_map(stamp).max();
                let current=(stamp(pins_file()?),threads);
                if watcher.is_empty() && let Some(target)=observer.clone() {
                    let client=client.clone();
                    watcher.spawn(async move {
                        let agent=lookup(&client,&target).await.ok()?;
                        let (notes,_)=widgets::render(&client,&agent).await.ok()?;
                        Some((generation,Value::Array(notes)))
                    });
                }
                if let Some(old)=previous.replace(current) && old!=current {
                    write(&json!({"event":"files","pins":old.0!=current.0,"commons":old.1!=current.1}))?;
                }
            }
            Some(result)=watcher.join_next(),if !watcher.is_empty()=>{
                if let Ok(Some((version,notes)))=result && version==generation && notes!=last_notes && let Some(target)=&observer {
                    write(&json!({"event":"widgets","store":target.store,"name":target.name,"agentID":target.id,"notes":notes}))?;
                    last_notes=notes;
                }
            }
            frame=input.recv(), if live && !eof && jobs.len()<12=>{
                let Some(frame)=frame else {eof=true; continue};
                let Frame{id,request}=frame?;
                if let Request::Watch{target}=request {
                    generation+=1;
                    last_notes=Value::Null;
                    observer=target;
                    write(&json!({"id":id,"reply":{"store":client.store()}}))?;
                    continue;
                }
                let client=client.clone();
                jobs.spawn(async move {
                    match handle(&client,request).await {
                        Ok(reply)=>json!({"id":id,"reply":reply}),
                        Err(error)=>json!({"id":id,"error":error})
                    }
                });
            }
            Some(frame)=jobs.join_next(), if !jobs.is_empty()=>write(&frame.map_err(|e|e.to_string())?)?,
        }
    }
}
