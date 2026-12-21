//! JumpServer Koko WebSocket 终端隧道
//!
//! 通过 Koko 组件的 WebSocket 接口建立字符终端会话:
//! - 端点:`wss://<host>/koko/ws/terminal/?token=<connection_token_id>`
//! - 子协议:`JMS-KOKO`
//! - 认证:Cookie(`jms_sessionid` + `X-JMS-ORG`)
//!
//! 消息信封为 JSON `{"id","type","data"}`:
//! - JumpServer v3/v4 的 Koko 使用 JSON 文本帧，`TERMINAL_DATA.data` 是原始字节（UTF-8 文本）；
//!   终端输出走 WebSocket 二进制帧（`TERMINAL_BINARY`）。
//! - JumpServer v5 的终端固定使用二进制信封协议
//!   `[0x01][type][u32 BE len][payload]`，连接后服务端以 `CONNECT` 命令信封开头。

#[cfg(test)]
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio_tungstenite::tungstenite::Message;

use crate::JmsError;

#[cfg(test)]
const B64: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::STANDARD;

// Koko 消息类型常量
pub const MSG_PING: &str = "PING";
pub const MSG_PONG: &str = "PONG";
pub const MSG_CONNECT: &str = "CONNECT";
pub const MSG_CLOSE: &str = "CLOSE";
pub const MSG_TERMINAL_INIT: &str = "TERMINAL_INIT";
pub const MSG_TERMINAL_DATA: &str = "TERMINAL_DATA";
pub const MSG_TERMINAL_RESIZE: &str = "TERMINAL_RESIZE";
pub const MSG_TERMINAL_SESSION: &str = "TERMINAL_SESSION";
pub const MSG_TERMINAL_ERROR: &str = "TERMINAL_ERROR";
pub const MSG_MESSAGE_NOTIFY: &str = "MESSAGE_NOTIFY";

// Koko v5 二进制信封协议常量
const ENVELOPE_VERSION: u8 = 0x01;
const ENVELOPE_TERMINAL_INPUT: u8 = 0x01;
const ENVELOPE_TERMINAL_OUTPUT: u8 = 0x02;
const ENVELOPE_TERMINAL_COMMAND: u8 = 0x03;
const ENVELOPE_ERROR: u8 = 0x04;
const ENVELOPE_TERMINAL_CREATE: u8 = 0x06;
const ENVELOPE_TERMINAL_CLOSE: u8 = 0x07;
const ENVELOPE_HEADER_SIZE: usize = 6;
const ENVELOPE_TERMINAL_ID_SIZE: usize = 4;

/// 构建二进制信封帧：[version(1B), type(1B), length(4B big-endian), payload...]
fn build_envelope(msg_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(ENVELOPE_HEADER_SIZE + payload.len());
    buf.push(ENVELOPE_VERSION);
    buf.push(msg_type);
    buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    buf.extend_from_slice(payload);
    buf
}

/// 构建终端输入二进制信封 (0x01)：[terminalId(4B big-endian), raw_data...]
fn build_terminal_input_envelope(terminal_id: u32, data: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(ENVELOPE_TERMINAL_ID_SIZE + data.len());
    payload.extend_from_slice(&terminal_id.to_be_bytes());
    payload.extend_from_slice(data);
    build_envelope(ENVELOPE_TERMINAL_INPUT, &payload)
}

/// 构建终端创建信封 (0x06)
fn build_terminal_create_envelope(request_id: &str, cols: u16, rows: u16) -> Vec<u8> {
    let json_val = serde_json::json!({
        "requestId": request_id,
        "params": {
            "type": "primary",
            "cols": cols,
            "rows": rows
        }
    });
    let payload = serde_json::to_vec(&json_val).unwrap_or_default();
    build_envelope(ENVELOPE_TERMINAL_CREATE, &payload)
}

/// 构建终端命令信封 (0x03)
fn build_terminal_command_envelope(
    terminal_id: u32,
    command: &str,
    params: serde_json::Value,
    request_id: &str,
) -> Vec<u8> {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let json_val = serde_json::json!({
        "terminalId": terminal_id,
        "command": command,
        "params": params,
        "requestId": request_id,
        "timestamp": timestamp,
    });
    let payload = serde_json::to_vec(&json_val).unwrap_or_default();
    build_envelope(ENVELOPE_TERMINAL_COMMAND, &payload)
}

struct ParsedEnvelope<'a> {
    msg_type: u8,
    payload: &'a [u8],
}

