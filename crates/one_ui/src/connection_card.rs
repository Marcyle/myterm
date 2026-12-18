use gpui::prelude::FluentBuilder;
use gpui::{
    App, ClickEvent, ElementId, FontWeight, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, SharedString, Stateful, StatefulInteractiveElement, Styled, Window, div, px,
};
use gpui_component::{
    ActiveTheme, Icon, IconName, InteractiveElementExt, Sizable,
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    h_flex,
    menu::DropdownMenu,
    v_flex,
};
use std::rc::Rc;

mod chrome;
mod tag_badge;
use chrome::{protocol_color, protocol_display_name};
use tag_badge::tag_badge_with_color;
pub use tag_badge::tag_color;

const CARD_GROUP: &str = "connection-card";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CardDensity {
    #[default]
    Grid,
    List,
}

/// 通用连接紧凑卡片，用于首页等场景。
#[derive(IntoElement)]
pub struct ConnectionCard {
    id: ElementId,
    icon: Option<Icon>,
    title: SharedString,
    subtitle: Option<SharedString>,
    team_badge: Option<SharedString>,
    protocol: Option<SharedString>,
    endpoint: Option<SharedString>,
    env: Option<SharedString>,
    tags: Vec<SharedString>,
    tag_colors: crate::TagPalette,
    last_used: Option<SharedString>,
    selected: bool,
    is_favorite: bool,
    checked: bool,
    show_checkbox: bool,
    density: CardDensity,
    actions: Vec<Button>,
    menu_id: ElementId,
    menu_builder: Option<
        Rc<
            dyn Fn(
                gpui_component::menu::PopupMenu,
                &mut Window,
                &mut gpui::Context<gpui_component::menu::PopupMenu>,
            ) -> gpui_component::menu::PopupMenu,
        >,
    >,
    on_click: Option<Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>>,
    on_double_click: Option<Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>>,
    on_check: Option<Rc<dyn Fn(bool, &mut Window, &mut App)>>,
    on_connect: Option<Rc<dyn Fn(&mut Window, &mut App)>>,
    on_toggle_favorite: Option<Rc<dyn Fn(&mut Window, &mut App)>>,
}

impl ConnectionCard {
    pub fn new(
        id: impl Into<ElementId>,
        icon: impl Into<Icon>,
        title: impl Into<SharedString>,
    ) -> Self {
        Self {
            id: id.into(),
            icon: Some(icon.into()),
            title: title.into(),
            subtitle: None,
            team_badge: None,
            protocol: None,
            endpoint: None,
            env: None,
            tags: Vec::new(),
            tag_colors: crate::TagPalette::default(),
            last_used: None,
            selected: false,
            is_favorite: false,
            checked: false,
            show_checkbox: false,
            density: CardDensity::Grid,
            actions: Vec::new(),
            menu_id: "connection-card-more".into(),
            menu_builder: None,
            on_click: None,
            on_double_click: None,
            on_check: None,
            on_connect: None,
            on_toggle_favorite: None,
        }
    }

    pub fn subtitle(mut self, subtitle: impl Into<SharedString>) -> Self {
        self.subtitle = Some(subtitle.into());
        self
    }

    pub fn team_badge(mut self, badge: impl Into<SharedString>) -> Self {
        self.team_badge = Some(badge.into());
        self
    }

    pub fn protocol(mut self, protocol: impl Into<SharedString>) -> Self {
        self.protocol = Some(protocol.into());
        self
    }

    pub fn endpoint(mut self, endpoint: impl Into<SharedString>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }

    pub fn env(mut self, env: impl Into<SharedString>) -> Self {
        self.env = Some(env.into());
        self
    }

    pub fn tag(mut self, tag: impl Into<SharedString>) -> Self {
        self.tags.push(tag.into());
        self
    }

    pub fn tags(mut self, tags: impl IntoIterator<Item = impl Into<SharedString>>) -> Self {
        self.tags.extend(tags.into_iter().map(|t| t.into()));
        self
    }

