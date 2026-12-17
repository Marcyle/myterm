//! 批量执行命令面板。
//!
//! 面板只是一个「视图 + 控制台」：真正的执行状态放在全局
//! [`crate::batch::BatchRunner`]，因此关掉面板不会打断任务，重新打开
//! 还能看到进度和结果。

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::dialog::DialogButtonProps;
use gpui_component::input::{Input, InputState};
use gpui_component::{ActiveTheme, Disableable, Sizable, WindowExt, h_flex, v_flex};
use rust_i18n::t;
use std::time::Duration;
use terminal::terminal::{ConnectionState, TerminalConnectionKind};

use crate::TerminalView;
use crate::batch::{self, BatchProgress, TargetReport, TargetStatus};
use crate::pane_area::TerminalPaneArea;
use crate::session_registry::{self, SessionMeta};

/// 目标范围。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchScope {
    /// 当前标签页内所有分屏
    CurrentTab,
    /// 所有已打开会话
    AllSessions,
}

/// 面板中的一行目标。
struct TargetRow {
    meta: SessionMeta,
    view: Entity<TerminalView>,
    selected: bool,
    skip_reason: Option<SharedString>,
}

/// 批量执行面板。
pub struct BatchExecutePanel {
    source_pane_area: Option<WeakEntity<TerminalPaneArea>>,
    scope: BatchScope,
    rows: Vec<TargetRow>,
    command_input: Entity<InputState>,
    runner: Entity<batch::BatchRunner>,
    status_line: Option<SharedString>,
}

