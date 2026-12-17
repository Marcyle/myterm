use gpui::{AnyView, AnyWindowHandle, AppContext, Context, Entity, Window, px, size};
use one_core::storage::ConnectionType;
use port_forwarding_view::{PortForwardingFormWindow, PortForwardingFormWindowConfig};
use terminal_view::{SshFormWindow, SshFormWindowConfig};

use crate::home_tab::HomePage;
use crate::jms_connection_window::JmsConnectionWindow;
use crate::new_connection::NewConnectionWindow;
use crate::new_connection::connection_kind::NewConnectionKind;

pub(crate) enum NewConnectionFormResult {
    Form(AnyView),
    Blocked,
}

pub(crate) trait NewConnectionFormPage {
    fn build_form_view(
        self,
        parent: Entity<HomePage>,
        parent_window: AnyWindowHandle,
        window: &mut Window,
        cx: &mut Context<NewConnectionWindow>,
    ) -> NewConnectionFormResult;
}

impl NewConnectionFormPage for NewConnectionKind {
    fn build_form_view(
        self,
        parent: Entity<HomePage>,
        _parent_window: AnyWindowHandle,
        window: &mut Window,
        cx: &mut Context<NewConnectionWindow>,
    ) -> NewConnectionFormResult {
        let window_size = match self {
            Self::Ssh => size(px(700.0), px(480.0)),
            Self::Jms => size(px(800.0), px(600.0)),
            Self::PortForwarding => size(px(700.0), px(520.0)),
        };

        let result = match self {
            Self::Ssh => build_ssh_form(parent, window, cx),
            Self::Jms => NewConnectionFormResult::Form(
                cx.new(|cx| JmsConnectionWindow::new(parent, window, cx))
                    .into(),
            ),
            Self::PortForwarding => build_port_forwarding_form(parent, window, cx),
        };
        if matches!(result, NewConnectionFormResult::Form(_)) {
            window.resize(window_size);
        }
        result
    }
}

fn build_port_forwarding_form(
    parent: Entity<HomePage>,
    window: &mut Window,
    cx: &mut Context<NewConnectionWindow>,
) -> NewConnectionFormResult {
    let Some(config) = parent.update(cx, |home, _cx| {
        if !home.is_master_key_ready_for_new_connection() {
            return None;
        }

        let editing_connection = home.editing_connection_id.and_then(|id| {
            home.connections
                .iter()
                .find(|c| c.id == Some(id) && c.connection_type == ConnectionType::PortForwarding)
                .cloned()
        });
        let ssh_connections = home
            .connections
            .iter()
            .filter(|connection| connection.connection_type == ConnectionType::SshSftp)
            .cloned()
            .collect();
        home.editing_connection_id = None;
        Some(PortForwardingFormWindowConfig {
            editing_connection,
            ssh_connections,
            workspaces: home.workspaces.clone(),
        })
    }) else {
        return NewConnectionFormResult::Blocked;
    };

    NewConnectionFormResult::Form(
        cx.new(|cx| PortForwardingFormWindow::new(config, window, cx))
            .into(),
    )
}

fn build_ssh_form(
    parent: Entity<HomePage>,
    window: &mut Window,
    cx: &mut Context<NewConnectionWindow>,
) -> NewConnectionFormResult {
    let Some(config) = parent.update(cx, |home, _cx| {
        if !home.is_master_key_ready_for_new_connection() {
            return None;
        }

        let editing_connection = home.editing_connection_id.and_then(|id| {
            home.connections
                .iter()
                .find(|c| c.id == Some(id) && c.connection_type == ConnectionType::SshSftp)
                .cloned()
        });
        home.editing_connection_id = None;
        Some(SshFormWindowConfig {
            editing_connection,
            workspaces: home.workspaces.clone(),
        })
    }) else {
        return NewConnectionFormResult::Blocked;
    };

    NewConnectionFormResult::Form(cx.new(|cx| SshFormWindow::new(config, window, cx)).into())
}
