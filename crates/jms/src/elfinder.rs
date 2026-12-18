//! JumpServer v3 Koko elfinder SFTP 兼容通道
//!
//! JumpServer v3 的 Koko 没有 `/koko/ws/sftp/`，文件管理由两部分组成：
//! 1. 先建立 `/koko/ws/elfinder/` WebSocket（`?token=<connect_token>`），服务端
//!    返回 `CONNECT` 文本消息，其中的 `id` 即后续 HTTP 连接器需要的 `sid`；
//! 2. 具体文件操作通过 HTTP 表单 POST `/koko/elfinder/connector/<sid>/`，
//!    携带 `sid` 字段和登录 Cookie，使用标准 elFinder 2.x 命令。
//!
//! 该通道仅作为 [`crate::WebSftpChannel`]（Koko v4/v5 的 `/koko/ws/sftp/`）不可用时的
//! 回退，对外暴露与 Web SFTP 相同的一组方法，便于 `crates/sftp` 无感切换。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use futures::AsyncReadExt as _;
use futures_util::{SinkExt, StreamExt};
use gpui::http_client::{self, HttpClient, http};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt};
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::Message;

use crate::JmsError;
use crate::koko::{KokoConnectParams, KokoMessage, MSG_CONNECT, MSG_PING, MSG_TERMINAL_ERROR};
use crate::websftp::SftpFileEntry;
use crate::wsconn::{WsStream, open_koko_socket};

/// elfinder 分片上传的单片大小（Go 端 `ParseMultipartForm(32 << 20)`）
const UPLOAD_CHUNK_SIZE: usize = 8 * 1024 * 1024;
/// 等待 CONNECT / HTTP 响应头的超时
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Koko v3 elfinder 文件通道
pub struct ElfinderSftpChannel {
    client: Arc<dyn HttpClient>,
    base_url: String,
    org_id: String,
    sid: String,
    cookie: Option<String>,
    /// 由根目录 `cwd.hash` 得到的 volume id
    volume_id: String,
    /// 用于生成不重复的分片上传 `cid`
    next_cid: i64,
    stop_tx: Option<oneshot::Sender<()>>,
    keepalive: Option<tokio::task::JoinHandle<()>>,
}

