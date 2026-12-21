mod backend;
mod config;
mod oauth;
mod pty;
mod templates;
mod tools;

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    middleware,
    response::IntoResponse,
    routing::{get, post},
};
use backend::{TargetTransport, docker::DockerBackend};
use config::Config;
use oauth::OAuthState;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService,
    session::local::{LocalSessionManager, SessionConfig},
};
use templates::TemplateRegistry;
use tools::SandboxServer;
use tower_http::{cors::CorsLayer, trace::TraceLayer};
use tracing_subscriber::EnvFilter;

#[derive(Clone)]
struct HealthState {
    transport: DockerBackend,
    templates_count: usize,
}

async fn healthz(State(state): State<HealthState>) -> impl IntoResponse {
    match state.transport.ping().await {
        Ok(pong) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "status": "ok",
                "docker": pong,
                "templates": state.templates_count,
            })),
        ),
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "status": "degraded",
                "docker_error": e.to_string(),
                "templates": state.templates_count,
            })),
        ),
    }
}

fn local_session_manager_without_sse_priming() -> LocalSessionManager {
    let mut session_config = SessionConfig::default();
    session_config.sse_retry = None;

    let mut session_manager = LocalSessionManager::default();
    session_manager.session_config = session_config;
    session_manager
}

fn streamable_http_config_without_sse_priming() -> StreamableHttpServerConfig {
    StreamableHttpServerConfig::default().with_sse_retry(None)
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

    if cfg.oauth_enabled && cfg.oauth_password.is_none() {
        tracing::warn!(
            "MCP_OAUTH_ENABLED=true but MCP_OAUTH_PASSWORD is not set — /oauth/authorize will approve requests without a password!"
        );
    }

    let templates = TemplateRegistry::load(
        &cfg.sandbox_image_prefix,
        &cfg.sandbox_image_tag,
        &cfg.sandbox_default_template,
        &cfg.sandbox_default_workdir,
        cfg.sandbox_templates_file.as_deref(),
    )?;

    let docker = DockerBackend::from_config(&cfg)?;
    let pty_manager = pty::PtyManager::new(cfg.pty_config(), cfg.max_output_bytes);
    let _pty_reaper = pty_manager.spawn_reaper();
    let templates_count = templates.list().len();

    let docker_for_mcp = docker.clone();
    let templates_for_mcp = templates.clone();
    let mcp_service = StreamableHttpService::new(
        move || {
            Ok(SandboxServer::new(
                docker_for_mcp.clone(),
                templates_for_mcp.clone(),
            ))
        },
        local_session_manager_without_sse_priming().into(),
        streamable_http_config_without_sse_priming(),
    );

    let oauth_state = OAuthState::new(cfg.clone());
    let health_state = HealthState {
        transport: docker,
        templates_count,
    };

    let protected_mcp =
        Router::new()
            .nest_service("/mcp", mcp_service)
            .layer(middleware::from_fn_with_state(
                oauth_state.clone(),
                oauth::auth_middleware,
            ));

    let oauth_routes = Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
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
        .with_state(oauth_state);

    let health_route = Router::new()
        .route("/healthz", get(healthz))
        .with_state(health_state);

    let app = Router::new()
        .merge(health_route)
        .merge(oauth_routes)
        .merge(protected_mcp)
        .layer(CorsLayer::permissive())
        .layer(TraceLayer::new_for_http());

    let listener = tokio::net::TcpListener::bind(&cfg.bind).await?;
    tracing::info!(
        bind = %cfg.bind,
        public_url = %cfg.public_url,
        mode = %cfg.mode_label(),
        backend = ?cfg.backend,
        oauth_enabled = cfg.oauth_enabled,
        docker_host = ?cfg.docker_host,
        docker_managed_only = cfg.docker_managed_only,
        image_prefix = %cfg.sandbox_image_prefix,
        image_tag = %cfg.sandbox_image_tag,
        templates = templates_count,
        "sandbox-mcp listening"
    );

    axum::serve(listener, app).await?;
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
    };
    use serde_json::{Value, json};
    use std::time::Duration;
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

    #[tokio::test]
    async fn initialize_and_tools_list_do_not_start_with_sse_priming_event() {
        let service = StreamableHttpService::<TestServer, LocalSessionManager>::new(
            || Ok(TestServer),
            local_session_manager_without_sse_priming().into(),
            streamable_http_config_without_sse_priming(),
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
}
