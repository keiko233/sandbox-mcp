use axum::{
    Form, Json,
    extract::{ConnectInfo, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{Html, IntoResponse, Redirect, Response},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use form_urlencoded::Serializer as FormSerializer;
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::Write,
    net::{IpAddr, SocketAddr},
    path::Path,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;
use tokio::sync::RwLock;

use crate::{config::Config, ip_allowlist::IpAllowlist};

#[derive(Clone)]
pub struct OAuthState {
    pub config: Config,
    pub allowlist: Arc<IpAllowlist>,
    pub inner: Arc<RwLock<OAuthStore>>,
}

/// Upper bound on remembered dynamic client registrations (the endpoint is unauthenticated).
const MAX_CLIENTS: usize = 1000;

#[derive(Default)]
pub struct OAuthStore {
    auth_codes: HashMap<String, AuthCodeRecord>,
    persisted: PersistedState,
}

/// The part of the store that survives restarts. Token maps are keyed by
/// [`OAuthState::token_key`], so the file never holds a usable token.
#[derive(Default, Serialize, Deserialize)]
struct PersistedState {
    clients: HashMap<String, RegisteredClient>,
    access_tokens: HashMap<String, TokenRecord>,
    refresh_tokens: HashMap<String, TokenRecord>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RegisteredClient {
    pub client_id: String,
    pub client_id_issued_at: u64,
    pub client_name: Option<String>,
    pub redirect_uris: Vec<String>,
    pub grant_types: Vec<String>,
    pub response_types: Vec<String>,
    pub token_endpoint_auth_method: String,
}

#[derive(Clone, Debug)]
struct AuthCodeRecord {
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    code_challenge_method: String,
    scope: String,
    resource: Option<String>,
    expires_at: Instant,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct TokenRecord {
    client_id: String,
    scope: String,
    resource: Option<String>,
    /// Unix timestamp in seconds.
    expires_at: u64,
}

impl OAuthState {
    pub fn new(config: Config) -> Self {
        let allowlist = IpAllowlist::parse(&config.auth_allowlist_cidrs).unwrap_or_default();
        let persisted = config
            .oauth_state_file
            .as_deref()
            .map(load_state)
            .unwrap_or_default();
        Self {
            config,
            allowlist: Arc::new(allowlist),
            inner: Arc::new(RwLock::new(OAuthStore {
                auth_codes: HashMap::new(),
                persisted,
            })),
        }
    }

    /// Storage key for a token. Mixing in the admin password means that changing
    /// `MCP_OAUTH_PASSWORD` revokes every previously issued token.
    fn token_key(&self, token: &str) -> String {
        let password = self.config.oauth_password.as_deref().unwrap_or("");
        let mut hasher = Sha256::new();
        hasher.update((password.len() as u64).to_be_bytes());
        hasher.update(password.as_bytes());
        hasher.update(token.as_bytes());
        URL_SAFE_NO_PAD.encode(hasher.finalize())
    }

    /// Drop expired tokens and write the state file. Call with the write lock held.
    fn persist(&self, state: &mut PersistedState) {
        let now = unix_now();
        state.access_tokens.retain(|_, r| r.expires_at > now);
        state.refresh_tokens.retain(|_, r| r.expires_at > now);

        if let Some(path) = &self.config.oauth_state_file
            && let Err(e) = save_state(path, state)
        {
            tracing::warn!(path = %path.display(), error = %e, "failed to save OAuth state");
        }
    }

    pub fn public_base(&self) -> &str {
        self.config.public_url.trim_end_matches('/')
    }

    pub fn resource_url(&self) -> String {
        format!("{}/mcp", self.public_base())
    }

    pub fn resource_metadata_url(&self) -> String {
        format!(
            "{}/.well-known/oauth-protected-resource",
            self.public_base()
        )
    }

    async fn validate_redirect_uri(&self, client_id: &str, redirect_uri: &str) -> bool {
        let store = self.inner.read().await;
        if let Some(client) = store.persisted.clients.get(client_id) {
            client.redirect_uris.iter().any(|u| u == redirect_uri)
        } else {
            // Allow unregistered public clients for MCP client compatibility (PKCE S256 still required).
            true
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn load_state(path: &Path) -> PersistedState {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(path = %path.display(), error = %e, "failed to read OAuth state");
            }
            return PersistedState::default();
        }
    };
    serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        tracing::warn!(path = %path.display(), error = %e, "ignoring unreadable OAuth state");
        PersistedState::default()
    })
}

fn save_state(path: &Path, state: &PersistedState) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&tmp)?;
    file.write_all(&serde_json::to_vec(state)?)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)
}

