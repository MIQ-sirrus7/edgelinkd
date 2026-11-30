use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::Context as _;
use scraper::{ElementRef, Html, Selector};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::runtime::flow::Flow;
use crate::runtime::model::Variant;
use crate::runtime::nodes::*;
use edgelink_macro::*;

const DEFAULT_MAX_INPUT_BYTES: usize = 1024 * 1024;
const DEFAULT_MAX_SELECTOR_BYTES: usize = 4096;
const DEFAULT_MAX_DOM_NODES: usize = 100_000;
const DEFAULT_MAX_MATCHES: usize = 10_000;
const DEFAULT_MAX_EXTRACTED_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_MAX_OUTPUT_MESSAGES: usize = 1000;

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(default)]
struct HtmlNodeLimits {
    max_input_bytes: usize,
    max_selector_bytes: usize,
    max_dom_nodes: usize,
    max_matches: usize,
    max_extracted_bytes: usize,
    max_output_messages: usize,
}

impl Default for HtmlNodeLimits {
    fn default() -> Self {
        Self {
            max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
            max_selector_bytes: DEFAULT_MAX_SELECTOR_BYTES,
            max_dom_nodes: DEFAULT_MAX_DOM_NODES,
            max_matches: DEFAULT_MAX_MATCHES,
            max_extracted_bytes: DEFAULT_MAX_EXTRACTED_BYTES,
            max_output_messages: DEFAULT_MAX_OUTPUT_MESSAGES,
        }
    }
}

impl HtmlNodeLimits {
    fn load(settings: Option<&config::Config>) -> crate::Result<Self> {
        if !cfg!(feature = "hardened") {
            return Ok(Self {
                max_input_bytes: usize::MAX,
                max_selector_bytes: usize::MAX,
                max_dom_nodes: usize::MAX,
                max_matches: usize::MAX,
                max_extracted_bytes: usize::MAX,
                max_output_messages: usize::MAX,
            });
        }
        let limits = match settings {
            Some(settings) => match settings.get::<Self>("runtime.nodes.html") {
                Ok(limits) => limits,
                Err(config::ConfigError::NotFound(_)) => Self::default(),
                Err(error) => return Err(error.into()),
            },
            None => Self::default(),
        };
        limits.validate()?;
        Ok(limits)
    }