fn parse_envelope(data: &[u8]) -> Option<ParsedEnvelope<'_>> {
    if data.len() < ENVELOPE_HEADER_SIZE {
        return None;
    }
    if data[0] != ENVELOPE_VERSION {
        return None;
    }
    let msg_type = data[1];
    if !matches!(
        msg_type,
        ENVELOPE_TERMINAL_INPUT
            | ENVELOPE_TERMINAL_OUTPUT
            | ENVELOPE_TERMINAL_COMMAND
            | ENVELOPE_ERROR
            | ENVELOPE_TERMINAL_CREATE
            | ENVELOPE_TERMINAL_CLOSE
    ) {
        return None;
    }
    let payload_len = u32::from_be_bytes([data[2], data[3], data[4], data[5]]) as usize;
    // 服务端要求长度与剩余字节完全一致。宽松匹配会把 v3/v4 的原始终端输出
    // （首字节恰好为 0x01）错误地当作信封而丢数据。
    if data.len() != ENVELOPE_HEADER_SIZE + payload_len {
        return None;
    }
    Some(ParsedEnvelope {
        msg_type,
        payload: &data[ENVELOPE_HEADER_SIZE..],
    })
}

fn parse_terminal_output(payload: &[u8]) -> Option<(u32, &[u8])> {
    if payload.len() < ENVELOPE_TERMINAL_ID_SIZE {
        return None;
    }
    let terminal_id = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    Some((terminal_id, &payload[ENVELOPE_TERMINAL_ID_SIZE..]))
}

/// Koko WebSocket 消息信封
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KokoMessage {
    #[serde(default)]
    pub id: String,
    #[serde(rename = "type")]
    pub msg_type: String,
    #[serde(default)]
    pub data: String,
    #[serde(default)]
    pub err: String,
}

/// 终端尺寸负载(TERMINAL_INIT / TERMINAL_RESIZE 的 data 字段)
#[derive(Debug, Clone, Serialize, Deserialize)]
struct TerminalSizePayload {
    cols: u16,
    rows: u16,
    /// TERMINAL_INIT 需要携带空 code 字段(与浏览器行为保持一致)
    #[serde(default, skip_serializing_if = "String::is_empty")]
    code: String,
}

/// 代理配置(支持 SOCKS5 与 HTTP CONNECT)
#[derive(Clone, Debug)]
pub enum KokoProxy {
    Socks5 {
        host: String,
        port: u16,
        username: Option<String>,
        password: Option<String>,
    },
    Http {
        host: String,
        port: u16,
        username: Option<String>,
        password: Option<String>,
    },
}

/// Koko 连接参数
#[derive(Clone, Debug)]
pub struct KokoConnectParams {
    /// JMS 服务器基础地址(如 https://jms.example.com)
    pub base_url: String,
    /// 连接 token 的 id(UUID,用于 ?token= 查询参数)
    pub token_id: String,
    /// 会话 cookie(jms_sessionid)
    pub session_cookie: Option<String>,
    /// 组织 ID
    pub org_id: String,
    /// 代理(可选)
    pub proxy: Option<KokoProxy>,
    /// 终端显示名(用于 tab 标题)
    pub title: String,
    /// 资产 ID（用于复制标签页时重新申请连接 token）
    pub asset_id: Option<String>,
    /// 账号名（用于复制标签页时重新申请连接 token）
    pub account_name: Option<String>,
    /// 账号 ID（UUID，用于创建连接 token）
    pub account_id: Option<String>,
    /// 资产连接地址（IP/域名/主机名，用于分屏标题栏展示连接账号@连接地址）
    pub asset_address: Option<String>,
    /// Koko 临时连接票据（JumpServer v5 使用）
    pub ticket: Option<String>,
}

/// recv 返回的事件
#[derive(Debug)]
pub enum KokoEvent {
    /// 服务端 CONNECT 消息,携带其分配的终端 id
    Connect(String),
    /// 终端输出字节
    Output(Vec<u8>),
    /// 服务端通知/会话消息(已记录,无需处理)
    Notify(String),
    /// 连接关闭
    Closed,
}

type WsStream = crate::wsconn::WsStream;

/// Koko WebSocket 通道
pub struct KokoChannel {
    stream: WsStream,
    /// 服务端 CONNECT 消息中分配的终端 id,后续上行消息必须复用该 id
    term_id: String,
    /// Koko v5 终端 ID（由服务端 `created` 命令分配；0 表示尚未分配）
    terminal_id: u32,
    /// 是否使用 v5 二进制信封协议
    is_envelope: bool,
    /// v5 终端 id 分配前的用户输入（避免输入被服务端静默丢弃）
    pending_input: Vec<u8>,
}