fn random_token(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

fn ct_eq(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

fn verify_pkce_s256(verifier: &str, challenge: &str) -> bool {
    let digest = Sha256::digest(verifier.as_bytes());
    let computed = URL_SAFE_NO_PAD.encode(digest);
    ct_eq(&computed, challenge)
}

/// RFC 9728: OAuth 2.0 Protected Resource Metadata
pub async fn protected_resource_metadata(State(state): State<OAuthState>) -> impl IntoResponse {
    Json(serde_json::json!({
        "resource": state.resource_url(),
        "authorization_servers": [state.public_base()],
        "scopes_supported": ["sandbox:read", "sandbox:write", "sandbox:exec"],
        "bearer_methods_supported": ["header"],
        "resource_documentation": state.public_base(),
    }))
}

/// RFC 8414: OAuth 2.0 Authorization Server Metadata
pub async fn authorization_server_metadata(State(state): State<OAuthState>) -> impl IntoResponse {
    let base = state.public_base();
    Json(serde_json::json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "registration_endpoint": format!("{base}/oauth/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none", "client_secret_post", "client_secret_basic"],
        "scopes_supported": ["sandbox:read", "sandbox:write", "sandbox:exec"],
    }))
}

#[derive(Debug, Deserialize)]
pub struct RegisterRequest {
    pub client_name: Option<String>,
    pub redirect_uris: Vec<String>,
    pub grant_types: Option<Vec<String>>,
    pub response_types: Option<Vec<String>>,
    pub token_endpoint_auth_method: Option<String>,
}

/// RFC 7591 Dynamic Client Registration (kept for compatibility with MCP clients)
pub async fn register_client(
    State(state): State<OAuthState>,
    Json(req): Json<RegisterRequest>,
) -> impl IntoResponse {
    tracing::info!(
        client_name = ?req.client_name,
        redirect_uris = ?req.redirect_uris,
        requested_auth_method = ?req.token_endpoint_auth_method,
        "oauth client registration"
    );
    let client_id = format!("mcp_{}", random_token(16));
    let client = RegisteredClient {
        client_id: client_id.clone(),
        client_id_issued_at: unix_now(),
        client_name: req.client_name,
        redirect_uris: req.redirect_uris,
        grant_types: req
            .grant_types
            .unwrap_or_else(|| vec!["authorization_code".into(), "refresh_token".into()]),
        response_types: req.response_types.unwrap_or_else(|| vec!["code".into()]),
        // Every client is a public PKCE client and no secret is ever issued, so
        // don't echo back `client_secret_*` (RFC 7591 §3.2.1 permits replacing it).
        token_endpoint_auth_method: "none".into(),
    };

    let mut store = state.inner.write().await;
    let clients = &mut store.persisted.clients;
    if clients.len() >= MAX_CLIENTS
        && let Some(oldest) = clients
            .values()
            .min_by_key(|c| c.client_id_issued_at)
            .map(|c| c.client_id.clone())
    {
        clients.remove(&oldest);
    }
    clients.insert(client_id, client.clone());
    state.persist(&mut store.persisted);
    (StatusCode::CREATED, Json(client))
}

