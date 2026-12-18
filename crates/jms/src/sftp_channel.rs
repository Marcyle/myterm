//! JMS SFTP 通道选择。
//!
//! JumpServer v4/v5 的 Koko 提供 `/koko/ws/sftp/`（[`WebSftpChannel`]）；
//! JumpServer v3 只有 elfinder（[`ElfinderSftpChannel`]）。这里优先使用
//! Web SFTP，握手失败（v3 上该路由不存在，返回 404）时自动回退到 elfinder。

use std::sync::atomic::AtomicBool;

use tokio::io::{AsyncRead, AsyncWrite};

use crate::JmsError;
use crate::elfinder::ElfinderSftpChannel;
use crate::koko::KokoConnectParams;
use crate::websftp::{SftpFileEntry, WebSftpChannel};

/// 按服务端版本自动选择的 JMS SFTP 通道。
pub enum JmsSftpChannel {
    Web(WebSftpChannel),
    Elfinder(ElfinderSftpChannel),
}

impl JmsSftpChannel {
    /// 建立 SFTP 通道：先试 Web SFTP，不可用时回退 elfinder（JumpServer v3）。
    pub async fn connect(params: &KokoConnectParams) -> Result<Self, JmsError> {
        match WebSftpChannel::connect(params).await {
            Ok(channel) => Ok(Self::Web(channel)),
            Err(web_err) => {
                tracing::info!(
                    "Koko Web SFTP 不可用（{}），尝试兼容 JumpServer v3 的 elfinder 通道",
                    web_err
                );
                match ElfinderSftpChannel::connect(params).await {
                    Ok(channel) => {
                        tracing::info!("已切换到 JumpServer v3 elfinder SFTP 通道");
                        Ok(Self::Elfinder(channel))
                    }
                    Err(elf_err) => Err(JmsError::ApiError(format!(
                        "Web SFTP 不可用（{web_err}）；JumpServer v3 elfinder 回退也失败（{elf_err}）"
                    ))),
                }
            }
        }
    }

    pub async fn list(&mut self, path: &str) -> Result<(String, Vec<SftpFileEntry>), JmsError> {
        match self {
            Self::Web(channel) => channel.list(path).await,
            Self::Elfinder(channel) => channel.list(path).await,
        }
    }

    pub async fn realpath(&mut self, path: &str) -> Result<String, JmsError> {
        match self {
            Self::Web(channel) => channel.realpath(path).await,
            Self::Elfinder(channel) => channel.realpath(path).await,
        }
    }

    pub async fn mkdir(&mut self, path: &str) -> Result<(), JmsError> {
        match self {
            Self::Web(channel) => channel.mkdir(path).await,
            Self::Elfinder(channel) => channel.mkdir(path).await,
        }
    }

    pub async fn remove(&mut self, path: &str) -> Result<(), JmsError> {
        match self {
            Self::Web(channel) => channel.remove(path).await,
            Self::Elfinder(channel) => channel.remove(path).await,
        }
    }

    pub async fn rename(&mut self, path: &str, new_name: &str) -> Result<(), JmsError> {
        match self {
            Self::Web(channel) => channel.rename(path, new_name).await,
            Self::Elfinder(channel) => channel.rename(path, new_name).await,
        }
    }

    pub async fn download_to_writer<W>(
        &mut self,
        path: &str,
        writer: &mut W,
        cancelled: &AtomicBool,
        progress: impl FnMut(u64),
    ) -> Result<u64, JmsError>
    where
        W: AsyncWrite + Unpin,
    {
        match self {
            Self::Web(channel) => {
                channel
                    .download_to_writer(path, writer, cancelled, progress)
                    .await
            }
            Self::Elfinder(channel) => {
                channel
                    .download_to_writer(path, writer, cancelled, progress)
                    .await
            }
        }
    }

    pub async fn upload_from_reader<R>(
        &mut self,
        path: &str,
        size: u64,
        reader: &mut R,
        cancelled: &AtomicBool,
        progress: impl FnMut(u64),
    ) -> Result<u64, JmsError>
    where
        R: AsyncRead + Unpin,
    {
        match self {
            Self::Web(channel) => {
                channel
                    .upload_from_reader(path, size, reader, cancelled, progress)
                    .await
            }
            Self::Elfinder(channel) => {
                channel
                    .upload_from_reader(path, size, reader, cancelled, progress)
                    .await
            }
        }
    }

    pub async fn read_file(&mut self, path: &str, max_bytes: usize) -> Result<Vec<u8>, JmsError> {
        match self {
            Self::Web(channel) => channel.read_file(path, max_bytes).await,
            Self::Elfinder(channel) => channel.read_file(path, max_bytes).await,
        }
    }

    pub async fn write_file(&mut self, path: &str, content: &[u8]) -> Result<(), JmsError> {
        match self {
            Self::Web(channel) => channel.write_file(path, content).await,
            Self::Elfinder(channel) => channel.write_file(path, content).await,
        }
    }

    pub async fn close(&mut self) {
        match self {
            Self::Web(channel) => channel.close().await,
            Self::Elfinder(channel) => channel.close().await,
        }
    }
}
