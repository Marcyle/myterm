//! Visual rules shared by the connection-card renderers.
//!
//! Protocol text remains visible, but its chip must not compete with the
//! connection name. The short name also keeps list columns aligned.

use gpui::Hsla;

/// A protocol is carried by typography, not another bordered control.
pub(super) fn protocol_color(protocol: &str, theme: &gpui_component::theme::Theme) -> Hsla {
    match protocol.to_ascii_uppercase().as_str() {
        "SSH" | "SFTP" => theme.connection_ssh,
        "JMS" => theme.connection_jms,
        "PFD" | "PORTFORWARDING" => theme.connection_port_forwarding,
        _ => theme.muted_foreground,
    }
}

/// Show the compact spelling in both card densities.
pub(super) fn protocol_display_name(protocol: &str) -> &str {
    match protocol.to_ascii_uppercase().as_str() {
        "PORTFORWARDING" => "PFD",
        _ => protocol,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn protocol_text_is_readable_against_the_card(cx: &mut gpui::TestAppContext) {
        cx.update(gpui_component::theme::init);
        cx.read(|cx| {
            let theme = gpui_component::theme::Theme::global(cx);
            for protocol in ["SSH", "JMS", "PortForwarding", "unknown"] {
                let color = protocol_color(protocol, theme);
                assert_ne!(color, theme.background, "{protocol}");
                assert!(color.a > 0., "{protocol}");
            }
        });
    }

    #[test]
    fn protocol_names_stay_compact_without_losing_identity() {
        assert_eq!(protocol_display_name("PortForwarding"), "PFD");
        assert_eq!(protocol_display_name("SSH"), "SSH");
        assert_eq!(protocol_display_name("JMS"), "JMS");
    }
}