impl BatchExecutePanel {
    pub fn new(
        source_pane_area: Option<WeakEntity<TerminalPaneArea>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let command_input = cx.new(|cx| {
            // auto_grow：多行输入框的高度跟着行数长（最少 4 行、最多 12 行）。
            // 用 rows() 的话 min_height 只有一行，放在自适应高度的父容器里
            // 会塔陷成单行，多行命令看不出来。
            InputState::new(window, cx)
                .multi_line(true)
                .auto_grow(4, 12)
                .placeholder(t!("Batch.placeholder").to_string())
        });

        let runner = match batch::global(cx) {
            Some(runner) => runner,
            None => {
                batch::init(cx);
                batch::global(cx).expect("批量执行器应已初始化")
            }
        };

        let mut panel = Self {
            source_pane_area,
            scope: BatchScope::AllSessions,
            rows: Vec::new(),
            command_input,
            runner,
            status_line: None,
        };
        panel.refresh_rows(false, cx);

        // 会话列表会随 tab 开关变化，打开面板期间轻量轮询刷新
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if this
                    .update(cx, |this, cx| this.refresh_rows(true, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        panel
    }

    /// 重新扫描存活会话。
    ///
    /// `preserve` 为 true 时保留用户手工勾选的状态（只对仍然存在的会话生效）。
    fn refresh_rows(&mut self, preserve: bool, cx: &mut Context<Self>) {
        let previously_selected: Vec<EntityId> = if preserve {
            self.rows
                .iter()
                .filter(|row| row.selected)
                .map(|row| row.meta.entity_id)
                .collect()
        } else {
            Vec::new()
        };

        let Some(registry) = session_registry::global(cx) else {
            self.rows.clear();
            return;
        };
        let sessions = registry.update(cx, |registry, cx| registry.live(cx));

        let source_group = self
            .source_pane_area
            .as_ref()
            .and_then(|weak| weak.upgrade())
            .map(|area| area.entity_id());

        let scope = self.scope;
        self.rows = sessions
            .into_iter()
            .map(|(meta, view)| {
                let skip_reason: Option<SharedString> = if meta.alt_screen {
                    Some(t!("Batch.skip_alt_screen").to_string().into())
                } else if meta.state != ConnectionState::Connected {
                    Some(t!("Batch.skip_disconnected").to_string().into())
                } else {
                    None
                };

                let in_scope = match scope {
                    BatchScope::AllSessions => true,
                    BatchScope::CurrentTab => meta.group.is_some() && meta.group == source_group,
                };

                let selected = if preserve && previously_selected.contains(&meta.entity_id) {
                    skip_reason.is_none()
                } else {
                    in_scope && skip_reason.is_none()
                };

                TargetRow {
                    meta,
                    view,
                    selected,
                    skip_reason,
                }
            })
            .collect();
    }

    fn set_scope(&mut self, scope: BatchScope, cx: &mut Context<Self>) {
        if self.scope == scope {
            return;
        }
        self.scope = scope;
        self.refresh_rows(false, cx);
        cx.notify();
    }

    fn toggle_target(&mut self, id: EntityId, cx: &mut Context<Self>) {
        if let Some(row) = self.rows.iter_mut().find(|row| row.meta.entity_id == id) {
            if row.skip_reason.is_none() {
                row.selected = !row.selected;
            }
        }
        cx.notify();
    }

    fn selected_views(&self) -> Vec<Entity<TerminalView>> {
        self.rows
            .iter()
            .filter(|row| row.selected && row.skip_reason.is_none())
            .map(|row| row.view.clone())
            .collect()
    }

    fn command_text(&self, cx: &App) -> String {
        self.command_input.read(cx).value().to_string()
    }

    /// 仅粘贴：把命令文本写进每个目标的输入区，不自动回车、不再逐个弹确认。
    fn on_paste_only(&mut self, cx: &mut Context<Self>) {
        let text = self.command_text(cx);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            self.status_line = Some(t!("Batch.empty_command").to_string().into());
            cx.notify();
            return;
        }
        let targets = self.selected_views();
        if targets.is_empty() {
            self.status_line = Some(t!("Batch.empty_targets").to_string().into());
            cx.notify();
            return;
        }
        let mut pasted = 0usize;
        for view in targets {
            let ok = view
                .downgrade()
                .update(cx, |view, cx| {
                    view.batch_paste_text(trimmed, cx);
                })
                .is_ok();
            if ok {
                pasted += 1;
            }
        }
        self.status_line = Some(t!("Batch.pasted", count = pasted).to_string().into());
        cx.notify();
    }

    /// 执行：高危命令先统一确认一次，再交给批量引擎。
    fn on_execute(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.command_text(cx);
        let commands = split_commands(&text);
        if commands.is_empty() {
            self.status_line = Some(t!("Batch.empty_command").to_string().into());
            cx.notify();
            return;
        }
        let targets = self.selected_views();
        if targets.is_empty() {
            self.status_line = Some(t!("Batch.empty_targets").to_string().into());
            cx.notify();
            return;
        }

        let risky = targets
            .iter()
            .any(|view| view.read(cx).matches_high_risk_command(&text));
        // 高危命令，或一次打到多台会话，都先确认一次，避免误操作放大
        if risky || targets.len() > 1 {
            let panel = cx.entity().clone();
            let count = targets.len();
            let (title, message) = if risky {
                (
                    t!("Batch.high_risk_title").to_string(),
                    t!("Batch.high_risk_message", count = count).to_string(),
                )
            } else {
                (
                    t!("Batch.confirm_title").to_string(),
                    t!("Batch.confirm_message", count = count).to_string(),
                )
            };
            let preview = commands
                .iter()
                .take(6)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            window.open_dialog(cx, move |dialog, _window, _cx| {
                let panel = panel.clone();
                dialog
                    .title(title.clone())
                    .alert()
                    .child(
                        v_flex()
                            .gap_2()
                            .child(div().text_sm().child(message.clone()))
                            .child(
                                div()
                                    .text_xs()
                                    .max_h(px(120.))
                                    .overflow_hidden()
                                    .child(preview.clone()),
                            ),
                    )
                    .confirm()
                    .button_props(
                        DialogButtonProps::default()
                            .ok_text(t!("Batch.execute").to_string())
                            .cancel_text(t!("Common.cancel").to_string()),
                    )
                    .on_ok(move |_, _window, cx| {
                        panel.update(cx, |this, cx| this.run_job(cx));
                        true
                    })
            });
            return;
        }

        self.run_job(cx);
    }

    fn run_job(&mut self, cx: &mut Context<Self>) {
        let text = self.command_text(cx);
        let commands = split_commands(&text);
        let targets = self.selected_views();
        if commands.is_empty() || targets.is_empty() {
            return;
        }
        let count = targets.len();
        self.runner
            .update(cx, |runner, cx| runner.start(targets, commands, cx));
        self.status_line = Some(t!("Batch.started", count = count).to_string().into());
        cx.notify();
    }

    fn on_cancel(&mut self, cx: &mut Context<Self>) {
        self.runner.update(cx, |runner, cx| runner.cancel(cx));
        self.status_line = Some(t!("Batch.cancelled").to_string().into());
        cx.notify();
    }

    fn render_scope_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut row = h_flex().gap_2().items_center();
        let options = [
            (
                BatchScope::CurrentTab,
                t!("Batch.scope_current_tab").to_string(),
            ),
            (BatchScope::AllSessions, t!("Batch.scope_all").to_string()),
        ];
        for (index, (scope, label)) in options.into_iter().enumerate() {
            let active = self.scope == scope;
            row = row.child(
                div()
                    .id(("batch-scope", index))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .text_color(if active {
                        cx.theme().foreground
                    } else {
                        cx.theme().muted_foreground
                    })
                    .cursor_pointer()
                    .when(active, |this| this.bg(cx.theme().accent.opacity(0.10)))
                    .hover(|this| this.bg(cx.theme().foreground.opacity(0.05)))
                    .on_click(cx.listener(move |this, _, _, cx| this.set_scope(scope, cx)))
                    .child(div().text_sm().child(label)),
            );
        }
        row
    }
}

