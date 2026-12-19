// Local fragmented stdio transport regression. No external services.
use rmcp::{
    transport::{async_rw::AsyncRwTransport, Transport},
    RoleClient,
};
use std::time::Duration;
use tokio::io::{duplex, AsyncWriteExt};

#[tokio::test]
async fn cancelled_receive_preserves_partial_json_line() -> anyhow::Result<()> {
    let (mut writer, reader) = duplex(4096);
    let mut transport = AsyncRwTransport::<RoleClient, _, _>::new(reader, tokio::io::sink());
    writer
        .write_all(br#"{"jsonrpc":"2.0","id":42,"res"#)
        .await?;
    // A competing select branch cancels receive after its partial read.
    assert!(
        tokio::time::timeout(Duration::from_millis(30), transport.receive())
            .await
            .is_err()
    );
    writer.write_all(b"ult\":{}}\n").await?;
    let response = tokio::time::timeout(Duration::from_millis(150), transport.receive()).await?;
    let value = serde_json::to_value(response.expect("response was lost"))?;
    assert_eq!(
        value,
        serde_json::json!({"jsonrpc":"2.0","id":42,"result":{}})
    );
    Ok(())
}

use rmcp::{
    service::{serve_directly, QuitReason},
    RoleServer, ServerHandler,
};
use std::{
    collections::BTreeSet,
    future::{poll_fn, Future},
    task::Poll,
};
use tokio::io::{AsyncBufReadExt, BufReader};

async fn poll_and_cancel<F: Future>(future: F) {
    let mut f = std::pin::pin!(future);
    poll_fn(|cx| {
        assert!(
            f.as_mut().poll(cx).is_pending(),
            "expected incomplete frame"
        );
        Poll::Ready(())
    })
    .await;
}

// Split at every byte boundary, including CRLF, BOM, JSON escape and UTF-8 bytes.
#[tokio::test]
async fn all_fragment_boundaries_client_and_server() -> anyhow::Result<()> {
    let response = serde_json::json!({"jsonrpc":"2.0","id":"unicode-雪","result":{"content":[{"type":"text","text":"é日本🌱\n\t\\\""}]}});
    let request = serde_json::json!({"jsonrpc":"2.0","id":"unicode-雪","method":"tools/call","params":{"name":"local","arguments":{"text":"é日本🌱\n\t\\\""}}});
    let mut checked = 0;
    for (value, client) in [(response, true), (request, false)] {
        let bytes = [
            b"\xef\xbb\xbf".as_slice(),
            serde_json::to_string(&value)?.as_bytes(),
            b"\r\n",
        ]
        .concat();
        for split in 1..bytes.len() {
            let (mut w, r) = duplex(4096);
            w.write_all(&bytes[..split]).await?;
            if client {
                let mut t = AsyncRwTransport::<RoleClient, _, _>::new(r, tokio::io::sink());
                poll_and_cancel(t.receive()).await;
                w.write_all(&bytes[split..]).await?;
                let msg = tokio::time::timeout(Duration::from_secs(1), t.receive())
                    .await?
                    .expect("client frame lost");
                assert_eq!(serde_json::to_value(msg)?, value, "client split {split}");
            } else {
                let mut t = AsyncRwTransport::<RoleServer, _, _>::new(r, tokio::io::sink());
                poll_and_cancel(t.receive()).await;
                w.write_all(&bytes[split..]).await?;
                let msg = tokio::time::timeout(Duration::from_secs(1), t.receive())
                    .await?
                    .expect("server frame lost");
                assert_eq!(serde_json::to_value(msg)?, value, "server split {split}");
            }
            checked += 1;
        }
    }
    println!("verified {checked} split positions across both directions");
    Ok(())
}

#[tokio::test]
async fn repeated_cancellation_coalesced_frames_and_eof() -> anyhow::Result<()> {
    let (mut w, r) = duplex(65536);
    let mut t = AsyncRwTransport::<RoleServer, _, _>::new(r, tokio::io::sink());
    let first = serde_json::json!({"jsonrpc":"2.0","method":"ping","id":1});
    let bytes = serde_json::to_vec(&first)?;
    for chunk in bytes.chunks(3) {
        w.write_all(chunk).await?;
        poll_and_cancel(t.receive()).await;
    }
    // Empty CRLF frames, a normal frame, and a final complete EOF frame with no newline.
    w.write_all(b"\r\n\n{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":2}\n{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":3}").await?;
    w.shutdown().await?;
    for id in 1..=3 {
        let msg = tokio::time::timeout(Duration::from_secs(1), t.receive())
            .await?
            .expect("missing frame");
        assert_eq!(
            serde_json::to_value(msg)?,
            serde_json::json!({"jsonrpc":"2.0","method":"ping","id":id})
        );
    }
    assert!(t.receive().await.is_none());
    assert!(t.receive().await.is_none());
    Ok(())
}

#[tokio::test]
async fn invalid_frames_report_error_then_resume() -> anyhow::Result<()> {
    let (server, peer) = duplex(4096);
    let (r, w) = tokio::io::split(server);
    let (pr, mut pw) = tokio::io::split(peer);
    let mut pr = BufReader::new(pr);
    let mut t = AsyncRwTransport::<RoleServer, _, _>::new(r, w);
    pw.write_all(b"bad json\n\xff\n{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":9}\n")
        .await?;
    let got = tokio::time::timeout(Duration::from_secs(1), t.receive())
        .await?
        .expect("valid frame lost");
    assert_eq!(serde_json::to_value(got)?["id"], 9);
    for _ in 0..2 {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(1), pr.read_line(&mut line)).await??;
        let err: serde_json::Value = serde_json::from_str(&line)?;
        assert_eq!(err["error"]["code"], -32700);
        assert!(err.get("id").is_none());
    }
    pw.write_all(b"{\"jsonrpc\":").await?;
    poll_and_cancel(t.receive()).await;
    pw.shutdown().await?;
    assert!(tokio::time::timeout(Duration::from_secs(1), t.receive())
        .await?
        .is_none());
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(1), pr.read_line(&mut line)).await??;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&line)?["error"]["code"],
        -32700
    );
    Ok(())
}

