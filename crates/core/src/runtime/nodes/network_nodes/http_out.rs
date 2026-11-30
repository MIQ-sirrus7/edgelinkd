use std::collections::HashMap;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use axum::http::{
    HeaderMap, HeaderName, HeaderValue,
    header::{CONTENT_LENGTH, CONTENT_TYPE, SET_COOKIE, TRANSFER_ENCODING},
};
use serde::Deserialize;
use serde_json::Value;

use crate::runtime::flow::Flow;
use crate::runtime::http_registry::HttpResponse;
use crate::runtime::nodes::*;
use edgelink_macro::*;

#[derive(Debug)]
#[flow_node("http response", red_name = "httpin")]
struct HttpOutNode {
    base: BaseFlowNodeState,
    config: HttpOutNodeConfig,
}

impl HttpOutNode {
    fn build(
        _flow: &Flow,
        state: BaseFlowNodeState,
        config: &RedFlowNodeConfig,
        _options: Option<&config::Config>,
    ) -> crate::Result<Box<dyn FlowNodeBehavior>> {
        let http_config = HttpOutNodeConfig::deserialize(&config.rest)?;
        let node = HttpOutNode { base: state, config: http_config };
        Ok(Box::new(node))
    }
}

#[derive(Deserialize, Debug, Clone)]
struct HttpOutNodeConfig {
    /// Default status code
    #[serde(rename = "statusCode")]
    status_code: Option<u16>,

    /// Default headers
    #[serde(default)]
    headers: HashMap<String, String>,
}

impl HttpOutNode {
    async fn handle_response(&self, msg: MsgHandle) -> crate::Result<()> {
        let msg_guard = msg.read().await;

        // Check if this message has response information
        let res_info = if let Some(res) = msg_guard.get("res") {
            if let Some(res_obj) = res.as_object() {
                res_obj
            } else {
                log::warn!("HTTP out: Invalid res object");
                return Ok(());
            }
        } else {
            log::warn!("HTTP out: No res object in message");
            return Ok(());
        };

        // Get message ID and node ID for response routing
        let msg_id = res_info.get("_msgid").and_then(|v| v.as_str()).unwrap_or_default().to_string();

        let node_id = res_info.get("_node_id").and_then(|v| v.as_str()).unwrap_or_default().to_string();

        if msg_id.is_empty() || node_id.is_empty() {
            log::warn!("HTTP out: Missing message ID or node ID");
            return Ok(());
        }

        // Determine status code
        let status_code = msg_guard
            .get("statusCode")
            .and_then(|v| v.as_number())
            .and_then(|n| n.as_u64())
            .map(|n| n as u16)
            .or(self.config.status_code)
            .unwrap_or(200);

        // Collect validated headers. Response framing is always owned by the HTTP server.
        let mut headers = HeaderMap::new();
        for (key, value) in &self.config.headers {
            Self::insert_response_header(&mut headers, key, value)?;
        }

        // Add headers from message
        if let Some(msg_headers) = msg_guard.get("headers")
            && let Some(msg_headers_obj) = msg_headers.as_object()
        {
            for (key, value) in msg_headers_obj {
                if let Some(value_str) = value.as_str() {
                    Self::insert_response_header(&mut headers, key, value_str)?;
                }
            }
        }

        // Handle cookies
        if let Some(cookies) = msg_guard.get("cookies")
            && let Some(cookies_obj) = cookies.as_object()
        {
            for (name, cookie_value) in cookies_obj {
                Self::append_response_cookie(&mut headers, name, cookie_value)?;
            }
        }

        // Prepare response body
        let body = if let Some(payload) = msg_guard.get("payload") {
            self.serialize_payload(payload, &mut headers).await?
        } else {
            Vec::new()
        };

        // Create response
        let response = HttpResponse { status_code, headers, body: body.clone() };

        // Send response through global registry
        if let Some(engine) = self.engine() {
            let result =
                match engine.request_sessions().take::<crate::runtime::http_registry::HttpRequestSession>(&msg_id) {
                    Some(session) => session.respond(response),
                    None => Err(response),
                };
            match result {
                Ok(()) => {
                    log::info!(
                        "HTTP out: Sent response {} with {} bytes for message {}",
                        status_code,
                        body.len(),
                        msg_id
                    );
                }
                Err(_) => {
                    log::warn!("HTTP out: Failed to send response for message {msg_id} - no handler found");
                }
            }
        } else {
            log::error!("HTTP out: No engine available for response registry");
        }

        Ok(())
    }

