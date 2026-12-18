use gpui::{
    Hsla, InteractiveElement as _, IntoElement, ParentElement, RenderOnce, Styled, hsla, px,
};

/// Keep the same tag name on the same color across sessions and views.
pub fn tag_color(tag: &str) -> Hsla {
    let hash = tag
        .to_lowercase()
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        });
    tag_color_with_hue((hash as usize % 360) as f32 / 360.0)
}

pub fn tag_color_with_hue(hue: f32) -> Hsla {
    hsla(hue.clamp(0.0, 1.0), 0.70, 0.62, 1.0)
}

#[derive(IntoElement)]
pub(crate) struct TagBadge {
    label: gpui::SharedString,
    color: Hsla,
}

impl RenderOnce for TagBadge {
    fn render(self, _window: &mut gpui::Window, _cx: &mut gpui::App) -> impl IntoElement {
        let label = self.label;
        gpui::div()
            .id(gpui::ElementId::Name(label.clone()))
            .flex_shrink_0()
            .h(px(20.0))
            .w(px(48.0))
            .flex_shrink_0()
            .overflow_hidden()
            .px(px(7.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(self.color.opacity(0.14))
            .text_size(px(11.0))
            .text_color(self.color)
            .whitespace_nowrap()
            .child(label)
    }
}

pub(crate) fn tag_badge_with_color(tag: impl Into<gpui::SharedString>, color: Hsla) -> TagBadge {
    TagBadge {
        label: tag.into(),
        color,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn tags_have_stable_distinct_visible_colors(cx: &mut gpui::TestAppContext) {
        cx.update(|_| {
            assert_eq!(tag_color("生产"), tag_color("生产"));
            assert_eq!(tag_color("prod"), tag_color("PrOd"));
            assert_ne!(tag_color("prod"), tag_color("test"));
            let color = tag_color("数据库").to_rgb();
            assert!(color.r > 0. || color.g > 0. || color.b > 0.);
        });
    }
}
