//! Terminal 模型层
//!
//! 独立的 Terminal Entity，负责：
//! - PTY/SSH 后端通信
//! - 终端状态管理（Term grid、选择、滚动）
//! - 事件发送（Title、Bell、ChildExit 等）
//!
//! 与 TerminalView 分离，TerminalView 只负责视图逻辑。

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point as AlacPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{Config as TermConfig, Term, TermMode};
use alacritty_terminal::tty::{self, Options as PtyOptions};
use alacritty_terminal::vte::ansi::Color;
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use futures::StreamExt;
use gpui::*;
use one_core::gpui_tokio::Tokio;
use one_core::settings::AppSettings;
use one_core::storage::models::{ActiveConnections, SshAuthMethod, StoredConnection};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, channel, unbounded_channel};
use tokio::sync::oneshot;
use tokio::time::interval;

#[cfg(any(test, target_os = "windows"))]
use std::env;
#[cfg(any(test, target_os = "windows"))]
use std::ffi::OsStr;
#[cfg(any(test, target_os = "windows"))]
use std::path::Path;

use crate::agent::{self, AgentKind};
use crate::history::{
    HistoryEntry, HistoryIndex, PERSISTED_HISTORY_LIMIT, SESSION_HISTORY_LIMIT, ShellHistoryFormat,
    parse_shell_history, push_rich_history_entry,
};
use crate::pty_backend::{GpuiEventProxy, LocalPtyBackend};
#[cfg(not(target_os = "windows"))]
use crate::shell_integration::embedded_shell_integration_script;

use crate::{KokoBackend, LocalConfig, SshBackend, TerminalBackend, TerminalEvent, TerminalSize};
use jms::KokoConnectParams;
use ssh::{
    ChannelEvent, KeyboardInteractiveRequest, KeyboardInteractiveResponder,
    KeyboardInteractiveTarget, SshChannel, SshSessionManager, connect_config_from_params,
};
pub use ssh::{PtyConfig, SshConnectConfig};

/// 文本捕获锚点，见 [`Terminal::text_anchor`]。
#[derive(Clone, Copy, Debug)]
pub struct TextAnchor {
    /// 绝对行号：历史行数 + 光标所在行（0 为可见区顶部）
    pub abs_row: i32,
}

/// [`Terminal::text_since`] 的返回结果。
#[derive(Clone, Debug, Default)]
pub struct CapturedText {
    /// 截取到的文本
    pub text: String,
    /// 文本行数
    pub lines: usize,
    /// 是否因超过行数上限而截断尾部
    pub truncated: bool,
}

/// Terminal 发出的事件，供 TerminalView 订阅
#[derive(Debug, Clone)]
pub enum TerminalModelEvent {
    /// 终端内容已更新，需要重新渲染
    Wakeup,
    /// SSH keyboard-interactive/MFA 请求状态变化
    SshMfaChanged,
    /// shell 开始渲染新的 prompt（OSC 133;A）
    PromptStart,
    /// shell prompt 已渲染完成，用户可以输入（OSC 133;B）
    InputStart,
    /// shell 命令开始执行（OSC 133;C）
    CommandStart,
    /// shell 命令执行完毕（OSC 133;D），携带退出码
    ///
    /// 批量执行（BatchExecute）依赖该事件判断目标是否执行完成。
    CommandFinished { exit_code: i32 },
    /// 批量执行不可见哨兵（OSC 133;E;__MTB_<job>_DONE）
    BatchMarker(String),
    /// 终端标题已更改
    TitleChanged(String),
    /// 终端响铃
    Bell,
    /// 子进程已退出
    ChildExit(i32),
    /// 终端程序请求存储到剪贴板
    ClipboardStore(String),
    /// 远程工作目录变更（OSC 7）
    WorkingDirChanged(String),
    /// ZMODEM（rz/sz）文件传输事件
    Zmodem(crate::zmodem::ZmodemEvent),
}

/// 终端连接状态
#[derive(Clone, PartialEq, Debug)]
pub enum ConnectionState {
    Connected,
    Connecting,
    Disconnected { error: Option<String> },
}

/// 终端连接类型
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TerminalConnectionKind {
    Local,
    Ssh,
    /// JumpServer Koko WebSocket 隧道
    JmsKoko,
}

const SSH_CLEAR_SCREEN_REDRAW_BYTES: &[u8] = b"\x0c";

fn clear_screen_remote_redraw_bytes(kind: TerminalConnectionKind) -> Option<&'static [u8]> {
    match kind {
        TerminalConnectionKind::Ssh | TerminalConnectionKind::JmsKoko => {
            Some(SSH_CLEAR_SCREEN_REDRAW_BYTES)
        }
        TerminalConnectionKind::Local => None,
    }
}

/// SSH 终端配置
#[derive(Clone)]
pub struct SshTerminalConfig {
    pub ssh_config: SshConnectConfig,
    pub pty_config: PtyConfig,
    /// 关闭 shell integration 注入:走裸 request_shell,失去 OSC 集成。
    pub disable_shell_integration: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalMfaPrompt {
    pub prompt: String,
    pub echo: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalMfaRequest {
    pub name: String,
    pub instructions: String,
    pub prompts: Vec<TerminalMfaPrompt>,
}

#[derive(Clone, Default)]
pub struct TerminalMfaResponder {
    state: Arc<StdMutex<TerminalMfaState>>,
    event_tx: Option<UnboundedSender<TerminalEvent>>,
    jump_password: Option<String>,
    target_password: Option<String>,
}

#[derive(Default)]
struct TerminalMfaState {
    pending: Option<TerminalMfaPending>,
}

struct TerminalMfaPending {
    request: TerminalMfaRequest,
    response_tx: Option<oneshot::Sender<Vec<String>>>,
}

impl TerminalMfaResponder {
    pub fn new(
        event_tx: UnboundedSender<TerminalEvent>,
        jump_password: Option<String>,
        target_password: Option<String>,
    ) -> Self {
        Self {
            state: Arc::new(StdMutex::new(TerminalMfaState::default())),
            event_tx: Some(event_tx),
            jump_password,
            target_password,
        }
    }

    pub fn pending_request(&self) -> Option<TerminalMfaRequest> {
        self.state
            .lock()
            .ok()?
            .pending
            .as_ref()
            .map(|pending| pending.request.clone())
    }

    pub fn submit(&self, responses: Vec<String>) -> bool {
        let Some(mut pending) = self
            .state
            .lock()
            .ok()
            .and_then(|mut state| state.pending.take())
        else {
            return false;
        };

        let sent = pending
            .response_tx
            .take()
            .is_some_and(|tx| tx.send(responses).is_ok());
        self.notify_changed();
        sent
    }

    pub fn cancel(&self) -> bool {
        let cleared = self
            .state
            .lock()
            .ok()
            .and_then(|mut state| state.pending.take())
            .is_some();
        if cleared {
            self.notify_changed();
        }
        cleared
    }

    fn notify_changed(&self) {
        if let Some(event_tx) = &self.event_tx {
            let _ = event_tx.send(TerminalEvent::SshMfaChanged);
        }
    }
}

#[async_trait]
impl KeyboardInteractiveResponder for TerminalMfaResponder {
    async fn respond(&self, request: KeyboardInteractiveRequest) -> Result<Vec<String>> {
        let terminal_prompts = request
            .prompts
            .iter()
            .filter(|prompt| !is_ssh_password_prompt(&prompt.prompt))
            .map(|prompt| TerminalMfaPrompt {
                prompt: prompt.prompt.clone(),
                echo: prompt.echo,
            })
            .collect::<Vec<_>>();

        if terminal_prompts.is_empty() {
            return keyboard_interactive_answers_for_terminal(
                &request,
                &[],
                self.jump_password.as_deref(),
                self.target_password.as_deref(),
            );
        }

        let (response_tx, response_rx) = oneshot::channel();
        let terminal_request = TerminalMfaRequest {
            name: request.name.clone(),
            instructions: request.instructions.clone(),
            prompts: terminal_prompts,
        };

        if let Ok(mut state) = self.state.lock() {
            state.pending = Some(TerminalMfaPending {
                request: terminal_request,
                response_tx: Some(response_tx),
            });
        } else {
            return Err(anyhow!("failed to store SSH MFA request"));
        }
        self.notify_changed();

        let responses = response_rx
            .await
            .map_err(|_| anyhow!("SSH MFA response was cancelled"))?;

        keyboard_interactive_answers_for_terminal(
            &request,
            &responses,
            self.jump_password.as_deref(),
            self.target_password.as_deref(),
        )
    }
}

fn keyboard_interactive_answers_for_terminal(
    request: &KeyboardInteractiveRequest,
    responses: &[String],
    jump_password: Option<&str>,
    target_password: Option<&str>,
) -> Result<Vec<String>> {
    let mut response_index = 0;
    let mut answers = Vec::with_capacity(request.prompts.len());

    for prompt in &request.prompts {
        if is_ssh_password_prompt(&prompt.prompt) {
            let password = match request.target {
                KeyboardInteractiveTarget::JumpServer => jump_password,
                KeyboardInteractiveTarget::TargetServer => target_password,
            };
            answers.push(
                password
                    .ok_or_else(|| anyhow!("SSH password prompt has no configured password"))?
                    .to_string(),
            );
        } else {
            let response = responses
                .get(response_index)
                .ok_or_else(|| anyhow!("SSH MFA response is missing"))?;
            if response.trim().is_empty() {
                return Err(anyhow!("SSH MFA response is empty"));
            }
            answers.push(response.clone());
            response_index += 1;
        }
    }

    if response_index == responses.len() {
        Ok(answers)
    } else {
        Err(anyhow!("SSH MFA response count does not match prompts"))
    }
}

fn is_ssh_password_prompt(prompt: &str) -> bool {
    prompt
        .trim()
        .trim_end_matches(':')
        .to_ascii_lowercase()
        .ends_with("password")
}

const DEFAULT_COLS: usize = 80;
const DEFAULT_ROWS: usize = 24;
/// Hard cap for terminal scrollback.  Keeping this bounded is important when
/// several panes receive high-volume output concurrently.
pub const TERMINAL_SCROLLBACK_LIMIT: usize = 10_000;

/// scrollback 允许的最小/最大值（防止误配导致不可用或内存失控）
const SCROLLBACK_MIN: u32 = 1_000;
const SCROLLBACK_MAX: u32 = 100_000;

/// 从全局设置读取 scrollback 上限；设置缺失时回退编译期默认。
fn configured_scrollback(cx: &gpui::App) -> usize {
    cx.try_global::<AppSettings>()
        .map(|s| {
            s.terminal_scrollback_lines
                .clamp(SCROLLBACK_MIN, SCROLLBACK_MAX) as usize
        })
        .unwrap_or(TERMINAL_SCROLLBACK_LIMIT)
}

/// 本地 shell 历史全局缓存：同进程内所有本地终端共享同一份归一化历史，
/// 避免每个终端都读文件 + 克隆 1 万条命令（省内存也省启动 CPU）
#[derive(Default)]
struct LocalShellHistoryCache(Option<Arc<Vec<String>>>);
impl gpui::Global for LocalShellHistoryCache {}

/// 将路径安全地转为 POSIX shell 单参数，避免命令注入。
pub(crate) fn shell_escape_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_string();
    }

    let mut escaped = String::with_capacity(arg.len() + 2);
    escaped.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            escaped.push_str("'\"'\"'");
        } else {
            escaped.push(ch);
        }
    }
    escaped.push('\'');
    escaped
}

fn build_cd_command(dir: &str) -> String {
    format!("cd -- {}", shell_escape_arg(dir))
}

fn build_ssh_base_init_commands(
    working_dir: Option<&str>,
    default_directory: Option<&str>,
    init_script: Option<&str>,
) -> Option<String> {
    let mut commands = Vec::new();

    if let Some(work_dir) = working_dir {
        commands.push(build_cd_command(work_dir));
    } else {
        if let Some(dir) = default_directory.filter(|dir| !dir.is_empty()) {
            commands.push(build_cd_command(dir));
        }
        if let Some(script) = init_script.filter(|script| !script.is_empty()) {
            commands.push(script.to_string());
        }
    }

    (!commands.is_empty()).then(|| commands.join("\n"))
}