impl KokoChannel {
    /// 建立 Koko WebSocket 连接
    pub async fn connect(params: &KokoConnectParams) -> Result<Self, JmsError> {
        let stream = crate::wsconn::open_koko_socket(
            params,
            "/koko/ws/terminal/",
            &[("disableautohash", "false".to_string())],
        )
        .await?;

        // 终端 id 占位,收到服务端 CONNECT 消息后再更新为服务端分配的 id
        Ok(Self {
            stream,
            term_id: String::new(),
            terminal_id: 0,
            is_envelope: false,
            pending_input: Vec::new(),
        })
    }

    /// 发送 TERMINAL_INIT,告知初始终端尺寸
    pub async fn send_init(&mut self, cols: u16, rows: u16) -> Result<(), JmsError> {
        if self.is_envelope {
            // v5 通过 TERMINAL_CREATE 分配 terminalId 并启动代理，随后服务端
            // 以 `created` 命令回传 terminalId。再发 JSON 风格的 TERMINAL_INIT
            // 会被服务端当作重复初始化而忽略。
            let req_id = format!("init-{}", self.term_id);
            let create_frame = build_terminal_create_envelope(&req_id, cols.max(1), rows.max(1));
            self.stream
                .send(Message::Binary(create_frame.into()))
                .await
                .map_err(|e| JmsError::NetworkError(format!("发送 TERMINAL_CREATE 失败: {e}")))?;
            Ok(())
        } else {
            if self.term_id.is_empty() {
                return Err(JmsError::ApiError(
                    "尚未收到 CONNECT 消息,无法发送 TERMINAL_INIT".to_string(),
                ));
            }
            let data = serde_json::to_string(&TerminalSizePayload {
                cols,
                rows,
                code: String::new(),
            })
            .map_err(|e| JmsError::ParseError(e.to_string()))?;
            self.send_message(MSG_TERMINAL_INIT, data).await
        }
    }

    /// 发送用户输入
    ///
    /// Koko v5 二进制信封模式使用 0x01 (envelopeTerminalInput)，携带 4 字节 terminalId + 原始输入；
    /// v3/v4 模式发送 TERMINAL_DATA 文本消息（`data` 为原始文本）。
    pub async fn send_input(&mut self, bytes: &[u8]) -> Result<(), JmsError> {
        if self.is_envelope {
            if self.terminal_id == 0 {
                self.buffer_pending_input(bytes);
                return Ok(());
            }
            return self.send_envelope_input(bytes).await;
        } else {
            let data = String::from_utf8_lossy(bytes).to_string();
            self.send_message(MSG_TERMINAL_DATA, data).await
        }
    }

    /// 发送非文本（二进制）输入，用于 ZMODEM 等协议流。
    ///
    /// v5 与 [`Self::send_input`] 一致；v3/v4 直接发送 WebSocket 二进制帧，
    /// 服务端会把它当作 `TERMINAL_BINARY` 原样写入终端。
    pub async fn send_input_binary(&mut self, bytes: &[u8]) -> Result<(), JmsError> {
        if self.is_envelope {
            if self.terminal_id == 0 {
                self.buffer_pending_input(bytes);
                return Ok(());
            }
            return self.send_envelope_input(bytes).await;
        }

        self.stream
            .send(Message::Binary(bytes.to_vec().into()))
            .await
            .map_err(|e| JmsError::NetworkError(format!("WS 发送二进制输入失败: {e}")))
    }

    /// 缓存 v5 terminalId 分配前的输入
    fn buffer_pending_input(&mut self, bytes: &[u8]) {
        const MAX_PENDING_INPUT: usize = 1024 * 1024;
        if self.pending_input.len() + bytes.len() > MAX_PENDING_INPUT {
            tracing::warn!("Koko v5 尚未分配终端 id，待发送输入超过上限，丢弃最旧数据");
            let overflow = self.pending_input.len() + bytes.len() - MAX_PENDING_INPUT;
            let drain = overflow.min(self.pending_input.len());
            self.pending_input.drain(..drain);
        }
        self.pending_input.extend_from_slice(bytes);
    }

    async fn send_envelope_input(&mut self, bytes: &[u8]) -> Result<(), JmsError> {
        let frame = build_terminal_input_envelope(self.terminal_id, bytes);
        self.stream
            .send(Message::Binary(frame.into()))
            .await
            .map_err(|e| JmsError::NetworkError(format!("WS 发送二进制输入失败: {e}")))
    }

