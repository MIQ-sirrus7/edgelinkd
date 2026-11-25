use std::sync::{Arc, LazyLock};
use std::time::Instant;

use axum::{Extension, Json, http::StatusCode};
use edgelink_core::runtime::model::FlowsElement;
use serde_json::Value;

use crate::handlers::WebState;

pub(crate) async fn runtime_metrics(Extension(state): Extension<Arc<WebState>>) -> Result<Json<Value>, StatusCode> {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    let engine = state.engine.read().await.clone().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let nodes: Vec<_> = engine
        .flow_nodes()
        .iter()
        .map(|node| {
            serde_json::json!({
                "id": node.id(), "name": node.name(), "type": node.type_str(),
                "flow": node.flow().map(|flow| flow.id()), "disabled": node.get_base().disabled,
                "seriesId": node.get_base().metrics.series_id(), "counters": node.metrics(),
            })
        })
        .collect();
    #[cfg(target_os = "linux")]
    let usage = tokio::fs::read_to_string("/proc/self/stat").await.ok().and_then(|stat| {
        // sysconf takes no pointers and returns -1 for unavailable values.
        let ticks = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
        let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
        process_usage(&stat, ticks, page)
    });
    #[cfg(not(target_os = "linux"))]
    let usage: Option<(u64, u64)> = None;
    Ok(Json(serde_json::json!({
        "process": {"pid": std::process::id(), "cpuMs": usage.map(|v| v.0), "rssBytes": usage.map(|v| v.1)},
        "timestamp": chrono::Utc::now(), "elapsedMs": START.elapsed().as_millis() as u64,
        "running": engine.is_running(), "nodes": nodes,
    })))
}

#[cfg(any(target_os = "linux", test))]
fn process_usage(stat: &str, ticks: u64, page: u64) -> Option<(u64, u64)> {
    // The command in field 2 can contain spaces and parentheses.
    let (_, tail) = stat.rsplit_once(')')?;
    let fields: Vec<_> = tail.split_whitespace().collect();
    let user: u64 = fields.get(11)?.parse().ok()?; // field 14, utime
    let system: u64 = fields.get(12)?.parse().ok()?; // field 15, stime
    let resident: u64 = fields.get(21)?.parse().ok()?; // field 24, rss
    Some((user.checked_add(system)?.checked_mul(1000)?.checked_div(ticks)?, resident.checked_mul(page)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn redeploy_starts_a_new_counter_series() {
        use edgelink_core::runtime::{engine::Engine, registry::RegistryBuilder};
        let registry = RegistryBuilder::default().build().unwrap();
        let flows = serde_json::json!([{"id":"100","type":"tab"},{"id":"1","z":"100","type":"debug"}]);
        let engine = Engine::with_json(&registry, flows.clone(), None).unwrap();
        let state = WebState::new();
        *state.engine.write().await = Some(Arc::new(engine.clone()));
        let sample = || runtime_metrics(Extension(state.clone()));
        let first = sample().await.unwrap().0;
        let id = &first["nodes"][0]["seriesId"];
        assert!(id.is_string());
        assert_eq!(*id, sample().await.unwrap().0["nodes"][0]["seriesId"]);
        engine.redeploy_flows(flows, &registry, None).await.unwrap();
        let next = sample().await.unwrap().0;
        assert_ne!(*id, next["nodes"][0]["seriesId"]);
        assert_eq!(next["nodes"][0]["counters"]["received"], 0);
        engine.stop().await.unwrap();
    }

    #[test]
    fn reads_process_time_and_resident_pages() {
        let stat = "42 (flow (a) b) R 1 1 1 0 0 0 0 0 0 0 12 3 0 0 20 0 4 0 123 8192 3";
        assert_eq!(process_usage(stat, 100, 4096), Some((150, 12288)));
        assert_eq!(process_usage(stat, 0, 4096), None);
    }
}
