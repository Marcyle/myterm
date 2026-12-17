# 通透 UI 改造实施计划

**Goal:** 保持 MyTerm 的功能和结构，降低视觉噪声，让首页、连接卡和终端侧栏更轻、更清晰。

**Architecture:** `one-ui` 提供连接卡样式与纯视觉规则；`main` 调整首页命令栏和导航栏；`one-core` 和 `terminal_view` 调整标签栏及终端工具栏的表层样式。

**Tech Stack:** Rust、GPUI、gpui-component。

**Spec:** `docs/superpowers/specs/2026-12-17-translucent-ui-design.md`

## 约束

- 不修改连接、分屏、快捷键和标签页生命周期逻辑。
- 不引入新依赖、不改用 Web 技术栈、不复制 magpie 的品牌视觉。
- 跟随既有主题；不使用只适用于深色的固定色值。
- 命令栏不丢弃搜索、协议筛选、导入导出和批量操作。
- 不提交或合并代码，用户只要求修改、构建和查看效果。

## 审查重点

- 颜色/尺寸规则先有无实现的失败单元测试。
- 连接元信息、元操作回调与画面命中区不被无意删除。
- 避免在每条命令栏里硬编码新的混合主题色。
- 终端主内容与右侧工具栏保持同底色，工具按钮不过度高饱和。

### Task 1：连接卡视觉规则

**Files:**
- `crates/one_ui/src/connection_card.rs`
- `crates/one_ui/src/lib.rs`

**Produces:** `protocol_chrome()` 用于减轻协议徽章描边，`protocol_display_name()` 统一协议缩写，并有测试约束。

- [x] 已建立协议短名称/颜色规则与同背景的对比度测试；首页和终端控件仍沿真实组件交互进行验收。
- [x] 实现这两个小的纯函数；网格/列表卡仅使用这些规则调整边框、底色及文字。
- [x] 运行 `cargo test -p one-ui`：3 tests passed。

### Task 2：首页和终端表面

**Files:**
- `main/src/home_tab.rs`
- `crates/core/src/tab_container.rs`
- `crates/terminal_view/src/view.rs`
- `crates/terminal_view/src/sidebar/mod.rs`

- [x] 侧栏宽度从 216px 减至 192px，添加低对比品牌区，减少原有边线。
- [x] 命令栏高度调整至 44px；首页命令靠左，搜索与次级操作靠右；协议筛选改为低对比段式选择。
- [x] 标签栏保留当前高度与窗口拖动区域，使用更轻的表面色和更明确的激活文字。
- [x] 终端右侧工具栏改为透明表面；按钮尺寸调整至 30px，活动态使用极淡强调色。
- [x] 对修改文件执行定向 `rustfmt`；`cargo check -p one-ui -p one-core -p main -p terminal_view` 通过。

### Task 3：Debug 编译与真实窗口验证

- [x] 先前构建的 `cargo build -p main` 通过；更广范围 UI 统一后的 Debug 重编仍在验证。截图已验证新建连接类型卡和 SSH 表单，并修复了无标题设置分组缺少表面容器的问题。
- [x] 启动的调试窗口只有在该次启动对应的 PID 上操作。
- [x] 使用 pywinauto 原生启动、接管 `Zed::Window`，实际点击终端侧栏并保存截图。
- [x] 最终 Debug 已启动并保存 `ui-focus.png`、`ui-filter-click.png`；已确认品牌图标实际绘制、低对比选中态和筛选 hover/列表密度操作。
- [x] 全仓测试已运行：374 passed / 3 ignored / 1 failed；失败为未修改的 `history::tests::frecency_ranks_recent_commands_higher`，Windows `Instant - Duration` 溢出。one-ui 2/2、main 21/21 均通过；修改 crate 的 `cargo check` 通过。
- [x] 根据带连接数据的真实截图精修网格卡：恢复类型图标、104px 高度、名称/地址主层次、协议与完整日期、悬浮星标/菜单/箭头。修正了底部行溢出及空按钮尾节点。列表模式保留既有行为。
- [x] 最终 `cargo build -p main` 通过；带数据窗口已验证并保存 `ui-refined-complete.png`、`ui-refined-complete-hover.png`：无空操作色块，日期完整，悬浮星标/菜单/箭头正常绘制。one-ui 与 main 的 23 个定向测试通过；未重跑全仓测试。
