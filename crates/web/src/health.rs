use axum::{http::StatusCode, response::Json};
use serde_json::Value;

/// Health check endpoint
pub async fn health_check() -> Result<Json<Value>, StatusCode> {
    Ok(Json(serde_json::json!({
        "status": "healthy",
        "service": "edgelink-web",
        "version": env!("CARGO_PKG_VERSION"),
    })))
}

pub async fn flow_readiness(
    axum::Extension(state): axum::Extension<std::sync::Arc<crate::handlers::WebState>>,
) -> (StatusCode, Json<Value>) {
    let engine = state.engine.read().await;
    if let Some(engine) = engine.as_ref()
        && let Some((rev, nodes)) = engine.flow_readiness().await
    {
        let ready = nodes.is_empty();
        let status = if ready { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
        return (status, Json(serde_json::json!({"ready": ready, "rev": rev, "nodes": nodes})));
    }
    (StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({"ready": false, "rev": null, "nodes": {}})))
}

/// Get API information
pub async fn api_info() -> Result<Json<Value>, StatusCode> {
    Ok(Json(serde_json::json!({
        "name": "EdgeLinkd Web API",
        "version": env!("CARGO_PKG_VERSION"),
        "description": "Node-RED compatible API for EdgeLinkd",
        "endpoints": {
            "admin": {
                "flows": "/api/admin/flows",
                "nodes": "/api/admin/nodes",
                "settings": "/api/admin/settings"
            },
            "editor": {
                "icons": "/api/editor/icons"
            }
        }
    })))
}