fn build_ssh_init_commands(
    working_dir: Option<&str>,
    default_directory: Option<&str>,
    init_script: Option<&str>,
) -> Option<String> {
    build_ssh_base_init_commands(working_dir, default_directory, init_script)
        .filter(|commands| !commands.is_empty())
}

#[cfg(any(test, target_os = "windows"))]
fn path_if_file(path: impl Into<PathBuf>) -> Option<String> {
    let path = path.into();
    path.is_file().then(|| path.to_string_lossy().into_owned())
}

#[cfg(any(test, target_os = "windows"))]
fn find_executable_in_path(path_env: Option<&OsStr>, program: &str) -> Option<String> {
    let path_env = path_env?;
    env::split_paths(path_env)
        .map(|dir| dir.join(program))
        .find_map(path_if_file)
}

#[cfg(any(test, target_os = "windows"))]
fn resolve_default_windows_shell_from_env(
    path_env: Option<&OsStr>,
    system_root: Option<&OsStr>,
    comspec: Option<&OsStr>,
) -> String {
    if let Some(pwsh) = find_executable_in_path(path_env, "pwsh.exe") {
        return pwsh;
    }

    if let Some(system_root) = system_root {
        let powershell = Path::new(system_root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        if let Some(powershell) = path_if_file(powershell) {
            return powershell;
        }
    }

    if let Some(powershell) = find_executable_in_path(path_env, "powershell.exe") {
        return powershell;
    }

    if let Some(comspec) = comspec.and_then(path_if_file) {
        return comspec;
    }

    if let Some(system_root) = system_root {
        let cmd = Path::new(system_root).join("System32").join("cmd.exe");
        if let Some(cmd) = path_if_file(cmd) {
            return cmd;
        }
    }

    "cmd.exe".to_string()
}

#[cfg(target_os = "windows")]
fn build_local_shell(shell: Option<String>, _extra_args: Vec<String>) -> Option<tty::Shell> {
    let program = shell.unwrap_or_else(|| {
        resolve_default_windows_shell_from_env(
            env::var_os("PATH").as_deref(),
            env::var_os("SystemRoot")
                .or_else(|| env::var_os("SYSTEMROOT"))
                .as_deref(),
            env::var_os("COMSPEC").as_deref(),
        )
    });
    Some(tty::Shell::new(program, vec![]))
}

#[cfg(not(target_os = "windows"))]
fn build_local_shell(shell: Option<String>, extra_args: Vec<String>) -> Option<tty::Shell> {
    if extra_args.is_empty() {
        shell.map(|program| tty::Shell::new(program, vec![]))
    } else {
        // 有额外参数（如 --rcfile）时需显式指定 shell 程序
        let program = shell.or_else(|| std::env::var("SHELL").ok())?;
        Some(tty::Shell::new(program, extra_args))
    }
}

fn default_local_working_dir() -> Option<PathBuf> {
    dirs::home_dir()
}

pub fn resolve_local_working_dir(working_dir: Option<String>) -> Option<PathBuf> {
    match working_dir {
        Some(dir) if dir.trim().is_empty() => default_local_working_dir(),
        Some(dir) => Some(PathBuf::from(dir)),
        None => default_local_working_dir(),
    }
}

/// 准备本地终端的 Shell Integration 环境
///
/// 将 `shell_integration.sh` 写入进程级临时目录 `/tmp/myterm-<pid>/`，
/// 仅对当前 OnetCli 进程内的终端会话生效，不污染全局配置。
/// 返回 `(额外环境变量, shell 额外参数)`。
#[cfg(not(target_os = "windows"))]
fn prepare_shell_integration(shell: Option<&str>) -> (Vec<(String, String)>, Vec<String>) {
    // 使用进程级临时目录，确保不影响其他会话或工具
    let session_dir = std::env::temp_dir().join(format!("myterm-{}", std::process::id()));
    if fs::create_dir_all(&session_dir).is_err() {
        tracing::warn!(
            "无法创建临时目录 {}，跳过 Shell Integration",
            session_dir.display()
        );
        return (vec![], vec![]);
    }

    // 写入 shell_integration.sh（含交互式守卫，不影响 rsync/scp 等非交互通道）
    let integration_path = session_dir.join("shell_integration.sh");
    if let Err(e) = fs::write(&integration_path, embedded_shell_integration_script()) {
        tracing::warn!("写入 shell_integration.sh 失败: {e}");
        return (vec![], vec![]);
    }

    let mut extra_env: Vec<(String, String)> =
        vec![("MYTERM_SHELL_INTEGRATION".into(), "1".into())];
    let mut extra_args: Vec<String> = Vec::new();

    // 判断 shell 类型：优先用显式参数，否则读 $SHELL
    let shell_name = shell
        .map(|s| s.to_ascii_lowercase())
        .or_else(|| std::env::var("SHELL").ok().map(|s| s.to_ascii_lowercase()))
        .unwrap_or_default();

    if shell_name.contains("zsh") {
        // zsh: 通过 ZDOTDIR 注入集成脚本
        let zsh_dir = session_dir.join("zsh");
        if fs::create_dir_all(&zsh_dir).is_err() {
            return (extra_env, extra_args);
        }

        let script = integration_path.display();

        // .zshenv — 恢复原始 ZDOTDIR 并 source 用户的 .zshenv
        let zshenv = "ZDOTDIR=\"${_MYTERM_ORIG_ZDOTDIR:-$HOME}\"\n\
                       [[ -f \"$ZDOTDIR/.zshenv\" ]] && source \"$ZDOTDIR/.zshenv\"\n";
        let _ = fs::write(zsh_dir.join(".zshenv"), zshenv);

        // .zshrc — 恢复 ZDOTDIR，source 用户 .zshrc，再 source 集成脚本
        let zshrc = format!(
            "ZDOTDIR=\"${{_MYTERM_ORIG_ZDOTDIR:-$HOME}}\"\n\
             [[ -f \"$ZDOTDIR/.zshrc\" ]] && source \"$ZDOTDIR/.zshrc\"\n\
             source \"{script}\"\n"
        );
        let _ = fs::write(zsh_dir.join(".zshrc"), zshrc);

        let orig = std::env::var("ZDOTDIR").unwrap_or_default();
        extra_env.push(("_MYTERM_ORIG_ZDOTDIR".into(), orig));
        extra_env.push(("ZDOTDIR".into(), zsh_dir.display().to_string()));

        tracing::debug!(
            "已配置 zsh Shell Integration (ZDOTDIR={})",
            zsh_dir.display()
        );
    } else if shell_name.contains("bash") {
        // bash: 通过 --rcfile 注入集成脚本
        let bash_rc = session_dir.join("bash_integration.sh");
        let script = integration_path.display();
        let content = format!(
            "[[ -f \"$HOME/.bashrc\" ]] && source \"$HOME/.bashrc\"\n\
             source \"{script}\"\n"
        );
        let _ = fs::write(&bash_rc, content);

        extra_args.push("--rcfile".into());
        extra_args.push(bash_rc.display().to_string());

        tracing::debug!(
            "已配置 bash Shell Integration (--rcfile={})",
            bash_rc.display()
        );
    } else {
        tracing::debug!("未知 shell 类型 '{shell_name}'，跳过 Shell Integration 注入");
    }

    (extra_env, extra_args)
}

#[cfg(target_os = "windows")]
fn prepare_shell_integration(_shell: Option<&str>) -> (Vec<(String, String)>, Vec<String>) {
    // Windows 暂不支持 Shell Integration
    (vec![], vec![])
}

fn history_file_candidates(preferred_shell: Option<&str>) -> Vec<(PathBuf, ShellHistoryFormat)> {
    let Some(home_dir) = dirs::home_dir() else {
        return Vec::new();
    };

    let mut candidates = Vec::new();
    let lower_shell = preferred_shell.unwrap_or_default().to_ascii_lowercase();
    let prefer_zsh = lower_shell.contains("zsh");

    let bash = (home_dir.join(".bash_history"), ShellHistoryFormat::Bash);
    let zsh = (home_dir.join(".zsh_history"), ShellHistoryFormat::Zsh);

    if prefer_zsh {
        candidates.push(bash);
        candidates.push(zsh);
    } else {
        candidates.push(zsh);
        candidates.push(bash);
    }

    candidates
}

fn load_local_history(preferred_shell: Option<&str>) -> Vec<String> {
    history_file_candidates(preferred_shell)
        .into_iter()
        .filter_map(|(path, format)| fs::read_to_string(path).ok().map(|text| (text, format)))
        .flat_map(|(text, format)| parse_shell_history(&text, format))
        .collect()
}

fn build_remote_history_load_command() -> String {
    [
        "sh -lc",
        "'",
        "if [ -f \"$HOME/.bash_history\" ]; then tail -n 512 \"$HOME/.bash_history\" 2>/dev/null || true; fi;",
        "printf \"\\n__MYTERM_HISTORY_SPLIT__\\n\";",
        "if [ -f \"$HOME/.zsh_history\" ]; then tail -n 512 \"$HOME/.zsh_history\" 2>/dev/null || true; fi",
        "'",
    ]
    .join(" ")
}

fn parse_remote_history_output(output: &str) -> Vec<String> {
    let (bash_history, zsh_history) = output
        .split_once("\n__MYTERM_HISTORY_SPLIT__\n")
        .unwrap_or((output, ""));

    let mut commands = parse_shell_history(bash_history, ShellHistoryFormat::Bash);
    commands.extend(parse_shell_history(zsh_history, ShellHistoryFormat::Zsh));
    commands
}

async fn load_ssh_history(manager: Arc<SshSessionManager>) -> anyhow::Result<Vec<String>> {
    let mut channel = manager.open_channel().await?;
    let command = build_remote_history_load_command();
    channel.exec(&command).await?;

    let mut stdout = Vec::new();
    let mut exit_code = None;

    loop {
        match channel.recv().await {
            Some(ChannelEvent::Data(data)) => stdout.extend(data),
            Some(ChannelEvent::ExitStatus(code)) => exit_code = Some(code),
            Some(ChannelEvent::Eof) | Some(ChannelEvent::Close) | None => break,
            _ => {}
        }
    }

    let _ = channel.close().await;

    if let Some(code) = exit_code {
        anyhow::ensure!(code == 0, "ssh history loader exited with status {code}");
    }

    Ok(parse_remote_history_output(&String::from_utf8_lossy(
        &stdout,
    )))
}

/// 终端模型 Entity
///
/// 负责管理终端的核心状态，包括：
/// - alacritty Term grid
/// - PTY/SSH 后端
/// - 连接状态
/// - 标题
pub struct Terminal {
    /// alacritty 终端状态
    term: Arc<FairMutex<Term<GpuiEventProxy>>>,
    /// PTY/SSH 后端
    backend: Option<Box<dyn TerminalBackend>>,

    /// 终端标题
    title: String,
    /// 正在运行的 AI agent(None = 未检测到或非 agent 命令)
    running_agent: Option<AgentKind>,
    /// 是否检测到 shell integration(OSC 133 事件)。
    /// 激活后以命令检测为准,标题启发式仅用于本地终端等无 integration 的场景。
    shell_integration_active: bool,
    /// 当前工作目录（由 OSC 7 更新，仅 SSH 终端）
    current_working_dir: Option<String>,
    /// 子进程退出码
    child_exited: Option<i32>,
    /// 连接状态
    connection_state: ConnectionState,

    /// 终端尺寸
    cols: usize,
    rows: usize,
    /// 本终端的 scrollback 行数上限（来自设置，重建 surface 时复用）
    scrollback_history: usize,
    /// 最近一次同步给 PTY 的像素尺寸,用于 nudge_resize 重发 SIGWINCH
    pixel_width: u16,
    pixel_height: u16,

    /// SSH 配置（用于重连）
    ssh_config: Option<SshTerminalConfig>,
    /// SSH 会话管理器（同一 SSH tab 共享底层连接）
    ssh_session_manager: Option<Arc<SshSessionManager>>,
    /// SSH keyboard-interactive/MFA 输入响应器
    ssh_mfa_responder: Option<TerminalMfaResponder>,
    /// 事件发送器（用于 SSH 重连）
    event_tx: Option<UnboundedSender<TerminalEvent>>,
    /// 事件代理（用于设置 PtyWrite 回写通道）
    event_proxy: Option<GpuiEventProxy>,
    /// 连接 ID
    connection_id: Option<i64>,
    /// 连接名称
    connection_name: Option<String>,
    /// 初始化命令（连接成功后执行）
    init_commands: Option<String>,
    /// 当前 OnetCli 会话内记录的命令历史（富条目，含 frecency 元数据）
    session_history: VecDeque<HistoryEntry>,
    /// 从 shell 历史文件加载的持久化历史
    /// 本终端的 shell 历史持久化副本（跨终端共享，避免每个终端克隆一份）
    persisted_history: Arc<Vec<String>>,
    /// 历史 revision：session_history / persisted_history 每次变化都递增，
    /// 供视图层判断是否需要重新计算历史建议。
    history_revision: u64,
    /// 历史建议索引缓存：以 (history_revision, current_working_dir) 为失效键，
    /// 历史不变时按键查询只做线性扫描，不再重复克隆/小写化全部历史。
    history_index: RefCell<HistoryIndexCache>,
    /// 当前连接尝试代次，用于忽略过期的异步回调
    connection_generation: u64,
    /// 取消尚未完成的 Koko 握手任务。
    koko_connect_cancel: Option<oneshot::Sender<()>>,

    /// 连接类型
    connection_kind: TerminalConnectionKind,
    /// 是否成功建立过连接。用于区分「JMS 占位终端」与「连接后断链」。
    ever_connected: bool,
}

#[derive(Clone)]
pub struct TerminalScrollProxy {
    term: Arc<FairMutex<Term<GpuiEventProxy>>>,
    event_tx: Option<UnboundedSender<TerminalEvent>>,
}

/// 渲染帧所需的终端状态快照：一次加锁取齐，避免 UI 线程逐项争抢 FairMutex。
#[derive(Clone, Copy, Debug)]
pub struct TerminalUiSnapshot {
    pub display_offset: usize,
    pub history_size: usize,
    pub mode: TermMode,
    pub has_selection: bool,
}

/// 历史建议索引缓存：以 (history_revision, current_working_dir) 作为失效键。
#[derive(Default)]
struct HistoryIndexCache {
    key: Option<(u64, Option<String>)>,
    index: HistoryIndex,
}

/// Snapshot of terminal scroll state, captured in a single lock acquisition
/// to ensure consistency.
#[derive(Clone, Debug)]
pub struct TerminalScrollSnapshot {
    pub display_offset: usize,
    pub history_size: usize,
    pub screen_lines: usize,
    pub columns: usize,
}

impl TerminalScrollProxy {
    /// Snapshot all scroll-related state in a single lock acquisition
    /// to avoid inconsistency from multiple separate locks.
    pub fn snapshot(&self) -> TerminalScrollSnapshot {
        let term = self.term.lock();
        TerminalScrollSnapshot {
            display_offset: term.grid().display_offset(),
            history_size: term.history_size(),
            screen_lines: term.screen_lines(),
            columns: term.columns(),
        }
    }

    pub fn display_offset(&self) -> usize {
        self.term.lock().grid().display_offset()
    }

    pub fn history_size(&self) -> usize {
        self.term.lock().history_size()
    }

    pub fn screen_lines(&self) -> usize {
        self.term.lock().screen_lines()
    }

    pub fn columns(&self) -> usize {
        self.term.lock().columns()
    }

    pub fn mode(&self) -> TermMode {
        *self.term.lock().mode()
    }

    pub fn scroll_display_delta(&self, delta: i32) {
        if delta == 0 {
            return;
        }
        self.term
            .lock()
            .scroll_display(alacritty_terminal::grid::Scroll::Delta(delta));
        if let Some(tx) = &self.event_tx {
            let _ = tx.send(TerminalEvent::Wakeup);
        }
    }
}

impl Terminal {
    fn new_local_disconnected(error: String, cx: &mut Context<Self>) -> Self {
        let (event_tx, event_rx) = unbounded_channel::<TerminalEvent>();
        let scrollback_history = configured_scrollback(cx);
        let (term, event_proxy, _colors) = Self::create_term(
            DEFAULT_COLS,
            DEFAULT_ROWS,
            event_tx.clone(),
            scrollback_history,
        );

        Self::spawn_event_loop(event_rx, event_proxy.wakeup_pending_handle(), cx);

        Self {
            term,
            backend: None,
            title: String::new(),
            running_agent: None,
            shell_integration_active: false,
            current_working_dir: None,
            child_exited: None,
            connection_state: ConnectionState::Disconnected { error: Some(error) },
            cols: DEFAULT_COLS,
            rows: DEFAULT_ROWS,
            scrollback_history,
            pixel_width: 0,
            pixel_height: 0,
            ssh_config: None,
            ssh_session_manager: None,
            ssh_mfa_responder: None,
            event_tx: Some(event_tx),
            event_proxy: None,
            connection_id: None,
            connection_name: None,
            init_commands: None,
            session_history: VecDeque::new(),
            persisted_history: Arc::new(Vec::new()),
            history_revision: 0,
            history_index: RefCell::new(HistoryIndexCache::default()),
            connection_generation: 0,
            koko_connect_cancel: None,
            connection_kind: TerminalConnectionKind::Local,
            ever_connected: false,
        }
    }

    pub fn new_local_or_disconnected(
        config: LocalConfig,
        cx: &mut Context<Self>,
    ) -> (Self, Option<String>) {
        match Self::new_local(config, cx) {
            Ok(terminal) => (terminal, None),
            Err(error) => {
                let message = error.to_string();
                (
                    Self::new_local_disconnected(message.clone(), cx),
                    Some(message),
                )
            }
        }
    }

    /// 创建本地终端
    pub fn new_local(config: LocalConfig, cx: &mut Context<Self>) -> Result<Self> {
        let (event_tx, event_rx) = unbounded_channel::<TerminalEvent>();
        let scrollback_history = configured_scrollback(cx);
        let (term, event_proxy, _colors) = Self::create_term(
            DEFAULT_COLS,
            DEFAULT_ROWS,
            event_tx.clone(),
            scrollback_history,
        );
        let LocalConfig {
            shell,
            working_dir,
            env,
        } = config;
        let history_shell = shell.clone();
        let working_directory = resolve_local_working_dir(working_dir);

        // 准备 Shell Integration 环境（写入集成脚本、生成 wrapper 配置）
        let (integration_env, shell_args) = prepare_shell_integration(shell.as_deref());

        // 合并用户环境变量与 Shell Integration 环境变量
        let mut env_pairs = env;
        env_pairs.extend(integration_env);

        let pty_options = PtyOptions {
            shell: build_local_shell(shell, shell_args),
            working_directory,
            env: env_pairs.into_iter().collect(),
            drain_on_exit: true,
            #[cfg(target_os = "windows")]
            escape_args: true,
        };
        let local_backend = LocalPtyBackend::new(
            term.clone(),
            event_proxy.clone(),
            pty_options,
            event_tx.clone(),
        )?;

        Self::spawn_event_loop(event_rx, event_proxy.wakeup_pending_handle(), cx);
        Self::spawn_local_history_loader(history_shell.as_deref(), cx);

        Ok(Self {
            term,
            backend: Some(Box::new(local_backend)),
            title: String::new(),
            running_agent: None,
            shell_integration_active: false,
            current_working_dir: None,
            child_exited: None,
            connection_state: ConnectionState::Connected,
            cols: DEFAULT_COLS,
            rows: DEFAULT_ROWS,
            scrollback_history,
            pixel_width: 0,
            pixel_height: 0,
            ssh_config: None,
            ssh_session_manager: None,
            ssh_mfa_responder: None,
            event_tx: Some(event_tx),
            event_proxy: None, // 本地终端的 event_proxy 已在 LocalPtyBackend 中设置
            connection_id: None,
            connection_name: None,
            init_commands: None,
            session_history: VecDeque::new(),
            persisted_history: Arc::new(Vec::new()),
            history_revision: 0,
            history_index: RefCell::new(HistoryIndexCache::default()),
            connection_generation: 0,
            koko_connect_cancel: None,
            connection_kind: TerminalConnectionKind::Local,
            ever_connected: true,
        })
    }

    pub fn clear_screen(&mut self, cx: &mut Context<Self>) {
        let mut term = self.term.lock();
        term.grid_mut().reset::<Color>();
        term.selection = None;
        drop(term);
        if let Some(bytes) = clear_screen_remote_redraw_bytes(self.connection_kind) {
            self.write(bytes);
        }
        cx.emit(TerminalModelEvent::Wakeup);
    }

    /// 创建 SSH 终端
    pub fn new_ssh(
        conn: StoredConnection,
        cx: &mut Context<Self>,
        working_dir: Option<&str>,
    ) -> Self {
        let ssh_params = conn
            .to_ssh_params()
            .expect("StoredConnection should contain valid SSH params");

        let target_password = match &ssh_params.auth_method {
            SshAuthMethod::Password { password } => Some(password.clone()),
            _ => None,
        };
        let jump_password =
            ssh_params
                .jump_server
                .as_ref()
                .and_then(|jump| match &jump.auth_method {
                    SshAuthMethod::Password { password } => Some(password.clone()),
                    _ => None,
                });

        // 构建初始化命令
        let init_commands = build_ssh_init_commands(
            working_dir,
            ssh_params.default_directory.as_deref(),
            ssh_params.init_script.as_deref(),
        );

        let mut ssh_config = connect_config_from_params(&ssh_params);

        let pty_config = PtyConfig::default();
        let (event_tx, event_rx) = unbounded_channel::<TerminalEvent>();
        let ssh_mfa_responder =
            TerminalMfaResponder::new(event_tx.clone(), jump_password, target_password);
        ssh_config.keyboard_interactive_responder = Some(Arc::new(ssh_mfa_responder.clone()));
        let config = SshTerminalConfig {
            ssh_config,
            pty_config,
            disable_shell_integration: ssh_params.disable_shell_integration.unwrap_or(false),
        };
        let ssh_session_manager = Arc::new(SshSessionManager::new(config.ssh_config.clone()));

        let cols = config.pty_config.width as usize;
        let rows = config.pty_config.height as usize;

        let scrollback_history = configured_scrollback(cx);
        let (term, event_proxy, _colors) =
            Self::create_term(cols, rows, event_tx.clone(), scrollback_history);
        let (disconnect_tx, disconnect_rx) = oneshot::channel::<()>();
        let connection_generation = 1;

        Self::spawn_disconnect_handler(disconnect_rx, connection_generation, cx);
        Self::spawn_event_loop(event_rx, event_proxy.wakeup_pending_handle(), cx);
        Self::spawn_ssh_connect(
            ssh_session_manager.clone(),
            config.clone(),
            term.clone(),
            event_proxy.clone(),
            event_tx.clone(),
            conn.id,
            Some(disconnect_tx),
            init_commands.clone(),
            connection_generation,
            cx,
        );
        Self::spawn_ssh_history_loader(ssh_session_manager.clone(), cx);

        Self {
            term,
            backend: None,
            title: String::new(),
            running_agent: None,
            shell_integration_active: false,
            current_working_dir: None,
            child_exited: None,
            connection_state: ConnectionState::Connecting,
            cols,
            rows,
            scrollback_history,
            pixel_width: 0,
            pixel_height: 0,
            ssh_config: Some(config),
            ssh_session_manager: Some(ssh_session_manager),
            ssh_mfa_responder: Some(ssh_mfa_responder),
            event_tx: Some(event_tx),
            event_proxy: Some(event_proxy),
            connection_id: conn.id,
            connection_name: Some(conn.name),
            init_commands,
            session_history: VecDeque::new(),
            persisted_history: Arc::new(Vec::new()),
            history_revision: 0,
            history_index: RefCell::new(HistoryIndexCache::default()),
            connection_generation,
            koko_connect_cancel: None,
            connection_kind: TerminalConnectionKind::Ssh,
            ever_connected: false,
        }
    }

    fn next_connection_generation(&mut self) -> u64 {
        self.connection_generation = self.connection_generation.wrapping_add(1).max(1);
        self.connection_generation
    }

    /// 创建 JumpServer Koko WebSocket 终端
    pub fn new_jms_koko(params: KokoConnectParams, cx: &mut Context<Self>) -> Self {
        let title = params.title.clone();
        let (event_tx, event_rx) = unbounded_channel::<TerminalEvent>();

        let cols = 80usize;
        let rows = 24usize;
        let scrollback_history = configured_scrollback(cx);
        let (term, event_proxy, _colors) =
            Self::create_term(cols, rows, event_tx.clone(), scrollback_history);
        let (disconnect_tx, disconnect_rx) = oneshot::channel::<()>();
        let connection_generation = 1;

        Self::spawn_disconnect_handler(disconnect_rx, connection_generation, cx);
        Self::spawn_event_loop(event_rx, event_proxy.wakeup_pending_handle(), cx);
        let koko_connect_cancel = Self::spawn_koko_connect(
            params,
            term.clone(),
            event_proxy.clone(),
            event_tx.clone(),
            Some(disconnect_tx),
            cols as u16,
            rows as u16,
            connection_generation,
            cx,
        );

        Self {
            term,
            backend: None,
            title,
            running_agent: None,
            shell_integration_active: false,
            current_working_dir: None,
            child_exited: None,
            connection_state: ConnectionState::Connecting,
            cols,
            rows,
            scrollback_history,
            pixel_width: 0,
            pixel_height: 0,
            ssh_config: None,
            ssh_session_manager: None,
            ssh_mfa_responder: None,
            event_tx: Some(event_tx),
            event_proxy: Some(event_proxy),
            connection_id: None,
            connection_name: None,
            init_commands: None,
            session_history: VecDeque::new(),
            persisted_history: Arc::new(Vec::new()),
            history_revision: 0,
            history_index: RefCell::new(HistoryIndexCache::default()),
            connection_generation,
            koko_connect_cancel: Some(koko_connect_cancel),
            connection_kind: TerminalConnectionKind::JmsKoko,
            ever_connected: false,
        }
    }

    /// 创建 JMS Koko 占位终端(未连接,等待用户从资产树选择资产后再连接)
    ///
    /// 仿 [`Self::new_local_disconnected`]:无 backend、`Disconnected { error: None }`、
    /// 保留 event_tx/event_proxy 与事件循环,以便后续 [`Self::connect_jms_koko`] 复用。
    pub fn new_jms_koko_placeholder(cx: &mut Context<Self>) -> Self {
        let (event_tx, event_rx) = unbounded_channel::<TerminalEvent>();
        let cols = 80usize;
        let rows = 24usize;
        let scrollback_history = configured_scrollback(cx);
        let (term, event_proxy, _colors) =
            Self::create_term(cols, rows, event_tx.clone(), scrollback_history);

        Self::spawn_event_loop(event_rx, event_proxy.wakeup_pending_handle(), cx);

        Self {
            term,
            backend: None,
            title: String::new(),
            running_agent: None,
            shell_integration_active: false,
            current_working_dir: None,
            child_exited: None,
            connection_state: ConnectionState::Disconnected { error: None },
            cols,
            rows,
            scrollback_history,
            pixel_width: 0,
            pixel_height: 0,
            ssh_config: None,
            ssh_session_manager: None,
            ssh_mfa_responder: None,
            event_tx: Some(event_tx),
            event_proxy: Some(event_proxy),
            connection_id: None,
            connection_name: None,
            init_commands: None,
            session_history: VecDeque::new(),
            persisted_history: Arc::new(Vec::new()),
            history_revision: 0,
            history_index: RefCell::new(HistoryIndexCache::default()),
            connection_generation: 0,
            koko_connect_cancel: None,
            connection_kind: TerminalConnectionKind::JmsKoko,
            ever_connected: false,
        }
    }

    /// 在已有(占位或已断开的)JMS Koko 终端上发起连接
    ///
    /// 复用 [`Self::spawn_koko_connect`],通过递增 `connection_generation` 让旧连接的
    /// 回调失效。连接成功后 [`Self::handle_koko_result`] 会设置 backend 并同步尺寸。
    pub fn connect_jms_koko(&mut self, params: KokoConnectParams, cx: &mut Context<Self>) {
        let title = params.title.clone();
        if !title.is_empty() {
            self.title = title;
        }

        // Invalidate and cancel a previous connection attempt before starting another one.
        if let Some(cancel) = self.koko_connect_cancel.take() {
            let _ = cancel.send(());
        }
        if let Some(backend) = self.backend.take() {
            backend.shutdown();
        }

        let Some(event_tx) = self.event_tx.clone() else {
            tracing::error!("占位终端缺少 event_tx,无法连接 Koko");
            return;
        };
        let event_proxy = match self.event_proxy.clone() {
            Some(p) => p,
            None => {
                tracing::error!("占位终端缺少 event_proxy,无法连接 Koko");
                return;
            }
        };

        let generation = self.next_connection_generation();
        self.connection_state = ConnectionState::Connecting;

        let (disconnect_tx, disconnect_rx) = oneshot::channel::<()>();
        Self::spawn_disconnect_handler(disconnect_rx, generation, cx);
        self.koko_connect_cancel = Some(Self::spawn_koko_connect(
            params,
            self.term.clone(),
            event_proxy,
            event_tx,
            Some(disconnect_tx),
            self.cols as u16,
            self.rows as u16,
            generation,
            cx,
        ));
        cx.emit(TerminalModelEvent::Wakeup);
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_koko_connect(
        params: KokoConnectParams,
        term: Arc<FairMutex<Term<GpuiEventProxy>>>,
        event_proxy: GpuiEventProxy,
        event_tx: UnboundedSender<TerminalEvent>,
        on_disconnect: Option<oneshot::Sender<()>>,
        init_cols: u16,
        init_rows: u16,
        generation: u64,
        cx: &mut Context<Self>,
    ) -> oneshot::Sender<()> {
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let (notify_tx, mut notify_rx) = channel::<()>(1);
        let wakeup_pending = event_proxy.wakeup_pending_handle();

        let task = Tokio::spawn(cx, async move {
            let event_tx_clone = event_tx.clone();
            tokio::spawn(async move {
                while notify_rx.recv().await.is_some() {
                    if wakeup_pending.swap(true, Ordering::AcqRel) {
                        continue;
                    }
                    let _ = event_tx_clone.send(TerminalEvent::Wakeup);
                }
            });

            let disconnect_tx = on_disconnect.map(|tx| {
                let (sender, mut receiver) = unbounded_channel::<()>();
                tokio::spawn(async move {
                    if receiver.recv().await.is_some() {
                        let _ = tx.send(());
                    }
                });
                sender
            });

            tokio::select! {
                result = KokoBackend::connect(
                    params,
                    term,
                    event_proxy,
                    event_tx,
                    notify_tx,
                    disconnect_tx,
                    init_cols,
                    init_rows,
                ) => result,
                _ = cancel_rx => Err(anyhow!("Koko 连接已取消")),
            }
        });

        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.handle_koko_result(result, generation, cx);
            });
        })
        .detach();

        cancel_tx
    }

    fn handle_koko_result(
        &mut self,
        result: Result<Result<KokoBackend, anyhow::Error>, tokio::task::JoinError>,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if !self.is_current_connection_generation(generation) {
            if let Ok(Ok(backend)) = result {
                backend.shutdown();
            }
            return;
        }

        match result {
            Ok(Ok(backend)) => {
                self.connection_state = ConnectionState::Connected;
                self.ever_connected = true;
                self.set_connection_active(true, cx);
                self.term.lock().resize(TermDimensions {
                    cols: self.cols,
                    rows: self.rows,
                });
                tracing::info!("Koko 连接成功，同步终端尺寸: {}x{}", self.cols, self.rows);
                backend.resize(TerminalSize {
                    rows: self.rows as u16,
                    cols: self.cols as u16,
                    pixel_width: self.pixel_width,
                    pixel_height: self.pixel_height,
                });
                self.backend = Some(Box::new(backend));
            }
            Ok(Err(e)) => {
                self.connection_state = ConnectionState::Disconnected {
                    error: Some(format_connection_error(&e)),
                };
                self.set_connection_active(false, cx);
            }
            Err(e) => {
                self.connection_state = ConnectionState::Disconnected {
                    error: Some(e.to_string()),
                };
                self.set_connection_active(false, cx);
            }
        }
        cx.emit(TerminalModelEvent::Wakeup);
    }

    fn is_current_connection_generation(&self, generation: u64) -> bool {
        self.connection_generation == generation
    }

    fn create_term(
        cols: usize,
        rows: usize,
        event_tx: UnboundedSender<TerminalEvent>,
        scrollback_history: usize,
    ) -> (
        Arc<FairMutex<Term<GpuiEventProxy>>>,
        GpuiEventProxy,
        alacritty_terminal::term::color::Colors,
    ) {
        let term_config = TermConfig {
            scrolling_history: scrollback_history,
            ..Default::default()
        };
        let event_proxy = GpuiEventProxy::new(event_tx);
        let term = Term::new(
            term_config,
            &TermDimensions { cols, rows },
            event_proxy.clone(),
        );
        let colors = term.colors().clone();
        (Arc::new(FairMutex::new(term)), event_proxy, colors)
    }

    fn spawn_local_history_loader(preferred_shell: Option<&str>, cx: &mut Context<Self>) {
        // 命中缓存 → 直接共享，不再读文件
        if let Some(cached) = cx
            .try_global::<LocalShellHistoryCache>()
            .and_then(|c| c.0.clone())
        {
            cx.spawn(async move |this: WeakEntity<Self>, cx| {
                let _ = this.update(cx, |terminal, cx| {
                    terminal.set_persisted_history_shared(cached, cx);
                });
            })
            .detach();
            return;
        }

        let preferred_shell = preferred_shell.map(str::to_string);
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let history = load_local_history(preferred_shell.as_deref());
            let shared = Arc::new(Self::normalize_history_list(history));

            let _ = cx.update(|cx| {
                cx.set_global(LocalShellHistoryCache(Some(shared.clone())));
            });
            let _ = this.update(cx, |terminal, cx| {
                terminal.set_persisted_history_shared(shared, cx);
            });
        })
        .detach();
    }

    fn spawn_ssh_history_loader(manager: Arc<SshSessionManager>, cx: &mut Context<Self>) {
        let task = Tokio::spawn(cx, async move { load_ssh_history(manager).await });

        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let Ok(Ok(history)) = task.await else {
                return;
            };
            let _ = this.update(cx, |terminal, cx| {
                terminal.set_persisted_history_shared(
                    Arc::new(Self::normalize_history_list(history)),
                    cx,
                );
            });
        })
        .detach();
    }

    fn spawn_event_loop(
        mut event_rx: UnboundedReceiver<TerminalEvent>,
        wakeup_pending: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        let _entity = cx.entity().downgrade();
        let (render_tx, mut render_rx) = futures::channel::mpsc::unbounded::<TerminalEvent>();

        // 后台事件聚合任务 - 自适应节流
        //
        // Limit output-driven UI wakeups to roughly one frame per 16ms.
        // This leaves the GPUI thread room for keyboard and mouse events.
        Tokio::spawn(cx, async move {
            let fast_interval = Duration::from_millis(16);
            let idle_interval = Duration::from_millis(100);
            let mut ticker = interval(idle_interval);
            ticker.reset_immediately();
            let mut pending_wakeup = false;
            let mut pending_events: Vec<TerminalEvent> = Vec::new();
            // 最近一次收到事件的时刻，用于检测空闲状态
            let mut last_event_at: Option<std::time::Instant> = None;

            loop {
                tokio::select! {
                    result = event_rx.recv() => {
                        match result {
                            None => break,
                            Some(event) => {
                                last_event_at = Some(std::time::Instant::now());
                                // 收到事件时切换到快速 tick
                                ticker = tokio::time::interval(fast_interval);
                                ticker.reset_immediately();
                                match &event {
                                    TerminalEvent::Wakeup => pending_wakeup = true,
                                    _ => pending_events.push(event),
                                }
                            }
                        }
                    }
                    _ = ticker.tick() => {
                        // 如果连续 2 秒没有新事件，切换到空闲间隔
                        if let Some(last) = last_event_at {
                            if last.elapsed() >= Duration::from_secs(2) {
                                ticker = tokio::time::interval(idle_interval);
                                ticker.reset_immediately();
                            }
                        }
                        // 先发送非 Wakeup 事件
                        for event in pending_events.drain(..) {
                            if render_tx.unbounded_send(event).is_err() {
                                return;
                            }
                        }
                        // 最后发送 Wakeup
                        if pending_wakeup {
                            pending_wakeup = false;
                            // 转发完毕后允许 alacritty 线程的下一次 Wakeup 重新入队，
                            // 避免高速输出时被 GpuiEventProxy 的去重永久吞掉
                            wakeup_pending.store(false, Ordering::Release);
                            if render_tx.unbounded_send(TerminalEvent::Wakeup).is_err() {
                                return;
                            }
                        }
                    }
                }
            }
        })
        .detach();

        // GPUI 线程事件处理
        cx.spawn(async move |this, cx| {
            while let Some(event) = render_rx.next().await {
                if this
                    .update(cx, |this, cx| {
                        this.handle_terminal_event(event, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn spawn_disconnect_handler(
        disconnect_rx: tokio::sync::oneshot::Receiver<()>,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        let entity = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let _ = disconnect_rx.await;
            let _ = entity.update(cx, |this, cx| {
                if !this.is_current_connection_generation(generation) {
                    return;
                }
                this.connection_state = ConnectionState::Disconnected { error: None };
                this.backend = None;
                this.set_connection_active(false, cx);
                cx.emit(TerminalModelEvent::Wakeup);
            });
        })
        .detach();
    }

    fn spawn_ssh_connect(
        session_manager: Arc<SshSessionManager>,
        config: SshTerminalConfig,
        term: Arc<FairMutex<Term<GpuiEventProxy>>>,
        event_proxy: GpuiEventProxy,
        event_tx: UnboundedSender<TerminalEvent>,
        connection_id: Option<i64>,
        on_disconnect: Option<tokio::sync::oneshot::Sender<()>>,
        init_commands: Option<String>,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        // 创建 SSH 后端需要的通知通道（UnboundedSender<()>）
        let (notify_tx, mut notify_rx) = unbounded_channel::<()>();

        let task = Tokio::spawn(cx, async move {
            // 转发 SSH 通知到事件通道（必须在 tokio runtime 内部）
            let event_tx_clone = event_tx.clone();
            tokio::spawn(async move {
                while notify_rx.recv().await.is_some() {
                    let _ = event_tx_clone.send(TerminalEvent::Wakeup);
                }
            });

            let disconnect_tx = on_disconnect.map(|tx| {
                let (sender, mut receiver) = unbounded_channel::<()>();
                tokio::spawn(async move {
                    if receiver.recv().await.is_some() {
                        let _ = tx.send(());
                    }
                });
                sender
            });
            SshBackend::connect(
                session_manager,
                config.pty_config,
                connection_id,
                term,
                event_proxy,
                event_tx,
                notify_tx,
                disconnect_tx,
                init_commands,
                config.disable_shell_integration,
            )
            .await
        });

        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.handle_ssh_result(result, generation, cx);
            });
        })
        .detach();
    }

    fn handle_ssh_result(
        &mut self,
        result: Result<Result<SshBackend, anyhow::Error>, tokio::task::JoinError>,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if !self.is_current_connection_generation(generation) {
            if let Ok(Ok(backend)) = result {
                backend.shutdown();
            }
            return;
        }

        match result {
            Ok(Ok(backend)) => {
                self.connection_state = ConnectionState::Connected;
                self.ever_connected = true;
                self.set_connection_active(true, cx);
                // 连接后重新调整终端大小
                self.term.lock().resize(TermDimensions {
                    cols: self.cols,
                    rows: self.rows,
                });
                // 重要：将当前终端尺寸同步到新连接的 SSH 后端
                // 因为远程 PTY 是用 PtyConfig 默认尺寸（80x24）创建的，
                // 需要调整到当前实际尺寸
                tracing::info!(
                    "SSH 连接成功，同步终端尺寸到远程: {}x{}",
                    self.cols,
                    self.rows
                );
                backend.resize(TerminalSize {
                    rows: self.rows as u16,
                    cols: self.cols as u16,
                    pixel_width: self.pixel_width,
                    pixel_height: self.pixel_height,
                });
                self.backend = Some(Box::new(backend));
            }
            Ok(Err(e)) => {
                if let Some(responder) = &self.ssh_mfa_responder {
                    responder.cancel();
                }
                self.connection_state = ConnectionState::Disconnected {
                    error: Some(format_connection_error(&e)),
                };
                self.set_connection_active(false, cx);
            }
            Err(e) => {
                if let Some(responder) = &self.ssh_mfa_responder {
                    responder.cancel();
                }
                self.connection_state = ConnectionState::Disconnected {
                    error: Some(e.to_string()),
                };
                self.set_connection_active(false, cx);
            }
        }
        cx.emit(TerminalModelEvent::Wakeup);
    }

    fn set_connection_active(&self, active: bool, cx: &mut Context<Self>) {
        let Some(connection_id) = self.connection_id else {
            return;
        };

        let global_state = cx.global_mut::<ActiveConnections>();
        if active {
            global_state.add(connection_id);
        } else {
            global_state.remove(connection_id);
        }
    }

    fn record_history_entry(&mut self, command: &str, cx: &mut Context<Self>) {
        let entry =
            HistoryEntry::new(command.to_string()).with_cwd(self.current_working_dir.clone());
        if push_rich_history_entry(&mut self.session_history, entry, SESSION_HISTORY_LIMIT) {
            self.history_revision = self.history_revision.wrapping_add(1);
            cx.emit(TerminalModelEvent::Wakeup);
        }
    }

    /// 归一化历史列表（去空白、去重限长），供本地/SSH 历史加载共用
    fn normalize_history_list(history: Vec<String>) -> Vec<String> {
        history
            .into_iter()
            .filter_map(|command| crate::history::normalize_history_command(&command))
            .rev()
            .take(PERSISTED_HISTORY_LIMIT)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
    }

    /// 共享版本：多个终端可传入同一份 Arc 历史而无克隆开销
    fn set_persisted_history_shared(&mut self, history: Arc<Vec<String>>, cx: &mut Context<Self>) {
        if self.persisted_history.as_ref() != history.as_ref() {
            self.persisted_history = history;
            self.history_revision = self.history_revision.wrapping_add(1);
            cx.emit(TerminalModelEvent::Wakeup);
        }
    }

    fn handle_terminal_event(&mut self, event: TerminalEvent, cx: &mut Context<Self>) {
        tracing::debug!(
            target: "terminal.history_prompt.osc",
            event = ?event,
            "terminal model handling terminal event"
        );
        match event {
            TerminalEvent::Wakeup => {
                cx.emit(TerminalModelEvent::Wakeup);
            }
            TerminalEvent::SshMfaChanged => {
                cx.emit(TerminalModelEvent::SshMfaChanged);
            }
            TerminalEvent::PromptStart => {
                // 回到提示符 = 命令窗口结束,同时激活 shell integration 标记
                self.shell_integration_active = true;
                self.running_agent = None;
                cx.emit(TerminalModelEvent::PromptStart);
            }
            TerminalEvent::InputStart => {
                self.shell_integration_active = true;
                self.running_agent = None;
                cx.emit(TerminalModelEvent::InputStart);
            }
            TerminalEvent::CommandStart { command } => {
                self.shell_integration_active = true;
                // 粘性检测:仅命中已知 agent 时覆盖,避免管道后续命令抹掉已识别的 agent
                if let Some(kind) = command.as_deref().and_then(agent::detect_from_command) {
                    self.running_agent = Some(kind);
                }
                cx.emit(TerminalModelEvent::CommandStart);
            }
            TerminalEvent::TitleChanged(title) => {
                // 无 shell integration 的会话(本地终端/PowerShell 等)用标题启发式:
                // agent 设置的标题匹配已知特征则点亮图标,标题变走则清除。
                if !self.shell_integration_active {
                    self.running_agent = agent::detect_from_title(&title);
                }
                self.title = title.clone();
                cx.emit(TerminalModelEvent::TitleChanged(title));
            }
            TerminalEvent::Bell => {
                cx.emit(TerminalModelEvent::Bell);
            }
            TerminalEvent::ChildExit(code) => {
                self.child_exited = Some(code);
                self.running_agent = None;
                cx.emit(TerminalModelEvent::ChildExit(code));
            }
            TerminalEvent::ClipboardStore(_ty, data) => {
                cx.emit(TerminalModelEvent::ClipboardStore(data));
            }
            TerminalEvent::ClipboardLoad(_ty) => {
                // 剪贴板加载由 TerminalView 处理
            }
            TerminalEvent::WorkingDirChanged(path) => {
                self.current_working_dir = Some(path.clone());
                cx.emit(TerminalModelEvent::WorkingDirChanged(path));
            }
            TerminalEvent::CommandFinished { exit_code } => {
                // 命令执行完毕（OSC 133;D）— 将退出码记录到最后一条历史条目
                self.running_agent = None;
                tracing::debug!("命令执行完毕，退出码: {}", exit_code);
                if let Some(last) = self.session_history.back_mut() {
                    last.exit_code = Some(exit_code);
                    self.history_revision = self.history_revision.wrapping_add(1);
                }
                cx.emit(TerminalModelEvent::CommandFinished { exit_code });
            }
            TerminalEvent::BatchMarker(marker) => {
                cx.emit(TerminalModelEvent::BatchMarker(marker));
            }
            TerminalEvent::CommandRecorded(command) => {
                self.record_history_entry(&command, cx);
            }
            TerminalEvent::Zmodem(event) => {
                cx.emit(TerminalModelEvent::Zmodem(event));
            }
        }
    }

    // ========== 公共 API ==========

    /// 获取 Term 的共享引用
    pub fn term(&self) -> &Arc<FairMutex<Term<GpuiEventProxy>>> {
        &self.term
    }

    /// 获取终端标题
    pub fn title(&self) -> &str {
        &self.title
    }

    /// 获取当前运行的 AI agent(None = 未检测到)
    pub fn running_agent(&self) -> Option<AgentKind> {
        self.running_agent.clone()
    }

    /// 获取子进程退出码
    pub fn child_exited(&self) -> Option<i32> {
        self.child_exited
    }

    /// 获取连接状态
    pub fn connection_state(&self) -> &ConnectionState {
        &self.connection_state
    }

    /// 获取连接名称
    pub fn connection_name(&self) -> Option<&str> {
        self.connection_name.as_deref()
    }

    /// 获取连接 ID
    pub fn connection_id(&self) -> Option<i64> {
        self.connection_id
    }

    /// 获取当前工作目录（由 OSC 7 更新，仅 SSH 终端）
    pub fn current_working_dir(&self) -> Option<&str> {
        self.current_working_dir.as_deref()
    }

    /// 历史 revision：session / persisted 历史每次变化都会递增。
    pub fn history_revision(&self) -> u64 {
        self.history_revision
    }

    /// 用缓存的 [`HistoryIndex`] 查询历史建议；历史与 cwd 都没变时不重建索引。
    fn with_history_index<R>(&self, f: impl FnOnce(&HistoryIndex) -> R) -> R {
        let current_cwd = self.current_working_dir.clone();
        let mut cache = self.history_index.borrow_mut();
        let key_matches = cache
            .key
            .as_ref()
            .is_some_and(|(revision, cwd)| *revision == self.history_revision && *cwd == current_cwd);
        if !key_matches {
            cache.index =
                HistoryIndex::build(&self.session_history, &self.persisted_history, current_cwd.as_deref());
            cache.key = Some((self.history_revision, current_cwd));
        }
        f(&cache.index)
    }

    pub fn history_suggestions(&self, prefix: &str, limit: usize) -> Vec<String> {
        self.with_history_index(|index| index.suggestions(prefix, limit))
    }

    pub fn history_search_results(&self, query: &str, limit: usize) -> Vec<String> {
        self.with_history_index(|index| index.search(query, limit))
    }

    pub fn record_command(&mut self, command: &str, cx: &mut Context<Self>) {
        self.record_history_entry(command, cx);
    }

    /// 获取 SSH 连接配置（仅 SSH 终端）
    pub fn ssh_config(&self) -> Option<&SshTerminalConfig> {
        self.ssh_config.as_ref()
    }

    pub fn ssh_session_manager(&self) -> Option<&Arc<SshSessionManager>> {
        self.ssh_session_manager.as_ref()
    }

    pub fn ssh_mfa_request(&self) -> Option<TerminalMfaRequest> {
        self.ssh_mfa_responder
            .as_ref()
            .and_then(TerminalMfaResponder::pending_request)
    }

    pub fn submit_ssh_mfa(&self, responses: Vec<String>) -> bool {
        self.ssh_mfa_responder
            .as_ref()
            .is_some_and(|responder| responder.submit(responses))
    }

    /// 获取连接类型
    pub fn connection_kind(&self) -> TerminalConnectionKind {
        self.connection_kind
    }

    /// 是否可以重连
    pub fn can_reconnect(&self) -> bool {
        self.ssh_config.is_some()
    }

    /// 是否为 JMS 占位终端(登录后尚未选择资产,而非常断开)
    pub fn is_jms_placeholder(&self) -> bool {
        self.connection_kind == TerminalConnectionKind::JmsKoko
            && !self.ever_connected
            && matches!(
                self.connection_state,
                ConnectionState::Disconnected { error: None }
            )
    }

    /// 写入数据到终端
    pub fn write(&self, data: &[u8]) {
        if let Some(backend) = self.backend.as_ref() {
            backend.write(data.to_vec());
        }
    }

    /// 调整终端大小
    pub fn resize(&mut self, cols: usize, rows: usize, pixel_width: u16, pixel_height: u16) {
        if cols < 2 || rows == 0 {
            tracing::warn!(
                target: "terminal_residue",
                cols,
                rows,
                pixel_width,
                pixel_height,
                "Terminal::resize rejected invalid dimensions"
            );
            return;
        }

        if self.cols == cols
            && self.rows == rows
            && self.pixel_width == pixel_width
            && self.pixel_height == pixel_height
        {
            tracing::debug!(
                target: "terminal_residue",
                cols, rows, pixel_width, pixel_height,
                "Terminal::resize full noop"
            );
            return;
        }

        if self.cols == cols && self.rows == rows {
            // 单元格行列数未变时仍将像素尺寸同步给后端。TUI 程序可能依赖
            // 像素级窗口尺寸；只缓存该变化会让它们在分屏拖拽后使用旧值。
            self.pixel_width = pixel_width;
            self.pixel_height = pixel_height;
            tracing::debug!(
                target: "terminal_residue",
                cols, rows, pixel_width, pixel_height,
                backend = self.backend.is_some(),
                "Terminal::resize pixel-only update"
            );
            if let Some(backend) = self.backend.as_ref() {
                backend.resize(TerminalSize {
                    rows: rows as u16,
                    cols: cols as u16,
                    pixel_width,
                    pixel_height,
                });
            }
            return;
        }

        tracing::info!(
            target: "terminal_residue",
            "Terminal::resize: {}x{} -> {}x{}, pixel={}x{}, backend={}",
            self.cols,
            self.rows,
            cols,
            rows,
            pixel_width,
            pixel_height,
            self.backend.is_some()
        );

        self.cols = cols;
        self.rows = rows;
        self.pixel_width = pixel_width;
        self.pixel_height = pixel_height;

        self.term.lock().resize(TermDimensions { cols, rows });

        if let Some(backend) = self.backend.as_ref() {
            backend.resize(TerminalSize {
                rows: rows as u16,
                cols: cols as u16,
                pixel_width,
                pixel_height,
            });
        }
    }

    /// 重新向 PTY 后端发送当前尺寸,不修改 alacritty grid。
    ///
    /// 用于在 alt screen 切换等场景下触发 SIGWINCH,
    /// 让 TUI 应用(opencode/lazygit/vim 等)重新查询尺寸并刷新整屏画面,
    /// 避免出现底部残留旧画面的问题。
    pub fn nudge_resize(&self) {
        let Some(backend) = self.backend.as_ref() else {
            tracing::warn!(target: "terminal_residue", "nudge_resize skipped: no backend");
            return;
        };
        tracing::info!(
            target: "terminal_residue",
            cols = self.cols,
            rows = self.rows,
            pixel_width = self.pixel_width,
            pixel_height = self.pixel_height,
            "Terminal::nudge_resize -> backend.resize"
        );
        backend.resize(TerminalSize {
            rows: self.rows as u16,
            cols: self.cols as u16,
            pixel_width: self.pixel_width,
            pixel_height: self.pixel_height,
        });
    }

    /// 重新连接 SSH 或串口
    pub fn reconnect(&mut self, cx: &mut Context<Self>) {
        if let Some(config) = self.ssh_config.clone() {
            let Some(session_manager) = self.ssh_session_manager.clone() else {
                return;
            };
            let Some(event_tx) = self.event_tx.clone() else {
                return;
            };
            let Some(event_proxy) = self.event_proxy.clone() else {
                return;
            };

            self.connection_state = ConnectionState::Connecting;
            self.set_connection_active(false, cx);
            if let Some(backend) = self.backend.take() {
                backend.shutdown();
            }
            self.reset_terminal_surface();

            let generation = self.next_connection_generation();
            if let Some(responder) = &self.ssh_mfa_responder {
                responder.cancel();
            }
            let term = self.term.clone();
            let connection_id = self.connection_id;
            let init_commands = self.init_commands.clone();
            let entity = cx.entity().downgrade();
            cx.spawn(async move |_, cx| {
                let _ = session_manager.disconnect().await;
                let _ = entity.update(cx, |terminal, cx| {
                    if !terminal.is_current_connection_generation(generation) {
                        return;
                    }

                    let (disconnect_tx, disconnect_rx) = tokio::sync::oneshot::channel::<()>();
                    Self::spawn_disconnect_handler(disconnect_rx, generation, cx);
                    Self::spawn_ssh_connect(
                        session_manager.clone(),
                        config.clone(),
                        term.clone(),
                        event_proxy.clone(),
                        event_tx.clone(),
                        connection_id,
                        Some(disconnect_tx),
                        init_commands.clone(),
                        generation,
                        cx,
                    );
                });
            })
            .detach();
        } else {
            return;
        }

        cx.emit(TerminalModelEvent::Wakeup);
    }

    fn reset_terminal_surface(&mut self) {
        self.running_agent = None;
        self.shell_integration_active = false;
        let Some(event_tx) = self.event_tx.clone() else {
            return;
        };

        let event_proxy = self
            .event_proxy
            .clone()
            .unwrap_or_else(|| GpuiEventProxy::new(event_tx.clone()));
        let term_config = TermConfig {
            scrolling_history: self.scrollback_history,
            ..Default::default()
        };
        let new_term = Term::new(
            term_config,
            &TermDimensions {
                cols: self.cols,
                rows: self.rows,
            },
            event_proxy,
        );

        *self.term.lock() = new_term;
        self.title.clear();
        self.current_working_dir = None;
        self.child_exited = None;
    }

    /// Replace the terminal grid with a small detached surface.
    ///
    /// Closing a pane must release the potentially large scrollback grid even
    /// if the GPUI entity itself remains alive briefly during layout cleanup.
    fn release_terminal_surface(&mut self) {
        self.running_agent = None;
        self.shell_integration_active = false;
        let (event_tx, _event_rx) = unbounded_channel::<TerminalEvent>();
        let event_proxy = GpuiEventProxy::new(event_tx);
        let term_config = TermConfig {
            scrolling_history: 0,
            ..Default::default()
        };
        let new_term = Term::new(
            term_config,
            &TermDimensions {
                cols: DEFAULT_COLS,
                rows: DEFAULT_ROWS,
            },
            event_proxy,
        );

        *self.term.lock() = new_term;
        self.title.clear();
        self.current_working_dir = None;
        self.child_exited = None;
    }
    pub fn shutdown(&mut self) {
        // Invalidate every pending connection callback before releasing state.
        self.next_connection_generation();
        if let Some(cancel) = self.koko_connect_cancel.take() {
            let _ = cancel.send(());
        }
        if let Some(backend) = self.backend.take() {
            backend.shutdown();
        }
        self.event_tx.take();
        self.event_proxy.take();
        self.ssh_mfa_responder.take();
        self.ssh_session_manager.take();
        self.ssh_config.take();
        self.init_commands.take();
        self.session_history.clear();
        self.persisted_history = Arc::new(Vec::new());
        self.history_revision = self.history_revision.wrapping_add(1);
        self.history_index.borrow_mut().key = None;
        self.release_terminal_surface();
    }

    // ========== 选择操作 ==========

    /// 获取选中的文本
    pub fn selection_text(&self) -> Option<String> {
        self.term.lock().selection_to_string()
    }

    // ========== 文本捕获（批量执行） ==========

    /// 记录当前输出位置，供 [`Terminal::text_since`] 之后截取增量文本。
    ///
    /// 记录的绝对行号 = 历史行数 + 光标所在行（0 表示可见区顶部），
    /// 因此后续即使发生滚动，也能换算回当前 grid 坐标。
    pub fn text_anchor(&self) -> TextAnchor {
        let term = self.term.lock();
        TextAnchor {
            abs_row: term.history_size() as i32 + term.grid().cursor.point.line.0,
        }
    }

    /// 截取自 `anchor` 记录位置到屏幕末尾的文本，最多 `max_lines` 行。
    ///
    /// 通过临时选区提取文本，读取结束后恢复用户原有选区，不干扰用户的选择操作。
    /// `truncated` 为 true 表示行数超过 `max_lines`、尾部被截掉。
    pub fn text_since(&self, anchor: TextAnchor, max_lines: usize) -> CapturedText {
        let max_lines = max_lines.max(1);
        let mut term = self.term.lock();
        let history = term.history_size() as i32;
        let screen_lines = term.screen_lines() as i32;
        let columns = term.columns();

        let mut start = anchor.abs_row - history;
        if start < -history {
            // 锚点所在行已被滚出 scrollback，从最旧一行开始取。
            start = -history;
        }
        let mut end = screen_lines - 1;
        let mut truncated = false;

        if start > end || columns == 0 {
            return CapturedText {
                text: String::new(),
                lines: 0,
                truncated: false,
            };
        }

        if (end - start + 1) as usize > max_lines {
            end = start + max_lines as i32 - 1;
            truncated = true;
        }

        let saved_selection = term.selection.take();
        term.selection = Some(Selection::new(
            SelectionType::Simple,
            AlacPoint::new(Line(start), Column(0)),
            Side::Left,
        ));
        if let Some(selection) = &mut term.selection {
            selection.update(
                AlacPoint::new(Line(end), Column(columns.saturating_sub(1))),
                Side::Right,
            );
        }
        let text = term.selection_to_string().unwrap_or_default();
        term.selection = saved_selection;

        let lines = text.lines().count();
        CapturedText {
            text,
            lines,
            truncated,
        }
    }

    /// 是否处于备用屏幕（vim/less/htop 之类全屏程序）
    pub fn is_alt_screen(&self) -> bool {
        self.term.lock().mode().contains(TermMode::ALT_SCREEN)
    }

    /// 最近的可见区域里是否存在“整行内容等于 `expected`”的行（忽略首尾空白）。
    ///
    /// 用于批量执行的完成哨兵判定。不能用子串匹配：哨兵命令本身会被 PTY
    /// 回显成 `echo __MTB_x__DONE`，里面也包含哨兵文本，只有命令真正的输出行
    /// 才是“只有哨兵”这一行。
    pub fn has_recent_line(&self, expected: &str, max_lines: usize) -> bool {
        if expected.is_empty() {
            return false;
        }
        let expected = expected.trim();
        let term = self.term.lock();
        let history = term.history_size() as i32;
        let screen_lines = term.screen_lines() as i32;
        let columns = term.columns();
        if columns == 0 {
            return false;
        }

        // 钳制到 scrollback 底部(-history)，允许搜索视口之前的最近历史行；
        // 旧实现再 .max(0) 会把扫描范围限制在当前视口内，漏掉刚滚入历史的哨兵。
        let start = (screen_lines - max_lines as i32).max(-history);
        let mut line = String::with_capacity(columns);
        for index in start..screen_lines {
            line.clear();
            let row = &term.grid()[Line(index)];
            for column in 0..columns {
                line.push(row[Column(column)].c);
            }
            if line.trim() == expected {
                return true;
            }
        }
        false
    }

    /// 清除选择
    pub fn clear_selection(&mut self) {
        self.term.lock().selection = None;
    }

    /// 全选
    pub fn select_all(&mut self) {
        let mut term = self.term.lock();
        let start = AlacPoint::new(Line(-(term.history_size() as i32)), Column(0));
        let end = AlacPoint::new(
            Line(term.screen_lines() as i32 - 1),
            Column(term.columns() - 1),
        );
        term.selection = Some(Selection::new(SelectionType::Simple, start, Side::Left));
        if let Some(selection) = &mut term.selection {
            selection.update(end, Side::Right);
        }
    }

    /// 开始选择
    pub fn start_selection(&mut self, selection_type: SelectionType, point: AlacPoint, side: Side) {
        let mut term = self.term.lock();
        let point_with_offset = AlacPoint::new(
            point.line - term.grid().display_offset() as i32,
            point.column,
        );
        term.selection = Some(Selection::new(selection_type, point_with_offset, side));
    }

    /// 更新选择
    pub fn update_selection(&mut self, point: AlacPoint, side: Side) {
        let mut term = self.term.lock();
        let point_with_offset = AlacPoint::new(
            point.line - term.grid().display_offset() as i32,
            point.column,
        );
        if let Some(selection) = &mut term.selection {
            selection.update(point_with_offset, side);
        }
    }

    // ========== 滚动操作 ==========

    /// 滚动终端
    pub fn scroll(&mut self, delta: i32) {
        self.term
            .lock()
            .scroll_display(alacritty_terminal::grid::Scroll::Delta(delta));
    }

    /// 获取滚动代理（供视图层的滚动条使用）
    pub fn scroll_proxy(&self) -> TerminalScrollProxy {
        TerminalScrollProxy {
            term: self.term.clone(),
            event_tx: self.event_tx.clone(),
        }
    }

    // ========== Vi 模式 ==========

    /// 切换 Vi 模式
    pub fn toggle_vi_mode(&mut self) {
        self.term.lock().toggle_vi_mode();
    }

    /// 是否处于 Vi 模式
    pub fn in_vi_mode(&self) -> bool {
        self.term.lock().mode().contains(TermMode::VI)
    }

    /// 获取终端模式
    pub fn mode(&self) -> TermMode {
        *self.term.lock().mode()
    }

    /// 一次加锁读取渲染帧所需状态（显示偏移、历史行数、模式、是否有选区），
    /// 避免 UI 线程每帧多次争抢 FairMutex。
    pub fn ui_snapshot(&self) -> TerminalUiSnapshot {
        let term = self.term.lock();
        TerminalUiSnapshot {
            display_offset: term.grid().display_offset(),
            history_size: term.history_size(),
            mode: *term.mode(),
            has_selection: term.selection.is_some(),
        }
    }
}

