rust_i18n::i18n!("locales", fallback = "en");

pub mod addon;
pub mod batch;
pub mod batch_panel;
pub mod cd_completion;
mod dialog_helper;
pub mod highlight_presets;
pub mod history_prompt;
mod image_paste;
pub mod keys;
pub mod pane_area;
pub mod settings;
pub mod session_registry;
pub mod sidebar;
mod ssh_form_mfa;
pub mod ssh_form_window;
pub mod terminal_element;
pub mod theme;
pub mod view;

pub use addon::{AddonManager, HoveredLink, SearchAddon, TerminalAddon, WebLinksAddon};
pub use batch::{BatchJobId, BatchRunner, GlobalBatchRunner, TargetReport, TargetStatus};
pub use batch_panel::{BatchExecutePanel, BatchScope, open_batch_panel};
pub use one_core::layout::{
    SIDEBAR_DEFAULT_WIDTH, SIDEBAR_MAX_WIDTH, SIDEBAR_MIN_WIDTH, TOOLBAR_WIDTH,
};
pub use pane_area::TerminalPaneArea;
pub use settings::{
    TerminalHighlightRule, TerminalSettings, broadcast_settings_changed, current_settings,
    init_settings, update_settings,
};
pub use session_registry::{GlobalSessionRegistry, SessionMeta, SessionRegistry};
pub use sidebar::{
    JmsSidebarContext, SettingsPanel, SidebarPanel, TerminalSidebar, TerminalSidebarEvent,
};
pub use ssh_form_window::{SshFormWindow, SshFormWindowConfig};
pub use terminal::terminal::{
    ConnectionState, SshTerminalConfig, Terminal, TerminalConnectionKind, TerminalModelEvent,
};
pub use theme::{
    DEFAULT_LINE_HEIGHT_SCALE, MAX_FONT_SIZE, MIN_FONT_SIZE, TerminalTheme, default_font_fallbacks,
};
pub use view::{SplitPaneRequest, TerminalView, TerminalViewEvent, init, refresh_keybindings};
