use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::runtime::flow::Flow;
use crate::runtime::http_registry::HttpResponse;
use crate::runtime::nodes::*;
use edgelink_macro::*;

struct ParsedRequest {
    method: String,
    path: String,
    query: Option<Map<String, Value>>,
    headers: Map<String, Value>,
    body: Option<Vec<u8>>,
}

async fn read_head_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    remaining: &mut u64,
) -> Result<String, u16> {
    let mut line = String::new();
    let len = reader.take(*remaining).read_line(&mut line).await.map_err(|_| 400u16)?;
    *remaining -= len as u64;
    if !line.ends_with('\n') {
        return Err(if *remaining == 0 { 431 } else { 400 });
    }
    Ok(line)
}

async fn append_body<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    len: u64,
    limit: u64,
    data: &mut Vec<u8>,
) -> Result<(), u16> {
    if len > limit.saturating_sub(data.len() as u64) {
        return Err(413);
    }
    let read = reader.take(len).read_to_end(data).await.map_err(|_| 400u16)?;
    if read as u64 != len {
        return Err(400);
    }
    Ok(())
}

async fn read_chunks<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    limit: u64,
    body: &mut Vec<u8>,
) -> Result<(), u16> {
    loop {
        let line = read_head_line(reader, &mut 8192).await?;
        let digits = line.trim_end().split(';').next().unwrap_or("");
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(400);
        }
        let len = u64::from_str_radix(digits, 16).map_err(|_| 400u16)?;
        if len == 0 {
            let mut trailer_budget = 16 * 1024;
            loop {
                let trailer = read_head_line(reader, &mut trailer_budget).await?;
                if trailer == "\r\n" {
                    return Ok(());
                }
                if !trailer.contains(':') {
                    return Err(400);
                }
            }
        }
        append_body(reader, len, limit, body).await?;
        let mut ending = [0; 2];
        reader.read_exact(&mut ending).await.map_err(|_| 400u16)?;
        if &ending != b"\r\n" {
            return Err(400);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
enum HttpMethod {
    #[default]
    Get,
    Post,
    Put,
    Delete,
    Patch,
    Options,
    Head,
}

impl HttpMethod {
    fn as_str(&self) -> &'static str {
        match self {
            HttpMethod::Get => "GET",
            HttpMethod::Post => "POST",
            HttpMethod::Put => "PUT",
            HttpMethod::Delete => "DELETE",
            HttpMethod::Patch => "PATCH",
            HttpMethod::Options => "OPTIONS",
            HttpMethod::Head => "HEAD",
        }
    }

    fn from_str(s: &str) -> Option<Self> {
        match s.to_uppercase().as_str() {
            "GET" => Some(HttpMethod::Get),
            "POST" => Some(HttpMethod::Post),
            "PUT" => Some(HttpMethod::Put),
            "DELETE" => Some(HttpMethod::Delete),
            "PATCH" => Some(HttpMethod::Patch),
            "OPTIONS" => Some(HttpMethod::Options),
            "HEAD" => Some(HttpMethod::Head),
            _ => None,
        }
    }
}

#[derive(Debug)]
#[flow_node("http in", red_name = "httpin")]
struct HttpInNode {
    base: BaseFlowNodeState,
    config: HttpInNodeConfig,
    max_body_bytes: u64,
}

impl HttpInNode {
    fn build(
        _flow: &Flow,
        state: BaseFlowNodeState,
        config: &RedFlowNodeConfig,
        options: Option<&config::Config>,
    ) -> crate::Result<Box<dyn FlowNodeBehavior>> {
        let http_config = HttpInNodeConfig::deserialize(&config.rest)?;

        let max_body_bytes = match options.map(|cfg| cfg.get::<u64>("runtime.nodes.http_in.max_body_bytes")).transpose()
        {
            Ok(None | Some(0)) | Err(config::ConfigError::NotFound(_)) => 5 * 1024 * 1024,
            Ok(Some(bytes)) => bytes,
            Err(error) => return Err(error.into()),
        };
        let node = HttpInNode { base: state, config: http_config, max_body_bytes };
        Ok(Box::new(node))
    }
}

#[allow(dead_code)]
#[derive(Deserialize, Debug, Clone)]
struct HttpInNodeConfig {
    /// URL path for the HTTP endpoint
    url: String,

    /// HTTP method
    #[serde(default)]
    method: HttpMethod,

    /// Whether to enable file upload support
    #[serde(default)]
    upload: bool,

    /// Swagger documentation reference
    #[serde(rename = "swaggerDoc")]
    swagger_doc: Option<String>,

    /// Server port (optional, defaults to 1880)
    #[serde(default = "default_port")]
    port: u16,

    /// Server host (optional, defaults to "0.0.0.0")
    #[serde(default = "default_host")]
    host: String,
}

fn default_port() -> u16 {
    1880
}

fn default_host() -> String {
    "0.0.0.0".to_string()
}

impl HttpInNode {
    #[allow(clippy::too_many_arguments)]
    async fn create_request_message(
        &self,
        method: &str,
        path: &str,
        query: Option<Map<String, Value>>,
        headers: Map<String, Value>,
        body: Option<Vec<u8>>,
        remote_addr: Option<String>,
        msg_id: String,
    ) -> MsgHandle {
        let mut msg_body = std::collections::BTreeMap::new();

        // Generate message ID
        msg_body.insert("_msgid".to_string(), Variant::String(msg_id.clone()));

        // Create request object
        let mut req = std::collections::BTreeMap::new();

        // Add method and URL
        req.insert("method".to_string(), Variant::String(method.to_string()));
        req.insert("url".to_string(), Variant::String(path.to_string()));
        req.insert("originalUrl".to_string(), Variant::String(path.to_string()));
        req.insert("path".to_string(), Variant::String(path.to_string()));

        // Add headers
        let headers_variant = Self::json_value_to_variant(Value::Object(headers.clone()));
        req.insert("headers".to_string(), headers_variant);

        // Add query parameters or body based on method
        if matches!(self.config.method, HttpMethod::Get) {
            if let Some(query_params) = query {
                let query_variant = Self::json_value_to_variant(Value::Object(query_params));
                msg_body.insert("payload".to_string(), query_variant.clone());
                req.insert("query".to_string(), query_variant);
            } else {
                msg_body.insert("payload".to_string(), Variant::Object(std::collections::BTreeMap::new()));
                req.insert("query".to_string(), Variant::Object(std::collections::BTreeMap::new()));
            }
        } else {
            // For POST, PUT, PATCH, DELETE - use body as payload
            let payload = if let Some(body_bytes) = body {
                if let Ok(json_str) = String::from_utf8(body_bytes.clone()) {
                    // Try to parse as JSON
                    match serde_json::from_str::<Value>(&json_str) {
                        Ok(json_val) => Self::json_value_to_variant(json_val),
                        Err(_) => {
                            // If not JSON, check content type
                            if self.is_text_content(&headers) {
                                Variant::String(json_str)
                            } else {
                                // Return as buffer (array of bytes)
                                let bytes: Vec<Variant> =
                                    body_bytes.iter().map(|&b| Variant::Number(serde_json::Number::from(b))).collect();
                                Variant::Array(bytes)
                            }
                        }
                    }
                } else {
                    // Binary data - return as buffer
                    let bytes: Vec<Variant> =
                        body_bytes.iter().map(|&b| Variant::Number(serde_json::Number::from(b))).collect();
                    Variant::Array(bytes)
                }
            } else {
                Variant::String(String::new())
            };
            msg_body.insert("payload".to_string(), payload);
        }

        // Add remote address if available
        if let Some(addr) = remote_addr {
            req.insert("ip".to_string(), Variant::String(addr.clone()));
            req.insert("hostname".to_string(), Variant::String(addr));
        }

        req.insert("protocol".to_string(), Variant::String("http".to_string()));

        msg_body.insert("req".to_string(), Variant::Object(req));

        // Create response placeholder that will be used by http out node
        let mut res = std::collections::BTreeMap::new();
        res.insert("_msgid".to_string(), Variant::String(msg_id));
        res.insert("_node_id".to_string(), Variant::String(self.base.id.to_string()));
        res.insert("statusCode".to_string(), Variant::Number(serde_json::Number::from(200)));
        msg_body.insert("res".to_string(), Variant::Object(res));

        MsgHandle::with_properties(msg_body)
    }

    fn is_text_content(&self, headers: &Map<String, Value>) -> bool {
        if let Some(content_type) = headers.get("content-type")
            && let Some(ct_str) = content_type.as_str()
        {
            let ct_lower = ct_str.to_lowercase();
            return ct_lower.starts_with("text/")
                || ct_lower.starts_with("application/json")
                || ct_lower.starts_with("application/xml")
                || ct_lower.contains("charset");
        }
        false
    }

    fn json_value_to_variant(value: Value) -> Variant {
        match value {
            Value::Null => Variant::Null,
            Value::Bool(b) => Variant::Bool(b),
            Value::Number(n) => Variant::Number(n),
            Value::String(s) => Variant::String(s),
            Value::Array(arr) => {
                let variants: Vec<Variant> = arr.into_iter().map(Self::json_value_to_variant).collect();
                Variant::Array(variants)
            }
            Value::Object(obj) => {
                let mut map = std::collections::BTreeMap::new();
                for (k, v) in obj {
                    map.insert(k, Self::json_value_to_variant(v));
                }
                Variant::Object(map)
            }
        }
    }

    fn parse_query_string(query: &str) -> Map<String, Value> {
        let mut params = Map::new();
        for pair in query.split('&') {
            if let Some((key, value)) = pair.split_once('=') {
                let key = urlencoding::decode(key).unwrap_or_else(|_| key.into());
                let value = urlencoding::decode(value).unwrap_or_else(|_| value.into());
                params.insert(key.to_string(), Value::String(value.to_string()));
            } else if !pair.is_empty() {
                let key = urlencoding::decode(pair).unwrap_or_else(|_| pair.into());
                params.insert(key.to_string(), Value::String(String::new()));
            }
        }
        params
    }

    async fn read_request(&self, stream: &mut TcpStream) -> Result<ParsedRequest, u16> {
        let mut reader = BufReader::new(stream);
        let mut remaining = if cfg!(feature = "hardened") { 16 * 1024 } else { u64::MAX };
        let request_line = read_head_line(&mut reader, &mut remaining).await?;
        let mut line = request_line.split_whitespace();
        let method = line.next().ok_or(400u16)?.to_owned();
        let target = line.next().ok_or(400u16)?;
        if line.next().is_none() {
            return Err(400);
        }
        let (path, query) =
            target.split_once('?').map_or((target, None), |(p, q)| (p, Some(Self::parse_query_string(q))));
        if !self.path_matches(path) || !self.method_matches(&method) {
            return Err(404);
        }
        let mut headers = Map::new();
        let mut length = None;
        let mut chunked = false;
        loop {
            let line = read_head_line(&mut reader, &mut remaining).await?;
            if line == "\r\n" || line == "\n" {
                break;
            }
            let (name, value) = line.split_once(':').ok_or(400u16)?;
            let key = name.trim().to_ascii_lowercase();
            let value = value.trim();
            if key == "content-length" {
                if length.is_some() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(400);
                }
                length = Some(value.parse::<u64>().map_err(|_| 400u16)?);
            }
            if key == "transfer-encoding" {
                if chunked || !value.eq_ignore_ascii_case("chunked") {
                    return Err(501);
                }
                chunked = true;
            }
            headers.insert(key, Value::String(value.to_owned()));
        }
        if chunked && length.is_some() {
            return Err(400);
        }
        let media_type =
            headers.get("content-type").and_then(Value::as_str).unwrap_or("").split(';').next().unwrap_or("").trim();
        let restricted = cfg!(feature = "hardened")
            || media_type.eq_ignore_ascii_case("application/json")
            || media_type.eq_ignore_ascii_case("application/x-www-form-urlencoded");
        let limit = if restricted { self.max_body_bytes } else { u64::MAX };
        let mut bytes = Vec::new();
        if chunked {
            read_chunks(&mut reader, limit, &mut bytes).await?;
        } else if let Some(len) = length {
            append_body(&mut reader, len, limit, &mut bytes).await?;
        }
        let body = (!bytes.is_empty()).then_some(bytes);
        Ok(ParsedRequest { method, path: path.to_owned(), query, headers, body })
    }

    async fn handle_http_request(&self, mut stream: TcpStream, stop_token: CancellationToken) {
        let remote_addr = stream.peer_addr().ok().map(|addr| addr.to_string());
        let read = self.read_request(&mut stream);
        let request = tokio::select! {
            _ = stop_token.cancelled() => return,
            result = read => result,
            _ = tokio::time::sleep(std::time::Duration::from_secs(30)), if cfg!(feature = "hardened") => Err(408),
        };
        let ParsedRequest { method, path, query, headers, body } = match request {
            Ok(request) => request,
            Err(code) => {
                let text = axum::http::StatusCode::from_u16(code)
                    .ok()
                    .and_then(|s| s.canonical_reason())
                    .unwrap_or("Bad Request");
                self.send_http_response(
                    &mut stream,
                    HttpResponse { status_code: code, headers: Default::default(), body: text.as_bytes().to_vec() },
                )
                .await;
                return;
            }
        };

        // Generate unique message ID for this request
        let msg_id = format!(
            "{}_{}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
            std::ptr::addr_of!(self) as usize
        );

        // Create response channel and register with global registry
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        if let Some(engine) = self.engine() {
            if let Err(error) = engine
                .request_sessions()
                .register(msg_id.clone(), Arc::new(crate::runtime::http_registry::HttpRequestSession::new(response_tx)))
            {
                log::error!("HTTP session registration failed: {error}");
                return;
            }
        } else {
            log::error!("HTTP in: No engine available for response registry");
            let response = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 21\r\n\r\nInternal Server Error";
            let _ = stream.write_all(response.as_bytes()).await;
            return;
        }

        // Also unregister if this request task is aborted while awaiting I/O.
        let session_engine = self.engine();
        let _registration =
            session_engine.as_ref().map(|engine| engine.request_sessions().registration(msg_id.clone()));

        // Create and send message
        let msg = self
            .create_request_message(&method, &path, query, headers, body, remote_addr.clone(), msg_id.clone())
            .await;

        log::info!("HTTP in: {method} {path} from {remote_addr:?}");

        // Send message to flow
        if let Err(e) = self.fan_out_one(Envelope { port: 0, msg }, stop_token.clone()).await {
            log::error!("HTTP in: Failed to send message: {e}");
            if let Some(engine) = self.engine() {
                engine.request_sessions().remove(&msg_id);
            }
            let response = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 21\r\n\r\nInternal Server Error";
            let _ = stream.write_all(response.as_bytes()).await;
            return;
        }

        // Wait for response with timeout
        let response = tokio::select! {
            _ = stop_token.cancelled() => {
                log::debug!("HTTP in: Request cancelled");
                if let Some(engine) = self.engine() {
                    engine.request_sessions().remove(&msg_id);
                }
                return;
            }
            result = response_rx => {
                match result {
                    Ok(response) => response,
                    Err(_) => {
                        // The response capability was closed before replying.
                        HttpResponse {
                            status_code: 503,
                            headers: HashMap::new(),
                            body: b"Service Unavailable".to_vec(),
                        }
                    }
                }
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {
                // Timeout
                log::warn!("HTTP in: Response timeout for {msg_id}");
                HttpResponse {
                    status_code: 504,
                    headers: HashMap::new(),
                    body: b"Gateway Timeout".to_vec(),
                }
            }
        };

        // Clean up response handler from global registry
        if let Some(engine) = self.engine() {
            engine.request_sessions().remove(&msg_id);
        }

        // Send HTTP response
        self.send_http_response(&mut stream, response).await;
    }

    fn path_matches(&self, request_path: &str) -> bool {
        if self.config.url.is_empty() {
            return true;
        }

        let config_path = if self.config.url.starts_with('/') {
            &self.config.url
        } else {
            return request_path.contains(&self.config.url);
        };

        // Exact match or prefix match
        request_path == config_path || request_path.starts_with(&format!("{config_path}/"))
    }

    fn method_matches(&self, request_method: &str) -> bool {
        HttpMethod::from_str(request_method) == Some(self.config.method)
    }

    async fn send_http_response(&self, stream: &mut TcpStream, response: HttpResponse) {
        let mut response_text =
            format!("HTTP/1.1 {} {}\r\n", response.status_code, self.status_text(response.status_code));

        // Add headers
        for (key, value) in &response.headers {
            response_text.push_str(&format!("{key}: {value}\r\n"));
        }

        // Add content length
        response_text.push_str(&format!("Content-Length: {}\r\n", response.body.len()));

        // End headers
        response_text.push_str("\r\n");

        // Send response headers
        if let Err(e) = stream.write_all(response_text.as_bytes()).await {
            log::error!("HTTP in: Failed to send response headers: {e}");
            return;
        }

        // Send response body
        if !response.body.is_empty()
            && let Err(e) = stream.write_all(&response.body).await
        {
            log::error!("HTTP in: Failed to send response body: {e}");
        }

        let _ = stream.flush().await;
    }

    fn status_text(&self, code: u16) -> &'static str {
        match code {
            200 => "OK",
            201 => "Created",
            204 => "No Content",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            500 => "Internal Server Error",
            502 => "Bad Gateway",
            503 => "Service Unavailable",
            504 => "Gateway Timeout",
            _ => "Unknown",
        }
    }
}

