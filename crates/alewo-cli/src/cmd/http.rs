//! Streamable HTTP transport for the single-owner gateway.
mod oauth;
mod persistence;
mod sessions;

use std::{net::SocketAddr, path::PathBuf, sync::Arc};

use alewo_sandbox::stash::StashConfig;
use alewo_server::AlewoServer;
use anyhow::{ensure, Context, Result};
use axum::{
    body::{to_bytes, Body},
    extract::{Request, State},
    http::{header, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
    Router,
};
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tower_http::limit::RequestBodyLimitLayer;

use oauth::{is_public, AccessGrant, OAuth, TUNNEL_HOST};

/// Loopback listener and local client credentials.
#[derive(clap::Args)]
pub struct HttpArgs {
    #[arg(long, default_value = "127.0.0.1:7777")]
    listen: SocketAddr,
    #[arg(long)]
    auth_token_file: PathBuf,
    #[arg(long)]
    tunnel_json: bool,
    /// Enable restart-safe browser authorization for public connections managed by the installer.
    #[arg(long, requires = "tunnel_json")]
    oauth_home: Option<PathBuf>,
}

pub(super) struct HttpEndpoint {
    listener: TcpListener,
    access: Access,
    tunnel_json: bool,
    saved_sessions: Option<Arc<sessions::SavedSessions>>,
}

#[derive(Clone)]
struct Access {
    local: Arc<[u8]>,
    online: Option<OAuth>,
}

impl HttpEndpoint {
    pub(super) async fn bind(args: HttpArgs) -> Result<Self> {
        ensure!(
            args.listen.ip().is_loopback(),
            "the gateway listener must be loopback"
        );
        let token = std::fs::read_to_string(&args.auth_token_file)
            .context("could not read MCP bearer token file")?;
        let token = token.trim();
        ensure!(
            (32..=256).contains(&token.len())
                && token
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)),
            "MCP token must contain 32–256 URL-safe characters"
        );
        let saved_sessions = args
            .oauth_home
            .as_deref()
            .map(sessions::SavedSessions::new)
            .transpose()
            .context("could not initialize the MCP session directory")?
            .map(Arc::new);
        Ok(Self {
            listener: TcpListener::bind(args.listen).await?,
            tunnel_json: args.tunnel_json,
            saved_sessions,
            access: Access {
                local: format!("Bearer {token}").into_bytes().into(),
                online: args.oauth_home.map(OAuth::new),
            },
        })
    }

    pub(super) async fn serve(
        self,
        server: AlewoServer,
        stash: StashConfig,
        stop: CancellationToken,
    ) -> Result<()> {
        let addr = self.listener.local_addr()?;
        let local = format!("http://{addr}");
        let mut hosts = vec!["localhost", "127.0.0.1", "::1"];
        if self.tunnel_json {
            hosts.push(TUNNEL_HOST);
        }
        let origins = [local.clone(), format!("http://localhost:{}", addr.port())];
        let mut transport = StreamableHttpServerConfig::default()
            .with_allowed_hosts(hosts)
            .with_allowed_origins(origins)
            .with_cancellation_token(stop.clone());
        transport.stateful_json_host = self.tunnel_json.then(|| TUNNEL_HOST.to_owned());
        transport.session_store = self.saved_sessions.map(|saved| {
            saved as Arc<dyn rmcp::transport::streamable_http_server::session::SessionStore>
        });
        let mut sessions = LocalSessionManager::default();
        sessions.max_sessions = Some(64);
        let service = StreamableHttpService::new(
            move || Ok(server.clone().with_stash(stash.clone())),
            Arc::new(sessions),
            transport,
        );
        let mut router = Router::new()
            .route_service("/mcp", service)
            .layer(RequestBodyLimitLayer::new(128 * 1024 * 1024))
            .layer(middleware::from_fn_with_state(
                self.access.clone(),
                authenticate,
            ));
        if let Some(online) = self.access.online.clone() {
            router = router.merge(online.router()).merge(
                Router::new()
                    .route("/_alewo/online-probe", post(online_probe))
                    .with_state(self.access),
            );
        }
        println!("{local}/mcp");
        axum::serve(self.listener, router)
            .with_graceful_shutdown(stop.cancelled_owned())
            .await?;
        Ok(())
    }
}

fn bearer(headers: &axum::http::HeaderMap) -> Option<&axum::http::HeaderValue> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let first = values.next()?;
    values.next().is_none().then_some(first)
}

fn local_authorized(access: &Access, request: &Request) -> bool {
    bearer(request.headers())
        .is_some_and(|actual| bool::from(actual.as_bytes().ct_eq(&access.local)))
}

async fn authenticate(State(access): State<Access>, request: Request, next: Next) -> Response {
    if let Some(online) = access
        .online
        .as_ref()
        .filter(|_| is_public(request.headers()))
    {
        let permission = bearer(request.headers())
            .and_then(|header| header.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .and_then(|token| online.access(token));
        match permission {
            Some(AccessGrant::Client { .. }) => {}
            Some(AccessGrant::Probe) => return probe_request(request, next).await,
            None => {
                let browser_navigation = request.method() == axum::http::Method::GET
                    && request
                        .headers()
                        .get(axum::http::header::ACCEPT)
                        .and_then(|value| value.to_str().ok())
                        .is_some_and(|accept| accept.contains("text/html"));
                return online.challenge(browser_navigation);
            }
        }
    } else if !local_authorized(&access, &request) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response();
    }
    next.run(request).await
}

async fn probe_request(request: Request, next: Next) -> Response {
    if request.method() == Method::DELETE {
        return next.run(request).await;
    }
    if request.method() != Method::POST {
        return StatusCode::FORBIDDEN.into_response();
    }
    let (parts, body) = request.into_parts();
    let Ok(bytes) = to_bytes(body, 8192).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let allowed = serde_json::from_slice::<serde_json::Value>(&bytes).is_ok_and(|message| {
        matches!(
            message.get("method").and_then(serde_json::Value::as_str),
            Some("initialize" | "notifications/initialized" | "tools/list")
        )
    });
    if !allowed {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}

async fn online_probe(State(access): State<Access>, request: Request) -> Response {
    if is_public(request.headers()) || !local_authorized(&access, &request) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match access.online {
        Some(online) => online.probe_token(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
