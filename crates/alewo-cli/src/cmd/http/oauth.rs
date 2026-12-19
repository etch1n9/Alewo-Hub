//! Password authorization for MCP clients connecting through the public tunnel.
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use axum::{
    extract::{DefaultBodyLimit, Form, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;
use url::Url;

use super::persistence;

pub(super) const TUNNEL_HOST: &str = "alewo-hub-tunnel.localhost";
const RESOURCE_METADATA: &str = "/.well-known/oauth-protected-resource/mcp";
const GROK_CALLBACK: &str = "https://grok.com/connectors-oauth-exchange-code/";
const ACCESS_TTL: u64 = 3600;
const REFRESH_TTL: u64 = 7 * 24 * 3600;
const CAPACITY: usize = 256;
const USED_REFRESH_LIMIT: usize = 16384;
const STATE_LIMIT: u64 = 8 * 1024 * 1024;
const AUTHORIZED_CLIENT_TTL: u64 = 30 * 24 * 3600;
const SCOPE: &str = "mcp";
/// Address of the remote client, set by the tunnel edge and not by the client.
const SOURCE_HEADER: &str = "cf-connecting-ip";
const WINDOW: Duration = Duration::from_secs(60);
/// Attempts per minute for one source, and for all sources together.
const REQUESTS: (usize, usize) = (30, 600);
const PASSWORD_FAILURES: (usize, usize) = (5, 30);

type OAuthResult = Result<Response, OAuthError>;
struct OAuthError(StatusCode, &'static str);

impl IntoResponse for OAuthError {
    fn into_response(self) -> Response {
        no_store((self.0, Json(json!({"error": self.1}))).into_response())
    }
}

const INVALID_REQUEST: OAuthError = OAuthError(StatusCode::BAD_REQUEST, "invalid_request");
const INVALID_GRANT: OAuthError = OAuthError(StatusCode::BAD_REQUEST, "invalid_grant");
const BUSY: OAuthError = OAuthError(StatusCode::TOO_MANY_REQUESTS, "temporarily_unavailable");
const UNAVAILABLE: OAuthError =
    OAuthError(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable");

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn random() -> Result<String, OAuthError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| UNAVAILABLE)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn sha256(value: &str) -> [u8; 32] {
    Sha256::digest(value.as_bytes()).into()
}

#[derive(Clone, Deserialize, Serialize)]
struct Timed<T> {
    expires: SystemTime,
    value: T,
}
type Entries<K, V> = HashMap<K, Timed<V>>;

fn purge<K, V>(entries: &mut Entries<K, V>, now: SystemTime) {
    entries.retain(|_, item| item.expires > now);
}

fn remember<K: std::hash::Hash + Eq, V>(
    entries: &mut Entries<K, V>,
    key: K,
    value: V,
    seconds: u64,
) -> Result<(), OAuthError> {
    if entries.len() >= CAPACITY {
        return Err(BUSY);
    }
    entries.insert(
        key,
        Timed {
            expires: SystemTime::now() + Duration::from_secs(seconds),
            value,
        },
    );
    Ok(())
}

/// Make room in a table that anyone can fill before signing in. Entries in use
/// are kept; the oldest abandoned one goes first.
fn evict_abandoned<V>(entries: &mut Entries<String, V>, in_use: impl Fn(&str) -> bool) {
    while entries.len() >= CAPACITY {
        let oldest = entries
            .iter()
            .filter(|(key, _)| !in_use(key))
            .min_by_key(|(_, entry)| entry.expires)
            .map(|(key, _)| key.clone());
        let Some(key) = oldest else { return };
        entries.remove(&key);
    }
}

/// Recent attempts by source. Limiting each source keeps one client from
/// blocking sign-in for everybody else.
#[derive(Clone, Default)]
struct Attempts(Vec<(Instant, String)>);

impl Attempts {
    fn full(&mut self, source: &str, (per_source, total): (usize, usize)) -> bool {
        self.0.retain(|(time, _)| time.elapsed() < WINDOW);
        self.0.len() >= total
            || self.0.iter().filter(|(_, from)| from == source).count() >= per_source
    }

    fn record(&mut self, source: &str) {
        self.0.push((Instant::now(), source.to_owned()));
    }
}

fn source(headers: &HeaderMap) -> String {
    headers
        .get(SOURCE_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.chars().take(64).collect())
        .unwrap_or_default()
}

#[derive(Clone)]
pub(super) struct OAuth {
    home: PathBuf,
    sessions: Arc<Mutex<Store>>,
    password_checks: Arc<Semaphore>,
}

#[derive(Clone, Default)]
struct Store {
    issuer: String,
    clients: Entries<String, Vec<String>>,
    requests: Entries<String, Authorization>,
    codes: Entries<[u8; 32], Authorization>,
    access: Entries<[u8; 32], AccessGrant>,
    refresh: Entries<[u8; 32], RefreshGrant>,
    used_refresh: Entries<[u8; 32], RefreshGrant>,
    attempts: Attempts,
    password_failures: Attempts,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub(super) enum AccessGrant {
    Client { family: [u8; 32] },
    Probe,
}

#[derive(Clone, Deserialize, Serialize)]
struct RefreshGrant {
    client_id: String,
    family: [u8; 32],
}

impl Store {
    /// Count one unauthenticated request against its source.
    fn admit(&mut self, source: &str) -> Result<(), OAuthError> {
        if self.attempts.full(source, REQUESTS) {
            return Err(BUSY);
        }
        self.attempts.record(source);
        Ok(())
    }

    fn revoke_family(&mut self, family: [u8; 32]) -> bool {
        let count = self.refresh.len() + self.access.len();
        self.refresh.retain(|_, entry| entry.value.family != family);
        self.access.retain(|_, entry| !matches!(entry.value, AccessGrant::Client { family: active } if active == family));
        self.refresh.len() + self.access.len() != count
    }
}

// JSON keys cannot represent hashes directly, so the bounded credential maps use entry pairs on disk.
#[derive(Deserialize, Serialize)]
struct SavedAuthorization {
    version: u8,
    issuer: String,
    clients: Entries<String, Vec<String>>,
    access: Vec<([u8; 32], Timed<AccessGrant>)>,
    refresh: Vec<([u8; 32], Timed<RefreshGrant>)>,
    used_refresh: Vec<([u8; 32], Timed<RefreshGrant>)>,
}

impl SavedAuthorization {
    fn from_store(store: &Store) -> Self {
        let clients = store
            .refresh
            .values()
            .filter_map(|grant| {
                let id = &grant.value.client_id;
                store
                    .clients
                    .get(id)
                    .map(|client| (id.clone(), client.clone()))
            })
            .collect();
        Self {
            version: 1,
            issuer: store.issuer.clone(),
            clients,
            access: store
                .access
                .iter()
                .filter(|(_, entry)| matches!(entry.value, AccessGrant::Client { .. }))
                .map(|(key, entry)| (*key, entry.clone()))
                .collect(),
            refresh: store
                .refresh
                .iter()
                .map(|(key, entry)| (*key, entry.clone()))
                .collect(),
            used_refresh: store
                .used_refresh
                .iter()
                .map(|(key, entry)| (*key, entry.clone()))
                .collect(),
        }
    }

    fn restore(self, issuer: &str) -> Result<Store, OAuthError> {
        if self.version != 1
            || self.clients.len() > CAPACITY
            || self.access.len() > CAPACITY
            || self.refresh.len() > CAPACITY
            || self.used_refresh.len() > USED_REFRESH_LIMIT
        {
            return Err(UNAVAILABLE);
        }
        if self.issuer != issuer {
            return Ok(Store {
                issuer: issuer.to_owned(),
                ..Store::default()
            });
        }
        Ok(Store {
            issuer: self.issuer,
            clients: self.clients,
            access: self.access.into_iter().collect(),
            refresh: self.refresh.into_iter().collect(),
            used_refresh: self.used_refresh.into_iter().collect(),
            ..Store::default()
        })
    }
}

impl OAuth {
    pub(super) fn new(home: PathBuf) -> Self {
        Self {
            home,
            sessions: Default::default(),
            password_checks: Arc::new(Semaphore::new(1)),
        }
    }

    fn issuer(&self) -> Result<String, OAuthError> {
        let origin =
            std::fs::read_to_string(self.home.join("oauth-origin")).map_err(|_| UNAVAILABLE)?;
        let origin = origin.trim();
        let url = Url::parse(origin).map_err(|_| UNAVAILABLE)?;
        if url.scheme() != "https" || origin != url.origin().ascii_serialization() {
            return Err(UNAVAILABLE);
        }
        Ok(origin.to_owned())
    }

    fn restore(&self, store: &mut Store, issuer: &str) -> Result<(), OAuthError> {
        if store.issuer == issuer {
            return Ok(());
        }
        *store = match persistence::read_json::<SavedAuthorization>(
            &self.home.join("oauth-sessions.json"),
            STATE_LIMIT,
        )
        .map_err(|error| {
            tracing::error!(%error, "could not read saved OAuth grants");
            UNAVAILABLE
        })? {
            Some(saved) => saved.restore(issuer)?,
            None => Store {
                issuer: issuer.to_owned(),
                ..Store::default()
            },
        };
        Ok(())
    }

    fn with_store<T>(
        &self,
        issuer: &str,
        access: impl FnOnce(&mut Store) -> Result<T, OAuthError>,
    ) -> Result<T, OAuthError> {
        let mut store = self.sessions.lock().map_err(|_| UNAVAILABLE)?;
        self.restore(&mut store, issuer)?;
        let now = SystemTime::now();
        purge(&mut store.clients, now);
        purge(&mut store.requests, now);
        purge(&mut store.codes, now);
        purge(&mut store.access, now);
        purge(&mut store.refresh, now);
        purge(&mut store.used_refresh, now);
        access(&mut store)
    }

    fn commit_credentials(
        &self,
        issuer: &str,
        exchange: impl FnOnce(&mut Store) -> Result<Option<Response>, OAuthError>,
    ) -> OAuthResult {
        self.with_store(issuer, |store| {
            let mut next = store.clone();
            let result = exchange(&mut next)?;
            persistence::write_json(
                &self.home.join("oauth-sessions.json"),
                &SavedAuthorization::from_store(&next),
                STATE_LIMIT,
            )
            .map_err(|error| {
                tracing::error!(%error, "could not save OAuth grants");
                UNAVAILABLE
            })?;
            *store = next;
            result.ok_or(INVALID_GRANT)
        })
    }

    pub(super) fn challenge(&self, browser_navigation: bool) -> Response {
        let challenge = self.issuer().map_or_else(
            |_| "Bearer".to_owned(),
            |issuer| {
                format!(
                    "Bearer resource_metadata=\"{issuer}{RESOURCE_METADATA}\", scope=\"{SCOPE}\""
                )
            },
        );
        let body = if browser_navigation {
            "Alewo-Hub memerlukan otorisasi. Buka konektor di aplikasi klien untuk memulai login."
        } else {
            ""
        };
        no_store(
            (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, challenge)],
                body,
            )
                .into_response(),
        )
    }

    pub(super) fn access(&self, token: &str) -> Option<AccessGrant> {
        if token.len() != 43 {
            return None;
        }
        let issuer = self.issuer().ok()?;
        let mut store = self.sessions.lock().ok()?;
        self.restore(&mut store, &issuer).ok()?;
        store
            .access
            .get(&sha256(token))
            .filter(|entry| entry.expires > SystemTime::now())
            .map(|entry| entry.value)
    }

    pub(super) fn router(self) -> Router {
        Router::new()
            .route(RESOURCE_METADATA, get(resource_metadata))
            .route(
                "/.well-known/oauth-protected-resource",
                get(resource_metadata),
            )
            .route(
                "/.well-known/oauth-authorization-server",
                get(server_metadata),
            )
            .route("/register", post(register))
            .route("/authorize", get(authorize).post(password))
            .route("/token", post(token))
            .layer(DefaultBodyLimit::max(8192))
            .layer(middleware::from_fn(public_host_only))
            .with_state(self)
    }

    fn issue_probe(&self) -> OAuthResult {
        let issuer = self.issuer()?;
        let access_token = random()?;
        self.with_store(&issuer, |store| {
            remember(
                &mut store.access,
                sha256(&access_token),
                AccessGrant::Probe,
                30,
            )
        })?;
        Ok(no_store(
            Json(json!({"access_token": access_token})).into_response(),
        ))
    }

    pub(super) fn probe_token(&self) -> Response {
        self.issue_probe().into_response()
    }
}

pub(super) fn is_public(headers: &HeaderMap) -> bool {
    headers
        .get(header::HOST)
        .is_some_and(|host| host.as_bytes().eq_ignore_ascii_case(TUNNEL_HOST.as_bytes()))
}

async fn public_host_only(request: Request, next: Next) -> Response {
    if !is_public(request.headers()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    next.run(request).await
}

async fn resource_metadata(State(auth): State<OAuth>) -> OAuthResult {
    let issuer = auth.issuer()?;
    Ok(no_store(
        Json(json!({
            "resource": format!("{issuer}/mcp"),
            "authorization_servers": [issuer],
            "scopes_supported": [SCOPE],
            "bearer_methods_supported": ["header"]
        }))
        .into_response(),
    ))
}

async fn server_metadata(State(auth): State<OAuth>) -> OAuthResult {
    let issuer = auth.issuer()?;
    Ok(no_store(
        Json(json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}/authorize"),
            "token_endpoint": format!("{issuer}/token"),
            "registration_endpoint": format!("{issuer}/register"),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"],
            "scopes_supported": [SCOPE]
        }))
        .into_response(),
    ))
}

