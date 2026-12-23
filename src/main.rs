mod backend;
mod config;
mod ip_allowlist;
mod oauth;
mod pty;
mod templates;
mod tools;

use axum::{
    Json, Router,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use backend::{TargetTransport, docker::DockerBackend};
use config::Config;
use oauth::OAuthState;
use pty::PtyManager;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService,
    session::{
        SessionState, SessionStore, SessionStoreError,
        local::{LocalSessionManager, SessionConfig},
    },
};
use std::{
    collections::HashMap, future::Future, net::SocketAddr, pin::Pin, sync::Arc, time::Duration,
};
use templates::TemplateRegistry;
use tokio::sync::RwLock;
use tools::SandboxServer;
use tower_http::{
    cors::{Any, CorsLayer},
    trace::TraceLayer,
};
use tracing_subscriber::EnvFilter;

#[derive(Clone)]
struct HealthState {
    config: Arc<Config>,
    transport: DockerBackend,
    templates_count: usize,
}

/// In-memory [`SessionStore`] used in stateful mode (`MCP_STATELESS_MODE=false`) so
/// requests carrying an expired/idle-reaped `Mcp-Session-Id` are transparently
/// restored instead of failing with `404 Session not found`.
#[derive(Default)]
struct InMemorySessionStore {
    sessions: RwLock<HashMap<String, SessionState>>,
}

impl SessionStore for InMemorySessionStore {
    fn load<'life0, 'life1, 'async_trait>(
        &'life0 self,
        session_id: &'life1 str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Option<SessionState>, SessionStoreError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { Ok(self.sessions.read().await.get(session_id).cloned()) })
    }

    fn store<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        session_id: &'life1 str,
        state: &'life2 SessionState,
    ) -> Pin<Box<dyn Future<Output = Result<(), SessionStoreError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.sessions
                .write()
                .await
                .insert(session_id.to_owned(), state.clone());
            Ok(())
        })
    }

    fn delete<'life0, 'life1, 'async_trait>(
        &'life0 self,
        session_id: &'life1 str,
    ) -> Pin<Box<dyn Future<Output = Result<(), SessionStoreError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.sessions.write().await.remove(session_id);
            Ok(())
        })
    }
}

async fn healthz(State(state): State<HealthState>) -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "ok",
            "mode": state.config.mode_label(),
            "backend": state.config.backend,
            "targets": state.config.targets.len(),
            "templates": state.templates_count,
        })),
    )
}

async fn readyz(State(state): State<HealthState>) -> impl IntoResponse {
    let ping = state.transport.ping().await;
    let Ok(pong) = ping else {
        let err = ping.err().map(|e| e.to_string()).unwrap_or_default();
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "status": "not_ready",
                "mode": state.config.mode_label(),
                "backend_error": err,
            })),
        );
    };

    if state.config.is_fixed() {
        let mut target_statuses = Vec::with_capacity(state.config.targets.len());
        let mut all_ok = true;
        for target in &state.config.targets {
            match state.transport.check_target(target).await {
                Ok(health) => {
                    if !health.reachable {
                        all_ok = false;
                    }
                    target_statuses.push(serde_json::to_value(health).unwrap_or_default());
                }
                Err(e) => {
                    all_ok = false;
                    target_statuses.push(serde_json::json!({
                        "id": target.id,
                        "reachable": false,
                        "detail": e.to_string(),
                    }));
                }
            }
        }
        let status = if all_ok {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };
        return (
            status,
            Json(serde_json::json!({
                "status": if all_ok { "ready" } else { "degraded" },
                "mode": state.config.mode_label(),
                "docker": pong,
                "targets": target_statuses,
            })),
        );
    }

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "ready",
            "mode": state.config.mode_label(),
            "docker": pong,
            "templates": state.templates_count,
        })),
    )
}

