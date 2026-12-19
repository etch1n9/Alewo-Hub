// Local transport lifecycle fault injection. No network or external service.
use rmcp::{
    model::{ClientJsonRpcMessage, ServerJsonRpcMessage},
    service::{serve_directly, QuitReason},
    transport::Transport,
    RoleServer, ServerHandler,
};
use std::{future::Future, io, sync::Arc, time::Duration};
use tokio::sync::{mpsc, Notify};

struct Handler;
impl ServerHandler for Handler {}

struct TestTransport {
    inbound: mpsc::Receiver<ClientJsonRpcMessage>,
    outbound: mpsc::Sender<ServerJsonRpcMessage>,
    failed: Arc<Notify>,
    release: Arc<Notify>,
    delayed: Arc<Notify>,
}

impl Transport<RoleServer> for TestTransport {
    type Error = io::Error;

    fn send(
        &mut self,
        item: ServerJsonRpcMessage,
    ) -> impl Future<Output = Result<(), io::Error>> + Send + 'static {
        let sender = self.outbound.clone();
        let failed = self.failed.clone();
        let release = self.release.clone();
        let delayed = self.delayed.clone();
        async move {
            let id = serde_json::to_value(&item).unwrap()["id"].as_i64();
            match id {
                Some(1) => {
                    failed.notify_one();
                    panic!("intentional local transport task panic");
                }
                Some(2) => {
                    delayed.notify_one();
                    release.notified().await;
                }
                _ => {}
            }
            sender.send(item).await.map_err(io::Error::other)
        }
    }

    async fn receive(&mut self) -> Option<ClientJsonRpcMessage> {
        self.inbound.recv().await
    }

    async fn close(&mut self) -> Result<(), io::Error> {
        Ok(())
    }
}

fn ping(id: i64) -> ClientJsonRpcMessage {
    serde_json::from_value(serde_json::json!({"jsonrpc":"2.0","id":id,"method":"ping"})).unwrap()
}

#[tokio::test]
async fn response_send_panic_does_not_stop_other_requests() -> anyhow::Result<()> {
    let (input, inbound) = mpsc::channel(16);
    let (outbound, mut output) = mpsc::channel(16);
    let failed = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let delayed = Arc::new(Notify::new());
    let service = serve_directly::<RoleServer, _, _, _, _>(
        Handler,
        TestTransport {
            inbound,
            outbound,
            failed: failed.clone(),
            release: release.clone(),
            delayed: delayed.clone(),
        },
        None,
    );
    // A response is genuinely in flight while a different send task fails.
    input.send(ping(2)).await?;
    tokio::time::timeout(Duration::from_secs(2), delayed.notified()).await?;
    input.send(ping(1)).await?;
    tokio::time::timeout(Duration::from_secs(2), failed.notified()).await?;
    // Give the event loop time to observe the failed join before continuing.
    tokio::time::sleep(Duration::from_millis(50)).await;
    input.send(ping(3)).await?;
    let response = tokio::time::timeout(Duration::from_secs(2), output.recv())
        .await?
        .expect("service closed prematurely");
    assert_eq!(serde_json::to_value(response)?["id"], 3);
    release.notify_one();
    let response = tokio::time::timeout(Duration::from_secs(2), output.recv())
        .await?
        .expect("in-flight response lost");
    assert_eq!(serde_json::to_value(response)?["id"], 2);
    drop(input);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(6), service.waiting()).await??,
        QuitReason::Closed
    ));
    Ok(())
}