#[derive(Debug, Deserialize)]
pub struct AuthorizeQuery {
    pub client_id: String,
    pub redirect_uri: String,
    pub response_type: String,
    pub code_challenge: String,
    pub code_challenge_method: Option<String>,
    pub state: Option<String>,
    pub scope: Option<String>,
    pub resource: Option<String>,
}

/// GET /oauth/authorize — displays consent screen
pub async fn authorize_get(
    State(state): State<OAuthState>,
    Query(q): Query<AuthorizeQuery>,
) -> Response {
    if q.response_type != "code" {
        return (StatusCode::BAD_REQUEST, "unsupported response_type").into_response();
    }
    let method = q.code_challenge_method.as_deref().unwrap_or("S256");
    if method != "S256" {
        return (StatusCode::BAD_REQUEST, "only PKCE S256 is supported").into_response();
    }
    if !state
        .validate_redirect_uri(&q.client_id, &q.redirect_uri)
        .await
    {
        return (StatusCode::BAD_REQUEST, "invalid redirect_uri for client").into_response();
    }

    let needs_pw = state.config.oauth_password.is_some();
    let pw_field = if needs_pw {
        r#"<label>Admin Password</label><input type="password" name="password" required autofocus placeholder="Enter MCP_OAUTH_PASSWORD" />"#
    } else {
        ""
    };

    let scope = q
        .scope
        .unwrap_or_else(|| "sandbox:read sandbox:write sandbox:exec".into());
    let oauth_state = q.state.unwrap_or_default();
    let resource = q.resource.unwrap_or_default();

    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>Authorize sandbox-mcp</title>
<style>
  body {{ font-family: system-ui, -apple-system, sans-serif; background: #0f172a; color: #e2e8f0; display: flex; align-items: center; justify-content: center; min-height: 100vh; margin: 0; }}
  .card {{ background: #1e293b; border: 1px solid #334155; border-radius: 12px; padding: 28px; width: 100%; max-width: 400px; box-shadow: 0 20px 25px -5px rgba(0,0,0,.4); }}
  h1 {{ font-size: 1.25rem; margin: 0 0 8px; }}
  p {{ color: #94a3b8; font-size: 0.9rem; margin: 0 0 20px; }}
  .meta {{ background: #0f172a; border-radius: 8px; padding: 12px; font-size: 0.85rem; margin-bottom: 18px; word-break: break-all; }}
  label {{ display: block; font-size: 0.85rem; margin-bottom: 6px; color: #cbd5e1; }}
  input[type=password] {{ width: 100%; box-sizing: border-box; padding: 10px 12px; border-radius: 8px; border: 1px solid #475569; background: #0f172a; color: #f8fafc; margin-bottom: 16px; }}
  button {{ width: 100%; padding: 11px; border: none; border-radius: 8px; background: #3b82f6; color: white; font-weight: 600; cursor: pointer; font-size: 0.95rem; }}
  button:hover {{ background: #2563eb; }}
</style>
</head>
<body>
  <div class="card">
    <h1>Authorize Docker Sandbox MCP</h1>
    <p>An AI client is requesting access to your Docker sandbox controller.</p>
    <div class="meta">
      <div><strong>Client:</strong> {client_id}</div>
      <div><strong>Scopes:</strong> {scope}</div>
      <div><strong>Redirect:</strong> {redirect_uri}</div>
    </div>
    <form method="post" action="/oauth/authorize">
      <input type="hidden" name="client_id" value="{client_id}" />
      <input type="hidden" name="redirect_uri" value="{redirect_uri}" />
      <input type="hidden" name="code_challenge" value="{challenge}" />
      <input type="hidden" name="code_challenge_method" value="{method}" />
      <input type="hidden" name="state" value="{oauth_state}" />
      <input type="hidden" name="scope" value="{scope}" />
      <input type="hidden" name="resource" value="{resource}" />
      {pw_field}
      <button type="submit">Approve &amp; Connect</button>
    </form>
  </div>
</body>
</html>"#,
        client_id = html_escape(&q.client_id),
        scope = html_escape(&scope),
        redirect_uri = html_escape(&q.redirect_uri),
        challenge = html_escape(&q.code_challenge),
        method = html_escape(method),
        oauth_state = html_escape(&oauth_state),
        resource = html_escape(&resource),
        pw_field = pw_field,
    );
    Html(html).into_response()
}

#[derive(Debug, Deserialize)]
pub struct AuthorizeForm {
    pub client_id: String,
    pub redirect_uri: String,
    pub code_challenge: String,
    pub code_challenge_method: String,
    pub state: Option<String>,
    pub scope: Option<String>,
    pub resource: Option<String>,
    pub password: Option<String>,
}

/// POST /oauth/authorize — validates password and redirects with authorization code
pub async fn authorize_post(
    State(state): State<OAuthState>,
    Form(form): Form<AuthorizeForm>,
) -> Response {
    if form.code_challenge_method != "S256" {
        return (StatusCode::BAD_REQUEST, "only PKCE S256 is supported").into_response();
    }
    if !state
        .validate_redirect_uri(&form.client_id, &form.redirect_uri)
        .await
    {
        return (StatusCode::BAD_REQUEST, "invalid redirect_uri for client").into_response();
    }

    if let Some(expected) = &state.config.oauth_password {
        let provided = form.password.as_deref().unwrap_or("");
        if !ct_eq(provided, expected) {
            return (StatusCode::UNAUTHORIZED, "Invalid admin password").into_response();
        }
    }

    let code = random_token(24);
    let scope = form
        .scope
        .unwrap_or_else(|| "sandbox:read sandbox:write sandbox:exec".into());

    let record = AuthCodeRecord {
        client_id: form.client_id,
        redirect_uri: form.redirect_uri.clone(),
        code_challenge: form.code_challenge,
        code_challenge_method: form.code_challenge_method,
        scope,
        resource: form.resource.filter(|s| !s.is_empty()),
        expires_at: Instant::now() + Duration::from_secs(300),
    };

    state
        .inner
        .write()
        .await
        .auth_codes
        .insert(code.clone(), record);

    let mut qs = FormSerializer::new(String::new());
    qs.append_pair("code", &code);
    if let Some(st) = form.state.filter(|s| !s.is_empty()) {
        qs.append_pair("state", &st);
    }
    let sep = if form.redirect_uri.contains('?') {
        "&"
    } else {
        "?"
    };
    let target = format!("{}{sep}{}", form.redirect_uri, qs.finish());
    Redirect::to(&target).into_response()
}

#[derive(Debug, Deserialize)]
pub struct TokenRequest {
    pub grant_type: String,
    pub code: Option<String>,
    pub redirect_uri: Option<String>,
    pub client_id: Option<String>,
    pub code_verifier: Option<String>,
    pub refresh_token: Option<String>,
    pub resource: Option<String>,
}

fn token_error(error: &str, description: &str) -> Response {
    tracing::warn!(error, description, "oauth token request rejected");
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({"error": error, "error_description": description})),
    )
        .into_response()
}

/// POST /oauth/token — exchanges authorization code (PKCE S256) or refresh_token for access token
pub async fn token_endpoint(
    State(state): State<OAuthState>,
    Form(req): Form<TokenRequest>,
) -> Response {
    match req.grant_type.as_str() {
        "authorization_code" => {
            let Some(code) = req.code else {
                return token_error("invalid_request", "missing code");
            };
            let Some(verifier) = req.code_verifier else {
                return token_error("invalid_request", "missing code_verifier");
            };

            let record = {
                let mut store = state.inner.write().await;
                store.auth_codes.remove(&code)
            };

            let Some(rec) = record else {
                return token_error("invalid_grant", "invalid or expired code");
            };

            if Instant::now() > rec.expires_at {
                return token_error("invalid_grant", "code expired");
            }

            if let Some(cid) = &req.client_id
                && !cid.is_empty()
                && cid != &rec.client_id
            {
                return token_error("invalid_grant", "client_id mismatch");
            }

            if let Some(redir) = &req.redirect_uri
                && redir != &rec.redirect_uri
            {
                return token_error("invalid_grant", "redirect_uri mismatch");
            }

            if rec.code_challenge_method != "S256"
                || !verify_pkce_s256(&verifier, &rec.code_challenge)
            {
                return token_error("invalid_grant", "PKCE verification failed");
            }

            let access_token = random_token(32);
            let refresh_token = random_token(32);
            let now = unix_now();

            let mut store = state.inner.write().await;
            store.persisted.access_tokens.insert(
                state.token_key(&access_token),
                TokenRecord {
                    client_id: rec.client_id.clone(),
                    scope: rec.scope.clone(),
                    resource: rec.resource.clone().or(req.resource),
                    expires_at: now.saturating_add(state.config.access_token_ttl_secs),
                },
            );
            store.persisted.refresh_tokens.insert(
                state.token_key(&refresh_token),
                TokenRecord {
                    client_id: rec.client_id,
                    scope: rec.scope.clone(),
                    resource: rec.resource,
                    expires_at: now.saturating_add(state.config.refresh_token_ttl_secs),
                },
            );
            state.persist(&mut store.persisted);

            Json(serde_json::json!({
                "access_token": access_token,
                "token_type": "Bearer",
                "expires_in": state.config.access_token_ttl_secs,
                "refresh_token": refresh_token,
                "scope": rec.scope,
            }))
            .into_response()
        }
        "refresh_token" => {
            let Some(rt) = req.refresh_token else {
                return token_error("invalid_request", "missing refresh_token");
            };

            let mut store = state.inner.write().await;
            let Some(rec) = store
                .persisted
                .refresh_tokens
                .get(&state.token_key(&rt))
                .cloned()
            else {
                return token_error("invalid_grant", "invalid refresh_token");
            };
            if unix_now() >= rec.expires_at {
                return token_error("invalid_grant", "refresh_token expired");
            }

            let access_token = random_token(32);
            store.persisted.access_tokens.insert(
                state.token_key(&access_token),
                TokenRecord {
                    client_id: rec.client_id,
                    scope: rec.scope.clone(),
                    resource: rec.resource,
                    expires_at: unix_now().saturating_add(state.config.access_token_ttl_secs),
                },
            );
            state.persist(&mut store.persisted);

            // Repeat the refresh token: some clients replace their stored token set
            // with this response and would otherwise lose it.
            Json(serde_json::json!({
                "access_token": access_token,
                "token_type": "Bearer",
                "expires_in": state.config.access_token_ttl_secs,
                "refresh_token": rt,
                "scope": rec.scope,
            }))
            .into_response()
        }
        other => token_error("unsupported_grant_type", other),
    }
}

/// Auth middleware protecting `/mcp` with optional IP/CIDR allowlist no-auth mode,
/// OAuth 2.1 tokens, and optional static Bearer token.
pub async fn auth_middleware(
    State(state): State<OAuthState>,
    headers: HeaderMap,
    request: Request,
    next: Next,
) -> Response {
    let client_ip = extract_client_ip(&headers, &request, state.config.trust_proxy_headers);
    let in_allowlist = client_ip.is_some_and(|ip| state.allowlist.contains(ip));

    if state.config.auth_allowlist_only {
        if in_allowlist {
            return next.run(request).await;
        }
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "forbidden",
                "message": "Client IP is not in the configured allowlist"
            })),
        )
            .into_response();
    }

    if !state.allowlist.is_empty() && in_allowlist {
        return next.run(request).await;
    }

    if !state.config.oauth_enabled && state.config.bearer_token.is_none() {
        return next.run(request).await;
    }

    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(tok) = token {
        if let Some(expected) = &state.config.bearer_token
            && ct_eq(tok, expected)
        {
            return next.run(request).await;
        }
        if state.config.oauth_enabled {
            let valid_oauth = {
                let store = state.inner.read().await;
                store
                    .persisted
                    .access_tokens
                    .get(&state.token_key(tok))
                    .is_some_and(|r| unix_now() < r.expires_at)
            };
            if valid_oauth {
                return next.run(request).await;
            }
        }
    }

    let www_auth = format!(
        r#"Bearer resource_metadata="{}", scope="sandbox:read sandbox:write sandbox:exec""#,
        state.resource_metadata_url()
    );
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, www_auth)],
        Json(serde_json::json!({"error": "unauthorized", "message": "Valid Bearer or OAuth 2.1 token required"})),
    )
        .into_response()
}

fn extract_client_ip(
    headers: &HeaderMap,
    request: &Request,
    trust_proxy_headers: bool,
) -> Option<IpAddr> {
    if trust_proxy_headers {
        if let Some(ip) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(',').next())
            .and_then(|s| s.trim().parse::<IpAddr>().ok())
        {
            return Some(ip);
        }
        if let Some(ip) = headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<IpAddr>().ok())
        {
            return Some(ip);
        }
    }

    request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip())
}

fn html_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, middleware, routing::get};
    use tower::ServiceExt;

    fn base_cfg() -> Config {
        Config {
            config_file: None,
            mode: crate::config::SandboxMode::Dynamic,
            topology: None,
            backend: crate::config::BackendKind::Docker,
            default_target: None,
            target_container: None,
            target_id: None,
            target_description: None,
            target_workdir: None,
            target_user: None,
            target_shell: None,
            bind: "127.0.0.1:8080".into(),
            public_url: "http://localhost:8080".into(),
            timeout_secs: 30,
            max_timeout_secs: 50,
            max_output_bytes: 65_536,
            cors_allowed_origins: vec![],
            stateless_mode: true,
            json_response: true,
            session_keep_alive_secs: 3600,
            sse_keep_alive_secs: 15,
            max_request_body_bytes: 16_777_216,
            oauth_enabled: true,
            oauth_password: None,
            bearer_token: Some("secret-token".into()),
            auth_allowlist_cidrs: vec!["10.0.0.0/8".into(), "192.168.1.10".into()],
            auth_allowlist_only: false,
            trust_proxy_headers: false,
            access_token_ttl_secs: 3600,
            refresh_token_ttl_secs: 3600,
            oauth_state_file: None,
            docker_host: None,
            docker_managed_only: true,
            sandbox_templates_file: None,
            sandbox_default_template: "debian".into(),
            sandbox_default_workdir: "/workspace".into(),
            sandbox_default_network: "bridge".into(),
            sandbox_default_memory_mb: 2048,
            sandbox_default_cpus: 2.0,
            sandbox_default_pids_limit: 512,
            sandbox_default_auto_remove: false,
            sandbox_workspace_host_dir: None,
            pty_max_sessions_per_target: 4,
            pty_idle_timeout_secs: 1800,
            pty_buffer_bytes: 262_144,
            pty_default_cols: 120,
            pty_default_rows: 32,
            targets: vec![],
        }
    }

    fn test_app(cfg: Config) -> Router {
        let state = OAuthState::new(cfg);
        Router::new()
            .route("/mcp", get(|| async { "ok" }))
            .layer(middleware::from_fn_with_state(state, auth_middleware))
    }

    fn req_from(ip: &str, bearer: Option<&str>, xff: Option<&str>) -> Request {
        let addr: SocketAddr = format!("{ip}:54321").parse().unwrap();
        let mut b = Request::builder().uri("/mcp");
        if let Some(tok) = bearer {
            b = b.header(header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        if let Some(h) = xff {
            b = b.header("x-forwarded-for", h);
        }
        let mut req = b.body(Body::empty()).unwrap();
        req.extensions_mut().insert(ConnectInfo(addr));
        req
    }

    #[tokio::test]
    async fn allowlist_hybrid_allows_intranet_and_requires_auth_outside() {
        let app = test_app(base_cfg());

        // Allowlisted intranet IP bypasses auth
        let r = app
            .clone()
            .oneshot(req_from("10.1.2.3", None, None))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);

        // External IP without token -> 401
        let r = app
            .clone()
            .oneshot(req_from("8.8.8.8", None, Some("10.0.0.1")))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        // External IP with valid Bearer -> 200
        let r = app
            .oneshot(req_from("8.8.8.8", Some("secret-token"), None))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn allowlist_only_rejects_external_even_with_token() {
        let mut cfg = base_cfg();
        cfg.auth_allowlist_only = true;
        let app = test_app(cfg);

        let r = app
            .clone()
            .oneshot(req_from("192.168.1.10", None, None))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);

        let r = app
            .oneshot(req_from("8.8.8.8", Some("secret-token"), None))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn trusts_proxy_header_only_when_enabled() {
        let mut cfg = base_cfg();
        cfg.auth_allowlist_only = true;
        cfg.trust_proxy_headers = true;
        let app = test_app(cfg);

        let r = app
            .clone()
            .oneshot(req_from("172.18.0.5", None, Some("10.2.3.4, 172.18.0.5")))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);

        let r = app
            .oneshot(req_from("172.18.0.5", None, Some("203.0.113.9")))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
    }

    async fn body_json(response: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn refresh_request(token: &str) -> Form<TokenRequest> {
        Form(TokenRequest {
            grant_type: "refresh_token".into(),
            code: None,
            redirect_uri: None,
            client_id: None,
            code_verifier: None,
            refresh_token: Some(token.into()),
            resource: None,
        })
    }

    #[tokio::test]
    async fn tokens_survive_restart_and_password_change_revokes_them() {
        let dir = std::env::temp_dir().join(format!("sandbox-mcp-test-{}", random_token(8)));
        let mut cfg = base_cfg();
        cfg.bearer_token = None;
        cfg.oauth_password = Some("pw".into());
        cfg.oauth_state_file = Some(dir.join("oauth.json"));

        let before = OAuthState::new(cfg.clone());
        {
            let mut store = before.inner.write().await;
            store.persisted.refresh_tokens.insert(
                before.token_key("refresh-me"),
                TokenRecord {
                    client_id: "c".into(),
                    scope: "sandbox:read".into(),
                    resource: None,
                    expires_at: unix_now() + 600,
                },
            );
            before.persist(&mut store.persisted);
        }

        // "Restart": a fresh state loaded from the same file can still refresh.
        let after = OAuthState::new(cfg.clone());
        let response = token_endpoint(State(after), refresh_request("refresh-me")).await;
        assert_eq!(response.status(), StatusCode::OK);
        let tokens = body_json(response).await;
        assert_eq!(tokens["refresh_token"], "refresh-me");
        let access = tokens["access_token"].as_str().unwrap();

        // The access token issued after that restart also survives the next one.
        let r = test_app(cfg.clone())
            .oneshot(req_from("8.8.8.8", Some(access), None))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);

        let on_disk = std::fs::read_to_string(dir.join("oauth.json")).unwrap();
        assert!(!on_disk.contains(access) && !on_disk.contains("refresh-me"));

        cfg.oauth_password = Some("changed".into());
        let r = test_app(cfg.clone())
            .oneshot(req_from("8.8.8.8", Some(access), None))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        let response =
            token_endpoint(State(OAuthState::new(cfg)), refresh_request("refresh-me")).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn registration_never_claims_a_client_secret() {
        let response = register_client(
            State(OAuthState::new(base_cfg())),
            Json(RegisterRequest {
                client_name: Some("Google".into()),
                redirect_uris: vec!["https://oauth-redirect.googleusercontent.com/r/x".into()],
                grant_types: None,
                response_types: None,
                token_endpoint_auth_method: Some("client_secret_post".into()),
            }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = body_json(response).await;
        assert_eq!(body["token_endpoint_auth_method"], "none");
        assert!(body.get("client_secret").is_none());
    }
}
