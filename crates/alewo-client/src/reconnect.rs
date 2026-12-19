//! Reconnect dead sessions without replaying a possibly completed tool call.

use crate::{McpClient, TransportConfig};
use alewo_error::DispatchError;
use alewo_sandbox::{ResourceDispatcher, ToolDispatcher};
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{Mutex, RwLock},
    time::Instant,
};

/// Reconnect on a subsequent invocation, never implicitly repeat a failed tool call.
pub struct ReconnectingClient {
    name: String,
    transport_config: TransportConfig,
    inner: RwLock<Arc<McpClient>>,
    reconnect_gate: Mutex<()>,
    max_backoff: Duration,
    recovery_state: Mutex<RecoveryState>,
}

struct RecoveryState {
    last_failure: Option<(Instant, Duration)>,
    delay: Duration,
}

impl RecoveryState {
    fn new(max: Duration) -> Self {
        Self {
            last_failure: None,
            delay: Duration::from_secs(1).min(max),
        }
    }

    fn record_failure(&mut self, max: Duration, now: Instant) {
        self.last_failure = Some((now, self.delay));
        self.delay = self.delay.saturating_mul(2).min(max);
    }

    fn remaining(&self, now: Instant) -> Duration {
        self.last_failure.map_or(Duration::ZERO, |(when, delay)| {
            delay.saturating_sub(now.saturating_duration_since(when))
        })
    }
}

impl ReconnectingClient {
    /// Create a reconnecting wrapper.
    pub fn new(
        name: String,
        transport_config: TransportConfig,
        client: Arc<McpClient>,
        max_backoff: Duration,
    ) -> Self {
        Self {
            name,
            transport_config,
            inner: RwLock::new(client),
            reconnect_gate: Mutex::new(()),
            max_backoff,
            recovery_state: Mutex::new(RecoveryState::new(max_backoff)),
        }
    }

    async fn ready_client(&self) -> Result<Arc<McpClient>, DispatchError> {
        let current = self.inner.read().await.clone();
        if !current.inner.peer().is_transport_closed() {
            return Ok(current);
        }
        let recovery = tokio::time::timeout(Duration::from_secs(30), async {
            let _gate = self.reconnect_gate.lock().await;
            let current = self.inner.read().await.clone();
            if !current.inner.peer().is_transport_closed() {
                return Ok(current);
            }
            // Cooldown is measured between attempts, not slept afresh on
            // every call. A configured 30s backoff must never consume the
            // entire 30s recovery deadline before connect starts.
            let remaining = self.recovery_state.lock().await.remaining(Instant::now());
            if !remaining.is_zero() {
                return Err(DispatchError::TransportDead {
                    server: self.name.clone(),
                    reason: format!(
                        "reconnect cooldown active ({} ms remaining)",
                        remaining.as_millis()
                    ),
                });
            }
            match tokio::time::timeout(
                Duration::from_secs(20),
                McpClient::connect(self.name.clone(), &self.transport_config),
            )
            .await
            {
                Ok(Ok(client)) => {
                    let client = Arc::new(client);
                    *self.inner.write().await = client.clone();
                    *self.recovery_state.lock().await = RecoveryState::new(self.max_backoff);
                    Ok(client)
                }
                failure => {
                    self.recovery_state
                        .lock()
                        .await
                        .record_failure(self.max_backoff, Instant::now());
                    let reason = match failure {
                        Ok(Err(e)) => e.to_string(),
                        Err(_) => "reconnection deadline exceeded".into(),
                        _ => unreachable!(),
                    };
                    Err(DispatchError::TransportDead {
                        server: self.name.clone(),
                        reason,
                    })
                }
            }
        })
        .await;
        recovery.unwrap_or_else(|_| {
            Err(DispatchError::TransportDead {
                server: self.name.clone(),
                reason: "reconnection wait deadline exceeded".into(),
            })
        })
    }
}

#[async_trait::async_trait]
impl ToolDispatcher for ReconnectingClient {
    async fn call_tool(
        &self,
        server: &str,
        tool: &str,
        args: Value,
    ) -> Result<Value, DispatchError> {
        // The previous call may have executed even though its response was lost.
        // Do not retry it or assume the downstream operation is idempotent.
        self.ready_client()
            .await?
            .call_tool(server, tool, args)
            .await
    }
}

#[async_trait::async_trait]
impl ResourceDispatcher for ReconnectingClient {
    async fn read_resource(&self, server: &str, uri: &str) -> Result<Value, DispatchError> {
        let client = self.ready_client().await?;
        ResourceDispatcher::read_resource(client.as_ref(), server, uri).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_connection_then_recovery_uses_one_new_session() {
        // Use only a local MCP arithmetic fixture; no external endpoint.
        let binary = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("alewo-test-server");
        assert!(
            binary.is_file(),
            "build alewo-test-server before running tests"
        );
        let mut initial = McpClient::connect_stdio("local", binary.to_str().unwrap(), &[])
            .await
            .unwrap();
        match &mut initial.inner {
            crate::ClientInner::Stdio(service) => {
                service
                    .close_with_timeout(Duration::from_secs(5))
                    .await
                    .unwrap()
                    .expect("service closed");
            }
            _ => unreachable!(),
        }
        let initial = Arc::new(initial);
        let gate = tokio::time::timeout(Duration::from_secs(5), async {
            while !initial.inner.peer().is_transport_closed() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(gate.is_ok());
        let mut reconnect = ReconnectingClient::new(
            "local".into(),
            TransportConfig::Stdio {
                command: "/nonexistent/alewo-test-only".into(),
                args: vec![],
                env: Default::default(),
                max_frame_bytes: 128 * 1024 * 1024,
            },
            initial,
            Duration::from_millis(50),
        );
        assert!(reconnect.ready_client().await.is_err());
        let error = reconnect.ready_client().await.err().unwrap();
        assert!(error.to_string().contains("cooldown active"));
        tokio::time::sleep(Duration::from_millis(60)).await;
        reconnect.transport_config = TransportConfig::Stdio {
            command: binary.to_string_lossy().into_owned(),
            args: vec![],
            env: Default::default(),
            max_frame_bytes: 128 * 1024 * 1024,
        };
        let (a, b) = tokio::join!(reconnect.ready_client(), reconnect.ready_client());
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(Arc::ptr_eq(&a, &b));
        let value = reconnect
            .call_tool("local", "math.add", serde_json::json!({"a":19,"b":23}))
            .await
            .unwrap();
        assert_eq!(value["result"].as_f64(), Some(42.0));
    }

    #[test]
    fn extreme_backoff_duration_does_not_overflow_instant() {
        let now = Instant::now();
        let max = Duration::MAX;
        let mut state = RecoveryState {
            last_failure: None,
            delay: max,
        };
        state.record_failure(max, now);
        assert_eq!(state.remaining(now), max);
        assert_eq!(
            state.remaining(now + Duration::from_secs(1)),
            max - Duration::from_secs(1)
        );
    }

    #[test]
    fn cooldown_at_maximum_expires_without_restarting_on_request() {
        let max = Duration::from_secs(30);
        let mut state = RecoveryState::new(max);
        let mut now = Instant::now();
        for seconds in [1, 2, 4, 8, 16, 30, 30] {
            assert!(state.remaining(now).is_zero());
            state.record_failure(max, now);
            assert_eq!(state.remaining(now), Duration::from_secs(seconds));
            assert_eq!(
                state.remaining(now + Duration::from_millis(500)),
                Duration::from_millis(seconds * 1000 - 500)
            );
            now += Duration::from_secs(seconds);
            assert!(state.remaining(now).is_zero());
        }
    }
}