fn build_cors_layer(allowed_origins: &[String]) -> CorsLayer {
    if allowed_origins.iter().any(|o| o == "*") {
        return CorsLayer::permissive();
    }
    if allowed_origins.is_empty() {
        return CorsLayer::new();
    }
    let parsed: Vec<HeaderValue> = allowed_origins
        .iter()
        .filter_map(|o| match o.parse::<HeaderValue>() {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!(origin = %o, error = %e, "ignoring invalid CORS origin");
                None
            }
        })
        .collect();
    if parsed.is_empty() {
        CorsLayer::new()
    } else {
        CorsLayer::new()
            .allow_origin(parsed)
            .allow_methods(Any)
            .allow_headers(Any)
    }
}

fn header_text(headers: &HeaderMap, name: &str) -> String {
    let value = headers.get(name).and_then(|v| v.to_str().ok());
    value.unwrap_or("-").to_owned()
}

/// One line per HTTP request, so failed client handshakes are visible in the logs.
/// Health probes are skipped; query strings and credentials are never logged.
async fn access_log(request: Request, next: Next) -> Response {
    let path = request.uri().path().to_owned();
    if matches!(path.as_str(), "/healthz" | "/readyz") {
        return next.run(request).await;
    }
    let method = request.method().clone();
    let user_agent = header_text(request.headers(), "user-agent");
    let protocol_version = header_text(request.headers(), "mcp-protocol-version");

    let response = next.run(request).await;
    tracing::info!(
        %method,
        path,
        status = response.status().as_u16(),
        user_agent,
        protocol_version,
        "http request"
    );
    response
}

/// OAuth discovery/authorization endpoints plus the authenticated `/mcp` service.
fn mcp_and_oauth_routes<H: rmcp::ServerHandler>(
    oauth_state: OAuthState,
    mcp_service: StreamableHttpService<H, LocalSessionManager>,
) -> Router {
    // `route_layer` keeps authentication off the fallback, so unknown paths are 404.
    let protected_mcp = Router::new().nest_service("/mcp", mcp_service).route_layer(
        middleware::from_fn_with_state(oauth_state.clone(), oauth::auth_middleware),
    );

    Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(oauth::protected_resource_metadata),
        )
        // RFC 9728 path-suffixed location for the `/mcp` resource.
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(oauth::protected_resource_metadata),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth::authorization_server_metadata),
        )
        .route("/oauth/register", post(oauth::register_client))
        .route(
            "/oauth/authorize",
            get(oauth::authorize_get).post(oauth::authorize_post),
        )
        .route("/oauth/token", post(oauth::token_endpoint))
        .with_state(oauth_state)
        .merge(protected_mcp)
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

fn optional_duration_secs(secs: u64) -> Option<Duration> {
    (secs > 0).then(|| Duration::from_secs(secs))
}

fn build_local_session_manager(session_keep_alive_secs: u64) -> LocalSessionManager {
    let mut session_config = SessionConfig::default();
    session_config.sse_retry = None;
    session_config.keep_alive = optional_duration_secs(session_keep_alive_secs);

    let mut session_manager = LocalSessionManager::default();
    session_manager.session_config = session_config;
    session_manager
}

fn authority_from_public_url(public_url: &str) -> Option<String> {
    let trimmed = public_url.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let authority = rest
        .split('/')
        .next()?
        .split('?')
        .next()?
        .split('#')
        .next()?
        .trim();
    if authority.is_empty() {
        None
    } else {
        Some(authority.to_string())
    }
}

fn build_allowed_hosts(public_url: &str, extra_hosts: Option<&str>) -> Vec<String> {
    let mut allowed = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ];
    if let Some(auth) = authority_from_public_url(public_url)
        && !allowed.iter().any(|h| h.eq_ignore_ascii_case(&auth))
    {
        allowed.push(auth);
    }
    if let Some(extra) = extra_hosts {
        for item in extra.split(',') {
            let trimmed = item.trim();
            if !trimmed.is_empty() && !allowed.iter().any(|h| h.eq_ignore_ascii_case(trimmed)) {
                allowed.push(trimmed.to_string());
            }
        }
    }
    allowed
}

