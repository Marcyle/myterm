<div align="center">
  <p>
    <img src="logo.svg" alt="MyTerm" width="120" />
  </p>

  <h1>MyTerm</h1>

  <p><strong>原生极简桌面工作台：SSH、SFTP、本地终端、JumpServer、端口转发。</strong></p>
</div>

## 简介

MyTerm 是一款用 Rust + [GPUI](https://gpui.rs) 编写的桌面终端工作台。它把日常运维最常用的几件事——连服务器、传文件、登录堡垒机、开隧道——收进同一个窗口，不依赖外部 `ssh` 客户端，也不需要为 JumpServer 另开浏览器。

- **一个窗口搞定**：本地终端、SSH 终端、SFTP 文件管理、JumpServer 资产、端口转发共存于同一套标签页里。
- **为中文用户打磨**：界面支持简体中文 / 繁体中文 / English，内置中文字体与中英混排渲染。
- **本地优先**：连接信息保存在本地 SQLite，凭据使用仓库密码加密，不经过任何第三方服务。

## 功能特性

### 终端

- **三种会话，同一套交互**：本地 shell（Windows 走 ConPTY，Unix 走 PTY）、SSH 远端、JumpServer 资产终端。
- **多标签与分屏**：左右 / 上下分屏，拖拽分隔条调整比例，一键缩放当前分屏，关闭分屏不影响其他会话。
- **终端搜索**：向前 / 向后搜索滚动历史，支持高亮当前匹配。
- **vi 模式**：`F7` 切换到键盘选择，用 `hjkl` 等按键移动、复制。
- **字号调整**：放大、缩小、重置（回到 15px），无需进设置页。
- **粘贴保护**：
  - 远端宣告 bracketed paste 时，多行内容原样一次性交给远端 readline，不会拆散 heredoc、引号和多行命令；
  - 不支持 bracketed paste 的远端，多行命令自动拆成队列逐条执行，并带超时看门狗，不会因为提示符识别失败而卡死；
  - 高危命令（`rm -rf`、`dd`、`mkfs` 等，可自定义匹配规则）在执行前二次确认。
- **复制粘贴增强**：选中即复制、中键粘贴、粘贴内容进命令历史。
- **图片粘贴**：剪贴板中的图片自动保存为临时 PNG；本地终端直接粘贴文件路径，SSH 会话先把图片上传到远端 `/tmp/myterm-paste` 再粘贴远端路径，方便 Claude Code、Codex、OpenCode、pi 等 CLI 读取。
- **命令历史提示**：根据当前输入内联补全最近的历史命令（最多 6 条），也支持历史搜索。
- **自定义高亮**：按正则匹配输出内容，设置前景色 / 背景色 / 优先级，内置一组常用预设（日志级别、错误关键字等）。
- **AI Agent 识别**：自动识别 Claude Code、Codex、Gemini、pi、oh-my-pi、OpenCode、Grok 等 agent 会话，并在界面上给出对应标识。
- **ZMODEM（rz / sz）**：在终端里执行 `sz 文件` 即可下载，进度显示在终端右下角，文件自动保存到系统「下载」目录；执行 `rz` 弹出文件选择框（支持多选）上传。传输过程中按任意键取消。
- **批量执行命令**（`Ctrl+Shift+E` / `Cmd+Shift+E`）：
  - 范围可选「当前标签页」或「全部会话」，可逐个勾选目标（全屏程序、未连接的会话默认跳过并标注原因）；
  - 多行命令一次录入，支持续行；
  - 可只粘贴不回车，也可并行下发执行（并发上限 8，单目标超时 60 秒）；
  - 高危命令或一次下发多台时先弹出统一确认；
  - 结果区按会话显示「成功 / 失败、退出码、耗时」；有 shell 集成的会话给出精确退出码，其余会话标注「无退出码」；
  - 面板关闭后任务继续在后台执行，可随时取消（对执行中的目标补发 `Ctrl-C`）。

### 快捷命令

- 命令库保存在本地，可设置名称、描述、置顶与排序；
- 支持全局命令，也可绑定到某一条连接；
- 侧栏面板一键把命令写入终端，或直接从面板发起批量执行。

### SSH

- **认证方式**：密码、私钥（含口令）、SSH Agent、自动尝试公钥；
- **跳板机**：支持单跳 JumpServer/Jump Host，并支持跳板机侧的 MFA 提示；
- **网络**：HTTP / SOCKS 代理、KeepAlive 保活；
- **会话**：可设置登录后的默认目录与初始化脚本；
- **Shell 集成**：自动为 bash / zsh 注入 OSC 133 序列（可关闭），用于精确识别命令边界与退出码，批量执行和 agent 识别都依赖它。

### SFTP 文件管理

- **终端侧栏文件管理器**：仅对 SSH 终端显示，使用独立 SFTP 连接浏览远端，不阻塞当前终端；支持面包屑导航、上传、下载、拖拽文件、跟随终端 `cd` 同步目录。
- **独立 SFTP 窗口**：左右双面板（本地 ⇆ 远程），支持新建文件 / 目录、重命名、修改权限、删除、解压压缩包、显示隐藏文件、收藏常用路径。
- **传输队列**：进度、速度、剩余时间，可取消；同名文件冲突时可选择「跳过 / 保留两者 / 合并 / 覆盖」。

### JumpServer（JMS）

- **网页登录流程内建**：与浏览器一致的表单登录，密码使用 RSA + AES 加密，支持图形验证码与 MFA；
- **会话复用**：首页徽标显示 JMS 会话状态（已登录 / 已过期），点击即可复用会话打开资产树，免重复登录；
- **资产树侧栏**：按目录懒加载、支持服务端搜索；选择资产 → 选择账号 → 新开终端标签页（不会替换当前会话）；
- **Koko WebSocket 终端**：与网页端一致的全功能终端；
- **Web SFTP**：通过 JumpServer 的 SFTP 接口浏览和传输文件。

### 端口转发

- 基于已保存的 SSH 连接创建，支持两种模式：
  - **Local（`-L`）**：本地端口转发到远端地址；
  - **Dynamic SOCKS（`-D`）**：在本地开一个 SOCKS5 代理，流量经 SSH 隧道转发；
- 在首页直接启动 / 停止，监听地址与端口可配置。

### 连接与工作区

- 连接按**工作区**分组，支持筛选与搜索；
- 快速打开连接（`Cmd+O` / `Alt+O`）、新建连接（`Cmd+N` / `Alt+N`）；
- 连接支持编辑、复制、删除；
- **导入 / 导出**：JSON、CSV、YAML 三种格式，范围可选「全部 / 当前分组 / 选中」，可选择是否导出明文凭据（默认脱敏）。

### 安全

- 首次启动设置**仓库密码**，之后每次启动需解锁；
- 连接凭据（密码、私钥口令等）使用 AES-GCM 加密后存入本地 SQLite，仓库密码不以明文保存；
- 高危命令确认、bracketed paste 保护，避免误粘贴导致的破坏性操作。

### 外观与设置

- 内置 10 套主题：`midnight`、`daylight`、`ink`、`paper`、`ocean`、`obsidian`、`lotus`、`neon_blue`、`matrix`、`crimson`，另支持深色模式；
- 终端字体、字号、光标样式、光标闪烁可独立设置；
- 界面语言：简体中文、繁体中文、English；
- 所有快捷键均可在设置中重新绑定；
- 全局 HTTP / SOCKS 代理；
- 运行日志与 panic 日志落盘，便于排查异常退出。

## 快捷键

| 功能 | macOS | Windows / Linux |
|------|-------|-----------------|
| 复制 | `Cmd+C` | `Ctrl+Shift+C` |
| 粘贴 | `Cmd+V` | `Ctrl+Shift+V`（或 `Shift+Insert`） |
| 全选 | `Cmd+A` | `Ctrl+Shift+A` |
| 清屏 | `Cmd+K` | `Ctrl+L` |
| 向前搜索 | `Cmd+F` | `Ctrl+Shift+F` |
| 向后搜索 | `Cmd+G` | `Ctrl+Shift+G` |
| vi 模式 | `F7` | `F7` |
| 放大字号 | `Cmd++` / `Cmd+=` | `Ctrl++` / `Ctrl+=` |
| 缩小字号 | `Cmd+-` | `Ctrl+-` |
| 重置字号 | `Cmd+0` | `Ctrl+0` |
| 批量执行 | `Cmd+Shift+E` | `Ctrl+Shift+E` |
| 快速打开连接 | `Cmd+O` | `Alt+O` |
| 新建连接 | `Cmd+N` | `Alt+N` |

> 快捷键可在「设置 → 快捷键」中修改，修改后立即生效。

## 快速开始

1. 启动 MyTerm，设置仓库密码并解锁；
2. 在首页新建连接：SSH / SFTP、JumpServer 或端口转发；
3. 双击连接打开终端，或直接打开本地终端；
4. 在 SSH 终端里打开侧栏「文件管理」浏览远端目录，也可以把文件直接拖进窗口上传；
5. 连接 JumpServer 时，登录一次后可从侧栏资产树自由切换资产；
6. 需要隧道时，基于已保存的 SSH 连接创建端口转发并在首页启动。

## 从源码构建

### 环境要求

- Rust 1.85 及以上（工作区使用 edition 2024）；
- **Windows**：Visual Studio 2022「使用 C++ 的桌面开发」工作负载；建议执行一次
  ```powershell
  powershell -File script/fetch-conpty.ps1
  ```
  把新版 `conpty.dll` / `OpenConsole.exe` 放到构建输出目录。系统自带 ConPTY 会把终端查询应答（OSC 10/11 颜色、DA 应答等）当作键盘输入重编码，导致 `vim`、`fzf`、`pi` 等程序回包丢失或出现乱码；
- **macOS / Linux**：运行 `./script/bootstrap` 安装系统依赖。

### 构建与运行

```bash
# 开发运行
cargo run -p main

# 发布构建（Windows 产物：target/release/myterm.exe）
cargo build --release -p main

# 运行测试
cargo test --workspace
```

## 项目结构

| 目录 | 说明 |
|------|------|
| `main/` | 应用入口：首页、连接管理、设置、JMS 会话与资产窗口 |
| `crates/terminal/` | 终端内核：基于 `alacritty_terminal` 的网格、本地 PTY / SSH / Koko 后端、ZMODEM、OSC 解析、shell 集成 |
| `crates/terminal_view/` | 终端界面：GPUI 视图、分屏、侧栏（文件管理 / 快捷命令 / 资产树 / 设置）、批量执行、高亮、历史提示 |
| `crates/ssh/`、`crates/sftp/` | 基于 russh / russh-sftp 的 SSH 与 SFTP 客户端封装 |
| `crates/sftp_view/` | 独立 SFTP 双面板窗口 |
| `crates/jms/` | JumpServer 客户端：Web 登录、资产 API、Koko WebSocket 终端、Web SFTP |
| `crates/port_forwarding/`、`crates/port_forwarding_view/` | 端口转发运行时与界面 |
| `crates/core/` | 基础设施：配置、SQLite 存储、加密、i18n、快捷键、标签页容器 |
| `crates/ui/` | 内置的 gpui-component 组件库（在上游基础上定制） |

## 技术栈

| 类别 | 技术 |
|------|------|
| UI 框架 | [GPUI](https://gpui.rs)（GPU 渲染） |
| 语言 | Rust（edition 2024） |
| 终端内核 | [alacritty_terminal](https://github.com/alacritty/alacritty) |
| SSH / SFTP / 端口转发 | russh、russh-sftp、SSH direct-tcpip 之上的 SOCKS5 |
| JumpServer（JMS） | Koko WebSocket 终端、tokio-tungstenite、rustls、RSA + AES Web 登录 |
| 本地存储 | SQLite（rusqlite） |
| 加密 | AES-GCM |
| HTTP 客户端 | reqwest（Zed fork） |
| 国际化 | rust-i18n（en / zh-CN / zh-HK） |

## 常见问题

<details>
<summary><strong>MyTerm 能连接哪些目标？</strong></summary>

MyTerm 专注于远程访问：SSH 终端、SFTP 文件传输、本地终端、JumpServer 堡垒机资产（通过 Koko WebSocket 终端与 Web SFTP），以及基于 SSH 的端口转发（Local 与 Dynamic SOCKS）。
</details>

<details>
<summary><strong>JumpServer 集成是如何工作的？</strong></summary>

MyTerm 以与浏览器一致的方式向 JumpServer 认证——通过 Web 登录表单完成 RSA + AES 密码加密、图形验证码与 MFA——随后通过 Koko WebSocket 终端打开交互式会话。资产树常驻侧栏，支持服务端搜索与懒加载，选择资产和账号即新开一个终端标签页。
</details>

<details>
<summary><strong>支持 rz / sz 传文件吗？</strong></summary>

支持。在 SSH、本地或 JumpServer 终端里执行 `sz 文件名` 即可下载：MyTerm 自动识别 ZMODEM 协议，把文件保存到系统「下载」目录，并在终端右下角显示进度。执行 `rz` 会弹出文件选择框，把选中的文件（支持多选）发送到远端。传输过程中按任意键可取消。
</details>

<details>
<summary><strong>批量执行为什么有的会话没有退出码？</strong></summary>

批量执行依赖 shell 集成（OSC 133）判断每条命令何时结束、退出码是多少。SSH 会话会通过 bash / zsh 的 shell 集成拿到精确退出码；本地终端、JumpServer 等没有 shell 集成的会话改用哨兵标记判断完成，因此只显示成功 / 失败，不显示退出码。
</details>

<details>
<summary><strong>我的凭据安全吗？</strong></summary>

连接凭据使用仓库密码派生的密钥进行 AES-GCM 加密后存入本地 SQLite，仓库密码本身不以明文保存。源码中没有上报逻辑，连接信息不会离开你的机器。
</details>