    fn validate(&self) -> crate::Result<()> {
        let limits = [
            ("max_input_bytes", self.max_input_bytes),
            ("max_selector_bytes", self.max_selector_bytes),
            ("max_dom_nodes", self.max_dom_nodes),
            ("max_matches", self.max_matches),
            ("max_extracted_bytes", self.max_extracted_bytes),
            ("max_output_messages", self.max_output_messages),
        ];
        if let Some((name, _)) = limits.into_iter().find(|(_, value)| *value == 0) {
            return Err(crate::EdgelinkError::Configuration)
                .with_context(|| format!("`runtime.nodes.html.{name}` must be greater than zero"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum HtmlReturn {
    #[default]
    Html,
    Text,
    Attr,
    Compl,
}

#[derive(Debug, Clone, Copy, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum HtmlOutput {
    #[default]
    Single,
    Multi,
}

#[derive(Debug, Deserialize)]
struct HtmlConfig {
    #[serde(default = "default_property")]
    property: String,
    #[serde(default)]
    outproperty: Option<String>,
    #[serde(default)]
    tag: String,
    #[serde(default)]
    ret: HtmlReturn,
    #[serde(default)]
    r#as: HtmlOutput,
    #[serde(default = "default_chr")]
    chr: String,
}

fn default_property() -> String {
    "payload".to_string()
}
fn default_chr() -> String {
    "_".to_string()
}

#[derive(Debug)]
#[flow_node("html", red_name = "HTML")]
struct HtmlNode {
    base: BaseFlowNodeState,
    config: HtmlConfig,
    limits: HtmlNodeLimits,
}

impl HtmlNode {
    fn build(
        _flow: &Flow,
        state: BaseFlowNodeState,
        config: &RedFlowNodeConfig,
        options: Option<&config::Config>,
    ) -> crate::Result<Box<dyn FlowNodeBehavior>> {
        Ok(Box::new(Self {
            base: state,
            config: HtmlConfig::deserialize(&config.rest)?,
            limits: HtmlNodeLimits::load(options)?,
        }))
    }

    fn resource_limit_error(resource: &str, limit: usize) -> crate::EdgelinkError {
        crate::EdgelinkError::InvalidOperation(format!("HTML {resource} exceeds configured limit of {limit}"))
    }

    fn value(element: ElementRef<'_>, ret: HtmlReturn, chr: &str) -> (Variant, usize) {
        match ret {
            HtmlReturn::Html => {
                let value = element.inner_html().trim().to_string();
                let bytes = value.len();
                (Variant::String(value), bytes)
            }
            HtmlReturn::Text => {
                let value = element.text().collect::<String>();
                let bytes = value.len();
                (Variant::String(value), bytes)
            }
            HtmlReturn::Attr => {
                let mut bytes = 0usize;
                let value = element
                    .value()
                    .attrs()
                    .map(|(key, value)| {
                        bytes = bytes.saturating_add(key.len()).saturating_add(value.len());
                        (key.to_string(), Variant::String(value.to_string()))
                    })
                    .collect();
                (Variant::Object(value), bytes)
            }
            HtmlReturn::Compl => {
                let html = element.inner_html().trim().to_string();
                let mut bytes = chr.len().saturating_add(html.len());
                let mut obj: BTreeMap<String, Variant> = element
                    .value()
                    .attrs()
                    .map(|(key, value)| {
                        bytes = bytes.saturating_add(key.len()).saturating_add(value.len());
                        (key.to_string(), Variant::String(value.to_string()))
                    })
                    .collect();
                obj.insert(chr.to_string(), Variant::String(html));
                (Variant::Object(obj), bytes)
            }
        }
    }

    fn extract_values(
        source: &str,
        selector_text: &str,
        ret: HtmlReturn,
        chr: &str,
        limits: HtmlNodeLimits,
    ) -> crate::Result<Vec<Variant>> {
        if source.len() > limits.max_input_bytes {
            return Err(Self::resource_limit_error("input bytes", limits.max_input_bytes).into());
        }
        if selector_text.len() > limits.max_selector_bytes {
            return Err(Self::resource_limit_error("selector bytes", limits.max_selector_bytes).into());
        }

        let selector =
            Selector::parse(selector_text).map_err(|_| crate::EdgelinkError::BadArgument("invalid CSS selector"))?;
        let document = Html::parse_document(source);
        if limits.max_dom_nodes != usize::MAX && document.tree.nodes().nth(limits.max_dom_nodes).is_some() {
            return Err(Self::resource_limit_error("DOM nodes", limits.max_dom_nodes).into());
        }

        let mut values = Vec::new();
        let mut extracted_bytes = 0usize;
        for element in document.select(&selector) {
            if values.len() >= limits.max_matches {
                return Err(Self::resource_limit_error("selector matches", limits.max_matches).into());
            }
            let (value, value_bytes) = Self::value(element, ret, chr);
            extracted_bytes = extracted_bytes
                .checked_add(value_bytes)
                .ok_or_else(|| Self::resource_limit_error("extracted bytes", limits.max_extracted_bytes))?;
            if extracted_bytes > limits.max_extracted_bytes {
                return Err(Self::resource_limit_error("extracted bytes", limits.max_extracted_bytes).into());
            }
            values.push(value);
        }
        Ok(values)
    }

    fn validate_output_count(count: usize, limits: HtmlNodeLimits) -> crate::Result<()> {
        if count > limits.max_output_messages {
            return Err(Self::resource_limit_error("output messages", limits.max_output_messages).into());
        }
        Ok(())
    }

    async fn process(&self, msg: MsgHandle) -> crate::Result<()> {
        let mut guard = msg.write().await;
        let Some(input) = guard.get_nav_stripped(&self.config.property) else {
            drop(guard);
            return self.fan_out_one(Envelope { port: 0, msg }, CancellationToken::new()).await;
        };
        let Some(source) = input.as_str() else {
            return Err(crate::EdgelinkError::BadArgument("html input must be a string").into());
        };
        let selector_text = guard
            .get("select")
            .and_then(Variant::as_str)
            .filter(|_| self.config.tag.is_empty())
            .unwrap_or(&self.config.tag);
        let values = Self::extract_values(source, selector_text, self.config.ret, &self.config.chr, self.limits)?;
        let outproperty = self.config.outproperty.as_deref().unwrap_or(&self.config.property);
        if matches!(self.config.r#as, HtmlOutput::Single) {
            guard.set_nav_stripped(outproperty, Variant::Array(values), true)?;
            drop(guard);
            self.fan_out_one(Envelope { port: 0, msg }, CancellationToken::new()).await
        } else {
            let count = values.len();
            Self::validate_output_count(count, self.limits)?;
            let id = guard.id().unwrap_or_else(crate::runtime::model::Msg::generate_id);
            let template = guard.clone();
            drop(guard);
            for (index, value) in values.into_iter().enumerate() {
                if value.as_str() == Some("") {
                    continue;
                }
                let mut out_guard = template.clone();
                out_guard.set_nav_stripped(outproperty, value, true)?;
                let mut parts = BTreeMap::new();
                parts.insert("id".to_string(), Variant::String(id.to_string()));
                parts.insert("index".to_string(), Variant::Number(serde_json::Number::from(index)));
                parts.insert("count".to_string(), Variant::Number(serde_json::Number::from(count)));
                parts.insert("type".to_string(), Variant::String("string".to_string()));
                parts.insert("ch".to_string(), Variant::String(String::new()));
                out_guard.set("parts".to_string(), Variant::Object(parts));
                self.fan_out_one(Envelope { port: 0, msg: MsgHandle::new(out_guard) }, CancellationToken::new())
                    .await?;
            }
            Ok(())
        }
    }
}

#[async_trait::async_trait]
impl FlowNodeBehavior for HtmlNode {
    fn get_base(&self) -> &BaseFlowNodeState {
        &self.base
    }
    async fn run(self: Arc<Self>, stop_token: CancellationToken) {
        while !stop_token.is_cancelled() {
            let node = self.clone();
            with_uow(node.as_ref(), stop_token.clone(), |node, msg| async move { node.process(msg).await }).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_limit_error(result: crate::Result<Vec<Variant>>, resource: &str) {
        let error = result.expect_err("resource overage must be rejected");
        assert!(error.to_string().contains(resource));
    }

    #[test]
    fn ordinary_extraction_remains_supported() {
        let values = HtmlNode::extract_values(
            "<html><body><h1>Hello</h1></body></html>",
            "body h1",
            HtmlReturn::Html,
            "_",
            HtmlNodeLimits::default(),
        )
        .unwrap();

        assert_eq!(values, vec![Variant::String("Hello".to_string())]);
    }

    #[test]
    fn extraction_rejects_each_resource_overage() {
        let defaults = HtmlNodeLimits::default();
        assert_limit_error(
            HtmlNode::extract_values(
                "<p>x</p>",
                "p",
                HtmlReturn::Text,
                "_",
                HtmlNodeLimits { max_input_bytes: 4, ..defaults },
            ),
            "input bytes",
        );
        assert_limit_error(
            HtmlNode::extract_values(
                "<p>x</p>",
                "body p",
                HtmlReturn::Text,
                "_",
                HtmlNodeLimits { max_selector_bytes: 1, ..defaults },
            ),
            "selector bytes",
        );
        assert_limit_error(
            HtmlNode::extract_values(
                "<p>x</p>",
                "p",
                HtmlReturn::Text,
                "_",
                HtmlNodeLimits { max_dom_nodes: 1, ..defaults },
            ),
            "DOM nodes",
        );
        assert_limit_error(
            HtmlNode::extract_values(
                "<p>a</p><p>b</p>",
                "p",
                HtmlReturn::Text,
                "_",
                HtmlNodeLimits { max_matches: 1, ..defaults },
            ),
            "selector matches",
        );
        assert_limit_error(
            HtmlNode::extract_values(
                "<p>ab</p>",
                "p",
                HtmlReturn::Text,
                "_",
                HtmlNodeLimits { max_extracted_bytes: 1, ..defaults },
            ),
            "extracted bytes",
        );
        let error = HtmlNode::validate_output_count(2, HtmlNodeLimits { max_output_messages: 1, ..defaults })
            .expect_err("output overage must be rejected");
        assert!(error.to_string().contains("output messages"));
    }

    #[test]
    fn zero_resource_limits_are_invalid_configuration() {
        assert!(HtmlNodeLimits { max_input_bytes: 0, ..HtmlNodeLimits::default() }.validate().is_err());
    }
}
