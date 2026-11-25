use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Response};
use axum::serve;
use axum::{Extension, Router};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tower_http::services::ServeDir;

use edgelink_core::runtime::registry::RegistryHandle;

use crate::api::create_all_routes;
use crate::handlers::{FlowEngineRestartCallback, WebState};
use crate::models::*;

pub struct WebServer {
    pub static_dir: PathBuf,
    pub state: Arc<WebState>,
}

impl WebServer {
    pub fn new(static_dir: impl Into<PathBuf>, cancel_token: CancellationToken, cfg: &config::Config) -> Self {
        let args = match RedSystemSettings::load(cfg) {
            Ok(a) => Arc::new(a),
            Err(e) => {
                log::warn!("Failed to load WebServerArgs from config: {e}, using default");
                Arc::new(RedSystemSettings::default())
            }
        };
        let read_only = match cfg.get_bool("ui-host.read_only") {
            Ok(value) => value,
            Err(config::ConfigError::NotFound(_)) => false,
            Err(error) => {
                log::warn!("Invalid ui-host.read_only: {error}; starting read-only");
                true
            }
        };
        let web_state = Arc::new(WebState {
            read_only,
            red_settings: args,
            registry: tokio::sync::RwLock::new(None),
            comms: crate::handlers::CommsManager::new(),
            flows_file_path: tokio::sync::RwLock::new(None),
            restart_callback: tokio::sync::RwLock::new(None),
            engine: tokio::sync::RwLock::new(None),
            cancel_token: tokio::sync::RwLock::new(Some(cancel_token.clone())),
            static_dir: static_dir.into(),
            web_handlers: edgelink_core::web::WebHandlerRegistry::new(),
        });

        // Start heartbeat task
        tokio::spawn({
            let comms = web_state.comms.clone();
            let cancel = cancel_token.clone();
            async move {
                comms.start_heartbeat_task(cancel).await;
            }
        });

        Self { static_dir: web_state.static_dir.clone(), state: web_state }
    }

    pub async fn with_registry(self, registry: RegistryHandle) -> Self {
        {
            let mut reg = self.state.registry.write().await;
            *reg = Some(registry);
        }
        self
    }

    pub async fn with_flows_file_path(self, path: PathBuf) -> Self {
        {
            let mut f = self.state.flows_file_path.write().await;
            *f = Some(path);
        }
        self
    }

    pub async fn with_restart_callback(self, callback: FlowEngineRestartCallback) -> Self {
        {
            let mut cb = self.state.restart_callback.write().await;
            *cb = Some(callback);
        }
        self
    }

    pub async fn with_engine(
        self,
        engine: std::sync::Arc<tokio::sync::RwLock<edgelink_core::runtime::engine::Engine>>,
        cancel_token: CancellationToken,
    ) -> Self {
        // Get the internal reference of Engine
        let engine_guard = engine.read().await;
        let engine_inner = engine_guard.clone();
        drop(engine_guard); // Release read lock

        {
            let mut eng = self.state.engine.write().await;
            *eng = Some(std::sync::Arc::new(engine_inner));
        }

        // Start event listeners and debug listeners
        self.state.start_event_listeners(cancel_token).await;

        self
    }

    pub fn router(&self) -> Router {
        // Create API routes (directly under root path, compatible with Node-RED frontend)
        let api_routes = create_all_routes(&self.state);

        // Static file service - use the static directory from the instance
        let static_service = ServeDir::new(&self.static_dir);

        // Use trait object for Extension so handlers using Extension<Arc<dyn WebStateCore + Send + Sync>> work
        let router = api_routes.fallback_service(static_service);
        let router = if self.state.read_only {
            router.layer(from_fn(read_only_request))
        } else {
            router.layer(from_fn(crate::handlers::websocket_node_handler))
        };
        router.layer(Extension(self.state.clone())).layer(Extension(
            self.state.clone() as Arc<dyn edgelink_core::web::web_state_trait::WebStateCore + Send + Sync>
        ))
    }

    /// Start the web server and return a JoinHandle
    pub async fn spawn(
        self,
        addr: std::net::SocketAddr,
        cancel_token: CancellationToken,
    ) -> edgelink_core::Result<tokio::task::JoinHandle<()>> {
        let router = self.router();
        let listener = TcpListener::bind(&addr).await?;
        Ok(tokio::spawn(async move {
            let server = serve(listener, router);
            tokio::select! {
                result = server => {
                    if let Err(e) = result {
                        log::error!("Web server error: {e}");
                    }
                }
                _ = cancel_token.cancelled() => {
                    log::info!("Web server shutting down gracefully...");
                }
            }
        }))
    }
}

async fn read_only_request(request: Request, next: Next) -> Response {
    match *request.method() {
        Method::GET | Method::HEAD => next.run(request).await,
        _ => StatusCode::FORBIDDEN.into_response(),
    }
}