struct LocalHandler;
impl ServerHandler for LocalHandler {}

#[tokio::test]
async fn service_preserves_responses_under_bounded_backpressure() -> anyhow::Result<()> {
    // Small independent pipes allow a blocked response writer without blocking the client writer.
    let (mut cw, sr) = duplex(8192);
    let (sw, cr) = duplex(64);
    let service = serve_directly::<RoleServer, _, _, _, _>(
        LocalHandler,
        AsyncRwTransport::<RoleServer, _, _>::new(sr, sw),
        None,
    );
    let mut cr = BufReader::new(cr);
    let n = 128;
    for id in 1..=n {
        let frame = format!("{{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":{id}}}\n");
        cw.write_all(frame.as_bytes()).await?;
    }
    // Let the bounded pipe exert backpressure while the service receives more requests.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut seen = BTreeSet::new();
    for _ in 0..n {
        let mut line = String::new();
        assert!(tokio::time::timeout(Duration::from_secs(2), cr.read_line(&mut line)).await?? > 0);
        let r: serde_json::Value = serde_json::from_str(&line)?;
        assert_eq!(r["result"], serde_json::json!({}));
        assert!(seen.insert(r["id"].as_i64().expect("response ID")));
    }
    assert_eq!(seen, (1..=n).collect());
    cw.shutdown().await?;
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(6), service.waiting()).await??,
        QuitReason::Closed
    ));
    Ok(())
}

#[tokio::test]
async fn cancelled_parse_error_flush_keeps_exactly_one_error_frame() -> anyhow::Result<()> {
    let (mut cw, sr) = duplex(4096);
    let (sw, cr) = duplex(1);
    let mut cr = BufReader::new(cr);
    let mut t = AsyncRwTransport::<RoleServer, _, _>::new(sr, sw);
    cw.write_all(b"bad json\n{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":17}\n")
        .await?;
    // The one-byte output pipe guarantees the error frame cannot finish writing.
    poll_and_cancel(t.receive()).await;
    let (received, line) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(1), t.receive()),
        async {
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(1), cr.read_line(&mut line)).await??;
            anyhow::Ok(line)
        }
    );
    assert_eq!(
        serde_json::to_value(received?.expect("valid message lost"))?["id"],
        17
    );
    let err: serde_json::Value = serde_json::from_str(&line?)?;
    assert_eq!(err["error"]["code"], -32700);
    // A later response must neither duplicate the parse error nor corrupt its framing.
    let response =
        serde_json::from_value(serde_json::json!({"jsonrpc":"2.0","id":17,"result":{}}))?;
    let (sent, read) = tokio::join!(t.send(response), async {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(1), cr.read_line(&mut line)).await??;
        anyhow::Ok(line)
    });
    sent?;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&read?)?,
        serde_json::json!({"jsonrpc":"2.0","id":17,"result":{}})
    );
    Ok(())
}