    /// 发送 resize
    pub async fn resize(&mut self, cols: u16, rows: u16) -> Result<(), JmsError> {
        if self.is_envelope {
            if self.terminal_id == 0 {
                // 初始尺寸已随 TERMINAL_CREATE 提交，分配 id 前的 resize 无意义
                return Ok(());
            }
            let data_str = serde_json::to_string(&TerminalSizePayload {
                cols,
                rows,
                code: String::new(),
            })
            .unwrap_or_default();
            let cmd_frame = build_terminal_command_envelope(
                self.terminal_id,
                MSG_TERMINAL_RESIZE,
                serde_json::json!({
                    "id": self.term_id,
                    "type": MSG_TERMINAL_RESIZE,
                    "data": data_str,
                    "terminalId": self.terminal_id,
                }),
                "resize",
            );
            self.stream
                .send(Message::Binary(cmd_frame.into()))
                .await
                .map_err(|e| JmsError::NetworkError(format!("WS 发送 resize 失败: {e}")))?;
            Ok(())
        } else {
            let data = serde_json::to_string(&TerminalSizePayload {
                cols,
                rows,
                code: String::new(),
            })
            .map_err(|e| JmsError::ParseError(e.to_string()))?;
            self.send_message(MSG_TERMINAL_RESIZE, data).await
        }
    }

    /// 发送应用层 PING 心跳，用于保持长连接不被中间件/防火墙因空闲而断开。
    pub async fn send_ping(&mut self) -> Result<(), JmsError> {
        if self.is_envelope {
            let cmd_frame = build_terminal_command_envelope(
                0,
                MSG_PING,
                serde_json::json!({
                    "id": self.term_id,
                    "type": MSG_PING,
                    "data": "",
                }),
                "ping",
            );
            let _ = self.stream.send(Message::Binary(cmd_frame.into())).await;
            let _ = self.stream.send(Message::Ping(vec![].into())).await;
            Ok(())
        } else {
            self.send_message(MSG_PING, String::new()).await
        }
    }

    /// 关闭连接
    pub async fn close(&mut self) -> Result<(), JmsError> {
        if self.is_envelope && self.terminal_id != 0 {
            let json_val = serde_json::json!({
                "terminalId": self.terminal_id,
                "requestId": "close",
                "reason": "client_close",
            });
            let payload = serde_json::to_vec(&json_val).unwrap_or_default();
            let frame = build_envelope(ENVELOPE_TERMINAL_CLOSE, &payload);
            let _ = self.stream.send(Message::Binary(frame.into())).await;
        }
        let _ = self.stream.send(Message::Close(None)).await;
        Ok(())
    }

    async fn send_message(&mut self, msg_type: &str, data: String) -> Result<(), JmsError> {
        let msg = KokoMessage {
            id: self.term_id.clone(),
            msg_type: msg_type.to_string(),
            data,
            err: String::new(),
        };
        let txt = serde_json::to_string(&msg).map_err(|e| JmsError::ParseError(e.to_string()))?;
        self.stream
            .send(Message::Text(txt.into()))
            .await
            .map_err(|e| JmsError::NetworkError(format!("WS 发送失败: {e}")))?;
        Ok(())
    }

