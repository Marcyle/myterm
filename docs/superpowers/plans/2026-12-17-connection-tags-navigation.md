# 标签导航与卡片彩色徽标实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在主页通过已有标签导航和筛选连接，并在所有卡片中以相同标签色徽标展示。

**Architecture:** `one_ui` 导出稳定的标签色和徽标绘制，`main` 用存储连接的标签派生导航条目并增加可选标签筛选条件。沿用现有连接数据、搜索和分组，无需数据库迁移。

**Tech Stack:** Rust、GPUI、Cargo 单元测试。

**Spec:** `docs/superpowers/specs/2026-12-17-connection-tags-navigation-design.md`

## Global Constraints

- 不显示 `#` 前缀；同一标签名颜色稳定。
- 标签筛选与现有视图、分组、协议和搜索组合。
- 保留用户未提交的改动，不操作 `crates/terminal/src/history.rs`，不擅自提交。
- 先写失败测试再实现功能。

## Review Focus

- 同一连接重复标签不能重复计数，测试于 Task 2 Step 1。
- 重复连接的重复标签不产生重复导航或颜色跳变，测试于 Task 2 Step 1。
- 标签需忽略大小写匹配，但保留首次出现的名称，测试于 Task 2 Step 1。
- 清除全部筛选须取消标签选择，实现于 Task 2 Step 4。
- 颜色不能为空且相同标签跨调用保持一致，测试于 Task 1 Step 1。

### Task 1: 标签配色和徽标

**Files:** `crates/one_ui/src/connection_card/chrome.rs`、`crates/one_ui/src/connection_card.rs`、`crates/one_ui/src/lib.rs`

**Interfaces:** 导出 `pub fn tag_color(tag: &str) -> Hsla`；内部以稳定哈希取八种预设颜色之一；卡片使用统一细边框/背景和原始标签文本。

- [ ] **Step 1:** 先写测试：中文/英文标签重复调用颜色相同，常用不同标签应产生不同颜色，色彩的分量不能全部为 0。
- [ ] **Step 2:** 运行 `cargo test -p one-ui tag_ --lib`，确认缺少函数而失败。
- [ ] **Step 3:** 实现非随机稳定哈希（FNV-1a 或同写的确定性算法）、调色板、徽标绘制；替换网格和列表标签的旧 `#` 文本。
- [ ] **Step 4:** 运行单元测试，确认通过。

### Task 2: 左栏标签导航与筛选

**Files:** `main/src/home_tab.rs`

**Interfaces:** `connection_tag_counts(&[StoredConnection]) -> Vec<(String, usize)>`、`connection_has_tag(&StoredConnection, Option<&str>) -> bool`，`HomePage.selected_tag: Option<String>`。

- [ ] **Step 1:** 写不存在的计数/匹配测试，覆盖重复同一连接标签、重复名前的大小写、空标签和首现顺序。
- [ ] **Step 2:** 运行 `cargo test -p myterm connection_tag_counts --lib`，确认缺少函数而失败，再实现纯函数。
- [ ] **Step 3:** 左栏分组下插入“标签”区，条目为彩色圆点、标签和计数，点击切换 `selected_tag`，视图中不存在该标签时清除。
- [ ] **Step 4:** 将选中标签接入 `visible_connections` 与 `clear_connection_filters`，修正“全部”高亮并在顶栏摘要显示标签；`grep` 检查标签清除后不会遗留 stale ID。
- [ ] **Step 5:** 跑 `cargo test -p myterm --lib`、`cargo test --workspace`、`rustfmt --edition 2024 --check <modified files>`、`cargo build`，排除非本次来源的错误。