fn format_connection_error(err: &anyhow::Error) -> String {
    format!("{err:#}")
}

impl EventEmitter<TerminalModelEvent> for Terminal {}

#[cfg(test)]
mod tests {
    use super::{
        ConnectionState, HistoryIndexCache, TERMINAL_SCROLLBACK_LIMIT, Terminal,
        TerminalConnectionKind, TerminalMfaPrompt, TerminalMfaRequest, TerminalMfaResponder,
        build_cd_command, build_ssh_base_init_commands, build_ssh_init_commands,
        clear_screen_remote_redraw_bytes, format_connection_error,
        keyboard_interactive_answers_for_terminal, resolve_default_windows_shell_from_env,
        resolve_local_working_dir, shell_escape_arg,
    };
    use crate::TerminalEvent;
    use crate::history::{
        HistoryEntry, ShellHistoryFormat, collect_history_suggestions, normalize_history_command,
        parse_shell_history, push_history_entry,
    };
    use alacritty_terminal::grid::Dimensions;
    use alacritty_terminal::index::{Column, Line};
    use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
    use anyhow::anyhow;
    use ssh::{KeyboardInteractiveRequest, KeyboardInteractiveResponder};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::fs;
    use tokio::sync::mpsc::unbounded_channel;

    #[test]
    fn shell_escape_arg_handles_single_quote() {
        let escaped = shell_escape_arg("a'b");
        assert_eq!(escaped, "'a'\"'\"'b'");
    }