    fn insert_response_header(headers: &mut HeaderMap, name: &str, value: &str) -> crate::Result<()> {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
            crate::EdgelinkError::InvalidOperation(format!("Invalid HTTP response header name: {error}"))
        })?;
        let value = HeaderValue::from_str(value).map_err(|error| {
            crate::EdgelinkError::InvalidOperation(format!("Invalid HTTP response header value for '{name}': {error}"))
        })?;

        if name == CONTENT_LENGTH || name == TRANSFER_ENCODING {
            return Ok(());
        }

        headers.insert(name, value);
        Ok(())
    }

    fn append_response_cookie(headers: &mut HeaderMap, name: &str, cookie: &Variant) -> crate::Result<()> {
        let Some(cookie) = Self::serialize_response_cookie(name, cookie)? else {
            return Ok(());
        };
        let value = HeaderValue::from_str(&cookie).map_err(|error| {
            crate::EdgelinkError::InvalidOperation(format!("Invalid HTTP response cookie: {error}"))
        })?;
        headers.append(SET_COOKIE, value);
        Ok(())
    }

    fn serialize_response_cookie(name: &str, cookie: &Variant) -> crate::Result<Option<String>> {
        let (value, cookie_obj) = match cookie {
            Variant::String(value) => (value.as_str(), None),
            Variant::Object(cookie_obj) => {
                (cookie_obj.get("value").and_then(|value| value.as_str()).unwrap_or(""), Some(cookie_obj))
            }
            _ => return Ok(None),
        };

        // RFC 6265 cookie names use the same token grammar as HTTP field names.
        HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
            crate::EdgelinkError::InvalidOperation(format!("Invalid HTTP response cookie name: {error}"))
        })?;

        let mut cookie_parts = vec![format!("{name}={}", Self::encode_cookie_value(value)?)];
        if let Some(cookie_obj) = cookie_obj {
            if let Some(domain) = cookie_obj.get("domain").and_then(|value| value.as_str()) {
                Self::validate_cookie_attribute("Domain", domain)?;
                cookie_parts.push(format!("Domain={domain}"));
            }
            if let Some(path) = cookie_obj.get("path").and_then(|value| value.as_str()) {
                Self::validate_cookie_attribute("Path", path)?;
                cookie_parts.push(format!("Path={path}"));
            }
            if let Some(max_age) =
                cookie_obj.get("maxAge").and_then(|value| value.as_number()).and_then(|number| number.as_u64())
            {
                cookie_parts.push(format!("Max-Age={max_age}"));
            }
            if cookie_obj.get("httpOnly").and_then(|value| value.as_bool()).unwrap_or(false) {
                cookie_parts.push("HttpOnly".to_string());
            }
            if cookie_obj.get("secure").and_then(|value| value.as_bool()).unwrap_or(false) {
                cookie_parts.push("Secure".to_string());
            }
        }

        Ok(Some(cookie_parts.join("; ")))
    }

    fn validate_cookie_attribute(name: &str, value: &str) -> crate::Result<()> {
        if value.bytes().any(|byte| byte.is_ascii_control() || byte == b';') {
            return Err(crate::EdgelinkError::InvalidOperation(format!(
                "Invalid character in HTTP response cookie {name} attribute"
            ))
            .into());
        }
        Ok(())
    }

    fn encode_cookie_value(value: &str) -> crate::Result<String> {
        if value.bytes().any(|byte| byte.is_ascii_control()) {
            return Err(crate::EdgelinkError::InvalidOperation(
                "Invalid control character in HTTP response cookie value".to_string(),
            )
            .into());
        }

        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let mut encoded = String::with_capacity(value.len());
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric()
                || matches!(byte, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')')
            {
                encoded.push(char::from(byte));
            } else {
                encoded.push('%');
                encoded.push(char::from(HEX[(byte >> 4) as usize]));
                encoded.push(char::from(HEX[(byte & 0x0f) as usize]));
            }
        }
        Ok(encoded)
    }

    async fn serialize_payload(&self, payload: &Variant, headers: &mut HeaderMap) -> crate::Result<Vec<u8>> {
        match payload {
            Variant::String(s) => {
                // Set content type if not already set
                if !headers.contains_key(CONTENT_TYPE) {
                    headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
                }
                Ok(s.as_bytes().to_vec())
            }
            Variant::Array(arr) => {
                // Check if this is a buffer (array of numbers)
                if arr.iter().all(|v| v.as_number().is_some()) {
                    let bytes: Result<Vec<u8>, _> = arr
                        .iter()
                        .map(|v| {
                            v.as_number()
                                .and_then(|n| n.as_u64())
                                .filter(|&n| n <= 255)
                                .map(|n| n as u8)
                                .ok_or("Invalid byte value")
                        })
                        .collect();

                    match bytes {
                        Ok(byte_vec) => {
                            if !headers.contains_key(CONTENT_TYPE) {
                                headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
                            }
                            Ok(byte_vec)
                        }
                        Err(_) => {
                            // Not a valid buffer, serialize as JSON
                            let json_value = Self::variant_to_json_value(payload);
                            let json_string = serde_json::to_string(&json_value)?;
                            if !headers.contains_key(CONTENT_TYPE) {
                                headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                            }
                            Ok(json_string.into_bytes())
                        }
                    }
                } else {
                    // Serialize as JSON
                    let json_value = Self::variant_to_json_value(payload);
                    let json_string = serde_json::to_string(&json_value)?;
                    if !headers.contains_key(CONTENT_TYPE) {
                        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                    }
                    Ok(json_string.into_bytes())
                }
            }
            Variant::Object(_) => {
                // Serialize as JSON
                let json_value = Self::variant_to_json_value(payload);
                let json_string = serde_json::to_string(&json_value)?;
                if !headers.contains_key(CONTENT_TYPE) {
                    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                }
                Ok(json_string.into_bytes())
            }
            Variant::Number(n) => {
                let s = n.to_string();
                if !headers.contains_key(CONTENT_TYPE) {
                    headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
                }
                Ok(s.into_bytes())
            }
            Variant::Bool(b) => {
                let s = b.to_string();
                if !headers.contains_key(CONTENT_TYPE) {
                    headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
                }
                Ok(s.into_bytes())
            }
            Variant::Null => Ok(Vec::new()),
            _ => {
                // For other types, convert to string
                let s = format!("{payload:?}");
                if !headers.contains_key(CONTENT_TYPE) {
                    headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
                }
                Ok(s.into_bytes())
            }
        }
    }

    fn variant_to_json_value(variant: &Variant) -> Value {
        match variant {
            Variant::Null => Value::Null,
            Variant::Bool(b) => Value::Bool(*b),
            Variant::Number(n) => Value::Number(n.clone()),
            Variant::String(s) => Value::String(s.clone()),
            Variant::Array(arr) => {
                let json_array: Vec<Value> = arr.iter().map(Self::variant_to_json_value).collect();
                Value::Array(json_array)
            }
            Variant::Object(obj) => {
                let mut json_obj = serde_json::Map::new();
                for (k, v) in obj {
                    json_obj.insert(k.clone(), Self::variant_to_json_value(v));
                }
                Value::Object(json_obj)
            }
            Variant::Bytes(bytes) => {
                // Convert bytes to array of numbers (like Node.js Buffer)
                let byte_array: Vec<Value> =
                    bytes.iter().map(|&b| Value::Number(serde_json::Number::from(b))).collect();
                Value::Array(byte_array)
            }
            Variant::Date(date) => Value::String(format!("{date:?}")),
            Variant::Regexp(regex) => Value::String(regex.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_headers_validate_names_and_values() {
        let mut headers = HeaderMap::new();
        assert!(HttpOutNode::insert_response_header(&mut headers, "two words", "value").is_err());
        assert!(HttpOutNode::insert_response_header(&mut headers, "X-Test", "\n").is_err());
        assert!(headers.is_empty());
    }

    #[test]
    fn response_headers_reserve_framing() {
        let mut headers = HeaderMap::new();
        HttpOutNode::insert_response_header(&mut headers, "Content-Length", "999").unwrap();
        HttpOutNode::insert_response_header(&mut headers, "transfer-encoding", "chunked").unwrap();
        HttpOutNode::insert_response_header(&mut headers, "X-Response", "allowed").unwrap();

        assert!(!headers.contains_key(CONTENT_LENGTH));
        assert!(!headers.contains_key(TRANSFER_ENCODING));
        assert_eq!(headers.get("x-response").unwrap(), "allowed");
    }

    #[test]
    fn response_cookies_use_separate_encoded_headers() {
        let mut headers = HeaderMap::new();
        HttpOutNode::append_response_cookie(&mut headers, "first", &Variant::String("one two".to_string())).unwrap();
        HttpOutNode::append_response_cookie(&mut headers, "second", &Variant::String("three;four".to_string()))
            .unwrap();

        let mut cookie = std::collections::BTreeMap::new();
        cookie.insert("value".to_string(), Variant::String("value".to_string()));
        cookie.insert("domain".to_string(), Variant::String("example.test".to_string()));
        cookie.insert("path".to_string(), Variant::String("/api".to_string()));
        cookie.insert("maxAge".to_string(), Variant::Number(serde_json::Number::from(60)));
        cookie.insert("httpOnly".to_string(), Variant::Bool(true));
        cookie.insert("secure".to_string(), Variant::Bool(true));
        HttpOutNode::append_response_cookie(&mut headers, "third", &Variant::Object(cookie.into_iter().collect()))
            .unwrap();

        let cookies = headers.get_all(SET_COOKIE).iter().map(|value| value.to_str().unwrap()).collect::<Vec<_>>();
        assert_eq!(
            cookies,
            [
                "first=one%20two",
                "second=three%3Bfour",
                "third=value; Domain=example.test; Path=/api; Max-Age=60; HttpOnly; Secure"
            ]
        );
        assert!(
            HttpOutNode::append_response_cookie(&mut headers, "unsafe\r\nname", &Variant::String("value".to_string()))
                .is_err()
        );
        assert!(HttpOutNode::append_response_cookie(&mut headers, "safe", &Variant::String("\n".to_string())).is_err());

        let mut unsafe_cookie = std::collections::BTreeMap::new();
        unsafe_cookie.insert("value".to_string(), Variant::String("value".to_string()));
        unsafe_cookie.insert("path".to_string(), Variant::String("/path;extra".to_string()));
        assert!(
            HttpOutNode::append_response_cookie(
                &mut headers,
                "safe",
                &Variant::Object(unsafe_cookie.into_iter().collect())
            )
            .is_err()
        );
    }
}

#[async_trait::async_trait]
impl FlowNodeBehavior for HttpOutNode {
    fn get_base(&self) -> &BaseFlowNodeState {
        &self.base
    }

    async fn run(self: Arc<Self>, stop_token: CancellationToken) {
        while !stop_token.is_cancelled() {
            let self_clone = self.clone();
            let stop_token_clone = stop_token.clone();
            with_uow(self_clone.as_ref(), stop_token_clone.clone(), |node, msg| async move {
                if let Err(e) = node.handle_response(msg).await {
                    log::error!("HTTP out: Error handling response: {e}");
                }
                Ok(())
            })
            .await;
        }

        log::info!("HTTP out: Node stopped");
    }
}
