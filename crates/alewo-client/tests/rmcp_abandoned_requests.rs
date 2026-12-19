// Local allocator measurement of abandoned request bookkeeping.
use rmcp::{
    model::{ClientJsonRpcMessage, ClientRequest, PingRequest, ServerJsonRpcMessage},
    service::{serve_directly, PeerRequestOptions},
    transport::Transport,
    RoleClient,
};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    future::Future,
    io,
    sync::{
        atomic::{AtomicIsize, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::mpsc;
struct Counting;
static LIVE: AtomicIsize = AtomicIsize::new(0);
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            LIVE.fetch_add(l.size() as isize, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size() as isize, Ordering::Relaxed);
        unsafe { System.dealloc(p, l) }
    }
}
#[global_allocator]
static A: Counting = Counting;
struct Local {
    sent: Arc<AtomicUsize>,
    incoming: mpsc::Receiver<ServerJsonRpcMessage>,
}
impl Transport<RoleClient> for Local {
    type Error = io::Error;
    fn send(
        &mut self,
        _item: ClientJsonRpcMessage,
    ) -> impl Future<Output = Result<(), io::Error>> + Send + 'static {
        let sent = self.sent.clone();
        async move {
            sent.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }
    async fn receive(&mut self) -> Option<ServerJsonRpcMessage> {
        self.incoming.recv().await
    }
    async fn close(&mut self) -> Result<(), io::Error> {
        Ok(())
    }
}
#[tokio::test]
async fn dropped_requests_release_allocations_without_losing_live_request() -> anyhow::Result<()> {
    let (tx, incoming) = mpsc::channel(8);
    let sent = Arc::new(AtomicUsize::new(0));
    let service = serve_directly::<RoleClient, _, _, _, _>(
        (),
        Local {
            sent: sent.clone(),
            incoming,
        },
        None,
    );
    let live = service
        .send_request_with_option(
            ClientRequest::PingRequest(PingRequest::default()),
            PeerRequestOptions::no_options(),
        )
        .await?;
    let id = serde_json::to_value(&live.id)?;
    let mut samples = Vec::new();
    let mut abandoned_id = serde_json::Value::Null;
    for batch in 0..4 {
        for _ in 0..10000 {
            let handle = service
                .send_request_with_option(
                    ClientRequest::PingRequest(PingRequest::default()),
                    PeerRequestOptions::with_timeout(Duration::from_secs(60))
                        .reset_timeout_on_progress(),
                )
                .await?;
            if abandoned_id.is_null() {
                abandoned_id = serde_json::to_value(&handle.id)?;
            }
            drop(handle);
        }
        tokio::time::timeout(Duration::from_secs(8), async {
            while sent.load(Ordering::Relaxed) < 1 + (batch + 1) * 10000 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        tokio::time::sleep(Duration::from_millis(2200)).await;
        samples.push(LIVE.load(Ordering::Relaxed));
        println!(
            "abandoned={} live_allocated_bytes={}",
            (batch + 1) * 10000,
            samples.last().unwrap()
        );
    }
    // A delayed response for a reclaimed entry must not be routed to the live caller.
    tx.send(serde_json::from_value(
        serde_json::json!({"jsonrpc":"2.0","id":abandoned_id,"error":{"code":-32603,"message":"late reply to dropped local request"}}),
    )?)
    .await?;
    tx.send(serde_json::from_value(
        serde_json::json!({"jsonrpc":"2.0","id":id,"result":{}}),
    )?)
    .await?;
    tokio::time::timeout(Duration::from_secs(2), live.await_response()).await??;
    let growth = samples[3] - samples[0];
    println!("growth_after_warmup_bytes={growth}");
    assert!(
        growth < 1024 * 1024,
        "abandoned request allocations retained: {growth}"
    );
    drop(tx);
    tokio::time::timeout(Duration::from_secs(6), service.waiting()).await??;
    Ok(())
}
