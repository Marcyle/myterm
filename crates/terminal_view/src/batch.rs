//! 跨会话批量执行引擎。
//!
//! 复用 [`TerminalView`] 已有的命令队列（OSC 133 事件驱动，缺 shell
//! integration 时退化为输出静默计时），本模块只负责：
//!
//! 1. 按并发上限把命令派发给多个目标会话；
//! 2. 收集每个目标的完成事件、退出码、输出切片与耗时；
//! 3. 处理超时与取消。
//!
//! UI 侧见 [`crate::batch_panel`]，运行状态放在全局实体里，因此关掉
//! 面板不会打断正在跑的任务。

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use gpui::*;
use terminal::terminal::{CapturedText, ConnectionState};

use crate::TerminalView;
use crate::view::TerminalViewEvent;

/// 批量任务编号。
pub type BatchJobId = u64;

/// 默认并发目标数。
pub const DEFAULT_CONCURRENCY: usize = 8;
/// 默认单目标超时。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// 单目标最多采集的输出行数。
pub const MAX_OUTPUT_LINES: usize = 400;

/// 单个目标的执行状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetStatus {
    /// 排队中
    Pending,
    /// 已派发，执行中
    Running,
    /// 执行完毕（无退出码或退出码为 0）
    Done,
    /// 执行完毕但退出码非 0
    Failed,
    /// 超时未返回
    TimedOut,
    /// 用户取消
    Cancelled,
    /// 因不可用被跳过（未连接/备用屏幕等）
    Skipped,
}

impl TargetStatus {
    /// 是否终态。
    pub fn is_terminal(self) -> bool {
        !matches!(self, TargetStatus::Pending | TargetStatus::Running)
    }

    /// 中文展示名。
    pub fn label(self) -> &'static str {
        match self {
            TargetStatus::Pending => "排队中",
            TargetStatus::Running => "执行中",
            TargetStatus::Done => "成功",
            TargetStatus::Failed => "失败",
            TargetStatus::TimedOut => "超时",
            TargetStatus::Cancelled => "已取消",
            TargetStatus::Skipped => "已跳过",
        }
    }
}

/// 单个目标的执行结果。
#[derive(Clone, Debug)]
pub struct TargetReport {
    /// 会话实体 ID
    pub entity_id: EntityId,
    /// 会话标题
    pub title: SharedString,
    /// 执行状态
    pub status: TargetStatus,
    /// 退出码（仅 OSC 133 shell integration 可用时拿到）
    pub exit_code: Option<i32>,
    /// 耗时
    pub elapsed: Duration,
    /// 采集到的输出
    pub output: String,
    /// 输出是否因行数上限被截断
    pub truncated: bool,
    /// 备注（跳过原因、超时提示等）
    pub note: Option<SharedString>,
}

/// 整体进度快照。
#[derive(Clone, Debug)]
pub struct BatchProgress {
    /// 任务编号
    pub job_id: BatchJobId,
    /// 命令条数
    pub commands: usize,
    /// 目标总数
    pub total: usize,
    /// 已结束的目标数
    pub finished: usize,
    /// 是否仍在执行
    pub running: bool,
    /// 开始时间
    pub started_at: Instant,
}

/// 批量执行引擎。
pub struct BatchRunner {
    job_id: Option<BatchJobId>,
    next_job_id: BatchJobId,
    commands: Vec<String>,
    reports: Vec<TargetReport>,
    queue: VecDeque<Entity<TerminalView>>,
    inflight: Vec<(EntityId, Entity<TerminalView>, Instant)>,
    subscriptions: Vec<Subscription>,
    watchdog_running: bool,
    watchdog: Option<Task<()>>,
    started_at: Option<Instant>,
    concurrency: usize,
    timeout: Duration,
    max_output_lines: usize,
}

impl Default for BatchRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl BatchRunner {
    pub fn new() -> Self {
        Self {
            job_id: None,
            next_job_id: 1,
            commands: Vec::new(),
            reports: Vec::new(),
            queue: VecDeque::new(),
            inflight: Vec::new(),
            subscriptions: Vec::new(),
            watchdog_running: false,
            watchdog: None,
            started_at: None,
            concurrency: DEFAULT_CONCURRENCY,
            timeout: DEFAULT_TIMEOUT,
            max_output_lines: MAX_OUTPUT_LINES,
        }
    }

    /// 是否正在执行。
    pub fn is_running(&self) -> bool {
        self.job_id.is_some()
    }

    /// 调整并发上限。
    pub fn set_concurrency(&mut self, concurrency: usize) {
        self.concurrency = concurrency.max(1);
    }

