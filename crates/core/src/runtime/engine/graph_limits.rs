use std::collections::HashMap;

use serde::Deserialize;
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
pub struct GraphLimits {
    pub max_nodes: Option<usize>,
    pub max_functions: Option<usize>,
    pub max_wires: Option<usize>,
}

#[derive(Default)]
struct Subflow {
    nodes: usize,
    functions: usize,
    wires: usize,
    instances: Vec<usize>,
    parents: usize,
    copies: u128,
}

impl GraphLimits {
    pub fn check_json(&self, flows: &Value) -> crate::Result<()> {
        let rows =
            flows.as_array().ok_or_else(|| crate::EdgelinkError::BadFlowsJson("Expected a flow array".into()))?;
        self.check(rows)
    }

    pub fn check(&self, rows: &[Value]) -> crate::Result<()> {
        if *self == Self::default() {
            return Ok(());
        }
        // Single-flow editor requests embed their nodes and configs; a full deploy is flat.
        let mut records: Vec<_> = rows.iter().map(|row| (row, None)).collect();
        let mut i = 0;
        while i < records.len() {
            let (row, _) = records[i];
            i += 1;
            if matches!(row["type"].as_str(), None | Some("subflow" | "tab")) {
                for key in ["nodes", "configs", "subflows"] {
                    if let Some(children) = row[key].as_array() {
                        records.extend(children.iter().map(|child| (child, row["id"].as_str())));
                    }
                }
            }
        }

        let mut ids = HashMap::new();
        for (row, _) in &records {
            if row["type"] == "subflow"
                && let Some(id) = row["id"].as_str()
            {
                let next = ids.len() + 1;
                if ids.insert(id, next).is_some() {
                    anyhow::bail!("Duplicate subflow definition: {id}");
                }
            }
        }
        // Index zero holds ordinary tabs and global configuration nodes.
        let mut groups: Vec<_> = (0..=ids.len()).map(|_| Subflow::default()).collect();
        for (row, owner) in records {
            let Some(kind) = row["type"].as_str() else { continue };
            if kind == "subflow" {
                if let Some(&id) = row["id"].as_str().and_then(|id| ids.get(id)) {
                    for port in ["in", "out"].iter().flat_map(|key| row[key].as_array()).flatten() {
                        groups[id].wires += port["wires"].as_array().map_or(0, Vec::len);
                    }
                }
                continue;
            }
            if matches!(kind, "tab" | "group" | "comment") {
                continue;
            }
            let id = row["z"].as_str().or(owner).and_then(|z| ids.get(z)).copied().unwrap_or(0);
            groups[id].nodes += 1;
            groups[id].functions += usize::from(kind == "function");
            groups[id].wires +=
                row["wires"].as_array().into_iter().flatten().filter_map(Value::as_array).map(Vec::len).sum::<usize>();
            if let Some(&child) = kind.strip_prefix("subflow:").and_then(|s| ids.get(s)) {
                groups[id].instances.push(child);
                groups[child].parents += 1;
            }
        }

        // Propagate instance counts before allocating any expanded subflow nodes.
        let mut ready: Vec<_> = (0..groups.len()).filter(|&i| groups[i].parents == 0).collect();
        let mut visited = 0;
        let mut totals = [0u128; 3];
        while let Some(id) = ready.pop() {
            visited += 1;
            let g = &groups[id];
            let copies = g.copies.max(1);
            for (total, (count, limit, name)) in totals.iter_mut().zip([
                (g.nodes, self.max_nodes, "nodes"),
                (g.functions, self.max_functions, "functions"),
                (g.wires, self.max_wires, "wires"),
            ]) {
                *total = total.saturating_add(copies.saturating_mul(count as u128));
                if let Some(limit) = limit
                    && *total > limit as u128
                {
                    anyhow::bail!("Expanded flow exceeds the limit of {limit} {name}");
                }
            }
            for child in std::mem::take(&mut groups[id].instances) {
                let g = &mut groups[child];
                g.copies = g.copies.saturating_add(copies);
                g.parents -= 1;
                if g.parents == 0 {
                    ready.push(child);
                }
            }
        }
        if visited != groups.len() {
            anyhow::bail!("Cannot count nodes in a recursive subflow");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn counts_nested_instances_and_port_wires() {
        let rows = json!([
            {"id":"1","type":"subflow"},{"id":"2","type":"subflow","out":[{"wires":[{"id":"f","port":0}]}]},
            {"z":"tab","type":"subflow:1"},{"z":"tab","type":"subflow:1"},
            {"z":"1","type":"subflow:2"},{"z":"1","type":"subflow:2"},{"z":"1","type":"subflow:2"},
            {"id":"f","z":"2","type":"function","wires":[["d"]]}, {"id":"d","z":"2","type":"debug"}
        ]);
        let rows = rows.as_array().unwrap();
        let limits = GraphLimits { max_nodes: Some(20), max_functions: Some(6), max_wires: Some(12) };
        limits.check(rows).unwrap();
        for below in [
            GraphLimits { max_nodes: Some(19), ..limits },
            GraphLimits { max_functions: Some(5), ..limits },
            GraphLimits { max_wires: Some(11), ..limits },
        ] {
            assert!(below.check(rows).is_err());
        }
    }

    #[test]
    fn checks_single_flow_objects_and_cycles() {
        let limit = GraphLimits { max_functions: Some(0), ..Default::default() };
        let tab = json!({"id":"tab","nodes":[{"id":"f","type":"function"}]});
        assert!(limit.check(&[tab]).is_err());
        let cycle = [json!({"id":"a","type":"subflow"}), json!({"z":"a","type":"subflow:a"})];
        assert!(limit.check(&cycle).is_err());
        GraphLimits::default().check(&cycle).unwrap();
    }
}