    pub fn tag_palette(mut self, palette: crate::TagPalette) -> Self {
        self.tag_colors = palette;
        self
    }

    pub fn last_used(mut self, last_used: impl Into<SharedString>) -> Self {
        self.last_used = Some(last_used.into());
        self
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    pub fn favorite(mut self, is_favorite: bool) -> Self {
        self.is_favorite = is_favorite;
        self
    }

    pub fn checked(mut self, checked: bool) -> Self {
        self.checked = checked;
        self
    }

    pub fn show_checkbox(mut self, show: bool) -> Self {
        self.show_checkbox = show;
        self
    }

    pub fn density(mut self, density: CardDensity) -> Self {
        self.density = density;
        self
    }

    pub fn action(mut self, action: Button) -> Self {
        self.actions.push(action);
        self
    }

    pub fn menu_id(mut self, id: impl Into<ElementId>) -> Self {
        self.menu_id = id.into();
        self
    }

    pub fn menu(
        mut self,
        builder: impl Fn(
            gpui_component::menu::PopupMenu,
            &mut Window,
            &mut gpui::Context<gpui_component::menu::PopupMenu>,
        ) -> gpui_component::menu::PopupMenu
        + 'static,
    ) -> Self {
        self.menu_builder = Some(Rc::new(builder));
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Rc::new(handler));
        self
    }

    pub fn on_double_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_double_click = Some(Rc::new(handler));
        self
    }

    pub fn on_check(mut self, handler: impl Fn(bool, &mut Window, &mut App) + 'static) -> Self {
        self.on_check = Some(Rc::new(handler));
        self
    }

    pub fn on_connect(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_connect = Some(Rc::new(handler));
        self
    }

    pub fn on_toggle_favorite(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_toggle_favorite = Some(Rc::new(handler));
        self
    }
}

impl RenderOnce for ConnectionCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let is_list = self.density == CardDensity::List;

        if is_list {
            self.render_list_card(cx)
        } else {
            self.render_grid_card(cx)
        }
    }
}