    #[test]
    fn build_cd_command_escapes_injection_chars() {
        let cmd = build_cd_command("dir; rm -rf /");
        assert_eq!(cmd, "cd -- 'dir; rm -rf /'");
    }

    #[test]
    fn build_cd_command_escapes_newline() {
        let cmd = build_cd_command("a\nb");
        assert_eq!(cmd, "cd -- 'a\nb'");
    }

    #[test]
    fn clear_screen_requests_remote_prompt_redraw_for_ssh_only() {
        assert_eq!(
            Some(b"\x0c".as_slice()),
            clear_screen_remote_redraw_bytes(TerminalConnectionKind::Ssh)
        );
        assert_eq!(
            None,
            clear_screen_remote_redraw_bytes(TerminalConnectionKind::Local)
        );
    }

    #[test]
    fn resolve_local_working_dir_uses_home_when_unspecified() {
        assert_eq!(dirs::home_dir(), resolve_local_working_dir(None));
    }

    #[test]
    fn resolve_local_working_dir_keeps_explicit_directory() {
        assert_eq!(
            Some(std::path::PathBuf::from("/tmp/onetcli")),
            resolve_local_working_dir(Some("/tmp/onetcli".to_string()))
        );
    }

    #[test]
    fn resolve_local_working_dir_treats_blank_as_unspecified() {
        assert_eq!(
            dirs::home_dir(),
            resolve_local_working_dir(Some("  ".to_string()))
        );
    }