#[derive(Deserialize)]
struct Registration {
    redirect_uris: Vec<String>,
    token_endpoint_auth_method: Option<String>,
}

fn native_callback(value: &str) -> bool {
    if value.len() > 2048 {
        return false;
    }
    let Ok(uri) = Url::parse(value) else {
        return false;
    };
    uri.scheme() == "http"
        && matches!(uri.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"))
        && uri.port().is_some()
        && uri.username().is_empty()
        && uri.password().is_none()
        && uri.fragment().is_none()
}

fn allowed_callback(uri: &str) -> bool {
    uri == GROK_CALLBACK || native_callback(uri)
}

async fn register(
    State(auth): State<OAuth>,
    headers: HeaderMap,
    Json(registration): Json<Registration>,
) -> OAuthResult {
    let issuer = auth.issuer()?;
    if registration.redirect_uris.is_empty()
        || registration.redirect_uris.len() > 4
        || !registration
            .redirect_uris
            .iter()
            .all(|uri| allowed_callback(uri))
        || registration
            .token_endpoint_auth_method
            .as_deref()
            .is_some_and(|method| method != "none")
    {
        return Err(OAuthError(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
        ));
    }
    let client_id = random()?;
    auth.with_store(&issuer, |store| {
        store.admit(&source(&headers))?;
        let Store {
            clients,
            requests,
            codes,
            refresh,
            ..
        } = store;
        evict_abandoned(clients, |id| {
            refresh.values().any(|entry| entry.value.client_id == id)
                || codes.values().any(|entry| entry.value.client_id == id)
                || requests.values().any(|entry| entry.value.client_id == id)
        });
        remember(
            &mut store.clients,
            client_id.clone(),
            registration.redirect_uris.clone(),
            600,
        )
    })?;
    Ok(no_store(
        (
            StatusCode::CREATED,
            Json(json!({
                "client_id": client_id,
                "redirect_uris": registration.redirect_uris,
                "token_endpoint_auth_method": "none",
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "scope": SCOPE
            })),
        )
            .into_response(),
    ))
}

#[derive(Clone, Deserialize)]
struct Authorization {
    response_type: String,
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    code_challenge_method: String,
    state: Option<String>,
    scope: Option<String>,
    resource: Option<String>,
}

fn audience(resource: Option<&str>, issuer: &str) -> bool {
    resource.is_none_or(|resource| resource == format!("{issuer}/mcp"))
}

/// Name the application that receives access, so a link sent by somebody else stands out.
fn requester(redirect_uri: &str) -> &'static str {
    if redirect_uri == GROK_CALLBACK {
        "Grok (grok.com)"
    } else {
        "aplikasi di komputer yang membuka halaman ini"
    }
}