#[async_trait::async_trait]
impl FlowNodeBehavior for HttpInNode {
    fn get_base(&self) -> &BaseFlowNodeState {
        &self.base
    }

    async fn run(self: Arc<Self>, stop_token: CancellationToken) {
        let bind_addr = format!("{}:{}", self.config.host, self.config.port);

        match TcpListener::bind(&bind_addr).await {
            Ok(listener) => {
                let actual_addr = listener.local_addr().unwrap_or_else(|_| bind_addr.parse().unwrap());
                log::info!(
                    "HTTP in: Server listening on {} for {} {}",
                    actual_addr,
                    self.config.method.as_str(),
                    self.config.url
                );

                let slots = Arc::new(tokio::sync::Semaphore::new(32));
                loop {
                    tokio::select! {
                        _ = stop_token.cancelled() => {
                            log::debug!("HTTP in: Server stop token cancelled");
                            break;
                        }
                        accept_result = listener.accept() => {
                            match accept_result {
                                Ok((stream, _remote_addr)) => {
                                    let permit = if cfg!(feature = "hardened") {
                                        let Ok(permit) = slots.clone().try_acquire_owned() else { continue };
                                        Some(permit)
                                    } else { None };
                                    let self_clone = self.clone();
                                    let stop_token_clone = stop_token.clone();

                                    tokio::spawn(async move {
                                        let _permit = permit;
                                        let request = self_clone.handle_http_request(stream, stop_token_clone.clone());
                                        tokio::select! {
                                            _ = stop_token_clone.cancelled() => {},
                                            _ = request => {},
                                            _ = tokio::time::sleep(std::time::Duration::from_secs(120)), if cfg!(feature = "hardened") => {},
                                        }
                                    });
                                }
                                Err(e) => {
                                    log::error!("HTTP in: Failed to accept connection: {e}");
                                    break;
                                }
                            }
                        }
                    }
                }

                log::info!("HTTP in: Server stopped listening on {actual_addr}");
            }
            Err(e) => {
                log::error!("HTTP in: Cannot bind to {bind_addr}: {e}");
            }
        }
    }
}

#[cfg(test)]
mod body_tests {
    use super::*;
    #[tokio::test]
    async fn chunked_input_uses_the_decoded_body_budget() {
        let encoded = b"2\r\nhe\r\n3\r\nllo\r\n0\r\n\r\n";
        let mut body = Vec::new();
        read_chunks(&mut &encoded[..], 5, &mut body).await.unwrap();
        assert_eq!(body, b"hello");
        assert_eq!(read_chunks(&mut &encoded[..], 4, &mut Vec::new()).await, Err(413));
    }
}