impl ConnectionCard {
    fn render_grid_card(self, cx: &App) -> Stateful<gpui::Div> {
        let is_checked = self.checked;
        let show_chk = self.show_checkbox || is_checked;
        let is_fav = self.is_favorite;
        let on_toggle_favorite = self.on_toggle_favorite;
        let on_check = self.on_check;
        let on_connect = self.on_connect;

        let mut card = v_flex()
            .id(self.id.clone())
            .w_full()
            .h(px(100.0))
            .rounded(px(10.0))
            .bg(cx.theme().secondary.opacity(0.24))
            .p_3()
            .border_1()
            .relative()
            .overflow_hidden()
            .group(CARD_GROUP)
            .border_color(cx.theme().transparent)
            .when(self.selected, |this| {
                this.bg(cx.theme().accent.opacity(0.09))
                    .border_color(cx.theme().accent.opacity(0.25))
            })
            .hover(|style| {
                style
                    .bg(cx.theme().secondary.opacity(0.5))
                    .border_color(cx.theme().border.opacity(0.45))
            })
            .when_some(self.on_click, |this, on_click| {
                this.cursor_pointer().on_click(move |ev, window, cx| {
                    on_click(ev, window, cx);
                })
            })
            .when_some(self.on_double_click, |this, on_double_click| {
                this.on_double_click(move |ev, window, cx| {
                    on_double_click(ev, window, cx);
                })
            });

        let protocol = self.protocol.unwrap_or_default();
        let tint = protocol_color(&protocol, &cx.theme());
        let icon = self
            .icon
            .map(|icon| icon.text_color(tint).with_size(px(16.0)));
        let identity = div()
            .w(px(32.0))
            .h(px(32.0))
            .flex_shrink_0()
            .rounded(px(9.0))
            .bg(tint.opacity(0.08))
            .border_1()
            .border_color(tint.opacity(0.16))
            .flex()
            .items_center()
            .justify_center()
            .when_some(icon, |this, icon| this.child(icon));
        let title = div()
            .pr_4()
            .text_sm()
            .font_weight(FontWeight::MEDIUM)
            .text_color(cx.theme().foreground)
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .child(self.title.clone());
        let endpoint = self.endpoint.or(self.subtitle).unwrap_or_default();
        let subtitle = div()
            .mt_0p5()
            .font_family("Consolas")
            .text_size(px(11.0))
            .text_color(cx.theme().muted_foreground)
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .child(endpoint);
        let content = v_flex().flex_1().min_w_0().child(title).child(subtitle);
        let top = h_flex()
            .items_start()
            .gap_2p5()
            .w_full()
            .child(identity)
            .child(content);

        let mut rail = h_flex()
            .absolute()
            .right_1()
            .top_1()
            .h(px(24.0))
            .rounded(px(6.0))
            .bg(cx.theme().secondary.opacity(0.96))
            .border_1()
            .border_color(cx.theme().border.opacity(0.4))
            .px_0p5()
            .invisible()
            .group_hover(CARD_GROUP, |s| s.visible())
            .when(is_fav, |this| this.visible())
            .when(self.team_badge.is_some(), |this| this.visible())
            .when(!self.actions.is_empty(), |this| this.visible())
            .items_center()
            .gap_0p5();
        if on_toggle_favorite.is_some() {
            let fav_cb = on_toggle_favorite.clone();
            rail = rail.child(
                Button::new("card-favorite")
                    .compact()
                    .icon(IconName::Star)
                    .xsmall()
                    .ghost()
                    .when(is_fav, |this| this.text_color(cx.theme().warning))
                    .when(!is_fav, |this| {
                        this.invisible()
                            .group_hover(CARD_GROUP, |s| s.visible())
                            .text_color(cx.theme().muted_foreground)
                    })
                    .tooltip(if is_fav { "取消收藏" } else { "收藏" })
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        if let Some(cb) = &fav_cb {
                            cb(window, cx);
                        }
                    }),
            );
        }
        if let Some(team_badge) = self.team_badge {
            rail = rail.child(
                div()
                    .px_1p5()
                    .text_xs()
                    .text_color(cx.theme().accent)
                    .flex_shrink_0()
                    .child(team_badge),
            );
        }
        rail = rail.children(self.actions);
        if let Some(menu_builder) = self.menu_builder {
            rail = rail.child(
                Button::new(self.menu_id)
                    .icon(IconName::Ellipsis)
                    .xsmall()
                    .ghost()
                    .tooltip("更多操作")
                    .dropdown_menu(move |menu, window, cx| menu_builder(menu, window, cx)),
            );
        }
        card = card.child(top).child(rail);

        let mut meta = h_flex()
            .items_center()
            .gap_2()
            .w_full()
            .min_w_0()
            .text_xs()
            .text_color(cx.theme().muted_foreground);
        if !protocol.is_empty() {
            meta = meta.child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_1()
                    .child(div().w(px(3.0)).h(px(3.0)).rounded_full().bg(tint))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(tint)
                            .child(protocol_display_name(&protocol).to_owned()),
                    ),
            );
        }
        if let Some(env) = self.env {
            meta = meta.child(div().flex_shrink_0().child(env));
        }
        if !self.tags.is_empty() {
            meta =
                meta.child(
                    h_flex().ml_3().gap_1p5().flex_shrink_0().children(
                        self.tags.clone().into_iter().take(3).map(|tag| {
                            tag_badge_with_color(tag.clone(), self.tag_colors.color(&tag))
                        }),
                    ),
                );
        }
        if let Some(last_used) = self.last_used {
            meta = meta.child(
                div()
                    .ml_auto()
                    .flex_shrink_0()
                    .w(px(72.0))
                    .text_right()
                    .child(last_used),
            );
        }
        card = card.child(div().mt_auto().child(meta));

        if let Some(check_cb) = on_check {
            card = card.child(
                div()
                    .absolute()
                    .left_2()
                    .top_2()
                    .when(!show_chk, |this| {
                        this.invisible().group_hover(CARD_GROUP, |s| s.visible())
                    })
                    .child(Checkbox::new("chk").checked(is_checked).on_click(
                        move |checked, window, cx| {
                            cx.stop_propagation();
                            check_cb(*checked, window, cx);
                        },
                    )),
            );
        }
        if let Some(connect_cb) = on_connect {
            card = card.child(
                div()
                    .absolute()
                    .right_1p5()
                    .bottom_1()
                    .h(px(24.0))
                    .px_0p5()
                    .rounded(px(6.0))
                    .bg(cx.theme().secondary.opacity(0.96))
                    .border_1()
                    .border_color(cx.theme().border.opacity(0.4))
                    .invisible()
                    .group_hover(CARD_GROUP, |s| s.visible())
                    .child(
                        Button::new("quick-connect-btn")
                            .compact()
                            .icon(IconName::ArrowRight)
                            .xsmall()
                            .ghost()
                            .tooltip("连接")
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                connect_cb(window, cx);
                            }),
                    ),
            );
        }
        card
    }

    fn render_list_card(self, cx: &App) -> Stateful<gpui::Div> {
        let is_checked = self.checked;
        let show_chk = self.show_checkbox || is_checked;
        let on_check = self.on_check;
        let on_connect = self.on_connect;
        let on_toggle_favorite = self.on_toggle_favorite;
        let is_fav = self.is_favorite;

        let mut card = h_flex()
            .id(self.id.clone())
            .w_full()
            .h(px(40.0))
            .rounded(px(6.0))
            .bg(cx.theme().background)
            .px_3()
            .border_1()
            .items_center()
            .gap_2()
            .overflow_hidden()
            .group(CARD_GROUP)
            .when(self.selected, |this| {
                this.bg(cx.theme().accent.opacity(0.09))
                    .border_color(cx.theme().accent.opacity(0.35))
            })
            .when(!self.selected, |this| {
                this.border_color(cx.theme().border.opacity(0.45))
            })
            .hover(|style| style.border_color(cx.theme().accent.opacity(0.65)))
            .when_some(self.on_click, |this, on_click| {
                this.cursor_pointer().on_click(move |ev, window, cx| {
                    on_click(ev, window, cx);
                })
            })
            .when_some(self.on_double_click, |this, on_double_click| {
                this.on_double_click(move |ev, window, cx| {
                    on_double_click(ev, window, cx);
                })
            });

        // 列表模式采用扁平单行 + 固定宽度列，保证协议/地址/时间各列跨行对齐：
        // [勾选][状态点][名称 flex_1][收藏][协议 w44][地址 w240] ┊ [env][标签][时间 w72][连接][菜单]（右对齐集群）
        // Col: Checkbox（悬浮显示，常驻占位保证列对齐）
        let chk_id = ElementId::NamedInteger("chk-list".into(), 1);
        let check_cb = on_check.clone();
        card = card.child(
            div()
                .w(px(18.0))
                .flex_shrink_0()
                .when(!show_chk, |this| {
                    this.invisible().group_hover(CARD_GROUP, |s| s.visible())
                })
                .child(Checkbox::new(chk_id).checked(is_checked).on_click(
                    move |checked, window, cx| {
                        cx.stop_propagation();
                        if let Some(cb) = &check_cb {
                            cb(*checked, window, cx);
                        }
                    },
                )),
        );

        // Col: 名称（唯一弹性列，吸收剩余宽度）
        card = card.child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(cx.theme().foreground)
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .flex_1()
                .min_w_0()
                .child(self.title.clone()),
        );

        // Col: 收藏星标（已收藏常显；未收藏悬浮显示）
        if on_toggle_favorite.is_some() {
            let fav_cb = on_toggle_favorite.clone();
            card = card.child(
                div()
                    .id(ElementId::NamedInteger("fav-list".into(), 1))
                    .text_sm()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .when(is_fav, |d| d.text_color(cx.theme().warning))
                    .when(!is_fav, |d| {
                        d.invisible()
                            .group_hover(CARD_GROUP, |s| s.visible())
                            .text_color(cx.theme().muted_foreground.opacity(0.55))
                            .hover(|s| s.text_color(cx.theme().warning))
                    })
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        if let Some(cb) = &fav_cb {
                            cb(window, cx);
                        }
                    })
                    .child(if is_fav { "★" } else { "☆" }),
            );
        }

        // Col: 协议（固定宽度短标签，跨行对齐）
        if let Some(proto) = self.protocol {
            let proto_color = protocol_color(&proto, &cx.theme());
            let proto_short = protocol_display_name(&proto).to_string();
            card = card.child(
                div()
                    .w(px(44.0))
                    .flex_shrink_0()
                    .flex()
                    .justify_center()
                    .px_1()
                    .py_0p5()
                    .text_xs()
                    .font_family("Consolas")
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(proto_color)
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(proto_short),
            );
        }

        // Col: 主机地址（固定宽度等宽字体，跨行对齐；极窄窗口时允许收缩）
        let endpoint_text = self
            .endpoint
            .unwrap_or_else(|| self.subtitle.unwrap_or_default());
        card = card.child(
            div()
                .w(px(240.0))
                .min_w(px(120.0))
                .font_family("Consolas")
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .child(endpoint_text),
        );

        // 尾部集群（右对齐）：env + 标签 + 时间 + 连接按钮 + 菜单
        let mut tail = h_flex()
            .items_center()
            .gap_2()
            .ml_auto()
            .flex_shrink_0()
            .min_w_0();

        if let Some(env_str) = self.env {
            let (_, text_c) = match env_str.to_lowercase().as_str() {
                "dev" => (cx.theme().warning, cx.theme().warning),
                "prod" => (cx.theme().danger, cx.theme().danger),
                "test" => (cx.theme().success, cx.theme().success),
                _ => (cx.theme().border, cx.theme().muted_foreground),
            };
            tail = tail.child(
                div()
                    .w(px(48.0))
                    .flex_shrink_0()
                    .text_center()
                    .text_color(text_c)
                    .text_xs()
                    .child(env_str),
            );
        } else {
            tail = tail.child(div().w(px(48.0)).flex_shrink_0());
        }

        let mut tag_slots = self.tags.clone();
        tag_slots.truncate(3);
        tag_slots.resize_with(3, SharedString::default);
        tail = tail.child(h_flex().ml_3().gap_1p5().flex_shrink_0().children(
            tag_slots.into_iter().map(|tag| {
                div()
                    .w(px(48.0))
                    .flex_shrink_0()
                    .when(!tag.is_empty(), |slot| {
                        slot.child(tag_badge_with_color(
                            tag.clone(),
                            self.tag_colors.color(&tag),
                        ))
                    })
            }),
        ));
        if let Some(last_used) = self.last_used {
            tail = tail.child(
                div()
                    .w(px(72.0))
                    .flex_shrink_0()
                    .flex()
                    .justify_end()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(last_used),
            );
        }

        if let Some(connect_cb) = on_connect {
            tail = tail.child(
                div()
                    .invisible()
                    .group_hover(CARD_GROUP, |s| s.visible())
                    .flex_shrink_0()
                    .child(
                        Button::new("quick-connect-list-btn")
                            .xsmall()
                            .primary()
                            .label("▶ 连接")
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                connect_cb(window, cx);
                            }),
                    ),
            );
        }

        if let Some(menu_builder) = self.menu_builder {
            tail = tail.child(
                div()
                    .invisible()
                    .group_hover(CARD_GROUP, |s| s.visible())
                    .flex_shrink_0()
                    .child(
                        Button::new(self.menu_id)
                            .icon(IconName::Ellipsis)
                            .xsmall()
                            .ghost()
                            .dropdown_menu(move |menu, window, cx| menu_builder(menu, window, cx)),
                    ),
            );
        }

        card = card.child(tail);
        card
    }
}
