// Regression tests for the local HTTP MCP transport; loopback only.
use rmcp::{model::ClientJsonRpcMessage, transport::streamable_http_client::StreamableHttpClient};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

async fn exchange(
    sse: bool,
    length: usize,
    declared: bool,
    encoding: Option<&'static str>,
) -> anyhow::Result<Result<(), String>> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    let sender = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let mut stream = BufReader::new(stream);
        let mut size = 0;
        loop {
            let mut line = String::new();
            if stream.read_line(&mut line).await? == 0 {
                return anyhow::Ok(());
            }
            if line == "\r\n" {
                break;
            }
            if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                size = n.trim().parse::<usize>()?;
            }
        }
        let mut request = vec![0; size];
        stream.read_exact(&mut request).await?;
        let mut stream = stream.into_inner();
        let kind = if sse {
            "text/event-stream"
        } else {
            "application/json"
        };
        let framing = if declared {
            format!("Content-Length: {length}\r\n")
        } else {
            "Transfer-Encoding: chunked\r\n".to_string()
        };
        let encoding = encoding
            .map(|v| format!("Content-Encoding: {v}\r\n"))
            .unwrap_or_default();
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\n{framing}{encoding}Connection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await?;
        let json = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}";
        let prefix = if sse {
            b"data: ".as_slice()
        } else {
            b"".as_slice()
        };
        let tail = if sse {
            b"\n\n".as_slice()
        } else {
            b"".as_slice()
        };
        let chunk = [b' '; 65536];
        // A valid JSON message padded by JSON whitespace, no malformed or
        // production traffic; stream the padding without allocating it all.
        let mut total = length - prefix.len() - json.len() - tail.len();
        let mut parts = vec![prefix, json];
        for bytes in parts.drain(..) {
            if bytes.is_empty() {
                continue;
            }
            if write_chunk(&mut stream, bytes, declared).await.is_err() {
                return anyhow::Ok(());
            }
        }
        while total > 0 {
            let n = total.min(chunk.len());
            if write_chunk(&mut stream, &chunk[..n], declared)
                .await
                .is_err()
            {
                return anyhow::Ok(());
            }
            total -= n;
        }
        if !tail.is_empty() {
            let _ = write_chunk(&mut stream, tail, declared).await;
        }
        if !declared {
            let _ = stream.write_all(b"0\r\n\r\n").await;
        }
        let _ = stream.shutdown().await;
        anyhow::Ok(())
    });
    let client = reqwest::Client::builder().no_proxy().build()?;
    let msg: ClientJsonRpcMessage =
        serde_json::from_value(serde_json::json!({"jsonrpc":"2.0","id":1,"method":"ping"}))?;
    let result = tokio::time::timeout(Duration::from_secs(20), async {
        match client
            .post_message(
                Arc::from(format!("http://{addr}")),
                msg,
                None,
                None,
                HashMap::new(),
            )
            .await
        {
            Ok(reply) if sse => reply
                .expect_initialized::<reqwest::Error>()
                .await
                .map(|_| ())
                .map_err(|e| e.to_string()),
            Ok(reply) => reply
                .expect_json::<reqwest::Error>()
                .map(|_| ())
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        }
    })
    .await?;
    tokio::time::timeout(Duration::from_secs(5), sender).await???;
    Ok(result)
}
async fn write_chunk(
    stream: &mut tokio::net::TcpStream,
    bytes: &[u8],
    declared: bool,
) -> std::io::Result<()> {
    if !declared {
        stream
            .write_all(format!("{:x}\r\n", bytes.len()).as_bytes())
            .await?;
    }
    stream.write_all(bytes).await?;
    if !declared {
        stream.write_all(b"\r\n").await?;
    }
    Ok(())
}

#[tokio::test]
async fn http_json_and_sse_enforce_the_128_mib_boundary() -> anyhow::Result<()> {
    let limit = 128 * 1024 * 1024;
    for (sse, declared, size, valid) in [
        (false, true, limit, true),
        (false, true, limit + 1, false),
        (false, false, limit + 1, false),
        (true, false, limit, true),
        (true, false, limit + 1, false),
    ] {
        let result = exchange(sse, size, declared, None).await?;
        println!("sse={sse} declared={declared} size={size} result={result:?}");
        if valid {
            assert!(result.is_ok(), "{result:?}");
        } else {
            assert!(result.unwrap_err().contains("128 MiB"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn encoded_http_responses_are_not_implicitly_inflated() -> anyhow::Result<()> {
    for sse in [false, true] {
        assert!(exchange(sse, 256, true, Some("identity")).await?.is_ok());
        for encoding in ["gzip", "br", "deflate", "zstd"] {
            let result = exchange(sse, 256, true, Some(encoding)).await?;
            assert!(result
                .unwrap_err()
                .contains("unsupported compressed HTTP MCP response"));
        }
    }
    Ok(())
}