fn build_streamable_http_config(
    stateless_mode: bool,
    json_response: bool,
    sse_keep_alive_secs: u64,
    max_request_body_bytes: usize,
    allowed_hosts: Vec<String>,
) -> StreamableHttpServerConfig {
    let mut config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(!stateless_mode)
        .with_json_response(json_response)
        .with_sse_retry(None)
        .with_sse_keep_alive(optional_duration_secs(sse_keep_alive_secs))
        .with_max_request_body_bytes(max_request_body_bytes)
        .with_allowed_hosts(allowed_hosts);
    if !stateless_mode {
        config.session_store = Some(Arc::new(InMemorySessionStore::default()));
    }
    config
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Load local .env file if present (Docker Compose injects env vars directly).
    dotenvy::dotenv().ok();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cfg = Config::load()?;
    let cfg_arc = Arc::new(cfg.clone());

    if cfg.oauth_enabled && cfg.oauth_password.is_none() && !cfg.auth_allowlist_only {
        tracing::warn!(
            "MCP_OAUTH_ENABLED=true but MCP_OAUTH_PASSWORD is not set — /oauth/authorize will approve requests without a password!"
        );
    }
    if cfg.auth_allowlist_only && cfg.trust_proxy_headers {
        tracing::warn!(
            "MCP_TRUST_PROXY_HEADERS=true with MCP_AUTH_ALLOWLIST_ONLY=true — ensure your reverse proxy overwrites X-Forwarded-For / X-Real-IP"
        );
    }

    let templates = TemplateRegistry::load(
        &cfg.sandbox_default_template,
        &cfg.sandbox_default_workdir,
        cfg.sandbox_templates_file.as_deref(),
    )?;

    let docker = DockerBackend::from_config(&cfg)?;
    let pty_manager = PtyManager::new(cfg.pty_config(), cfg.max_output_bytes);
    let reaper_handle = pty_manager.spawn_reaper();
    let templates_count = templates.list().len();

    let cfg_for_mcp = cfg_arc.clone();
    let docker_for_mcp = docker.clone();
    let templates_for_mcp = templates.clone();
    let pty_for_mcp = pty_manager.clone();
    let mcp_service = StreamableHttpService::new(
        move || {
            Ok(SandboxServer::new(
                cfg_for_mcp.clone(),
                docker_for_mcp.clone(),
                templates_for_mcp.clone(),
                pty_for_mcp.clone(),
            ))
        },
        build_local_session_manager(cfg.session_keep_alive_secs).into(),
        build_streamable_http_config(
            cfg.stateless_mode,
            cfg.json_response,
            cfg.sse_keep_alive_secs,
            cfg.max_request_body_bytes,
            build_allowed_hosts(
                &cfg.public_url,
                std::env::var("MCP_ALLOWED_HOSTS").ok().as_deref(),
            ),
        ),
    );

    let oauth_state = OAuthState::new(cfg.clone());
    let health_state = HealthState {
        config: cfg_arc.clone(),
        transport: docker,
        templates_count,
    };

    let health_routes = Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .with_state(health_state);

    let app = Router::new()
        .merge(health_routes)
        .merge(mcp_and_oauth_routes(oauth_state, mcp_service))
        .layer(build_cors_layer(&cfg.cors_allowed_origins))
        .layer(middleware::from_fn(access_log))
        .layer(TraceLayer::new_for_http());

    let listener = tokio::net::TcpListener::bind(&cfg.bind).await?;
    tracing::info!(
        bind = %cfg.bind,
        public_url = %cfg.public_url,
        mode = %cfg.mode_label(),
        backend = ?cfg.backend,
        targets = cfg.targets.len(),
        stateless_mode = cfg.stateless_mode,
        json_response = cfg.json_response,
        max_request_body_bytes = cfg.max_request_body_bytes,
        oauth_enabled = cfg.oauth_enabled,
        oauth_state_file = ?cfg.oauth_state_file,
        allowlist_entries = cfg.auth_allowlist_cidrs.len(),
        allowlist_only = cfg.auth_allowlist_only,
        trust_proxy_headers = cfg.trust_proxy_headers,
        docker_host = ?cfg.docker_host,
        docker_managed_only = cfg.docker_managed_only,
        templates = templates_count,
        "sandbox-mcp listening"
    );

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;

    reaper_handle.abort();
    let closed_ptys = pty_manager.shutdown_all().await;
    tracing::info!(closed_ptys, "sandbox-mcp shut down cleanly");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use rmcp::{
        ServerHandler,
        model::{ServerCapabilities, ServerConfig},
        transport::streamable_http_server::session::SessionManager,
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    #[derive(Clone)]
    struct TestServer;

    impl ServerHandler for TestServer {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        }
    }

    fn mcp_post(session_id: Option<&str>, body: Value) -> Request<Body> {
        let mut builder = Request::builder()
            .method("POST")
            .uri("http://localhost/mcp")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(session_id) = session_id {
            builder = builder
                .header("mcp-session-id", session_id)
                .header("mcp-protocol-version", "2025-11-25");
        }
        builder.body(Body::from(body.to_string())).unwrap()
    }

    async fn collect_body(response: axum::http::Response<Body>) -> String {
        let bytes = tokio::time::timeout(
            Duration::from_secs(5),
            to_bytes(response.into_body(), usize::MAX),
        )
        .await
        .expect("timed out reading MCP response body")
        .expect("failed to read MCP response body");
        String::from_utf8(bytes.to_vec()).expect("MCP response body is not UTF-8")
    }

    fn assert_first_sse_event_has_json_payload(body: &str) -> Value {
        let first_data = body
            .lines()
            .find_map(|line| line.strip_prefix("data:"))
            .expect("SSE response did not contain a data event");
        let first_data = first_data.trim();
        assert!(
            !first_data.is_empty(),
            "SSE response started with an empty priming event: {body:?}"
        );
        serde_json::from_str(first_data).expect("first SSE event was not JSON")
    }

    fn default_test_hosts() -> Vec<String> {
        build_allowed_hosts("http://localhost:8080", None)
    }

    #[tokio::test]
    async fn stateless_json_mode_serves_requests_and_large_bodies_without_sessions() {
        let service = StreamableHttpService::<TestServer, LocalSessionManager>::new(
            || Ok(TestServer),
            build_local_session_manager(3600).into(),
            build_streamable_http_config(true, true, 15, 16_777_216, default_test_hosts()),
        );

        let init_response = service
            .clone()
            .oneshot(mcp_post(
                None,
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-11-25",
                        "capabilities": {},
                        "clientInfo": {"name": "mcp", "version": "0.1.0"}
                    }
                }),
            ))
            .await
            .unwrap();
        assert_eq!(init_response.status(), StatusCode::OK);
        assert_eq!(
            init_response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        assert!(init_response.headers().get("mcp-session-id").is_none());
        let init_json: Value =
            serde_json::from_str(&collect_body(init_response.map(Body::new)).await).unwrap();
        assert_eq!(init_json["id"], 1);
        assert_eq!(init_json["result"]["protocolVersion"], "2025-11-25");

        let initialized_response = service
            .clone()
            .oneshot(mcp_post(
                Some("stale-session-id"),
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            ))
            .await
            .unwrap();
        assert_eq!(initialized_response.status(), StatusCode::ACCEPTED);

        // Requests carrying a stale Mcp-Session-Id still succeed in stateless mode.
        let list_response = service
            .clone()
            .oneshot(mcp_post(
                Some("stale-session-id"),
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/list",
                    "params": {
                        "_meta": {
                            "padding": "x".repeat(64 * 1024)
                        }
                    }
                }),
            ))
            .await
            .unwrap();
        assert_eq!(list_response.status(), StatusCode::OK);
        assert_eq!(
            list_response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        let list_json: Value =
            serde_json::from_str(&collect_body(list_response.map(Body::new)).await).unwrap();
        assert_eq!(list_json["id"], 2);
        assert!(list_json["result"]["tools"].is_array());

        // GET /mcp returns 405 Method Not Allowed so clients do not hold idle SSE streams.
        let get_req = Request::builder()
            .method("GET")
            .uri("http://localhost/mcp")
            .header(header::ACCEPT, "text/event-stream")
            .body(Body::empty())
            .unwrap();
        let get_response = service.clone().oneshot(get_req).await.unwrap();
        assert_eq!(get_response.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn stateful_mode_avoids_sse_priming_and_restores_evicted_sessions() {
        let session_manager = Arc::new(build_local_session_manager(3600));
        let service = StreamableHttpService::<TestServer, LocalSessionManager>::new(
            || Ok(TestServer),
            session_manager.clone(),
            build_streamable_http_config(false, false, 15, 16_777_216, default_test_hosts()),
        );

        let init_response = service
            .clone()
            .oneshot(mcp_post(
                None,
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-11-25",
                        "capabilities": {},
                        "clientInfo": {"name": "mcp", "version": "0.1.0"}
                    }
                }),
            ))
            .await
            .unwrap();
        assert_eq!(init_response.status(), StatusCode::OK);
        assert_eq!(
            init_response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("text/event-stream")
        );
        let session_id = init_response
            .headers()
            .get("mcp-session-id")
            .expect("initialize response did not include Mcp-Session-Id")
            .to_str()
            .unwrap()
            .to_owned();
        let init_json = assert_first_sse_event_has_json_payload(
            &collect_body(init_response.map(Body::new)).await,
        );
        assert_eq!(init_json["id"], 1);
        assert_eq!(init_json["result"]["protocolVersion"], "2025-11-25");

        let initialized_response = service
            .clone()
            .oneshot(mcp_post(
                Some(&session_id),
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            ))
            .await
            .unwrap();
        assert_eq!(initialized_response.status(), StatusCode::ACCEPTED);

        // Simulate idle eviction of the in-memory session worker; the store should restore it transparently.
        session_manager
            .close_session(&session_id.clone().into())
            .await
            .unwrap();

        let list_response = service
            .clone()
            .oneshot(mcp_post(
                Some(&session_id),
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/list",
                    "params": {}
                }),
            ))
            .await
            .unwrap();
        assert_eq!(list_response.status(), StatusCode::OK);
        assert_eq!(
            list_response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("text/event-stream")
        );
        let list_json = assert_first_sse_event_has_json_payload(
            &collect_body(list_response.map(Body::new)).await,
        );
        assert_eq!(list_json["id"], 2);
        assert!(list_json["result"]["tools"].is_array());
    }

    #[test]
    fn build_allowed_hosts_includes_defaults_public_url_and_extras() {
        let hosts = build_allowed_hosts(
            "https://mcp.example.com/mcp?foo=1",
            Some("10.0.0.8:8081, sandbox-mcp:8080, MCP.EXAMPLE.COM, "),
        );
        assert_eq!(
            hosts,
            vec![
                "localhost",
                "127.0.0.1",
                "::1",
                "mcp.example.com",
                "10.0.0.8:8081",
                "sandbox-mcp:8080",
            ]
        );
    }

    #[tokio::test]
    async fn serves_path_suffixed_metadata_and_404s_unknown_paths() {
        use clap::Parser;
        let cfg = Config::parse_from(["sandbox-mcp", "--bearer-token=t"]);
        let service = StreamableHttpService::<TestServer, LocalSessionManager>::new(
            || Ok(TestServer),
            build_local_session_manager(3600).into(),
            build_streamable_http_config(true, true, 15, 16_777_216, default_test_hosts()),
        );
        let app = mcp_and_oauth_routes(OAuthState::new(cfg), service);

        for (path, expected) in [
            ("/.well-known/oauth-protected-resource/mcp", StatusCode::OK),
            ("/.well-known/openid-configuration", StatusCode::NOT_FOUND),
            ("/mcp", StatusCode::UNAUTHORIZED),
        ] {
            let request = Request::builder().uri(path).body(Body::empty()).unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), expected, "{path}");
        }
    }
}
