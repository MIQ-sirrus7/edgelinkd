use std::sync::Arc;

use axum::{Extension, http::StatusCode, response::Json};
use edgelink_core::runtime::registry::RegistryHandle;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::handlers::WebState;

/// Health check endpoint
pub async fn health_check() -> Result<Json<Value>, StatusCode> {
    Ok(Json(serde_json::json!({
        "status": "healthy",
        "service": "edgelink-web",
        "version": env!("CARGO_PKG_VERSION"),
    })))
}

fn registry_id(registry: &RegistryHandle) -> String {
    let mut nodes: Vec<_> = registry
        .all()
        .values()
        .map(|n| (n.type_, n.module, n.version, n.red_id, n.red_name, n.local, n.user))
        .collect();
    nodes.sort_unstable();
    let bytes = serde_json::to_vec(&nodes).expect("serialize node metadata");
    format!("{:x}", Sha256::digest(bytes))
}

/// Get API information
pub async fn api_info(Extension(state): Extension<Arc<WebState>>) -> Result<Json<Value>, StatusCode> {
    let registry = state.registry.read().await;
    Ok(Json(serde_json::json!({
        "name": "EdgeLinkd Web API",
        "version": env!("CARGO_PKG_VERSION"),
        "apiVersion": {"major": 1, "minor": 0},
        "nodeRedVersion": env!("NODE_RED_VERSION"),
        "registryId": registry.as_ref().map(registry_id),
        "editorAssetId": option_env!("EDGELINK_EDITOR_ASSET_ID").filter(|id| !id.is_empty()),
        "capabilities": {
            "comms": true,
            "debug": registry.as_ref().is_some_and(|r| r.get("debug").is_some()),
            "function": registry.as_ref().is_some_and(|r| r.get("function").is_some())
        },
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
