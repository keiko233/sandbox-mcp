mod config;
mod docker;
mod oauth;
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
use clap::Parser;
use config::Config;
use docker::DockerService;
use oauth::OAuthState;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use templates::TemplateRegistry;
use tools::SandboxServer;
use tower_http::{cors::CorsLayer, trace::TraceLayer};
use tracing_subscriber::EnvFilter;

#[derive(Clone)]
struct HealthState {
    docker: DockerService,
    templates_count: usize,
}

async fn healthz(State(state): State<HealthState>) -> impl IntoResponse {
    match state.docker.ping().await {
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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Load local .env file if present (Docker Compose injects env vars directly).
    dotenvy::dotenv().ok();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cfg = Config::parse().normalized();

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

    let docker = DockerService::from_config(&cfg)?;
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
        LocalSessionManager::default().into(),
        StreamableHttpServerConfig::default(),
    );

    let oauth_state = OAuthState::new(cfg.clone());
    let health_state = HealthState {
        docker,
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
