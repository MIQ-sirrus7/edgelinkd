use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, watch};
use tokio_util::sync::CancellationToken;

use serde::Deserialize;

use crate::runtime::flow::Flow;
use crate::runtime::nodes::*;
use edgelink_macro::*;

const MAX_TCP_SERVER_CONNECTIONS: usize = 32;
const TCP_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const TCP_SERVER_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

#[derive(Debug)]
struct TcpConnection {
    writer: Mutex<OwnedWriteHalf>,
    activity: Option<watch::Sender<()>>,
}

impl TcpConnection {
    fn client(stream: TcpStream) -> Arc<Self> {
        let (_reader, writer) = stream.into_split();
        Arc::new(Self { writer: Mutex::new(writer), activity: None })
    }

    fn server(stream: TcpStream) -> (Arc<Self>, OwnedReadHalf, watch::Receiver<()>) {
        let (reader, writer) = stream.into_split();
        let (activity, activity_rx) = watch::channel(());
        (Arc::new(Self { writer: Mutex::new(writer), activity: Some(activity) }), reader, activity_rx)
    }

    async fn write(&self, data: &[u8], close: bool) -> io::Result<()> {
        if let Some(activity) = &self.activity {
            let _ = activity.send(());
        }
        let mut writer = self.writer.lock().await;
        let write = async {
            writer.write_all(data).await?;
            writer.flush().await?;
            if close {
                writer.shutdown().await?;
            }
            Ok::<(), io::Error>(())
        };
        if cfg!(feature = "hardened") {
            tokio::time::timeout(TCP_WRITE_TIMEOUT, write)
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TCP write timed out"))??;
        } else {
            write.await?;
        }

        if let Some(activity) = &self.activity {
            let _ = activity.send(());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
enum TcpOutMode {
    #[serde(rename = "client")]
    #[default]
    Client,
    #[serde(rename = "reply")]
    Reply,
    #[serde(rename = "server")]
    Server,
}

#[derive(Debug)]
#[flow_node("tcp out", red_name = "tcpout")]
struct TcpOutNode {
    base: BaseFlowNodeState,
    config: TcpOutNodeConfig,
    connections: Arc<Mutex<HashMap<String, Arc<TcpConnection>>>>,
}

impl TcpOutNode {
    fn build(
        _flow: &Flow,
        state: BaseFlowNodeState,
        config: &RedFlowNodeConfig,
        _options: Option<&config::Config>,
    ) -> crate::Result<Box<dyn FlowNodeBehavior>> {
        let tcp_config = TcpOutNodeConfig::deserialize(&config.rest)?;
        let node = TcpOutNode { base: state, config: tcp_config, connections: Arc::new(Mutex::new(HashMap::new())) };
        Ok(Box::new(node))
    }
}

#[derive(Deserialize, Debug)]
struct TcpOutNodeConfig {
    /// Host to connect to (client mode)
    host: Option<String>,

    /// Port to connect to (client mode) or bind to (server mode)
    #[serde(deserialize_with = "crate::runtime::model::json::deser::str_to_option_u16")]
    port: Option<u16>,

    /// Whether to use base64 encoding
    #[serde(default)]
    base64: bool,

    /// Whether to close connection after sending (for client mode)
    #[serde(default)]
    doend: bool,

    /// Mode: client, reply, or server
    #[serde(default, rename = "beserver")]
    mode: TcpOutMode,
}

impl TcpOutNode {
    async fn monitor_server_connection(
        connections: Arc<Mutex<HashMap<String, Arc<TcpConnection>>>>,
        connection_id: String,
        mut reader: OwnedReadHalf,
        mut activity: watch::Receiver<()>,
        stop_token: CancellationToken,
    ) {
        let idle_timeout = tokio::time::sleep(TCP_SERVER_IDLE_TIMEOUT);
        tokio::pin!(idle_timeout);
        let mut discard = [0u8; 1024];

        loop {
            tokio::select! {
                _ = stop_token.cancelled() => break,
                result = reader.read(&mut discard) => {
                    match result {
                        Ok(0) => break,
                        Ok(_) => idle_timeout.as_mut().reset(tokio::time::Instant::now() + TCP_SERVER_IDLE_TIMEOUT),
                        Err(error) => {
                            log::debug!("TCP out: Connection {connection_id} closed while monitoring: {error}");
                            break;
                        }
                    }
                }
                changed = activity.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    idle_timeout.as_mut().reset(tokio::time::Instant::now() + TCP_SERVER_IDLE_TIMEOUT);
                }
                _ = &mut idle_timeout, if cfg!(feature = "hardened") => {
                    log::info!("TCP out: Closing idle connection {connection_id}");
                    break;
                }
            }
        }

        connections.lock().await.remove(&connection_id);
    }

    async fn get_payload_bytes(&self, payload: &Variant) -> crate::Result<Vec<u8>> {
        match payload {
            Variant::String(s) => {
                if self.config.base64 {
                    base64::Engine::decode(&base64::engine::general_purpose::STANDARD, s).map_err(|e| {
                        crate::EdgelinkError::InvalidOperation(format!("Invalid base64 payload: {e}")).into()
                    })
                } else {
                    Ok(s.as_bytes().to_vec())
                }
            }
            Variant::Array(arr) => {
                // Convert array of numbers to bytes (Node.js Buffer format)
                let mut bytes = Vec::new();
                for item in arr {
                    if let Some(num) = item.as_number() {
                        if let Some(b) = num.as_u64() {
                            if b <= 255 {
                                bytes.push(b as u8);
                            } else {
                                return Err(crate::EdgelinkError::InvalidOperation(
                                    "Array contains numbers > 255".to_string(),
                                )
                                .into());
                            }
                        } else {
                            return Err(crate::EdgelinkError::InvalidOperation(
                                "Array contains non-integer numbers".to_string(),
                            )
                            .into());
                        }
                    } else {
                        return Err(crate::EdgelinkError::InvalidOperation(
                            "Array contains non-numeric items".to_string(),
                        )
                        .into());
                    }
                }
                Ok(bytes)
            }
            _ => {
                // Convert other types to string and then bytes
                let s = format!("{payload:?}");
                Ok(s.into_bytes())
            }
        }
    }

    async fn process_client_message(&self, msg: MsgHandle, _stop_token: CancellationToken) -> crate::Result<()> {
        let msg_guard = msg.read().await;

        if !msg_guard.contains("payload") {
            log::warn!("TCP out: No payload to send");
            return Ok(());
        }

        let payload = msg_guard.get("payload").unwrap();
        let data = self.get_payload_bytes(payload).await?;

        let host = self.config.host.as_deref().unwrap_or("localhost");
        let port = self.config.port.unwrap_or(0);

        if port == 0 {
            return Err(
                crate::EdgelinkError::InvalidOperation("Port must be specified for client mode".to_string()).into()
            );
        }

        let remote_addr = format!("{host}:{port}");
        let connection_key = remote_addr.clone();

        // Get or create connection
        let stream = {
            let mut connections = self.connections.lock().await;
            if let Some(existing_stream) = connections.get(&connection_key) {
                existing_stream.clone()
            } else {
                match TcpStream::connect(&remote_addr).await {
                    Ok(new_stream) => {
                        let connection = TcpConnection::client(new_stream);
                        connections.insert(connection_key.clone(), connection.clone());
                        log::info!("TCP out: Connected to {remote_addr}");
                        connection
                    }
                    Err(e) => {
                        return Err(crate::EdgelinkError::InvalidOperation(format!(
                            "Failed to connect to {remote_addr}: {e}"
                        ))
                        .into());
                    }
                }
            }
        };

        // Send data
        if let Err(error) = stream.write(&data, self.config.doend).await {
            let mut connections = self.connections.lock().await;
            connections.remove(&connection_key);
            return Err(crate::EdgelinkError::InvalidOperation(format!("Failed to send data: {error}")).into());
        }
        if self.config.doend {
            let mut connections = self.connections.lock().await;
            connections.remove(&connection_key);
        }

        Ok(())
    }

    async fn process_reply_message(&self, msg: MsgHandle, _stop_token: CancellationToken) -> crate::Result<()> {
        let msg_guard = msg.read().await;

        // Check for session information
        let session_id = if let Some(session) = msg_guard.get("_session") {
            if let Some(session_obj) = session.as_object() {
                if let Some(session_type) = session_obj.get("type") {
                    if session_type.as_str() == Some("tcp") {
                        session_obj.get("id").and_then(|id| id.as_str()).map(|s| s.to_string())
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        if session_id.is_none() {
            log::warn!("TCP out: Reply mode requires _session information");
            return Ok(());
        }

        let session_id = session_id.unwrap();
        if let Some(engine) = self.engine()
            && let Some(session) = engine.request_sessions().get::<super::tcp_session::TcpSession>(&session_id)
        {
            if msg_guard.get("reset").is_some_and(|value| value.as_bool() == Some(true) || value.as_str().is_some()) {
                engine.request_sessions().remove(&session_id);
                return Ok(());
            }
            if let Some(payload) = msg_guard.get("payload") {
                let data = self.get_payload_bytes(payload).await?;
                tokio::select! {
                    _ = session.cancel.cancelled() => return Err(crate::EdgelinkError::InvalidOperation("TCP session closed".into()).into()),
                    result = session.sender.send(data) => result.map_err(|_| crate::EdgelinkError::InvalidOperation("TCP session closed".into()))?,
                }
            }
            return Ok(());
        }

        // Check for reset command
        if let Some(reset) = msg_guard.get("reset")
            && (reset.as_bool().unwrap_or(false) || reset.as_str().is_some())
        {
            let mut connections = self.connections.lock().await;
            connections.remove(&session_id);
            log::info!("TCP out: Connection {session_id} reset");
            return Ok(());
        }

        if !msg_guard.contains("payload") {
            log::warn!("TCP out: No payload to send in reply mode");
            return Ok(());
        }

        let payload = msg_guard.get("payload").unwrap();
        let data = self.get_payload_bytes(payload).await?;

        // Find the connection by session ID
        let stream = {
            let connections = self.connections.lock().await;
            connections.get(&session_id).cloned()
        };

        if let Some(stream) = stream {
            if let Err(error) = stream.write(&data, false).await {
                log::error!("TCP out: Failed to send reply: {error}");
                let mut connections = self.connections.lock().await;
                connections.remove(&session_id);
            }
        } else {
            log::warn!("TCP out: Connection {session_id} not found for reply");
        }

        Ok(())
    }

    async fn process_server_message(&self, msg: MsgHandle, _stop_token: CancellationToken) -> crate::Result<()> {
        let msg_guard = msg.read().await;

        if !msg_guard.contains("payload") {
            log::warn!("TCP out: No payload to send in server mode");
            return Ok(());
        }

        let payload = msg_guard.get("payload").unwrap();
        let data = self.get_payload_bytes(payload).await?;

        // Send to all connected clients
        let connections = {
            let connections = self.connections.lock().await;
            connections.clone()
        };

        let mut failed_connections = Vec::new();

        for (connection_id, stream) in connections {
            if let Err(error) = stream.write(&data, self.config.doend).await {
                log::warn!("TCP out: Failed to send to connection {connection_id}: {error}");
                failed_connections.push(connection_id);
            } else if self.config.doend {
                failed_connections.push(connection_id);
            }
        }

        // Remove failed connections
        if !failed_connections.is_empty() {
            let mut connections = self.connections.lock().await;
            for connection_id in failed_connections {
                connections.remove(&connection_id);
            }
        }

        Ok(())
    }
}

#[async_trait::async_trait]
impl FlowNodeBehavior for TcpOutNode {
    fn get_base(&self) -> &BaseFlowNodeState {
        &self.base
    }

    async fn run(self: Arc<Self>, stop_token: CancellationToken) {
        match self.config.mode {
            TcpOutMode::Server => {
                // Start server and handle incoming connections
                let bind_addr =
                    format!("{}:{}", self.config.host.as_deref().unwrap_or("0.0.0.0"), self.config.port.unwrap_or(0));

                match TcpListener::bind(&bind_addr).await {
                    Ok(listener) => {
                        let actual_addr = listener.local_addr().unwrap_or_else(|_| bind_addr.parse().unwrap());
                        log::info!("TCP out: Server listening on {actual_addr}");

                        let connection_counter = Arc::new(tokio::sync::Mutex::new(0u64));

                        tokio::spawn({
                            let self_clone = self.clone();
                            let stop_token_clone = stop_token.clone();

                            async move {
                                loop {
                                    tokio::select! {
                                        _ = stop_token_clone.cancelled() => {
                                            log::debug!("TCP out: Server accept loop cancelled");
                                            break;
                                        }
                                        accept_result = listener.accept() => {
                                            match accept_result {
                                                Ok((stream, remote_addr)) => {
                                                    let at_capacity = cfg!(feature = "hardened") && self_clone.connections.lock().await.len()
                                                        >= MAX_TCP_SERVER_CONNECTIONS;
                                                    if at_capacity {
                                                        continue;
                                                    }

                                                    let mut counter = connection_counter.lock().await;
                                                    *counter += 1;
                                                    let session_id =
                                                        format!("tcp_out_server_{}_{}", actual_addr.port(), *counter);
                                                    drop(counter);

                                                    log::info!(
                                                        "TCP out: New connection from {remote_addr} ({session_id})"
                                                    );

                                                    let (connection, reader, activity) = TcpConnection::server(stream);
                                                    let mut connections = self_clone.connections.lock().await;
                                                    connections.insert(session_id.clone(), connection);
                                                    drop(connections);

                                                    tokio::spawn(Self::monitor_server_connection(
                                                        self_clone.connections.clone(),
                                                        session_id,
                                                        reader,
                                                        activity,
                                                        stop_token_clone.clone(),
                                                    ));
                                                }
                                                Err(e) => {
                                                    log::error!("TCP out: Failed to accept connection: {e}");
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        });

                        // Process messages
                        while !stop_token.is_cancelled() {
                            let self_clone = self.clone();
                            let stop_token_clone = stop_token.clone();
                            with_uow(self_clone.as_ref(), stop_token_clone.clone(), |node, msg| async move {
                                node.process_server_message(msg, stop_token_clone).await
                            })
                            .await;
                        }
                    }
                    Err(e) => {
                        log::error!("TCP out: Cannot bind to {bind_addr}: {e}");
                    }
                }
            }
            TcpOutMode::Client => {
                while !stop_token.is_cancelled() {
                    let self_clone = self.clone();
                    let stop_token_clone = stop_token.clone();
                    with_uow(self_clone.as_ref(), stop_token_clone.clone(), |node, msg| async move {
                        node.process_client_message(msg, stop_token_clone).await
                    })
                    .await;
                }
            }
            TcpOutMode::Reply => {
                while !stop_token.is_cancelled() {
                    let self_clone = self.clone();
                    let stop_token_clone = stop_token.clone();
                    with_uow(self_clone.as_ref(), stop_token_clone.clone(), |node, msg| async move {
                        node.process_reply_message(msg, stop_token_clone).await
                    })
                    .await;
                }
            }
        }

        log::info!("TCP out: Node stopped");
    }
}