fn password_page(transaction: &str, redirect_uri: &str, retry: bool) -> Response {
    let requester = requester(redirect_uri);
    let message = if retry {
        "<p>Password salah. Coba lagi.</p>"
    } else {
        ""
    };
    let mut response = no_store(Html(format!(r#"<!doctype html>
<html lang="id"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>Alewo-Hub</title></head><body><main><h1>Otorisasi Alewo-Hub</h1>
<p>Yang meminta akses: <strong>{requester}</strong></p>
<p>Klien ini akan bisa menjalankan semua plugin di perangkat server. Lanjutkan hanya jika Anda sendiri yang baru saja memulai koneksi ini.</p>{message}
<form action="/authorize" method="post">
<input type="hidden" name="transaction" value="{transaction}">
<label>Password <input type="password" name="password" autocomplete="current-password" required></label>
<button type="submit">Izinkan akses</button></form></main></body></html>"#)).into_response());
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
        ),
    );
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    if retry {
        *response.status_mut() = StatusCode::UNAUTHORIZED;
    }
    response
}

async fn authorize(
    State(auth): State<OAuth>,
    headers: HeaderMap,
    Query(params): Query<Authorization>,
) -> OAuthResult {
    let issuer = auth.issuer()?;
    if params.response_type != "code"
        || params.code_challenge_method != "S256"
        || !URL_SAFE_NO_PAD
            .decode(&params.code_challenge)
            .is_ok_and(|bytes| bytes.len() == 32)
        || params
            .state
            .as_ref()
            .is_some_and(|value| value.len() > 1024)
        || params.scope.as_deref().is_some_and(|scope| scope != SCOPE)
        || !audience(params.resource.as_deref(), &issuer)
    {
        return Err(INVALID_REQUEST);
    }
    let transaction = random()?;
    let redirect_uri = params.redirect_uri.clone();
    auth.with_store(&issuer, |store| {
        store.admit(&source(&headers))?;
        if !store
            .clients
            .get(&params.client_id)
            .is_some_and(|client| client.value.contains(&params.redirect_uri))
        {
            return Err(INVALID_REQUEST);
        }
        evict_abandoned(&mut store.requests, |_| false);
        remember(&mut store.requests, transaction.clone(), params, 300)
    })?;
    Ok(password_page(&transaction, &redirect_uri, false))
}

// Let the browser reach its loopback callback, including when a relay follows HTTP redirects.
fn callback_page(redirect: &Url) -> Response {
    let url = redirect
        .as_str()
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let mut response = no_store(Html(format!(r#"<!doctype html>
<html lang="id"><head><meta charset="utf-8"><meta name="referrer" content="no-referrer">
<meta http-equiv="refresh" content="0;url={url}"><title>Alewo-Hub</title></head>
<body><h1>Akses diizinkan</h1><a href="{url}" rel="noreferrer">Kembali ke klien MCP</a></body></html>"#)).into_response());
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'; base-uri 'none'"),
    );
    response
}

#[derive(Deserialize)]
struct PasswordForm {
    transaction: String,
    password: String,
}

#[derive(Deserialize)]
struct PasswordHash {
    salt: String,
    hash: String,
}

fn verify_password(path: PathBuf, password: String) -> Result<bool, OAuthError> {
    let file = std::fs::File::open(path).map_err(|_| UNAVAILABLE)?;
    let record: PasswordHash = serde_json::from_reader(file).map_err(|_| UNAVAILABLE)?;
    let salt = URL_SAFE_NO_PAD
        .decode(record.salt)
        .map_err(|_| UNAVAILABLE)?;
    let expected = URL_SAFE_NO_PAD
        .decode(record.hash)
        .map_err(|_| UNAVAILABLE)?;
    if salt.len() != 16 || expected.len() != 32 {
        return Err(UNAVAILABLE);
    }
    let params = scrypt::Params::new(15, 8, 3, 32).map_err(|_| UNAVAILABLE)?;
    let mut actual = [0u8; 32];
    scrypt::scrypt(password.as_bytes(), &salt, &params, &mut actual).map_err(|_| UNAVAILABLE)?;
    Ok(bool::from(actual.ct_eq(&expected)))
}

async fn password(
    State(auth): State<OAuth>,
    headers: HeaderMap,
    Form(form): Form<PasswordForm>,
) -> OAuthResult {
    let issuer = auth.issuer()?;
    if form.password.len() > 256 || form.transaction.len() != 43 {
        return Err(INVALID_REQUEST);
    }
    let source = source(&headers);
    // Checks are expensive by design, so they run one at a time and briefly queue.
    let guard = tokio::time::timeout(
        Duration::from_secs(10),
        auth.password_checks.clone().acquire_owned(),
    )
    .await
    .map_err(|_| BUSY)?
    .map_err(|_| BUSY)?;
    auth.with_store(&issuer, |store| {
        if store.password_failures.full(&source, PASSWORD_FAILURES) {
            return Err(BUSY);
        }
        if !store.requests.contains_key(&form.transaction) {
            return Err(INVALID_REQUEST);
        }
        Ok(())
    })?;
    let path = auth.home.join("oauth-password.json");
    let accepted = tokio::task::spawn_blocking(move || verify_password(path, form.password))
        .await
        .map_err(|_| UNAVAILABLE)??;
    if auth.issuer()? != issuer {
        return Err(UNAVAILABLE);
    }
    let result = auth.with_store(&issuer, |store| {
        if !accepted {
            store.password_failures.record(&source);
            let request = store
                .requests
                .get(&form.transaction)
                .ok_or(INVALID_REQUEST)?;
            return Ok(password_page(
                &form.transaction,
                &request.value.redirect_uri,
                true,
            ));
        }
        let request = store
            .requests
            .remove(&form.transaction)
            .ok_or(INVALID_REQUEST)?
            .value;
        let mut redirect = Url::parse(&request.redirect_uri).map_err(|_| INVALID_REQUEST)?;
        let code = random()?;
        {
            let mut query = redirect.query_pairs_mut();
            query.append_pair("code", &code);
            if let Some(state) = &request.state {
                query.append_pair("state", state);
            }
        }
        let client = store
            .clients
            .get_mut(&request.client_id)
            .ok_or(INVALID_REQUEST)?;
        client.expires = SystemTime::now() + Duration::from_secs(AUTHORIZED_CLIENT_TTL);
        remember(&mut store.codes, sha256(&code), request, 120)?;
        Ok(callback_page(&redirect))
    });
    drop(guard);
    result
}

#[derive(Deserialize)]
struct TokenRequest {
    grant_type: String,
    client_id: String,
    code: Option<String>,
    code_verifier: Option<String>,
    redirect_uri: Option<String>,
    refresh_token: Option<String>,
    resource: Option<String>,
}

async fn token(State(auth): State<OAuth>, Form(form): Form<TokenRequest>) -> OAuthResult {
    let issuer = auth.issuer()?;
    if !audience(form.resource.as_deref(), &issuer) {
        return Err(OAuthError(StatusCode::BAD_REQUEST, "invalid_target"));
    }
    // Reject unknown clients before copying the credential store.
    auth.with_store(&issuer, |store| {
        if store.clients.contains_key(&form.client_id) {
            Ok(())
        } else {
            Err(OAuthError(StatusCode::BAD_REQUEST, "invalid_client"))
        }
    })?;
    tokio::task::spawn_blocking(move || {
        auth.commit_credentials(&issuer, |store| {
            if !store.clients.contains_key(&form.client_id) {
                return Err(OAuthError(StatusCode::BAD_REQUEST, "invalid_client"));
            }
            let access_token = random()?;
            let refresh_token = random()?;
            let family = match form.grant_type.as_str() {
                "authorization_code" => {
                    if store.access.len() >= CAPACITY || store.refresh.len() >= CAPACITY {
                        return Err(BUSY);
                    }
                    let code = sha256(form.code.as_deref().ok_or(INVALID_REQUEST)?);
                    let verifier = form.code_verifier.as_deref().ok_or(INVALID_REQUEST)?;
                    if !(43..=128).contains(&verifier.len())
                        || !verifier
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte))
                    {
                        return Err(INVALID_GRANT);
                    }
                    let request = &store.codes.get(&code).ok_or(INVALID_GRANT)?.value;
                    let challenge = URL_SAFE_NO_PAD.encode(sha256(verifier));
                    if request.client_id != form.client_id
                        || form.redirect_uri.as_deref() != Some(request.redirect_uri.as_str())
                        || !bool::from(
                            request
                                .code_challenge
                                .as_bytes()
                                .ct_eq(challenge.as_bytes()),
                        )
                    {
                        return Err(INVALID_GRANT);
                    }
                    store.codes.remove(&code);
                    sha256(&refresh_token)
                }
                "refresh_token" => {
                    let previous = sha256(form.refresh_token.as_deref().ok_or(INVALID_REQUEST)?);
                    if let Some(replayed) = store.used_refresh.get(&previous) {
                        if replayed.value.client_id == form.client_id
                            && store.revoke_family(replayed.value.family)
                        {
                            return Ok(None);
                        }
                        return Err(INVALID_GRANT);
                    }
                    if store.used_refresh.len() >= USED_REFRESH_LIMIT {
                        return Err(BUSY);
                    }
                    let grant = store.refresh.get(&previous).ok_or(INVALID_GRANT)?;
                    if grant.value.client_id != form.client_id {
                        return Err(INVALID_GRANT);
                    }
                    let family = grant.value.family;
                    let consumed = store.refresh.remove(&previous).ok_or(INVALID_GRANT)?;
                    store.used_refresh.insert(previous, consumed);
                    // Other in-flight requests can still use the previous access token until it expires.
                    family
                }
                _ => {
                    return Err(OAuthError(
                        StatusCode::BAD_REQUEST,
                        "unsupported_grant_type",
                    ))
                }
            };
            store
                .clients
                .get_mut(&form.client_id)
                .ok_or(INVALID_GRANT)?
                .expires = SystemTime::now() + Duration::from_secs(AUTHORIZED_CLIENT_TTL);
            remember(
                &mut store.access,
                sha256(&access_token),
                AccessGrant::Client { family },
                ACCESS_TTL,
            )?;
            remember(
                &mut store.refresh,
                sha256(&refresh_token),
                RefreshGrant {
                    client_id: form.client_id,
                    family,
                },
                REFRESH_TTL,
            )?;
            Ok(Some(no_store(
                Json(json!({
                    "access_token": access_token,
                    "token_type": "Bearer",
                    "expires_in": ACCESS_TTL,
                    "refresh_token": refresh_token,
                    "scope": SCOPE
                }))
                .into_response(),
            )))
        })
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_native_and_grok_oauth_callbacks() {
        assert!(allowed_callback("http://localhost:32768/callback"));
        assert!(allowed_callback(
            "https://grok.com/connectors-oauth-exchange-code/"
        ));
        assert!(!allowed_callback("https://example.com/callback"));
        assert!(!allowed_callback("https://grok.com/"));
    }

    const ORIGIN: &str = "https://test.example";

    struct Home(PathBuf);

    impl Home {
        fn new(name: &str) -> (Self, OAuth) {
            let path =
                std::env::temp_dir().join(format!("alewo-{name}-{}", random().ok().unwrap()));
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("oauth-origin"), ORIGIN).unwrap();
            let auth = OAuth::new(path.clone());
            (Self(path), auth)
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn from(address: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(SOURCE_HEADER, address.parse().unwrap());
        headers
    }

    async fn try_register(auth: &OAuth, address: &str) -> bool {
        let registration = Registration {
            redirect_uris: vec!["http://127.0.0.1:4000/callback".into()],
            token_endpoint_auth_method: None,
        };
        register(State(auth.clone()), from(address), Json(registration))
            .await
            .is_ok()
    }

    #[tokio::test]
    async fn a_registration_flood_does_not_block_another_source() {
        let (_home, auth) = Home::new("flood");
        for _ in 0..REQUESTS.0 {
            assert!(try_register(&auth, "192.0.2.1").await);
        }
        assert!(!try_register(&auth, "192.0.2.1").await);
        assert!(try_register(&auth, "192.0.2.2").await);
        // Many sources fill the table; new sign-ins still get a place.
        for source in 0..(CAPACITY / REQUESTS.0 + 2) {
            for _ in 0..REQUESTS.0 {
                assert!(try_register(&auth, &format!("198.51.100.{source}")).await);
            }
        }
        auth.with_store(ORIGIN, |store| {
            assert_eq!(store.clients.len(), CAPACITY);
            Ok(())
        })
        .ok()
        .unwrap();
    }

    #[test]
    fn eviction_keeps_clients_in_use_and_drops_the_oldest() {
        let mut entries: Entries<String, ()> = HashMap::new();
        for number in 0..CAPACITY {
            let _ = remember(&mut entries, number.to_string(), (), 60 + number as u64);
        }
        evict_abandoned(&mut entries, |id| id == "0");
        assert!(entries.contains_key("0") && !entries.contains_key("1"));
        evict_abandoned(&mut entries, |_| true);
        assert_eq!(entries.len(), CAPACITY - 1);
    }

    #[test]
    fn wrong_passwords_lock_out_only_their_own_source() {
        let mut failures = Attempts::default();
        for _ in 0..PASSWORD_FAILURES.0 {
            assert!(!failures.full("a", PASSWORD_FAILURES));
            failures.record("a");
        }
        assert!(failures.full("a", PASSWORD_FAILURES));
        assert!(!failures.full("b", PASSWORD_FAILURES));
        for number in failures.0.len()..PASSWORD_FAILURES.1 {
            failures.record(&number.to_string());
        }
        assert!(failures.full("b", PASSWORD_FAILURES));
    }

    #[tokio::test]
    async fn sign_in_page_names_the_requesting_application() {
        for (uri, name) in [
            (GROK_CALLBACK, "Grok (grok.com)"),
            ("http://localhost:4000/callback", "aplikasi di komputer"),
        ] {
            let body = password_page("transaction", uri, false).into_body();
            let bytes = axum::body::to_bytes(body, 65536).await.unwrap();
            assert!(String::from_utf8_lossy(&bytes).contains(name));
        }
    }
}
