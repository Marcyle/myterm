# SSH 连接标签 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在 SSH 连接基础表单中创建、回填和保存自定义标签，并由现有主页卡片及搜索展示和检索。

**Architecture:** 复用 `StoredConnection.tags`、SQLite JSON 存储、`ConnectionCard.tags` 与 `match_connection` 已有路径；本功能只修改 SSH 表单与翻译。解析规则保持小到可独立测试：逗号或空白分隔、去除首尾 `#`、忽略大小写的稳定去重。

**Tech Stack:** Rust、GPUI、rust-i18n、cargo test。

**Spec:** `docs/superpowers/specs/2026-12-17-connection-tags-design.md`

## Global Constraints

- 不新建标签管理页、独立标签筛选栏或数据库表，不修改其他类型连接的表单。
- 标签为空时保存 `None`；已有标签原样显示，首次出现的大小写作为去重后的结果。
- 保留当前工作区已有的半透明 UI 改动，不格式化或覆盖无关修改；未经用户要求不提交。

## Review Focus

- 单个 `#`、空白及重复分隔符不能生成空标签或向回写表单时变为空项；由 `connection_tags` 解析测试覆盖。
- `dev,Dev DEV` 只能保存为 `dev`；由 `connection_tags` 稳定性测试覆盖。
- 编辑连接时保存标签不得抹掉收藏等不相关状态；由保存路径和针对性仓库测试确认。

---

### Task 1: 标签解析与保存测试

**Files:**
- Modify: `crates/terminal_view/src/ssh_form_window.rs`
- Test: `crates/terminal_view/src/ssh_form_window.rs` 现有 `tests` 模块
- Modify: `crates/core/src/storage/repository.rs` 现有测试模块（若确有必要）

**Interfaces:**
- Produces: `fn connection_tags(input: &str) -> Option<Vec<String>>`。

- [ ] 添加失败测试：`"#prod, 测试 prod #PROD，ops  #  ,"` 结果为 `Some(vec!["prod", "测试", "ops"])`；`" # ,， "` 结果为 `None`；空字符串结果为 `None`。
- [ ] 运行 `cargo test -p terminal_view connection_tags --lib`，确认因该函数尚不存在而失败。
- [ ] 添加最小纯函数实现并重新运行上述命令，确认解析测试通过。
- [ ] 针对保存重建连接对象的行为补真实仓储回归测试；若无法低成本复现，报告并保留已确认的编辑字段保护修复，不增加测试专用生产代码。
- [ ] 不提交。

### Task 2: 基础表单接线与本地化

**Files:**
- Modify: `crates/terminal_view/src/ssh_form_window.rs`
- Modify: `crates/terminal_view/locales/terminal_view.yml`

**Interfaces:**
- Consumes: `connection_tags`、`StoredConnection.tags`、`InputState` 与 `StoredConnection` 构造函数。
- Produces: `tags_input: Entity<InputState>`，SSH 连接完整保存链路。

- [ ] 在基本信息字段中加入 `tags_input`，placeholder 提示逗号或空格分隔。
- [ ] 编辑时在 SSH 参数回填之外独立回填 `conn.tags`，用 `", "` 拼接。
- [ ] 在基础页工作区行之后显示本地化的“标签”行，不参与 SSH 参数测试签名。
- [ ] 保存时将解析结果赋给 `conn.tags`，空输入写成 `None`。
- [ ] 填入原连接的收藏、最近使用、团队、创建者和环境等不属于表单的状态；导入连接的旧数据保持不变。
- [ ] 翻译 `SSH.tags` 与 `SSH.tags_placeholder` 的英语、简中和繁中。
- [ ] 运行 `cargo fmt --check` 与 `cargo test -p terminal_view --lib`，修复本次引入的问题并记录已有失败；最后运行完整 `cargo test --workspace`。
- [ ] 复核仅本功能产生的差异，不格式化用户原有 UI 改动，不提交。