    /// 最近一次任务的进度。
    pub fn progress(&self) -> Option<BatchProgress> {
        let job_id = self.job_id?;
        let started_at = self.started_at?;
        Some(BatchProgress {
            job_id,
            commands: self.commands.len(),
            total: self.reports.len(),
            finished: self.reports.iter().filter(|r| r.status.is_terminal()).count(),
            running: true,
            started_at,
        })
    }

    /// 各目标的结果。
    pub fn reports(&self) -> &[TargetReport] {
        &self.reports
    }

    /// 清空历史结果（不影响正在跑的任务）。
    pub fn clear_reports(&mut self) {
        if self.is_running() {
            return;
        }
        self.reports.clear();
    }

    /// 启动一次批量执行。
    ///
    /// `targets` 由调用方筛选好（已连接、非备用屏幕）；这里不再重复校验，
    /// 但派发时会检查连接状态，未连接的直接标记为跳过。
    pub fn start(
        &mut self,
        targets: Vec<Entity<TerminalView>>,
        commands: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if targets.is_empty() || commands.is_empty() || self.is_running() {
            return;
        }

        let job_id = self.next_job_id;
        self.next_job_id = self.next_job_id.wrapping_add(1);

        self.job_id = Some(job_id);
        self.commands = commands;
        self.started_at = Some(Instant::now());
        self.reports = targets
            .iter()
            .map(|view| {
                let title = view
                    .read(cx)
                    .session_meta(view.entity_id(), cx)
                    .title;
                TargetReport {
                    entity_id: view.entity_id(),
                    title,
                    status: TargetStatus::Pending,
                    exit_code: None,
                    elapsed: Duration::ZERO,
                    output: String::new(),
                    truncated: false,
                    note: None,
                }
            })
            .collect();
        self.queue = targets.iter().cloned().collect();
        self.inflight.clear();

        // 订阅每个目标的完成事件
        self.subscriptions = targets
            .iter()
            .map(|view| {
                cx.subscribe(view, |this, view, event: &TerminalViewEvent, cx| {
                    this.on_target_event(&view, event, cx);
                })
            })
            .collect();

        tracing::info!(
            target: "terminal.batch",
            job = job_id,
            targets = self.reports.len(),
            commands = self.commands.len(),
            concurrency = self.concurrency,
            "批量执行：任务启动"
        );

        self.arm_watchdog(cx);
        self.pump(cx);
    }

    /// 取消整次任务：清空队列、对所有执行中的目标发 Ctrl-C。
    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        if self.job_id.is_none() {
            return;
        }
        self.job_id = None;