impl ElfinderSftpChannel {
    /// 建立 elfinder 通道：先连 WebSocket 拿到 `sid`，再探测根目录拿 volume id。
    pub async fn connect(params: &KokoConnectParams) -> Result<Self, JmsError> {
        let mut extra: Vec<(&str, String)> = Vec::new();
        // 没有连接 token 时退回按资产打开（服务端按权限自动选账号）
        if params.token_id.trim().is_empty()
            && let Some(asset) = params.asset_id.as_ref().filter(|id| !id.trim().is_empty())
        {
            extra.push(("asset", asset.clone()));
        }

        let mut stream = open_koko_socket(params, "/koko/ws/elfinder/", &extra).await?;
        let sid = tokio::time::timeout(HANDSHAKE_TIMEOUT, wait_for_sid(&mut stream))
            .await
            .map_err(|_| JmsError::NetworkError("等待 Koko elfinder CONNECT 超时".to_string()))??;

        // WebSocket 只用于把 volume 注册到服务端 broadcaster；文件读写全部走 HTTP 连接器，
        // 这里保留一个后台任务持续读取/回 Pong，避免服务端按空闲关闭连接。
        let (mut sink, mut read) = stream.split();
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let keepalive = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    message = read.next() => match message {
                        Some(Ok(Message::Ping(payload))) => {
                            if sink.send(Message::Pong(payload)).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Err(_)) => break,
                        _ => {}
                    },
                }
            }
            let _ = sink.close().await;
        });

        let cookie = params.session_cookie.as_ref().map(|sid| {
            format!(
                "jms_sessionid={sid}; sessionid={sid}; X-JMS-ORG={org}; X-JMS-LUNA-ORG={org}",
                org = params.org_id
            )
        });

        let mut channel = Self {
            client: Arc::new(reqwest_client::ReqwestClient::new()),
            base_url: params.base_url.trim_end_matches('/').to_string(),
            org_id: params.org_id.clone(),
            sid,
            cookie,
            volume_id: String::new(),
            next_cid: 0,
            stop_tx: Some(stop_tx),
            keepalive: Some(keepalive),
        };
        channel.volume_id = channel.detect_volume_id().await?;
        tracing::info!(
            target: "jms.elfinder",
            host = %channel.base_url,
            volume = %channel.volume_id,
            "Koko elfinder SFTP 通道已连接（JumpServer v3）"
        );
        Ok(channel)
    }

    /// 打开根目录拿 `cwd.hash`，从中取出 volume id。
    async fn detect_volume_id(&mut self) -> Result<String, JmsError> {
        let value = self.open_dir("/").await?;
        let hash = value
            .get("cwd")
            .and_then(|cwd| cwd.get("hash"))
            .and_then(|hash| hash.as_str())
            .unwrap_or_default();
        let volume_id = hash.split('_').next().unwrap_or_default().to_string();
        if volume_id.is_empty() {
            return Err(JmsError::ApiError(
                "elfinder 根目录未返回可用的 volume id".to_string(),
            ));
        }
        Ok(volume_id)
    }

    /// 列目录，返回 (规范化后的当前路径, 目录项)。
    pub async fn list(&mut self, path: &str) -> Result<(String, Vec<SftpFileEntry>), JmsError> {
        let path = normalize_path(path);
        let value = self.open_dir(&path).await?;
        let cwd_hash = value
            .get("cwd")
            .and_then(|cwd| cwd.get("hash"))
            .and_then(|hash| hash.as_str())
            .unwrap_or_default()
            .to_string();

        let mut entries = Vec::new();
        if let Some(files) = value.get("files").and_then(|files| files.as_array()) {
            for file in files {
                let hash = file
                    .get("hash")
                    .and_then(|hash| hash.as_str())
                    .unwrap_or_default();
                // open 会把 cwd 自身也放进 files
                if !cwd_hash.is_empty() && hash == cwd_hash {
                    continue;
                }
                let entry = entry_from_file_dir(file);
                if entry.name.is_empty() || entry.name == "." || entry.name == ".." {
                    continue;
                }
                entries.push(entry);
            }
        }
        Ok((path, entries))
    }

    /// 解析路径的真实绝对路径（elfinder 没有 realpath，按输入规范化返回）。
    pub async fn realpath(&mut self, path: &str) -> Result<String, JmsError> {
        Ok(normalize_path(path))
    }

    pub async fn mkdir(&mut self, path: &str) -> Result<(), JmsError> {
        let path = normalize_path(path);
        let parent = parent_path(&path);
        let name = base_name(&path);
        self.post_form(&[
            ("cmd", "mkdir".to_string()),
            ("target", self.hash_for(&parent)),
            ("name", name.to_string()),
        ])
        .await?;
        Ok(())
    }

    /// 删除（目录由服务端递归删除）。
    pub async fn remove(&mut self, path: &str) -> Result<(), JmsError> {
        let path = normalize_path(path);
        self.post_form(&[
            ("cmd", "rm".to_string()),
            ("targets[]", self.hash_for(&path)),
        ])
        .await?;
        Ok(())
    }

    /// 改名（服务端接收的是新名字，不是新路径）。
    pub async fn rename(&mut self, path: &str, new_name: &str) -> Result<(), JmsError> {
        let path = normalize_path(path);
        self.post_form(&[
            ("cmd", "rename".to_string()),
            ("target", self.hash_for(&path)),
            ("name", new_name.to_string()),
        ])
        .await?;
        Ok(())
    }

    /// 流式下载：`cmd=file` 直接返回原始字节。
    pub async fn download_to_writer<W>(
        &mut self,
        path: &str,
        writer: &mut W,
        cancelled: &AtomicBool,
        mut progress: impl FnMut(u64),
    ) -> Result<u64, JmsError>
    where
        W: AsyncWrite + Unpin,
    {
        let path = normalize_path(path);
        let request = self.build_fields_request(&[
            ("cmd", "file".to_string()),
            ("target", self.hash_for(&path)),
            ("download", "1".to_string()),
        ])?;
        let response = tokio::time::timeout(REQUEST_TIMEOUT, self.client.send(request))
            .await
            .map_err(|_| JmsError::NetworkError("elfinder 下载请求超时".to_string()))?
            .map_err(|e| JmsError::NetworkError(format!("elfinder 下载请求失败: {e}")))?;

        let status = response.status().as_u16();
        let mut body = response.into_body();
        if !(200..300).contains(&status) {
            let text = read_body_text(&mut body).await?;
            return Err(JmsError::ApiError(format!(
                "elfinder 下载失败: HTTP {status}: {}",
                preview(&text)
            )));
        }

        let mut buffer = vec![0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            if cancelled.load(Ordering::Relaxed) {
                return Err(JmsError::Cancelled);
            }
            let read = body
                .read(&mut buffer)
                .await
                .map_err(|e| JmsError::NetworkError(format!("读取 elfinder 下载流失败: {e}")))?;
            if read == 0 {
                break;
            }
            writer
                .write_all(&buffer[..read])
                .await
                .map_err(|e| JmsError::NetworkError(format!("写入本地文件失败: {e}")))?;
            total += read as u64;
            progress(total);
        }
        writer
            .flush()
            .await
            .map_err(|e| JmsError::NetworkError(format!("刷新本地文件失败: {e}")))?;
        Ok(total)
    }

    /// 流式上传：分片 `upload` + 合并请求。
    pub async fn upload_from_reader<R>(
        &mut self,
        path: &str,
        size: u64,
        reader: &mut R,
        cancelled: &AtomicBool,
        mut progress: impl FnMut(u64),
    ) -> Result<u64, JmsError>
    where
        R: AsyncRead + Unpin,
    {
        let path = normalize_path(path);
        let parent = parent_path(&path);
        let filename = base_name(&path).to_string();
        let target = self.hash_for(&parent);
        let cid = self.take_cid();
        let total_parts = if size == 0 {
            1
        } else {
            ((size + UPLOAD_CHUNK_SIZE as u64 - 1) / UPLOAD_CHUNK_SIZE as u64) as usize
        };

        let mut buffer = vec![0u8; UPLOAD_CHUNK_SIZE];
        let mut offset = 0u64;
        for part in 1..=total_parts {
            if cancelled.load(Ordering::Relaxed) {
                return Err(JmsError::Cancelled);
            }
            let want = if size == 0 {
                0
            } else {
                ((size - offset) as usize).min(UPLOAD_CHUNK_SIZE)
            };
            let mut filled = 0usize;
            while filled < want {
                let read = reader
                    .read(&mut buffer[filled..want])
                    .await
                    .map_err(|e| JmsError::NetworkError(format!("读取本地文件失败: {e}")))?;
                if read == 0 {
                    break;
                }
                filled += read;
            }

            let chunk_name = format!("{filename}.{part}_{total_parts}.part");
            let fields = [
                ("cmd", "upload".to_string()),
                ("target", target.clone()),
                ("cid", cid.to_string()),
                ("chunk", chunk_name),
                ("range", format!("{offset},{filled},{size}")),
            ];
            self.post_multipart(
                &fields,
                Some(("upload[]", filename.as_str(), &buffer[..filled])),
            )
            .await?;

            offset += filled as u64;
            progress(offset);
        }

        // 合并：chunk=<cid>_<total>_<filename>
        let merge_chunk = format!("{cid}_{total_parts}_{filename}");
        self.post_multipart(
            &[
                ("cmd", "upload".to_string()),
                ("target", target),
                ("chunk", merge_chunk),
            ],
            None,
        )
        .await?;

        if offset != size {
            tracing::warn!(
                target: "jms.elfinder",
                path = %path,
                expected = size,
                read = offset,
                "本地文件实际读取长度与预期不一致"
            );
        }
        Ok(offset)
    }

    /// 读取整个文件内容（超过 `max_bytes` 直接报错）。
    pub async fn read_file(&mut self, path: &str, max_bytes: usize) -> Result<Vec<u8>, JmsError> {
        let path = normalize_path(path);
        let request = self.build_fields_request(&[
            ("cmd", "file".to_string()),
            ("target", self.hash_for(&path)),
        ])?;
        let response = tokio::time::timeout(REQUEST_TIMEOUT, self.client.send(request))
            .await
            .map_err(|_| JmsError::NetworkError("elfinder 读取请求超时".to_string()))?
            .map_err(|e| JmsError::NetworkError(format!("elfinder 读取请求失败: {e}")))?;

        let status = response.status().as_u16();
        let mut body = response.into_body();
        if !(200..300).contains(&status) {
            let text = read_body_text(&mut body).await?;
            return Err(JmsError::ApiError(format!(
                "elfinder 读取失败: HTTP {status}: {}",
                preview(&text)
            )));
        }

        let mut content = Vec::new();
        body.read_to_end(&mut content)
            .await
            .map_err(|e| JmsError::NetworkError(format!("读取 elfinder 文件流失败: {e}")))?;
        if content.len() > max_bytes {
            return Err(JmsError::ApiError(format!(
                "远端文件 {} 大小 {} 超过上限 {}",
                path,
                content.len(),
                max_bytes
            )));
        }
        Ok(content)
    }

    /// 写入整个文件（单次 multipart `upload`）。
    pub async fn write_file(&mut self, path: &str, content: &[u8]) -> Result<(), JmsError> {
        let path = normalize_path(path);
        let parent = parent_path(&path);
        let filename = base_name(&path);
        self.post_multipart(
            &[
                ("cmd", "upload".to_string()),
                ("target", self.hash_for(&parent)),
            ],
            Some(("upload[]", filename, content)),
        )
        .await?;
        Ok(())
    }

    /// 关闭通道：通知后台任务退出并关闭 WebSocket。
    pub async fn close(&mut self) {
        if let Some(stop_tx) = self.stop_tx.take() {
            let _ = stop_tx.send(());
        }
        if let Some(handle) = self.keepalive.take() {
            let _ = handle.await;
        }
    }

    /// `cmd=open`：返回 cwd + files。根目录使用空 target（默认 volume）。
    async fn open_dir(&self, path: &str) -> Result<Value, JmsError> {
        let target = if path == "/" {
            String::new()
        } else {
            self.hash_for(path)
        };
        self.post_form(&[
            ("cmd", "open".to_string()),
            ("target", target),
            ("init", "1".to_string()),
        ])
        .await
    }

    /// 由路径构造 elfinder hash：`<volumeId>_<base64url(path)>`。
    fn hash_for(&self, path: &str) -> String {
        let path = normalize_path(path);
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(path.as_bytes());
        format!("{}_{encoded}", self.volume_id)
    }

    fn take_cid(&mut self) -> i64 {
        self.next_cid += 1;
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        // Go 端是 int，保持正数且远小于 i32::MAX，避免跨请求碰撞
        ((millis + self.next_cid) % 2_000_000_000).max(1)
    }

    fn connector_url(&self) -> String {
        format!("{}/koko/elfinder/connector/{}/", self.base_url, self.sid)
    }

    fn build_request(
        &self,
        content_type: &str,
        body: Vec<u8>,
    ) -> Result<http::Request<http_client::AsyncBody>, JmsError> {
        let mut builder = http::Request::builder()
            .method("POST")
            .uri(self.connector_url())
            .header("Content-Type", content_type)
            .header("Accept", "application/json, text/plain, */*")
            .header("X-Requested-With", "XMLHttpRequest")
            .header("X-JMS-ORG", &self.org_id)
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
            )
            .header("Referer", format!("{}/koko/elfinder/sftp/", self.base_url));
        if let Some(cookie) = &self.cookie {
            builder = builder.header("Cookie", cookie);
        }
        builder
            .body(http_client::AsyncBody::from(body))
            .map_err(|e| JmsError::NetworkError(format!("构建 elfinder 请求失败: {e}")))
    }

    async fn post_form(&self, fields: &[(&str, String)]) -> Result<Value, JmsError> {
        self.send_json(self.build_fields_request(fields)?).await
    }

    /// Koko v3 的连接器对 POST 强制要求 multipart/form-data：
    /// urlencoded 会让服务端的 `ParseMultipartForm` 返回 `ErrNotMultipart`（HTTP 400），
    /// 所以没有文件的命令也用 multipart 提交。
    fn build_fields_request(
        &self,
        fields: &[(&str, String)],
    ) -> Result<http::Request<http_client::AsyncBody>, JmsError> {
        self.build_multipart_request(fields, None)
    }

    async fn post_multipart(
        &self,
        fields: &[(&str, String)],
        file: Option<(&str, &str, &[u8])>,
    ) -> Result<Value, JmsError> {
        self.send_json(self.build_multipart_request(fields, file)?)
            .await
    }

    fn build_multipart_request(
        &self,
        fields: &[(&str, String)],
        file: Option<(&str, &str, &[u8])>,
    ) -> Result<http::Request<http_client::AsyncBody>, JmsError> {
        // 连接器通过 sid 关联到已建立的 elfinder WebSocket，必须随每个请求提交
        let mut all_fields = Vec::with_capacity(fields.len() + 1);
        all_fields.push(("sid", self.sid.clone()));
        all_fields.extend(fields.iter().cloned());
        let boundary = format!(
            "----myterm{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let body = build_multipart(&boundary, &all_fields, file);
        self.build_request(&format!("multipart/form-data; boundary={boundary}"), body)
    }

    async fn send_json(
        &self,
        request: http::Request<http_client::AsyncBody>,
    ) -> Result<Value, JmsError> {
        let response = tokio::time::timeout(REQUEST_TIMEOUT, self.client.send(request))
            .await
            .map_err(|_| JmsError::NetworkError("elfinder 请求超时".to_string()))?
            .map_err(|e| JmsError::NetworkError(format!("elfinder 请求失败: {e}")))?;

        let status = response.status().as_u16();
        let mut body = response.into_body();
        let text = read_body_text(&mut body).await?;
        if !(200..300).contains(&status) {
            return Err(JmsError::ApiError(format!(
                "elfinder HTTP {status}: {}",
                preview(&text)
            )));
        }
        let value: Value = serde_json::from_str(&text).map_err(|e| {
            JmsError::ParseError(format!("解析 elfinder 响应失败: {e}: {}", preview(&text)))
        })?;
        if let Some(err) = api_error(&value) {
            return Err(JmsError::ApiError(format!("elfinder: {err}")));
        }
        Ok(value)
    }
}

