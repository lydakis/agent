use agent_client::Client;
use tokio::{io::AsyncWriteExt, net::UnixListener};

/// The line a daemon of this build opens a session with.
fn ready_line() -> String {
    format!(
        "{}\n",
        serde_json::json!({"event":"ready","protocol":agent_client::PROTOCOL})
    )
}

#[tokio::test]
async fn readiness_has_a_deadline_and_accepts_a_ready_peer() {
    let path = std::env::temp_dir().join(format!("ac-{}.sock", std::process::id()));
    let listener = UnixListener::bind(&path).unwrap();
    let connecting = tokio::spawn({
        let path = path.clone();
        async move { Client::connect(&path).await }
    });
    let (silent, _) = listener.accept().await.unwrap();
    // Let connect enter the readiness wait before advancing virtual time.
    tokio::task::yield_now().await;
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(6)).await;
    let result = tokio::time::timeout(std::time::Duration::from_secs(1), connecting)
        .await
        .expect("silent peer must not leave connect pending")
        .unwrap();
    assert_eq!(result.err().unwrap().code, "daemon_ready_timeout");
    tokio::time::resume();
    drop(silent);
    let ready = tokio::spawn({
        let path = path.clone();
        async move { Client::connect(&path).await }
    });
    let (mut peer, _) = listener.accept().await.unwrap();
    peer.write_all(ready_line().as_bytes()).await.unwrap();
    let (client, _) = ready.await.unwrap().unwrap();
    client.close().await;
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn large_event_burst_lags_by_bytes_before_the_count_limit() {
    let path = std::env::temp_dir().join(format!("ac-burst-{}.sock", std::process::id()));
    let listener = UnixListener::bind(&path).unwrap();
    let connecting = tokio::spawn({
        let path = path.clone();
        async move { Client::connect(&path).await }
    });
    let (mut peer, _) = listener.accept().await.unwrap();
    peer.write_all(ready_line().as_bytes()).await.unwrap();
    let (client, mut events) = connecting.await.unwrap().unwrap();
    let writer = tokio::spawn(async move {
        let line = format!(
            "{{\"event\":\"text_delta\",\"text\":\"{}\"}}\n",
            "x".repeat(512 * 1024)
        );
        for _ in 0..16 {
            if peer.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), writer)
        .await
        .unwrap()
        .unwrap();
    // Wait for the reader to finish processing the burst without draining its
    // budget. Writing the last line can complete before it has been queued.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if client
                .request("status", serde_json::json!({}))
                .await
                .err()
                .is_some_and(|e| e.code == "daemon_disconnected")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut received = 0;
    let mut lagged = false;
    while let Some(event) = events.recv().await {
        if event["event"] == "follow_lagged" {
            lagged = true;
        } else {
            received += 1;
        }
    }
    assert!(lagged);
    assert!(
        received > 0 && received < 16,
        "encoded queue exceeded 8 MiB: {received}"
    );
    assert_eq!(
        client
            .request("status", serde_json::json!({}))
            .await
            .err()
            .unwrap()
            .code,
        "daemon_disconnected"
    );
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn readiness_rejects_missing_or_mismatched_protocol_versions() {
    let path = std::env::temp_dir().join(format!("ac-version-{}.sock", std::process::id()));
    let listener = UnixListener::bind(&path).unwrap();
    for protocol in [
        serde_json::Value::Null,
        serde_json::json!(agent_client::PROTOCOL - 1),
        serde_json::json!(agent_client::PROTOCOL + 1),
        serde_json::json!(agent_client::PROTOCOL.to_string()),
    ] {
        let connecting = tokio::spawn({
            let path = path.clone();
            async move { Client::connect(&path).await }
        });
        let (mut peer, _) = listener.accept().await.unwrap();
        let ready = format!(
            "{}\n",
            serde_json::json!({"event":"ready","protocol":protocol})
        );
        peer.write_all(ready.as_bytes()).await.unwrap();
        assert_eq!(
            connecting.await.unwrap().err().map(|e| e.code).as_deref(),
            Some("daemon_protocol_mismatch")
        );
    }
    // A greeting that is not `ready` is not a daemon's, whatever it names.
    let connecting = tokio::spawn({
        let path = path.clone();
        async move { Client::connect(&path).await }
    });
    let (mut peer, _) = listener.accept().await.unwrap();
    let hello = serde_json::json!({"event":"hello","protocol":agent_client::PROTOCOL - 1,"pid":2});
    peer.write_all(format!("{hello}\n").as_bytes())
        .await
        .unwrap();
    let error = connecting.await.unwrap().err().unwrap();
    assert_eq!(error.code, "daemon_greeting_invalid");
    assert!(error.facts.is_none());
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn a_label_names_this_connection_and_every_later_one() {
    use tokio::io::AsyncBufReadExt;
    let path = std::env::temp_dir().join(format!("ac-label-{}.sock", std::process::id()));
    let listener = UnixListener::bind(&path).unwrap();
    agent_client::name_program("window");
    let connect =
        |path: std::path::PathBuf| tokio::spawn(async move { Client::connect(&path).await });
    let first = connect(path.clone());
    let (peer, _) = listener.accept().await.unwrap();
    let (read, mut write) = peer.into_split();
    write.write_all(ready_line().as_bytes()).await.unwrap();
    let mut said = tokio::io::BufReader::new(read).lines();
    let (client, _events) = first.await.unwrap().unwrap();
    let line = |text: String| serde_json::from_str::<serde_json::Value>(&text).unwrap();
    let hello = line(said.next_line().await.unwrap().unwrap());
    assert_eq!(
        (&hello["op"], &hello["program"]),
        (&"hello".into(), &"window".into())
    );
    assert!(hello.get("label").is_none(), "{hello}");
    client.label("shop.lead").await.unwrap();
    let again = line(said.next_line().await.unwrap().unwrap());
    assert_eq!(
        (&again["id"], &again["program"], &again["label"]),
        (&u64::MAX.into(), &"window".into(), &"shop.lead".into())
    );
    // A later connection names itself with the label from the start.
    let second = connect(path.clone());
    let (peer, _) = listener.accept().await.unwrap();
    let (read, mut write) = peer.into_split();
    write.write_all(ready_line().as_bytes()).await.unwrap();
    let (later, _events) = second.await.unwrap().unwrap();
    let hello = line(
        tokio::io::BufReader::new(read)
            .lines()
            .next_line()
            .await
            .unwrap()
            .unwrap(),
    );
    assert_eq!(hello["label"], "shop.lead");
    client.close().await;
    later.close().await;
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn wire_zstd_negotiates_compresses_requests_and_decodes_coalesced_frames() {
    use tokio::io::AsyncBufReadExt;
    let path = std::env::temp_dir().join(format!("ac-zstd-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap();

    let server = tokio::spawn(async move {
        let (peer, _) = listener.accept().await.unwrap();
        let (read, mut write) = peer.into_split();
        let mut reader = tokio::io::BufReader::new(read);

        let ready = serde_json::json!({
            "event": "ready",
            "protocol": agent_client::PROTOCOL,
            "wire": agent_client::wire::WIRE_ZSTD,
        });
        write
            .write_all(format!("{ready}\n").as_bytes())
            .await
            .unwrap();
        // Send an early notification before reading hello (still plain NDJSON).
        write
            .write_all(b"{\"event\":\"paused\",\"reason\":\"check\"}\n")
            .await
            .unwrap();

        let mut hello_line = String::new();
        reader.read_line(&mut hello_line).await.unwrap();
        let hello: serde_json::Value = serde_json::from_str(&hello_line).unwrap();
        assert_eq!(hello["op"], "hello");
        assert_eq!(hello["wire"], "zstd");
        let hello_reply = serde_json::json!({"id": hello["id"], "result": {"wire": "zstd"}});
        write
            .write_all(format!("{hello_reply}\n").as_bytes())
            .await
            .unwrap();
        write.flush().await.unwrap();

        // Next request is a large `create` payload; verify it arrives compressed as FLAG_ZSTD!
        let mut header = [0u8; agent_client::wire::HEADER_LEN];
        tokio::io::AsyncReadExt::read_exact(&mut reader, &mut header)
            .await
            .unwrap();
        let (flags, wire_len) = agent_client::wire::parse_header(header, 8 * 1024 * 1024).unwrap();
        assert_eq!(flags, agent_client::wire::FLAG_ZSTD);
        let mut payload = vec![0u8; wire_len];
        tokio::io::AsyncReadExt::read_exact(&mut reader, &mut payload)
            .await
            .unwrap();
        let decoded = agent_client::wire::decode_owned(flags, payload, 8 * 1024 * 1024).unwrap();
        assert!(
            wire_len * 4 < decoded.len(),
            "expected >= 75% compression on create request ({} -> {})",
            decoded.len(),
            wire_len
        );
        let req: serde_json::Value = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(req["op"], "create");

        // Send a coalesced batch of 100 events + the response in ONE zstd frame.
        let mut batch = Vec::new();
        for n in 0..100 {
            let ev = serde_json::json!({"event": "text_delta", "n": n, "text": "hello world"});
            batch.extend_from_slice(format!("{ev}\n").as_bytes());
        }
        let reply = serde_json::json!({"id": req["id"], "result": {"bot": "Bob", "ok": true}});
        batch.extend_from_slice(format!("{reply}\n").as_bytes());
        let frame = agent_client::wire::encode(&batch);
        assert_eq!(frame[0], agent_client::wire::FLAG_ZSTD);
        assert!(frame.len() * 4 < batch.len());
        write.write_all(&frame).await.unwrap();

        // Small request (< 192 B) arrives as FLAG_RAW.
        let small = agent_client::wire::read_frame_async(&mut reader, 1024 * 1024, 1024 * 1024)
            .await
            .unwrap()
            .unwrap();
        let req2: serde_json::Value = serde_json::from_slice(&small).unwrap();
        assert_eq!(req2["op"], "stats");
        let reply2 = serde_json::json!({"id": req2["id"], "result": {"sessions": 1}});
        write
            .write_all(&agent_client::wire::encode(
                format!("{reply2}\n").as_bytes(),
            ))
            .await
            .unwrap();

        // Keep stream open until client closes.
        let _ = agent_client::wire::read_frame_async(&mut reader, 1024 * 1024, 1024 * 1024).await;
    });

    let (client, mut events) = Client::connect(&path).await.unwrap();
    let early = events.recv().await.unwrap();
    assert_eq!(early["event"], "paused");

    let instructions =
        "You are a helpful assistant working on a software repository.\n".repeat(1024);
    let created = client
        .request(
            "create",
            serde_json::json!({"bot": "Bob", "instructions": instructions}),
        )
        .await
        .unwrap();
    assert_eq!(created["bot"], "Bob");
    for n in 0..100 {
        let ev = events.recv().await.unwrap();
        assert_eq!(ev["n"], n);
    }
    let stats = client
        .request("stats", serde_json::json!({}))
        .await
        .unwrap();
    assert_eq!(stats["sessions"], 1);

    client.close().await;
    server.await.unwrap();
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn wire_zstd_client_disconnects_on_decompression_bomb() {
    use tokio::io::AsyncBufReadExt;
    let path = std::env::temp_dir().join(format!("ac-bomb-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap();

    let server = tokio::spawn(async move {
        let (peer, _) = listener.accept().await.unwrap();
        let (read, mut write) = peer.into_split();
        let mut reader = tokio::io::BufReader::new(read);
        let ready = serde_json::json!({
            "event": "ready",
            "protocol": agent_client::PROTOCOL,
            "wire": agent_client::wire::WIRE_ZSTD,
        });
        write
            .write_all(format!("{ready}\n").as_bytes())
            .await
            .unwrap();
        let mut hello_line = String::new();
        reader.read_line(&mut hello_line).await.unwrap();
        let hello: serde_json::Value = serde_json::from_str(&hello_line).unwrap();
        write
            .write_all(
                format!(
                    "{}\n",
                    serde_json::json!({"id": hello["id"], "result": {"wire": "zstd"}})
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        // Send a zstd frame that decompresses past MAX_DAEMON_FRAME (1 MiB).
        let bomb = vec![b'x'; agent_client::wire::MAX_DAEMON_FRAME + 4096];
        let bomb_frame = agent_client::wire::encode(&bomb);
        assert!(bomb_frame.len() < 4096);
        let _ = write.write_all(&bomb_frame).await;
    });

    let (client, mut events) = Client::connect(&path).await.unwrap();
    assert!(events.recv().await.is_none());
    assert_eq!(
        client
            .request("stats", serde_json::json!({}))
            .await
            .unwrap_err()
            .code,
        "daemon_disconnected"
    );
    server.await.unwrap();
    std::fs::remove_file(path).unwrap();
}
