use std::collections::{BTreeMap, HashSet};

use serde_json::Value;

use super::EngineArgs;
use crate::runtime::registry::RegistryHandle;

#[derive(Debug, thiserror::Error)]
#[error("Unsupported node types: {0:?}")]
pub struct UnknownNodeTypes(pub BTreeMap<String, Vec<String>>);

impl EngineArgs {
    pub fn validate_flow_types(&self, registry: &RegistryHandle, flows: &Value) -> crate::Result<()> {
        if self.reject_unknown_nodes {
            let rows =
                flows.as_array().ok_or_else(|| crate::EdgelinkError::BadFlowsJson("Expected an array".into()))?;
            registry.validate_node_types(rows)?;
        }
        Ok(())
    }
}

impl RegistryHandle {
    pub fn validate_node_types(&self, rows: &[Value]) -> Result<(), UnknownNodeTypes> {
        let mut records: Vec<_> = rows.iter().collect();
        let mut index = 0;
        while index < records.len() {
            let row = records[index];
            index += 1;
            // Single-flow API objects contain nodes and configs; global flows also contain subflows.
            if matches!(row["type"].as_str(), None | Some("tab" | "subflow")) {
                for key in ["nodes", "configs", "subflows"] {
                    if let Some(children) = row[key].as_array() {
                        records.extend(children);
                    }
                }
            }
        }
        let subflows: HashSet<_> =
            records.iter().filter(|row| row["type"] == "subflow").filter_map(|row| row["id"].as_str()).collect();
        let mut missing = BTreeMap::<String, Vec<String>>::new();
        for row in records {
            let (Some(id), Some(kind)) = (row["id"].as_str(), row["type"].as_str()) else { continue };
            if matches!(kind, "tab" | "group" | "comment" | "subflow")
                || self.get(kind).is_some()
                || kind.strip_prefix("subflow:").is_some_and(|id| subflows.contains(id))
            {
                continue;
            }
            missing.entry(kind.to_owned()).or_default().push(id.to_owned());
        }
        if missing.is_empty() { Ok(()) } else { Err(UnknownNodeTypes(missing)) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{engine::Engine, registry::RegistryBuilder};
    use serde_json::json;

    #[tokio::test]
    async fn rejects_unknown_types_before_replacing_the_graph() {
        let registry = RegistryBuilder::default().build().unwrap();
        let cfg = config::Config::try_from(&json!({"runtime": {
            "engine": {"reject_unknown_nodes": true},
            "context": {"default": "memory", "stores": {"memory": {"provider": "memory"}}}
        }}))
        .unwrap();
        let valid = json!([{"id":"10","type":"tab"},{"id":"11","z":"10","type":"debug"}]);
        let invalid =
            json!([{"id":"10","type":"tab"},{"id":"12","z":"10","type":"absent"},{"id":"13","type":"absent"}]);
        let engine = Engine::with_json(&registry, valid, Some(cfg.clone())).unwrap();
        engine.start().await.unwrap();
        let revision = engine.flows_rev().await;
        let e = engine.redeploy_flows(invalid.clone(), &registry, None).await.unwrap_err();
        assert_eq!(e.downcast_ref::<UnknownNodeTypes>().unwrap().0["absent"], ["12", "13"]);
        assert!(engine.is_running());
        assert_eq!(engine.flows_rev().await, revision);
        engine.stop().await.unwrap();
        assert!(Engine::with_json(&registry, invalid, Some(cfg)).unwrap_err().is::<UnknownNodeTypes>());
    }
}