/// 等待 elfinder WebSocket 的 CONNECT 消息，返回 `sid`。
async fn wait_for_sid(stream: &mut WsStream) -> Result<String, JmsError> {
    loop {
        match stream.next().await {
            Some(Ok(Message::Text(text))) => {
                let Ok(msg) = serde_json::from_str::<KokoMessage>(text.as_str()) else {
                    continue;
                };
                match msg.msg_type.as_str() {
                    MSG_CONNECT => return Ok(msg.id),
                    MSG_TERMINAL_ERROR | "ERROR" => {
                        let message = if msg.err.is_empty() {
                            "Koko elfinder 初始化失败".to_string()
                        } else {
                            msg.err
                        };
                        return Err(JmsError::ApiError(message));
                    }
                    MSG_PING => continue,
                    _ => continue,
                }
            }
            Some(Ok(Message::Ping(payload))) => {
                let _ = stream.send(Message::Pong(payload)).await;
            }
            Some(Ok(Message::Close(_))) | None => {
                return Err(JmsError::NetworkError(
                    "Koko elfinder 连接在 CONNECT 前关闭".to_string(),
                ));
            }
            Some(Ok(_)) => continue,
            Some(Err(e)) => {
                return Err(JmsError::NetworkError(format!(
                    "Koko elfinder 接收失败: {e}"
                )));
            }
        }
    }
}

