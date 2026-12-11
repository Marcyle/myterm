//! 存活终端会话注册表。
//!
//! 批量执行（BatchExecute）等跨会话功能需要枚举「界面上所有还活着的
//! [`TerminalView`]」。逐个 tab 遍历 `TabContainer` 再 downcast 太脆弱，
//! 这里用一个全局注册表集中维护弱引用：
//!
//! - [`TerminalView::new_with_terminal`] 末尾调用 [`register_session`] 登记；
//! - 读取时 [`SessionRegistry::live`] 顺手丢掉已释放的弱引用。

use std::collections::HashMap;

use gpui::*;
use terminal::terminal::{ConnectionState, TerminalConnectionKind};

use crate::TerminalView;

/// 一个存活会话的元信息快照（列表展示与目标筛选用）。
#[derive(Clone, Debug)]
pub struct SessionMeta {
    /// 会话实体 ID
    pub entity_id: EntityId,
    /// 展示标题（与 tab 标题一致）
    pub title: SharedString,
    /// 连接类型
    pub kind: TerminalConnectionKind,
    /// 保存的连接 ID（本地终端为 None）
    pub connection_id: Option<i64>,
    /// 连接状态
    pub state: ConnectionState,
    /// 当前工作目录（SSH 走 OSC 7）
    pub cwd: Option<String>,
    /// 分屏序号
    pub pane_index: Option<usize>,
    /// 是否处于备用屏幕（vim/less 之类）
    pub alt_screen: bool,
    /// 是否有命令在跑
    pub busy: bool,
    /// 是否检测到 OSC 133 shell integration
    pub shell_integration: bool,
    /// 所属分屏区域 ID（「当前标签页」范围筛选用）
    pub group: Option<EntityId>,
}

/// 存活会话注册表。
#[derive(Default)]
pub struct SessionRegistry {
    sessions: HashMap<EntityId, WeakEntity<TerminalView>>,
}

impl SessionRegistry {
    pub fn new() -> Self {
        Self {
            sessions: HashMap::new(),
        }
    }

    /// 登记一个会话（重复登记会覆盖旧弱引用）。
    pub fn register(&mut self, view: Entity<TerminalView>) {
        self.sessions.insert(view.entity_id(), view.downgrade());
    }

    /// 注销一个会话。
    pub fn unregister(&mut self, id: EntityId) {
        self.sessions.remove(&id);
    }

    /// 返回所有存活会话，并顺手回收已释放的弱引用。
    ///
    /// 结果按标题排序，保证面板里的顺序稳定。
    pub fn live(&mut self, cx: &App) -> Vec<(SessionMeta, Entity<TerminalView>)> {
        self.sessions.retain(|_, weak| weak.upgrade().is_some());
        let mut live: Vec<(SessionMeta, Entity<TerminalView>)> = self
            .sessions
            .iter()
            .filter_map(|(id, weak)| {
                let view = weak.upgrade()?;
                let meta = view.read(cx).session_meta(*id, cx);
                Some((meta, view))
            })
            .collect();
        live.sort_by(|a, b| a.0.title.cmp(&b.0.title));
        live
    }

    /// 当前存活会话数量。
    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }
}

/// 全局注册表句柄。
#[derive(Clone)]
pub struct GlobalSessionRegistry(pub Entity<SessionRegistry>);

impl Global for GlobalSessionRegistry {}

/// 初始化全局注册表（重复调用安全）。
pub fn init(cx: &mut App) {
    if cx.try_global::<GlobalSessionRegistry>().is_some() {
        return;
    }
    let registry = cx.new(|_| SessionRegistry::new());
    cx.set_global(GlobalSessionRegistry(registry));
}

/// 取全局注册表句柄。
pub fn global(cx: &App) -> Option<Entity<SessionRegistry>> {
    cx.try_global::<GlobalSessionRegistry>()
        .map(|global| global.0.clone())
}

/// 在 `TerminalView` 构造末尾登记当前会话。
pub fn register_session(cx: &mut Context<TerminalView>) {
    let Some(registry) = global(cx) else {
        return;
    };
    let view = cx.entity();
    registry.update(cx, |registry, _| registry.register(view));
}

/// 注销当前会话。
pub fn unregister_session(cx: &mut Context<TerminalView>) {
    let Some(registry) = global(cx) else {
        return;
    };
    let id = cx.entity().entity_id();
    registry.update(cx, |registry, _| registry.unregister(id));
}