fn kind_label(kind: TerminalConnectionKind) -> &'static str {
    match kind {
        TerminalConnectionKind::Local => "本地",
        TerminalConnectionKind::Ssh => "SSH",
        TerminalConnectionKind::JmsKoko => "JMS",
    }
}

fn state_label(meta: &SessionMeta) -> String {
    let mut label = match meta.state {
        ConnectionState::Connected => {
            if meta.shell_integration {
                "就绪"
            } else {
                "就绪(无集成)"
            }
        }
        ConnectionState::Connecting => "连接中",
        ConnectionState::Disconnected { .. } => "已断开",
    }
    .to_string();
    if meta.busy {
        label.push_str(" · 忙碌");
    }
    label
}

/// 把面板里的多行文本拆成逐条命令。
fn split_commands(text: &str) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    match crate::view::split_batch_commands(trimmed) {
        Some(commands) => commands,
        None => vec![trimmed.to_string()],
    }
}

impl Render for BatchExecutePanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.runner.read(cx).is_running();
        let progress: Option<BatchProgress> = self.runner.read(cx).progress();
        let reports: Vec<TargetReport> = self.runner.read(cx).reports().to_vec();
        let selected_count = self.rows.iter().filter(|row| row.selected).count();
        let command_text = self.command_text(cx);
        let can_send = !running && selected_count > 0 && !command_text.trim().is_empty();

        // 目标列表
        let mut list = v_flex()
            .id("batch-target-list")
            .gap_0p5()
            .max_h(px(180.))
            .overflow_y_scroll();
        for index in 0..self.rows.len() {
            let (id, title, kind, state, selected, skip_reason) = {
                let row = &self.rows[index];
                (
                    row.meta.entity_id,
                    row.meta.title.clone(),
                    kind_label(row.meta.kind),
                    state_label(&row.meta),
                    row.selected,
                    row.skip_reason.clone(),
                )
            };
            list = list.child(
                h_flex()
                    .id(("batch-target", index))
                    .gap_2()
                    .items_center()
                    .px_2()
                    .py_1()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(if selected {
                        cx.theme().accent.opacity(0.25)
                    } else {
                        cx.theme().transparent
                    })
                    .cursor_pointer()
                    .when(selected, |this| this.bg(cx.theme().accent.opacity(0.09)))
                    .hover(|this| this.bg(cx.theme().foreground.opacity(0.05)))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_target(id, cx)))
                    .child(
                        div()
                            .text_sm()
                            .text_color(if selected {
                                cx.theme().accent
                            } else {
                                cx.theme().muted_foreground
                            })
                            .child(if selected { "☑" } else { "☐" }),
                    )
                    .child(div().flex_1().text_sm().child(title))
                    .child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded(px(4.0))
                            .bg(cx.theme().secondary.opacity(0.32))
                            .text_color(cx.theme().muted_foreground)
                            .text_xs()
                            .child(kind),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(state),
                    )
                    .children(skip_reason.map(|reason| {
                        div().text_xs().text_color(cx.theme().warning).child(reason)
                    })),
            );
        }

        if self.rows.is_empty() {
            list = list.child(
                div()
                    .p_2()
                    .text_xs()
                    .child(t!("Batch.no_targets").to_string()),
            );
        }

        // 结果
        let mut results = v_flex()
            .id("batch-result-list")
            .gap_1()
            .max_h(px(200.))
            .overflow_y_scroll();
        for report in reports.iter() {
            let status_color = match report.status {
                TargetStatus::Failed | TargetStatus::TimedOut => cx.theme().danger,
                TargetStatus::Done => cx.theme().success,
                _ => cx.theme().muted_foreground,
            };
            results = results.child(
                v_flex()
                    .gap_0p5()
                    .px_2()
                    .py_1()
                    .rounded(px(6.0))
                    .bg(cx.theme().secondary.opacity(0.12))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().flex_1().text_sm().child(report.title.clone()))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(status_color)
                                    .child(report.status.label()),
                            )
                            .children(
                                report
                                    .exit_code
                                    .map(|code| div().text_xs().child(format!("exit {}", code))),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .child(format!("{:.1}s", report.elapsed.as_secs_f32())),
                            ),
                    )
                    .children(
                        report
                            .note
                            .clone()
                            .filter(|_| {
                                matches!(
                                    report.status,
                                    TargetStatus::TimedOut
                                        | TargetStatus::Skipped
                                        | TargetStatus::Cancelled
                                )
                            })
                            .map(|note| {
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(note)
                            }),
                    ),
            );
        }

        let progress_line = progress
            .map(|progress| {
                t!(
                    "Batch.progress",
                    finished = progress.finished,
                    total = progress.total,
                    commands = progress.commands
                )
                .to_string()
            })
            .or_else(|| self.status_line.as_ref().map(|line| line.to_string()))
            .unwrap_or_default();

        v_flex()
            .gap_3()
            .p_1()
            .child(self.render_scope_row(cx))
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(cx.theme().muted_foreground)
                    .child(t!("Batch.targets").to_string()),
            )
            .child(list)
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(cx.theme().muted_foreground)
                    .child(t!("Batch.command").to_string()),
            )
            .child(
                div()
                    .border_1()
                    .border_color(cx.theme().border.opacity(0.45))
                    .bg(cx.theme().secondary.opacity(0.24))
                    .rounded_md()
                    .p_1()
                    .child(Input::new(&self.command_input)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(progress_line),
                    )
                    .child(
                        Button::new("batch-close")
                            .small()
                            .label(t!("Common.close").to_string())
                            .on_click(cx.listener(|_this, _, window, cx| {
                                window.close_dialog(cx);
                            })),
                    )
                    .child(
                        Button::new("batch-cancel")
                            .small()
                            .disabled(!running)
                            .label(t!("Batch.cancel").to_string())
                            .on_click(cx.listener(|this, _, _, cx| this.on_cancel(cx))),
                    )
                    .child(
                        Button::new("batch-paste")
                            .small()
                            .ghost()
                            .disabled(!can_send)
                            .label(t!("Batch.paste_only").to_string())
                            .on_click(cx.listener(|this, _, _, cx| this.on_paste_only(cx))),
                    )
                    .child(
                        Button::new("batch-run")
                            .small()
                            .primary()
                            .disabled(!can_send)
                            .label(t!("Batch.execute").to_string())
                            .on_click(
                                cx.listener(|this, _, window, cx| this.on_execute(window, cx)),
                            ),
                    ),
            )
            .when(!reports.is_empty(), |this| this.child(results))
    }
}

/// 打开批量执行面板。
pub fn open_batch_panel(
    source_pane_area: Option<WeakEntity<TerminalPaneArea>>,
    window: &mut Window,
    cx: &mut App,
) {
    // 面板初始化要 read 全部存活会话（含发起方自己）。如果调用方此刻正在
    // `TerminalView::update` 里（快捷键/侧栏按钮都属于这种情况），直接 read
    // 会触发 `cannot read ... while it is already being updated` 的双重借用 panic，
    // 而 Windows 窗口进程里这种 panic 无法 unwind，进程会直接退出。
    // 因此推迟到本次 effect 周期末尾再建面板。
    window.defer(cx, move |window, cx| {
        let panel = cx.new(|cx| BatchExecutePanel::new(source_pane_area, window, cx));
        window.open_dialog(cx, move |dialog, _window, _cx| {
            let panel = panel.clone();
            dialog
                .title(t!("Batch.title").to_string())
                .w(px(680.))
                .child(panel)
                .overlay_closable(false)
        });
    });
}