/// 读取 elfinder 的错误字段（可能是字符串或 `[错误码, 详情]` 数组）。
fn api_error(value: &Value) -> Option<String> {
    match value.get("error") {
        Some(Value::String(message)) if !message.is_empty() => Some(message.clone()),
        Some(Value::Array(items)) if !items.is_empty() => {
            let text = items
                .iter()
                .map(|item| item.as_str().unwrap_or_default())
                .filter(|item| !item.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

fn build_multipart(
    boundary: &str,
    fields: &[(&str, String)],
    file: Option<(&str, &str, &[u8])>,
) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{}\r\n",
                escape_header(name),
                value
            )
            .as_bytes(),
        );
    }
    if let Some((name, filename, data)) = file {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: application/octet-stream\r\n\r\n",
                escape_header(name),
                escape_header(filename)
            )
            .as_bytes(),
        );
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

fn escape_header(value: &str) -> String {
    value.replace(['"', '\\', '\r', '\n'], "_")
}

fn entry_from_file_dir(value: &Value) -> SftpFileEntry {
    let is_dir = value.get("dirs").and_then(|v| v.as_u64()).unwrap_or(0) == 1;
    let readable = value.get("read").and_then(|v| v.as_u64()).unwrap_or(0) == 1;
    let writable = value.get("write").and_then(|v| v.as_u64()).unwrap_or(0) == 1;
    SftpFileEntry {
        name: value
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        size: value.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
        perm: build_perm(is_dir, readable, writable),
        mod_time: value.get("ts").and_then(|v| v.as_u64()).unwrap_or(0),
        file_type: if is_dir { "dir" } else { "file" }.to_string(),
        is_dir,
        version: String::new(),
    }
}