    /// 接收下一个事件(过滤掉协议层心跳/通知)
    pub async fn recv(&mut self) -> Option<KokoEvent> {
        loop {
            let msg = match self.stream.next().await {
                Some(Ok(m)) => m,
                Some(Err(e)) => {
                    tracing::warn!("Koko WS 接收错误: {e}");
                    return Some(KokoEvent::Closed);
                }
                None => return Some(KokoEvent::Closed),
            };

            match msg {
                Message::Binary(bytes) => {
                    // v5 的 CONNECT 以命令信封下发；仅确认该帧后才切到信封模式，
                    // 避免把 v3/v4 的原始终端输出误判为信封。
                    let envelope = parse_envelope(&bytes);
                    let is_envelope_start = envelope.as_ref().is_some_and(|env| {
                        match env.msg_type {
                            // v5 的 CONNECT 以命令信封下发
                            ENVELOPE_TERMINAL_COMMAND => {
                                serde_json::from_slice::<serde_json::Value>(env.payload)
                                    .ok()
                                    .and_then(|val| {
                                        val.get("command")
                                            .and_then(|v| v.as_str())
                                            .map(|cmd| cmd == MSG_CONNECT)
                                    })
                                    .unwrap_or(false)
                            }
                            // 鉴权失败/终端拒绝时，v5 会先发错误或关闭信封
                            ENVELOPE_ERROR | ENVELOPE_TERMINAL_CLOSE => true,
                            _ => false,
                        }
                    });
                    if let Some(env) = envelope.filter(|_| self.is_envelope || is_envelope_start) {
                        self.is_envelope = true;
                        match env.msg_type {
                            ENVELOPE_TERMINAL_OUTPUT => {
                                if let Some((term_id, output)) = parse_terminal_output(env.payload)
                                {
                                    if term_id > 0 {
                                        self.terminal_id = term_id;
                                    }
                                    return Some(KokoEvent::Output(output.to_vec()));
                                }
                            }
                            ENVELOPE_TERMINAL_COMMAND => {
                                if let Ok(val) =
                                    serde_json::from_slice::<serde_json::Value>(env.payload)
                                {
                                    let cmd = val
                                        .get("command")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or_default();
                                    let term_id =
                                        val.get("terminalId").and_then(|v| v.as_u64()).unwrap_or(0)
                                            as u32;
                                    if term_id > 0 {
                                        self.terminal_id = term_id;
                                    }
                                    match cmd {
                                        MSG_CONNECT => {
                                            let id = val
                                                .get("params")
                                                .and_then(|p| p.get("id"))
                                                .and_then(|v| v.as_str())
                                                .unwrap_or_default()
                                                .to_string();
                                            if !id.is_empty() {
                                                self.term_id = id;
                                            }
                                            return Some(KokoEvent::Connect(self.term_id.clone()));
                                        }
                                        "created" => {
                                            tracing::info!(
                                                "Koko v5 终端分配成功: terminal_id={}",
                                                self.terminal_id
                                            );
                                            if !self.pending_input.is_empty() {
                                                let pending =
                                                    std::mem::take(&mut self.pending_input);
                                                if let Err(err) =
                                                    self.send_envelope_input(&pending).await
                                                {
                                                    tracing::warn!(
                                                        "发送缓存的终端输入失败: {}",
                                                        err
                                                    );
                                                }
                                            }
                                        }
                                        MSG_CLOSE => {
                                            return Some(KokoEvent::Closed);
                                        }
                                        MSG_PING => {
                                            let _ = self.send_ping().await;
                                        }
                                        _ => {
                                            tracing::debug!("Koko 忽略命令消息: {}", cmd);
                                        }
                                    }
                                }
                            }
                            ENVELOPE_ERROR => {
                                if let Ok(val) =
                                    serde_json::from_slice::<serde_json::Value>(env.payload)
                                {
                                    let err_msg = val
                                        .get("message")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("终端错误");
                                    tracing::warn!("Koko 收到服务端错误: {}", err_msg);
                                    return Some(KokoEvent::Notify(err_msg.to_string()));
                                }
                            }
                            ENVELOPE_TERMINAL_CLOSE => {
                                return Some(KokoEvent::Closed);
                            }
                            _ => {}
                        }
                    } else {
                        return Some(KokoEvent::Output(bytes.to_vec()));
                    }
                }
                Message::Text(text) => {
                    let parsed: Result<KokoMessage, _> = serde_json::from_str(text.as_str());
                    let km = match parsed {
                        Ok(km) => km,
                        Err(_) => {
                            continue;
                        }
                    };

                    match km.msg_type.as_str() {
                        MSG_CONNECT => {
                            // 保存服务端分配的终端 id,后续上行消息必须复用
                            if !km.id.is_empty() {
                                self.term_id = km.id.clone();
                            }
                            return Some(KokoEvent::Connect(self.term_id.clone()));
                        }
                        MSG_TERMINAL_DATA => {
                            // v3/v4 的 `data` 是原始文本（服务端直接 WriteData），不是 base64
                            return Some(KokoEvent::Output(km.data.into_bytes()));
                        }
                        MSG_PING => {
                            continue;
                        }
                        MSG_PONG => continue,
                        MSG_CLOSE | MSG_TERMINAL_ERROR => {
                            if !km.err.is_empty() {
                                tracing::warn!("Koko 终端错误: {}", km.err);
                            }
                            return Some(KokoEvent::Closed);
                        }
                        MSG_TERMINAL_SESSION | MSG_MESSAGE_NOTIFY => {
                            return Some(KokoEvent::Notify(km.data));
                        }
                        _ => continue,
                    }
                }
                Message::Ping(payload) => {
                    let _ = self.stream.send(Message::Pong(payload)).await;
                    continue;
                }
                Message::Pong(_) => continue,
                Message::Close(_) => return Some(KokoEvent::Closed),
                Message::Frame(_) => continue,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_koko_message_roundtrip() {
        let msg = KokoMessage {
            id: "abc".to_string(),
            msg_type: MSG_TERMINAL_DATA.to_string(),
            data: "ZWNobyBoaQ==".to_string(),
            err: String::new(),
        };
        let json = serde_json::to_string(&msg).unwrap();
        // type 字段必须序列化为 "type"
        assert!(json.contains("\"type\":\"TERMINAL_DATA\""));
        let back: KokoMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(back.id, "abc");
        assert_eq!(back.msg_type, MSG_TERMINAL_DATA);
        assert_eq!(back.data, "ZWNobyBoaQ==");
    }

    #[test]
    fn test_terminal_data_base64() {
        let input = b"echo hello\n";
        let encoded = B64.encode(input);
        let decoded = B64.decode(encoded.as_bytes()).unwrap();
        assert_eq!(decoded, input);
    }

    #[test]
    fn test_size_payload_json() {
        let data = serde_json::to_string(&TerminalSizePayload {
            cols: 191,
            rows: 43,
            code: String::new(),
        })
        .unwrap();
        assert_eq!(data, "{\"cols\":191,\"rows\":43}");
    }

    #[test]
    fn test_parse_server_terminal_data() {
        let raw = r#"{"id":"t1","type":"TERMINAL_DATA","data":"aGVsbG8="}"#;
        let km: KokoMessage = serde_json::from_str(raw).unwrap();
        assert_eq!(km.msg_type, MSG_TERMINAL_DATA);
        let bytes = B64.decode(km.data.as_bytes()).unwrap();
        assert_eq!(bytes, b"hello");
    }

    #[test]
    fn test_envelope_roundtrip() {
        let payload = b"hello terminal";
        let frame = build_envelope(ENVELOPE_TERMINAL_OUTPUT, payload);
        assert_eq!(frame[0], 0x01);
        assert_eq!(frame[1], 0x02);
        assert_eq!(frame.len(), 6 + payload.len());

        let parsed = parse_envelope(&frame).expect("should parse envelope");
        assert_eq!(parsed.msg_type, 0x02);
        assert_eq!(parsed.payload, payload);
    }

    #[test]
    fn test_terminal_input_output_envelopes() {
        let input_data = b"ls -la\n";
        let input_frame = build_terminal_input_envelope(1, input_data);
        let parsed = parse_envelope(&input_frame).unwrap();
        assert_eq!(parsed.msg_type, ENVELOPE_TERMINAL_INPUT);
        assert_eq!(&parsed.payload[..4], &1u32.to_be_bytes());
        assert_eq!(&parsed.payload[4..], input_data);

        let output_data = b"total 40\ndrwxr-xr-x";
        let mut out_payload = Vec::new();
        out_payload.extend_from_slice(&2u32.to_be_bytes());
        out_payload.extend_from_slice(output_data);
        let (term_id, output) = parse_terminal_output(&out_payload).unwrap();
        assert_eq!(term_id, 2);
        assert_eq!(output, output_data);
    }

    #[test]
    fn test_terminal_create_and_command_envelopes() {
        let create_frame = build_terminal_create_envelope("test-req", 120, 40);
        let parsed = parse_envelope(&create_frame).unwrap();
        assert_eq!(parsed.msg_type, ENVELOPE_TERMINAL_CREATE);
        let json_val: serde_json::Value = serde_json::from_slice(parsed.payload).unwrap();
        assert_eq!(json_val["requestId"], "test-req");
        assert_eq!(json_val["params"]["cols"], 120);
        assert_eq!(json_val["params"]["rows"], 40);

        let cmd_frame = build_terminal_command_envelope(
            1,
            "TERMINAL_RESIZE",
            serde_json::json!({"cols": 100, "rows": 30}),
            "resize-1",
        );
        let parsed_cmd = parse_envelope(&cmd_frame).unwrap();
        assert_eq!(parsed_cmd.msg_type, ENVELOPE_TERMINAL_COMMAND);
        let cmd_val: serde_json::Value = serde_json::from_slice(parsed_cmd.payload).unwrap();
        assert_eq!(cmd_val["command"], "TERMINAL_RESIZE");
        assert_eq!(cmd_val["terminalId"], 1);
    }
}