#[tokio::test]
async fn cancelled_parse_error_waiting_for_writer_is_not_lost() -> anyhow::Result<()> {
    let (mut cw, sr) = duplex(4096);
    let (sw, cr) = duplex(1);
    let mut cr = BufReader::new(cr);
    let mut t = AsyncRwTransport::<RoleServer, _, _>::new(sr, sw);
    let normal = serde_json::json!({"jsonrpc":"2.0","id":18,"result":{}});
    let mut blocked = std::pin::pin!(t.send(serde_json::from_value(normal.clone())?));
    poll_fn(|cx| {
        assert!(blocked.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    cw.write_all(b"bad json\n{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":19}\n")
        .await?;
    // A normal send holds the mutex. The error reply has not been enqueued.
    poll_and_cancel(t.receive()).await;
    let (sent, line) = tokio::join!(blocked, async {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(1), cr.read_line(&mut line)).await??;
        anyhow::Ok(line)
    });
    sent?;
    assert_eq!(serde_json::from_str::<serde_json::Value>(&line?)?, normal);
    let (received, line) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(1), t.receive()),
        async {
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(1), cr.read_line(&mut line)).await??;
            anyhow::Ok(line)
        }
    );
    assert_eq!(
        serde_json::to_value(received?.expect("valid message lost"))?["id"],
        19
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&line?)?["error"]["code"],
        -32700
    );
    Ok(())
}

#[tokio::test]
async fn normal_send_can_flush_pending_error_without_duplicate() -> anyhow::Result<()> {
    let (mut cw, sr) = duplex(4096);
    let (sw, cr) = duplex(1);
    let mut cr = BufReader::new(cr);
    let mut t = AsyncRwTransport::<RoleServer, _, _>::new(sr, sw);
    cw.write_all(b"bad json\n{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":22}\n")
        .await?;
    poll_and_cancel(t.receive()).await;
    let normal = serde_json::json!({"jsonrpc":"2.0","id":21,"result":{}});
    let (sent, lines) = tokio::join!(t.send(serde_json::from_value(normal.clone())?), async {
        let mut lines = Vec::new();
        for _ in 0..2 {
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(1), cr.read_line(&mut line)).await??;
            lines.push(serde_json::from_str::<serde_json::Value>(&line)?);
        }
        anyhow::Ok(lines)
    });
    sent?;
    let lines = lines?;
    assert_eq!(lines[0]["error"]["code"], -32700);
    assert_eq!(lines[1], normal);
    assert_eq!(
        serde_json::to_value(
            tokio::time::timeout(Duration::from_secs(1), t.receive())
                .await?
                .expect("next request lost")
        )?["id"],
        22
    );
    // No queued duplicate remains.
    t.close().await?;
    let mut line = String::new();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), cr.read_line(&mut line)).await??,
        0
    );
    Ok(())
}

struct ScriptedRead {
    chunks: std::collections::VecDeque<std::io::Result<Vec<u8>>>,
}
impl tokio::io::AsyncRead for ScriptedRead {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.chunks.pop_front() {
            Some(Ok(bytes)) => {
                buf.put_slice(&bytes);
                Poll::Ready(Ok(()))
            }
            Some(Err(error)) => Poll::Ready(Err(error)),
            None => Poll::Ready(Ok(())),
        }
    }
}

#[tokio::test]
async fn terminal_read_error_does_not_leave_stale_frame_bytes() -> anyhow::Result<()> {
    let reader = ScriptedRead {
        chunks: [
            Ok(b"{\"jsonrpc\":".to_vec()),
            Err(std::io::Error::other("local read error")),
            Ok(b"{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":81}\n".to_vec()),
        ]
        .into(),
    };
    let mut t = AsyncRwTransport::<RoleServer, _, _>::new(reader, tokio::io::sink());
    assert!(t.receive().await.is_none());
    // Public transport can be polled again: preserve the old clearing semantics after actual I/O errors.
    let msg = t
        .receive()
        .await
        .expect("stale bytes destroyed later frame");
    assert_eq!(serde_json::to_value(msg)?["id"], 81);
    Ok(())
}

#[tokio::test]
async fn explicit_close_does_not_wait_forever_on_cancelled_error_flush() -> anyhow::Result<()> {
    let (mut cw, sr) = duplex(4096);
    let (sw, _cr) = duplex(1);
    let mut t = AsyncRwTransport::<RoleServer, _, _>::new(sr, sw);
    cw.write_all(b"bad json\n").await?;
    poll_and_cancel(t.receive()).await;
    tokio::time::timeout(Duration::from_secs(1), t.close()).await??;
    let msg = serde_json::from_value(serde_json::json!({"jsonrpc":"2.0","id":1,"result":{}}))?;
    assert_eq!(
        t.send(msg).await.unwrap_err().kind(),
        std::io::ErrorKind::NotConnected
    );
    Ok(())
}