/// elfinder 只暴露 read/write 位，这里合成 UI 需要的 `drwxr-xr-x` 形式权限串。
fn build_perm(is_dir: bool, readable: bool, writable: bool) -> String {
    let ty = if is_dir { 'd' } else { '-' };
    let r = if readable { 'r' } else { '-' };
    let w = if writable { 'w' } else { '-' };
    let x = if is_dir { 'x' } else { '-' };
    format!("{ty}{r}{w}{x}{r}{w}{x}{r}{w}{x}")
}

/// 规范化远端路径：保证以 `/` 开头，去掉重复/末尾斜杠。
fn normalize_path(path: &str) -> String {
    let mut parts = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            parts.pop();
            continue;
        }
        parts.push(part);
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

fn parent_path(path: &str) -> String {
    let path = normalize_path(path);
    match path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(index) => path[..index].to_string(),
    }
}

fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

async fn read_body_text(body: &mut http_client::AsyncBody) -> Result<String, JmsError> {
    let mut bytes = Vec::new();
    body.read_to_end(&mut bytes)
        .await
        .map_err(|e| JmsError::NetworkError(format!("读取 elfinder 响应失败: {e}")))?;
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

fn preview(text: &str) -> String {
    text.chars().take(300).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hash_encoding() {
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"/");
        assert_eq!(encoded, "Lw");
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"/dir/a.txt");
        assert_eq!(encoded, "L2Rpci9hLnR4dA");
    }

    #[test]
    fn test_normalize_path() {
        assert_eq!(normalize_path("/"), "/");
        assert_eq!(normalize_path(""), "/");
        assert_eq!(normalize_path("//a//b/"), "/a/b");
        assert_eq!(normalize_path("/a/./b/../c"), "/a/c");
    }

    #[test]
    fn test_parent_and_base() {
        assert_eq!(parent_path("/a/b"), "/a");
        assert_eq!(parent_path("/a"), "/");
        assert_eq!(base_name("/a/b"), "b");
    }

    #[test]
    fn test_build_multipart_with_file() {
        let body = build_multipart(
            "BOUNDARY",
            &[("cmd", "upload".to_string())],
            Some(("upload[]", "a.txt", b"hello")),
        );
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("name=\"cmd\""));
        assert!(text.contains("filename=\"a.txt\""));
        assert!(text.ends_with("--BOUNDARY--\r\n"));
    }

    #[test]
    fn test_api_error_shapes() {
        let value: Value = serde_json::from_str(r#"{"error":["errUploadFile","boom"]}"#).unwrap();
        assert_eq!(api_error(&value).as_deref(), Some("errUploadFile boom"));
        let value: Value = serde_json::from_str(r#"{"error":"拒绝访问"}"#).unwrap();
        assert_eq!(api_error(&value).as_deref(), Some("拒绝访问"));
        let value: Value = serde_json::from_str(r#"{}"#).unwrap();
        assert!(api_error(&value).is_none());
    }

    #[test]
    fn test_build_perm() {
        assert_eq!(build_perm(true, true, true), "drwxrwxrwx");
        assert_eq!(build_perm(false, true, false), "-r--r--r--");
        assert_eq!(build_perm(false, true, true), "-rw-rw-rw-");
    }

    #[test]
    fn test_entry_from_file_dir() {
        let value: Value = serde_json::from_str(
            r#"{"name":"a.txt","size":12,"ts":1700000000,"dirs":0,"read":1,"write":1}"#,
        )
        .unwrap();
        let entry = entry_from_file_dir(&value);
        assert_eq!(entry.name, "a.txt");
        assert!(!entry.is_dir);
        assert_eq!(entry.size, 12);
        assert_eq!(entry.mod_time, 1700000000);
    }

    #[test]
    fn test_upload_chunk_name_matches_server_regex() {
        let filename = "big.bin";
        let part = 1usize;
        let total = 3usize;
        let name = format!("{filename}.{part}_{total}.part");
        let re = regex::Regex::new(r"(.*?)\.([0-9][0-9]*?_[0-9][0-9]*?)(\.part)").unwrap();
        let captures = re.captures(&name).expect("must match koko chunk regex");
        assert_eq!(captures.get(1).unwrap().as_str(), filename);
        assert_eq!(captures.get(2).unwrap().as_str(), "1_3");
    }
}