    #[test]
    fn build_ssh_init_commands_keeps_script_integration_commands() {
        let commands = build_ssh_init_commands(None, Some("/tmp"), Some("echo ready"))
            .expect("应保留基础初始化命令");
        assert!(commands.contains("echo ready"));

        assert!(
            build_ssh_init_commands(None, None, None).is_none(),
            "无基础命令时不应生成初始化命令"
        );
    }

    #[test]
    fn build_ssh_base_init_commands_prioritizes_explicit_working_dir() {
        let commands =
            build_ssh_base_init_commands(Some("/workspace"), Some("/default"), Some("echo ready"))
                .expect("显式工作目录应生成初始化命令");

        assert!(commands.contains("cd -- '/workspace'"));
        assert!(!commands.contains("/default"));
        assert!(!commands.contains("echo ready"));
    }

    #[test]
    fn resolve_default_windows_shell_prefers_pwsh_from_path() {
        let temp_dir =
            std::env::temp_dir().join(format!("myterm-terminal-test-{}", std::process::id()));
        fs::create_dir_all(&temp_dir).expect("应创建临时目录");

        let pwsh = temp_dir.join("pwsh.exe");
        let cmd = temp_dir.join("cmd.exe");
        fs::write(&pwsh, b"").expect("应创建 pwsh 占位文件");
        fs::write(&cmd, b"").expect("应创建 cmd 占位文件");

        let path_env = std::ffi::OsString::from(temp_dir.as_os_str());
        let resolved = resolve_default_windows_shell_from_env(
            Some(path_env.as_os_str()),
            None,
            Some(cmd.as_os_str()),
        );

        assert_eq!(resolved, pwsh.to_string_lossy());
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn resolve_default_windows_shell_falls_back_to_comspec() {
        let temp_dir = std::env::temp_dir().join(format!(
            "myterm-terminal-test-comspec-{}",
            std::process::id()
        ));
        fs::create_dir_all(&temp_dir).expect("应创建临时目录");

        let cmd = temp_dir.join("cmd.exe");
        fs::write(&cmd, b"").expect("应创建 cmd 占位文件");

        let resolved = resolve_default_windows_shell_from_env(None, None, Some(cmd.as_os_str()));

        assert_eq!(resolved, cmd.to_string_lossy());
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn prepare_shell_integration_writes_lf_only_script() {
        let session_dir = std::env::temp_dir().join(format!("myterm-{}", std::process::id()));
        let integration_path = session_dir.join("shell_integration.sh");
        let _ = fs::remove_dir_all(&session_dir);

        let (_env, _args) = super::prepare_shell_integration(Some("/bin/bash"));

        let script = fs::read_to_string(&integration_path).expect("应写入本地 integration 脚本");
        assert!(
            !script.contains('\r'),
            "本地 shell integration 脚本应统一写成 LF，避免 Windows 工件污染"
        );

        let _ = fs::remove_dir_all(&session_dir);
    }

    #[test]
    fn normalize_history_command_trims_and_rejects_blank_input() {
        assert_eq!(
            normalize_history_command("  git status  "),
            Some("git status".to_string())
        );
        assert_eq!(normalize_history_command("   "), None);
        assert_eq!(normalize_history_command("\n\t"), None);
    }

    #[test]
    fn parse_shell_history_supports_zsh_extended_format() {
        let commands = parse_shell_history(
            ": 1710000000:0;git status\n: 1710000001:0;cargo test\n",
            ShellHistoryFormat::Zsh,
        );

        assert_eq!(commands, vec!["git status", "cargo test"]);
    }

    #[test]
    fn push_history_entry_dedupes_adjacent_duplicates() {
        let mut entries = VecDeque::new();
        push_history_entry(&mut entries, "git status", 5);
        push_history_entry(&mut entries, "git status", 5);
        push_history_entry(&mut entries, "cargo test", 5);

        let commands: Vec<_> = entries.iter().map(|e| e.command.as_str()).collect();
        assert_eq!(commands, vec!["git status", "cargo test"]);
    }

    #[test]
    fn collect_history_suggestions_prioritizes_session_history() {
        let session: VecDeque<HistoryEntry> = ["git status", "git stash", "cargo test"]
            .iter()
            .map(|c| HistoryEntry::new(c.to_string()))
            .collect();
        let persisted = vec![
            "git status".to_string(),
            "git switch main".to_string(),
            "git commit".to_string(),
        ];

        let matches = collect_history_suggestions(&session, &persisted, "git s", 4);

        // session 中的结果优先（frecency 更高），且去重
        assert!(matches.contains(&"git stash".to_string()));
        assert!(matches.contains(&"git status".to_string()));
        assert!(matches.contains(&"git switch main".to_string()));
    }

    #[test]
    fn collect_history_suggestions_skips_empty_prefix() {
        let session: VecDeque<HistoryEntry> = [HistoryEntry::new("git status".to_string())].into();
        let persisted = vec!["git switch".to_string()];

        let matches = collect_history_suggestions(&session, &persisted, "   ", 5);

        assert!(matches.is_empty());
    }

    #[tokio::test]
    async fn terminal_mfa_responder_waits_for_submitted_response() {
        let (event_tx, mut event_rx) = unbounded_channel();
        let responder = TerminalMfaResponder::new(event_tx, Some("jump123".to_string()), None);
        let pending = responder.clone();
        let task = tokio::spawn(async move {
            pending
                .respond(KeyboardInteractiveRequest {
                    target: ssh::KeyboardInteractiveTarget::JumpServer,
                    name: "MFA".to_string(),
                    instructions: "Enter code".to_string(),
                    prompts: vec![ssh::KeyboardInteractivePrompt {
                        prompt: "Verification code:".to_string(),
                        echo: false,
                    }],
                })
                .await
        });

        assert!(matches!(
            event_rx.recv().await,
            Some(TerminalEvent::SshMfaChanged)
        ));
        assert_eq!(
            Some(TerminalMfaRequest {
                name: "MFA".to_string(),
                instructions: "Enter code".to_string(),
                prompts: vec![TerminalMfaPrompt {
                    prompt: "Verification code:".to_string(),
                    echo: false,
                }],
            }),
            responder.pending_request()
        );
        assert!(responder.submit(vec!["123456".to_string()]));
        assert!(matches!(
            event_rx.recv().await,
            Some(TerminalEvent::SshMfaChanged)
        ));
        assert_eq!(vec!["123456".to_string()], task.await.unwrap().unwrap());
    }

    #[tokio::test]
    async fn terminal_mfa_responder_cancel_clears_pending_request() {
        let (event_tx, mut event_rx) = unbounded_channel();
        let responder = TerminalMfaResponder::new(event_tx, None, None);
        let pending = responder.clone();
        let task = tokio::spawn(async move {
            pending
                .respond(KeyboardInteractiveRequest {
                    target: ssh::KeyboardInteractiveTarget::TargetServer,
                    name: "MFA".to_string(),
                    instructions: "Enter code".to_string(),
                    prompts: vec![ssh::KeyboardInteractivePrompt {
                        prompt: "Verification code:".to_string(),
                        echo: false,
                    }],
                })
                .await
        });

        assert!(matches!(
            event_rx.recv().await,
            Some(TerminalEvent::SshMfaChanged)
        ));
        assert!(responder.pending_request().is_some());
        assert!(responder.cancel());
        assert!(matches!(
            event_rx.recv().await,
            Some(TerminalEvent::SshMfaChanged)
        ));
        assert!(responder.pending_request().is_none());
        assert!(task.await.unwrap().is_err());
        assert!(!responder.cancel());
    }

    #[test]
    fn terminal_mfa_answers_jump_mfa_and_both_password_rounds() {
        let jump_password = keyboard_interactive_answers_for_terminal(
            &KeyboardInteractiveRequest {
                target: ssh::KeyboardInteractiveTarget::JumpServer,
                name: String::new(),
                instructions: String::new(),
                prompts: vec![ssh::KeyboardInteractivePrompt {
                    prompt: "Password:".to_string(),
                    echo: false,
                }],
            },
            &[],
            Some("jump123"),
            Some("target123"),
        )
        .unwrap();
        assert_eq!(vec!["jump123".to_string()], jump_password);

        let jump_mfa = keyboard_interactive_answers_for_terminal(
            &KeyboardInteractiveRequest {
                target: ssh::KeyboardInteractiveTarget::JumpServer,
                name: String::new(),
                instructions: String::new(),
                prompts: vec![ssh::KeyboardInteractivePrompt {
                    prompt: "Verification code:".to_string(),
                    echo: false,
                }],
            },
            &["123456".to_string()],
            Some("jump123"),
            Some("target123"),
        )
        .unwrap();
        assert_eq!(vec!["123456".to_string()], jump_mfa);

        let target_password = keyboard_interactive_answers_for_terminal(
            &KeyboardInteractiveRequest {
                target: ssh::KeyboardInteractiveTarget::TargetServer,
                name: String::new(),
                instructions: String::new(),
                prompts: vec![ssh::KeyboardInteractivePrompt {
                    prompt: "root@10.2.4.56's password:".to_string(),
                    echo: false,
                }],
            },
            &[],
            Some("jump123"),
            Some("target123"),
        )
        .unwrap();
        assert_eq!(vec!["target123".to_string()], target_password);
    }

    #[test]
    fn format_connection_error_keeps_anyhow_context_chain() {
        let err = anyhow!("channel open failed")
            .context("shell setup channel failed")
            .context("SSH connect failed");

        let message = format_connection_error(&err);

        assert!(
            message.contains("SSH connect failed"),
            "格式化结果应保留顶层上下文，实际: {message}"
        );
        assert!(
            message.contains("shell setup channel failed"),
            "格式化结果应保留中间上下文，实际: {message}"
        );
        assert!(
            message.contains("channel open failed"),
            "格式化结果应保留底层错误，实际: {message}"
        );
    }

    #[test]
    fn reset_terminal_surface_clears_buffer_and_stale_connection_metadata() {
        let (event_tx, _event_rx) = unbounded_channel();
        let (term, event_proxy, _colors) =
            Terminal::create_term(80, 24, event_tx.clone(), TERMINAL_SCROLLBACK_LIMIT);
        let mut terminal = Terminal {
            term,
            backend: None,
            title: "old title".to_string(),
            running_agent: None,
            shell_integration_active: false,
            current_working_dir: Some("/tmp/project".to_string()),
            child_exited: Some(255),
            connection_state: ConnectionState::Connected,
            cols: 80,
            rows: 24,
            scrollback_history: TERMINAL_SCROLLBACK_LIMIT,
            pixel_width: 0,
            pixel_height: 0,
            ssh_config: None,
            ssh_session_manager: None,
            ssh_mfa_responder: None,
            event_tx: Some(event_tx),
            event_proxy: Some(event_proxy),
            connection_id: Some(1),
            connection_name: Some("SSH".to_string()),
            init_commands: None,
            session_history: VecDeque::new(),
            persisted_history: std::sync::Arc::new(Vec::new()),
            history_revision: 0,
            history_index: RefCell::new(HistoryIndexCache::default()),
            connection_generation: 1,
            koko_connect_cancel: None,
            connection_kind: TerminalConnectionKind::Ssh,
            ever_connected: false,
        };

        let mut processor: Processor<StdSyncHandler> = Processor::new();
        processor.advance(&mut *terminal.term.lock(), b"hello");

        assert_eq!(terminal.term.lock().grid()[Line(0)][Column(0)].c, 'h');

        terminal.reset_terminal_surface();

        let term = terminal.term.lock();
        assert_eq!(term.grid()[Line(0)][Column(0)].c, ' ');
        assert_eq!(term.columns(), 80);
        assert_eq!(term.screen_lines(), 24);
        drop(term);
        assert_eq!(terminal.title(), "");
        assert_eq!(terminal.current_working_dir(), None);
        assert_eq!(terminal.child_exited(), None);
    }

    /// 构造一个不连后端的 Terminal，供需要真实 grid 的测试使用。
    fn test_terminal_for_grid(cols: usize, rows: usize) -> Terminal {
        let (event_tx, _event_rx) = unbounded_channel();
        let (term, event_proxy, _colors) = Terminal::create_term(cols, rows, event_tx.clone(), 100);
        Terminal {
            term,
            backend: None,
            title: String::new(),
            running_agent: None,
            shell_integration_active: false,
            current_working_dir: None,
            child_exited: None,
            connection_state: ConnectionState::Connected,
            cols,
            rows,
            scrollback_history: 100,
            pixel_width: 0,
            pixel_height: 0,
            ssh_config: None,
            ssh_session_manager: None,
            ssh_mfa_responder: None,
            event_tx: Some(event_tx),
            event_proxy: Some(event_proxy),
            connection_id: None,
            connection_name: None,
            init_commands: None,
            session_history: VecDeque::new(),
            persisted_history: std::sync::Arc::new(Vec::new()),
            history_revision: 0,
            history_index: RefCell::new(HistoryIndexCache::default()),
            connection_generation: 1,
            koko_connect_cancel: None,
            connection_kind: TerminalConnectionKind::Local,
            ever_connected: false,
        }
    }

    #[test]
    fn text_since_captures_output_written_after_the_anchor() {
        let terminal = test_terminal_for_grid(40, 6);
        let mut processor: Processor<StdSyncHandler> = Processor::new();
        processor.advance(&mut *terminal.term.lock(), b"$ ");

        let anchor = terminal.text_anchor();
        processor.advance(&mut *terminal.term.lock(), b"echo hi\r\nhi\r\n$ ");

        let captured = terminal.text_since(anchor, 20);
        assert!(
            captured.text.contains("echo hi"),
            "应捕获锚点之后的输出，实际: {:?}",
            captured.text
        );
        assert!(!captured.truncated);

        // 行数上限生效时标记截断
        let limited = terminal.text_since(anchor, 1);
        assert!(limited.truncated, "超过行数上限应标记为截断");
    }

    #[test]
    fn has_recent_line_ignores_echoed_command_line() {
        let terminal = test_terminal_for_grid(40, 6);
        let mut processor: Processor<StdSyncHandler> = Processor::new();

        assert!(!terminal.has_recent_line("__MTB_1_DONE", 10));

        // PTY 回显的命令行里包含哨兵文本，但不是“整行只有哨兵”，不能误判
        processor.advance(&mut *terminal.term.lock(), b"echo __MTB_1_DONE\r\n");
        assert!(!terminal.has_recent_line("__MTB_1_DONE", 10));

        // 命令真正的输出行才命中
        processor.advance(&mut *terminal.term.lock(), b"__MTB_1_DONE\r\n");
        assert!(terminal.has_recent_line("__MTB_1_DONE", 10));
        assert!(!terminal.has_recent_line("__MTB_2_DONE", 10));
    }

    #[test]
    fn has_recent_line_searches_recent_scrollback() {
        let terminal = test_terminal_for_grid(40, 6);
        let mut processor: Processor<StdSyncHandler> = Processor::new();

        // 6 行视口：哨兵输出后再刷 12 行，使其滚出视口、进入 scrollback
        processor.advance(&mut *terminal.term.lock(), b"__MTB_7_DONE\r\n");
        for i in 0..12 {
            processor.advance(
                &mut *terminal.term.lock(),
                format!("line {i}\r\n").as_bytes(),
            );
        }

        assert!(terminal.has_recent_line("__MTB_7_DONE", 20));
        assert!(!terminal.has_recent_line("__MTB_7_DONE", 5));
    }

    #[test]
    fn text_since_restores_previous_selection() {
        use alacritty_terminal::index::{Column, Line, Point as AlacPoint, Side};
        use alacritty_terminal::selection::{Selection, SelectionType};

        let terminal = test_terminal_for_grid(40, 6);
        let mut processor: Processor<StdSyncHandler> = Processor::new();
        processor.advance(&mut *terminal.term.lock(), b"hello");

        {
            let mut term = terminal.term.lock();
            term.selection = Some(Selection::new(
                SelectionType::Simple,
                AlacPoint::new(Line(0), Column(0)),
                Side::Left,
            ));
        }

        let anchor = terminal.text_anchor();
        processor.advance(&mut *terminal.term.lock(), b" world");
        let _ = terminal.text_since(anchor, 10);

        let term = terminal.term.lock();
        assert!(term.selection.is_some(), "捕获文本后应恢复用户原有选区");
    }

    #[test]
    fn jms_placeholder_lasts_until_first_successful_connection() {
        let mut terminal = test_terminal_for_grid(80, 24);
        terminal.connection_kind = TerminalConnectionKind::JmsKoko;
        terminal.connection_state = ConnectionState::Disconnected { error: None };

        assert!(
            terminal.is_jms_placeholder(),
            "从未连接过的 JMS 终端应视为占位终端"
        );

        terminal.ever_connected = true;
        assert!(
            !terminal.is_jms_placeholder(),
            "连接成功后再断链不应再被当成占位终端"
        );
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct TermDimensions {
    cols: usize,
    rows: usize,
}

impl Dimensions for TermDimensions {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}