#[tokio::test]
async fn wire_frame_budget_accepts_exact_boundary_and_rejects_larger_frame() -> anyhow::Result<()> {
    let frame = b"{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":42}\n";
    let (mut w, r) = duplex(4096);
    let mut t = AsyncRwTransport::<RoleServer, _, _>::with_max_frame_bytes(
        r,
        tokio::io::sink(),
        frame.len(),
    );
    w.write_all(&frame[..17]).await?;
    poll_and_cancel(t.receive()).await;
    w.write_all(&frame[17..]).await?;
    assert_eq!(
        serde_json::to_value(t.receive().await.expect("exact limit frame"))?["id"],
        42
    );
    let bigger = [b" ".as_slice(), frame.as_slice()].concat();
    w.write_all(&bigger).await?;
    w.write_all(frame).await?;
    assert!(t.receive().await.is_none());
    assert!(
        t.receive().await.is_none(),
        "oversized frame must terminate, not parse suffix"
    );
    Ok(())
}

#[tokio::test]
async fn oversized_partial_frame_is_rejected_without_waiting_for_newline() -> anyhow::Result<()> {
    let (mut w, r) = duplex(4096);
    let mut t =
        AsyncRwTransport::<RoleClient, _, _>::with_max_frame_bytes(r, tokio::io::sink(), 128);
    w.write_all(&[b'x'; 128]).await?;
    poll_and_cancel(t.receive()).await;
    w.write_all(b"x").await?;
    assert!(tokio::time::timeout(Duration::from_secs(1), t.receive())
        .await?
        .is_none());
    assert!(t.receive().await.is_none());
    Ok(())
}

#[tokio::test]
async fn default_128_mib_wire_limit_preserves_exact_boundary_and_rejects_next_byte(
) -> anyhow::Result<()> {
    const LIMIT: usize = 128 * 1024 * 1024;
    let (mut w, r) = duplex(8192);
    let mut t = AsyncRwTransport::<RoleServer, _, _>::new(r, tokio::io::sink());
    let suffix = b"{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":123}\n";
    let writer = tokio::spawn(async move {
        let chunk = [b' '; 8192];
        let mut remaining = LIMIT - suffix.len();
        while remaining > 0 {
            let n = remaining.min(chunk.len());
            w.write_all(&chunk[..n]).await?;
            remaining -= n;
        }
        w.write_all(suffix).await?;
        for _ in 0..LIMIT / chunk.len() {
            w.write_all(&chunk).await?;
        }
        w.write_all(b" ").await?;
        anyhow::Ok(())
    });
    let msg = tokio::time::timeout(Duration::from_secs(10), t.receive())
        .await?
        .expect("128 MiB frame was rejected");
    assert_eq!(serde_json::to_value(msg)?["id"], 123);
    assert!(tokio::time::timeout(Duration::from_secs(10), t.receive())
        .await?
        .is_none());
    writer.await??;
    assert!(t.receive().await.is_none());
    Ok(())
}

#[tokio::test]
async fn default_accepts_64_mib_of_actual_content() -> anyhow::Result<()> {
    const SIZE: usize = 64 * 1024 * 1024;
    let (mut w, r) = duplex(8192);
    let mut t = AsyncRwTransport::<RoleClient, _, _>::new(r, tokio::io::sink());
    let writer = tokio::spawn(async move {
        w.write_all(br#"{"jsonrpc":"2.0","id":42,"result":{"content":[{"type":"text","text":""#)
            .await?;
        let chunk = [b'x'; 8192];
        for _ in 0..SIZE / chunk.len() {
            w.write_all(&chunk).await?;
        }
        w.write_all(b"\"}]} }\n").await?;
        w.shutdown().await?;
        anyhow::Ok(())
    });
    let msg = tokio::time::timeout(Duration::from_secs(20), t.receive())
        .await?
        .expect("valid 64 MiB content");
    let value = serde_json::to_value(msg)?;
    let text = value["result"]["content"][0]["text"]
        .as_str()
        .expect("text");
    assert_eq!(text.len(), SIZE);
    assert!(text.bytes().all(|b| b == b'x'));
    writer.await??;
    assert!(t.receive().await.is_none());
    println!("verified {} content bytes", SIZE);
    Ok(())
}