        for (_, view, _) in std::mem::take(&mut self.inflight) {
            let _ = view.downgrade().update(cx, |view, cx| view.batch_cancel(cx));
        }
        self.queue.clear();
        for report in &mut self.reports {
            if !report.status.is_terminal() {
                report.status = TargetStatus::Cancelled;
            }
        }
        tracing::info!(target: "terminal.batch", "批量执行：任务已取消");
        self.finish(cx);
    }

    fn finish(&mut self, cx: &mut Context<Self>) {
        self.job_id = None;
        self.started_at = None;
        self.queue.clear();
        self.inflight.clear();
        self.subscriptions.clear();
        self.watchdog = None;
        self.watchdog_running = false;
        cx.notify();
    }

    /// 派发队列中的目标，直到达到并发上限。
    fn pump(&mut self, cx: &mut Context<Self>) {
        let Some(job_id) = self.job_id else {
            return;
        };

        while self.inflight.len() < self.concurrency {
            let Some(view) = self.queue.pop_front() else {
                break;
            };
            let id = view.entity_id();

            let connected =
                view.read(cx).connection_state(cx) == ConnectionState::Connected;
            if !connected {
                if let Some(report) = self.report_mut(id) {
                    report.status = TargetStatus::Skipped;
                    report.note = Some("会话未连接".into());
                }
                continue;
            }

            let commands = self.commands.clone();
            let dispatched = view
                .downgrade()
                .update(cx, |view, cx| view.batch_run_commands(job_id, commands, cx))
                .is_ok();
            if !dispatched {
                if let Some(report) = self.report_mut(id) {
                    report.status = TargetStatus::Skipped;
                    report.note = Some("会话已关闭".into());
                }
                continue;
            }

            if let Some(report) = self.report_mut(id) {
                report.status = TargetStatus::Running;
            }
            self.inflight.push((id, view, Instant::now()));
        }

        if self.inflight.is_empty() && self.queue.is_empty() {
            self.finish(cx);
        }
    }

    fn report_mut(&mut self, id: EntityId) -> Option<&mut TargetReport> {
        self.reports.iter_mut().find(|report| report.entity_id == id)
    }

    fn on_target_event(
        &mut self,
        view: &Entity<TerminalView>,
        event: &TerminalViewEvent,
        cx: &mut Context<Self>,
    ) {
        let TerminalViewEvent::BatchQueueFinished { job_id } = event else {
            return;
        };
        if Some(*job_id) != self.job_id {
            return;
        }
        let id = view.entity_id();
        let Some(index) = self
            .inflight
            .iter()
            .position(|(inflight_id, _, _)| *inflight_id == id)
        else {
            return;
        };
        self.inflight.remove(index);

        let max_lines = self.max_output_lines;
        let (captured, exit_code, elapsed) = view
            .downgrade()
            .update(cx, |view, cx| view.batch_take_result(max_lines, cx))
            .unwrap_or_else(|_| (CapturedText::default(), None, Duration::ZERO));

        if let Some(report) = self.report_mut(id) {
            if !report.status.is_terminal() {
                report.exit_code = exit_code;
                report.elapsed = elapsed;
                report.output = captured.text;
                report.truncated = captured.truncated;
                report.status = match exit_code {
                    Some(0) | None => TargetStatus::Done,
                    Some(_) => TargetStatus::Failed,
                };
                if exit_code.is_none() {
                    report.note = Some("无 shell integration：按哨兵行判定完成，无退出码".into());
                }
            }
        }

        self.pump(cx);
        cx.notify();
    }

    /// 周期性检查超时，返回 false 表示看门狗可以退出。
    fn tick(&mut self, cx: &mut Context<Self>) -> bool {
        if self.job_id.is_none() {
            return false;
        }

        let timeout = self.timeout;
        let expired: Vec<(EntityId, Entity<TerminalView>)> = self
            .inflight
            .iter()
            .filter(|(_, _, started)| started.elapsed() > timeout)
            .map(|(id, view, _)| (*id, view.clone()))
            .collect();

        for (id, view) in expired {
            self.inflight.retain(|(inflight_id, _, _)| *inflight_id != id);
            if let Some(report) = self.report_mut(id) {
                if !report.status.is_terminal() {
                    report.status = TargetStatus::TimedOut;
                    report.note = Some("超时未返回，可能停在密码或交互式提示".into());
                }
            }
            let _ = view.downgrade().update(cx, |view, cx| view.batch_cancel(cx));
            tracing::warn!(
                target: "terminal.batch",
                "批量执行：目标超时，已发送中断"
            );
        }

        self.pump(cx);
        cx.notify();
        self.job_id.is_some()
    }

    fn arm_watchdog(&mut self, cx: &mut Context<Self>) {
        if self.watchdog_running {
            return;
        }
        self.watchdog_running = true;
        let interval = Duration::from_millis(250);
        let task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(interval).await;
                let keep_going = this
                    .update(cx, |this, cx| this.tick(cx))
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
            let _ = this.update(cx, |this, _| {
                this.watchdog_running = false;
                this.watchdog = None;
            });
        });
        self.watchdog = Some(task);
    }
}

/// 全局批量执行器句柄。
#[derive(Clone)]
pub struct GlobalBatchRunner(pub Entity<BatchRunner>);

impl Global for GlobalBatchRunner {}

/// 初始化全局批量执行器（重复调用安全）。
pub fn init(cx: &mut App) {
    if cx.try_global::<GlobalBatchRunner>().is_some() {
        return;
    }
    let runner = cx.new(|_| BatchRunner::new());
    cx.set_global(GlobalBatchRunner(runner));
}

/// 取全局批量执行器句柄。
pub fn global(cx: &App) -> Option<Entity<BatchRunner>> {
    cx.try_global::<GlobalBatchRunner>()
        .map(|global| global.0.clone())
}

#[cfg(test)]
mod tests {
    use super::{BatchRunner, TargetStatus};

    #[test]
    fn target_status_terminal_states() {
        assert!(!TargetStatus::Pending.is_terminal());
        assert!(!TargetStatus::Running.is_terminal());
        assert!(TargetStatus::Done.is_terminal());
        assert!(TargetStatus::Failed.is_terminal());
        assert!(TargetStatus::TimedOut.is_terminal());
        assert!(TargetStatus::Cancelled.is_terminal());
        assert!(TargetStatus::Skipped.is_terminal());
    }

    #[test]
    fn runner_starts_idle() {
        let runner = BatchRunner::new();
        assert!(!runner.is_running());
        assert!(runner.progress().is_none());
        assert!(runner.reports().is_empty());
    }

    #[test]
    fn concurrency_is_at_least_one() {
        let mut runner = BatchRunner::new();
        runner.set_concurrency(0);
        assert_eq!(runner.concurrency, 1);
    }
}