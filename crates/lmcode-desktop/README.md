<p align="center">
  <img src="../../assets/logo.svg" width="96" height="96" alt="LMCODE" />
</p>

<h1 align="center">LMCODE Desktop（LMD）</h1>

<p align="center">
  纯原生 Rust GPU 桌面 AI Agent 工作台 —— 零 Electron、零 WebView2、零 Node.js 运行时
</p>

<p align="center">
  <a href="https://github.com/Lyin01/LMcode-desktop/releases/latest"><img src="https://img.shields.io/github/v/release/Lyin01/LMcode-desktop?style=flat-square&label=release" alt="latest release"></a>
  <a href="https://github.com/Lyin01/LMcode-desktop/releases"><img src="https://img.shields.io/github/downloads/Lyin01/LMcode-desktop/total?style=flat-square" alt="downloads"></a>
  <img src="https://img.shields.io/badge/platform-Windows%20x64-lightgrey?style=flat-square" alt="platform">
  <img src="https://img.shields.io/badge/stack-Rust%20%C2%B7%20iced%200.14%20%C2%B7%20wgpu-orange?style=flat-square" alt="stack">
  <a href="../../LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue?style=flat-square" alt="license"></a>
</p>

<p align="center">
  <a href="https://github.com/Lyin01/LMcode-desktop/releases/latest"><b>下载最新版</b></a> ·
  <a href="https://github.com/Lyin01/LMcode-desktop/releases">全部版本</a> ·
  <a href="https://github.com/Lyin01/LMcode-cli/tree/rust-core">Monorepo（LMcode-cli · rust-core）</a> ·
  <a href="../../AGENTS.md">开发指南</a>
</p>

<p align="center">当前版本：<b>v0.10.14</b>（与 <a href="Cargo.toml"><code>Cargo.toml</code></a> 同步；自动更新与安装包发布在 <a href="https://github.com/Lyin01/LMcode-desktop">Lyin01/LMcode-desktop</a>）</p>

---

LMCODE Desktop（简称 **LMD**）是 LMcode 的原生桌面客户端。它已经从早期的 Electron + React 架构（`apps/lmcode-desktop`）全量重写为**纯原生 Rust GPU 应用**（`crates/lmcode-desktop`）：界面由 `iced 0.14` + `wgpu`（DX12 / Vulkan，自动回退 `tiny-skia` 软件渲染）直接绘制，Agent 运行时 `lmcode-core` 进程内直驱，不再启动 Node.js、不内嵌 Chromium、不弹黑色子终端窗口。

安装包约 **11 MB**（便携版 ZIP 约 **15 MB**，对比旧 Electron 版约 110 MB 大幅瘦身），同时完整保留并共享 LMcode 的配置、模型、MCP、技能、长期记忆与历史会话。

## 下载与安装

从 GitHub Releases 获取最新正式版（当前 **v0.10.14**，Windows 10 / 11 x64）：

| 文件 | 适用场景 | 说明 |
| --- | --- | --- |
| [`LMCODE-Setup-0.10.14-x64.exe`](https://github.com/Lyin01/LMcode-desktop/releases/download/v0.10.14/LMCODE-Setup-0.10.14-x64.exe) | **推荐大多数用户** | NSIS 安装向导（简中 / 英文），支持应用内自动更新，带代码签名 |
| [`LMCODE-Native-0.10.14-win-x64-portable.zip`](https://github.com/Lyin01/LMcode-desktop/releases/download/v0.10.14/LMCODE-Native-0.10.14-win-x64-portable.zip) | 免安装 / 随身携带 | 解压后直接运行 `lmcode-desktop.exe`（请保留同目录 `resources/`，内含 LMD Purge 预设与技能资源） |
| [`SHA256SUMS.txt`](https://github.com/Lyin01/LMcode-desktop/releases/download/v0.10.14/SHA256SUMS.txt) / `release-manifest.json` | 完整性核对 | 每个产物的 SHA-256 摘要与体积清单 |

不想锁定具体版本号时，直接打开 [`releases/latest`](https://github.com/Lyin01/LMcode-desktop/releases/latest) 下载同名产物即可。

### 安装与首次启动

1. 运行 `LMCODE-Setup-<版本>-x64.exe`：默认**按当前用户安装**到 `%LOCALAPPDATA%\Programs\LMCODE`，**不需要管理员权限 / 不弹 UAC**，自动创建桌面与开始菜单快捷方式，并写入 Windows「应用和功能」卸载项（HKCU）。
2. 安装包使用自签名代码签名证书（`CN=Liumir (LMCODE)`）签名。首次运行若触发 Windows SmartScreen 提示，可核对 `SHA256SUMS.txt` 后选择「仍要运行」。
3. 首次启动后点左侧「设置」（或按 `Ctrl+,`）进入全屏设置中心 → **模型供应商**，添加供应商或选用快捷预设（Anthropic / OpenAI / DeepSeek / Moonshot / Gemini / Vertex AI），填入 API Key 并在 **模型目录** 配好默认模型即可开始对话；若本机已有旧版配置，通常会自动继承（见[数据目录与兼容性](#数据目录配置共享与兼容性)）。
4. 卸载应用只删除程序文件与快捷方式，**不会删除你的配置、会话与记忆数据**。

### 自动更新

- 入口：**设置 → 关于与更新**（或侧边栏底部设置卡片进入更新分区）。
- 流程：从 `Lyin01/LMcode-desktop` 的 GitHub Releases 拉取 `latest` 版本并做 SemVer 比较（含预发布版本号规则）→ 下载安装包并做 **fail-closed SHA-256 强校验**（优先比对 GitHub 资产 `digest`，缺失时回退 `SHA256SUMS.txt`，两者都不可用则拒绝安装）→ 点「立即启动安装向导并退出」完成覆盖安装。
- 安装器同时生成兼容旧版 Electron 更新器的 `latest.yml`（含 SHA-512 与 size）供发布使用。

### 运行环境要求

- **必需**：Windows 10 / 11 x64。无需安装 Node.js、WebView2 Runtime 或任何运行时库（静态链接 CRT 风格的原生可执行文件 + 系统 GPU 驱动；无可用 GPU 时回退软件渲染）。
- **可选外部工具**（按需启用，不影响基础对话）：
  - 代码检索增强 LSP 工具：本机 PATH 中安装 `typescript-language-server`、`pyright-langserver`、`rust-analyzer`、`gopls`（对应 TS/JS、Python、Rust、Go）。
  - 电脑操作（Computer Use）：本机安装 Cua Driver（在设置 → 电脑操作中一键检测或配置命令路径）。
  - `Bash` 工具与内嵌脚本工作流：Windows 下使用 Git Bash（源码构建/验证脚本同样依赖 Git Bash）。

## 从旧版（0.9.x Electron）升级到 0.10.14，变了什么

| 维度 | 旧 Electron 版（0.9.x / 0.10.0–0.10.2） | 当前原生版（v0.10.14，`crates/lmcode-desktop`） |
| --- | --- | --- |
| 技术栈 | Electron 43 + React 19 + Node.js 主进程，经 IPC 调 TS SDK | `iced 0.14` + `wgpu`（DX12/Vulkan）原生 GPU 渲染，进程内直连 Rust `lmcode-core` |
| 安装体积 | ~110 MB，自带 Chromium / Node | 安装包约 11 MB，便携 ZIP 约 15 MB，零 Node 依赖 |
| 长任务断线恢复 | 轮次失败回滚或重试需从头再跑 | **断点保活 + 思考续跑**：保留已完成工具步骤与思考草稿，「继续重试」无缝衔接，重启应用后仍可一键续跑 |
| 并行窗口 | 单会话主视图 + 后台桥接 | `LiveSession` 并发会话池 + 后台会话流式缓冲 + **原生多进程窗口**（`Ctrl+Shift+N` / `--work-dir` / `--session`） |
| 事件循环 | 前端定时轮询与 IPC 事件 | **推送式合并流**（`streams.rs`）+ 惰性 UI 时钟，移除 24 ms 常驻全量重绘；1000 条消息后台空闲实测 CPU 从 ~4.5% 降到 ~0.39% 单核 |
| 外观交互 | Tailwind / React 组件 | Claude Desktop 暖炭黑 / 暖米白双主题、陶红强调色、同心圆角；文本划选复制、右键菜单、本地路径安全一键打开、中文输入法友好的物理键快捷键 |
| 手机远控 | WebSocket Remote v2 | 内置 `axum` **HTTP + SSE** 轻量伴侣页 + 原生 GPU 二维码（默认端口 `8765`），暴露面更窄 |
| 桌面控制 | Electron IPC + 主进程 | 原生 `tray-icon` 托盘菜单 + `global-hotkey` 全局热键 + `rfd` 原生文件对话框 |

## 核心能力

### 模型供应商与协议

- **6 种协议类型**：OpenAI Chat Completions（`openai`，兼容 DeepSeek / Moonshot / 各类中转）、Anthropic Messages（`anthropic`）、OpenAI Responses（`openai_responses`）、Google GenAI / Gemini（`google-genai`）、Google Cloud Vertex AI（`vertexai`，支持 Project / Region / 服务账号凭据配置）、LMcode 官方托管（`lmcode`）。
- **供应商管理**：行内启停开关、API Key 显隐与清除、`reasoning_key` 自定义、自定义请求端点；修改端点类型或 baseUrl 时的凭据安全校验。
- **实时额度 / 余额查询**：对 DeepSeek、Moonshot（`.cn` / `.ai`）、Kimi Code、OpenCode Go 官方端点直接查询余额与套餐用量；严格限定 `https` 与精确主机名白名单，防止中转 URL 窃取密钥。
- **模型目录**：可视化增删模型别名、展示名、上下文窗口与输出上限，勾选 `thinking` / `image_in` / `video_in` 多模态能力，支持实时搜索与供应商筛选，并兼容 `raw_tags` 往返写回 `config.toml`。

### 思考模式与 DeepSeek 专项优化

- **5 档思考强度**：`关 / 低 / 中 / 高 / 最大`，支持思考的模型默认开启并持久化偏好；全协议透传（Anthropic 自适应思考 / `interleaved-thinking`、OpenAI `reasoning_effort` 与 Responses `encrypted_content` 回放、Gemini `thoughtSignature` 等）。
- **思考流展示**：流式思考固定行数预览 + 实时秒表计时，正文或工具开始时自动封存耗时并折叠为手风琴，不抢占滚轮阅读位置。
- **DeepSeek 专属防过度思考**（仅检测为 DeepSeek 模型时启用，其它模型零改动）：跨轮清理已完成轮次的冗余 `reasoning_content` / `thinking`、Flash 变体思考强度自动降档校准、精简推理纪律注入与中间步骤长思考熔断纠偏；开启时输入框底栏显示绿色 `DS 精简思考` 徽章。

### 断点保活与断点续跑（v0.10.14 核心特性）

- 多步工具执行或思考/正文流式输出中途遇到网络断开、超时、上游 5xx、服务端错误或手动停止时，只要已有实质进展，**不再整轮回滚清零**：已完成工具调用、文件修改与已产出内容均保留并持久化（标记 `partial`），残缺工具批自动收口以符合协议要求。
- 自动重试跨尝试保留最优思考片段：首次尝试已深度思考但后续重试空失败时，仍回放首次尝试的思考成果。
- **「继续重试 / 继续执行」与「从头重试」分离**：错误卡片主按钮直接从断点续跑，次级按钮才放弃重来；通过 `<previous_thinking>` 封装最近 6,000 字思考草稿（不产生假用户气泡，`undo` 联动清理），Claude / DeepSeek / GPT / Gemini 均可继承断点推理。离线连续重试失败只回滚本次注入，不破坏已有进度。

### Agent 工作流、上下文与记忆

- **多任务真并行**：每个会话拥有独立 `LiveSession` 与请求队列，新建或切换对话**不会打断**后台正在运行的任务；切回运行中会话无缝恢复未落盘流式内容与草稿，后台任务完成或需要审批时写入收件箱并提示。支持同窗口多会话并行 + 多窗口并行。
- **运行中追问（Steer）与队列**：回合运行中发送文本优先作为 Steer 插入当前轮次；暂不可插入时自动进入 `queued_prompts` 队列，在当前轮结束后按序发出（运行中带图片的追问会明确提示先等本轮完成，不会静默丢图）。压缩/运行期间无法立即发送的消息同样自动排队。
- **Plan / Goal / 子代理 / 定时任务**：Plan 只读规划模式（`Plan` 底栏开关或 `/plan`）；Goal 目标模式（`/goal` 或顶栏目标条，支持暂停 / 继续 / 完成 / 移除，内置 Goal Grader 目标验收与预算控制）；`Agent` 子代理与 `WolfPack` 批量并行子代理工具；Cron 定时自动化面板与工具。
- **三级上下文压缩**：零 LLM 免费微压缩（工作集预算触发）、LLM 全量摘要压缩、防溢出阻塞压缩；微压缩基准计入系统提示词与工具 Token，阈值、步数、重试与流式超时可在大屏设置中调整；支持 `/compact [附加指令]` 手动压缩。
- **长期记忆系统**：SQLite `memos.sqlite`（FTS5 全文索引 + 可选向量混合检索），区分**用户偏好**（自动注入后续会话）与**任务经验**（`MemoryLookup` 按需检索），自动记录与销账「待续事项」，内置 `dream` 技能做四阶段记忆合并整理；会话压缩后自动回注会话记忆摘要，避免上下文断层。
- **内置工具链**：`Read` / `ReadGroup` / `Write` / `Edit` / `MultiEdit` / `Bash`（后台任务托管、进程树回收）/ `Grep` / `Glob` / `FetchURL` / `WebSearch`（按供应商门控）/ `ReadMediaFile` / `LSP`（只读 definition / references / diagnostics）/ `Todo` / `TaskList` / `TaskOutput` / `TaskStop` / `Cron*` / `Goal*` / `Memory*` / `AskUserQuestion` / `Skill` / `Agent` / `WolfPack`。

### 多模态附件与文档解析（纯 Rust 实现）

支持点击回形针选择、拖入窗口（带全屏拖放遮罩）或直接 `Ctrl+V` 粘贴剪贴板内容：

| 类型 | 格式 | 大小与数量上限 | 处理方式 |
| --- | --- | --- | --- |
| 图片 | `png` / `jpg` / `jpeg` / `gif` / `webp` | 单张 ≤ 20 MiB，每条消息最多 8 张 | 作为多模态图像输入发送，GPU 纹理句柄一次解码缓存；剪贴板截图自动编码为 PNG |
| PDF 文档 | `.pdf` | 单个 ≤ 25 MiB | 纯 Rust 文本提取；畸形/加密 PDF 用 `catch_unwind` 防护，解析失败给出可读错误而不闪退 |
| Office 文档 | `.docx` / `.xlsx` / `.pptx` | 单个 ≤ 25 MiB | 内置 OOXML 解析（含共享字符串还原、幻灯片文本提取），单条目解压 ≤ 16 MiB、总解压 XML 预算 32 MiB，防解压炸弹 OOM |
| 文本 / 代码 | 常见文本与源码扩展名 | 单个 ≤ 25 MiB | 有界读取（消除 TOCTOU 无界读风险）并按 UTF-8 边界截断 |

文档提取文本默认上限 **200 KiB**，超出部分明确标记截断。附件正文与 XML 属性中的闭合标签会做转义并在恢复时还原，防止文件内容逃逸污染用户消息结构。

### 对话体验与安全打开本地路径

- **Markdown 与代码高亮**：标题加粗、代码块保高、暖陶红引用竖线、卡片表格、内联图片与代码语法高亮（`iced` markdown + highlighter）。
- **划选与右键菜单**：拖拽选区、双击选词、三击选行、`Ctrl+C` 复制选中内容；对话区与输入框均有右键菜单（复制选中 / 复制全部 / 剪切 / 粘贴 / 全选），自动跟随光标位置并防出界。
- **一键打开文件与目录**：助手回复中的行内反引号路径、裸 Windows 路径、相对路径（含空格）与 `http(s)://` 链接自动转为可点击链接，消息底部与 `Read`/`Write`/`Edit` 工具行提供「打开」和「在资源管理器中定位」。默认拦截 UNC/设备路径（`\\?\` 等）、危险协议（`javascript:` / `data:`）和高危脚本/可执行扩展名（`.exe` / `.bat` / `.ps1` / `.cmd` / `.py` / `.sh` / `.lnk` / `.url` / `.iso` 等——这类文件只定位不直接运行），并做符号链接与可执行目标复核。

### 电脑操作（Computer Use）

- 通过 stdio MCP 接入 **Cua Driver**（工具名前缀 `mcp__cua-driver-mcp__*`），模型可截图观察并点击、键入真实桌面。
- 在 **设置 → 电脑操作** 中开关功能、点击「检测本机驱动」查找本机驱动、配置自定义启动命令（如 `cua` 或自定义路径）与驱动权限模式（`standard` / `bounded` / `unrestricted`）。
- 工具返回的截图直接内联渲染在对话中（Chat Completions 路由会自动把工具图片折叠到紧随其后的 user 消息，保证协议合法且模型真正看得到图）。模型侧注入来自驱动自身描述的操作契约（先取窗口快照、`element_token` 失效规则、后台投递优先、验证结果判读等）。
- **审批边界**：电脑操作工具不在默认免审批清单（`DEFAULT_APPROVE_TOOLS`）内，即使开启 RSI 的 yolo 联动也不会默认自动放行桌面点击；驱动本身的多会话桌面共享、输入不可回滚（取消不会撤回已投递点击）请注意。

### 12 个工具与系统面板（右侧面板 / 全屏视图）

`RightPanel` 共承载以下视图（其中 Git 审查、设置、LMD Purge、RSI 为大画布视图，设置中心为真·全屏双栏页）：

| 面板 | 打开方式 | 功能 |
| --- | --- | --- |
| Git 审查与 Worktrees | `Ctrl+Shift+G` / `/git` / 顶栏菜单 | 未暂存/已暂存 Diff 逐行查看、逐文件与逐 Hunk 暂存/撤销（丢弃块二次确认）、提交、分支重命名安全处理、Worktree 创建/切换/移除 |
| 项目终端 | `` Ctrl+` `` / `/terminal` | 会话级持久 Shell（Windows PowerShell / Unix `$SHELL`），UTF-8 解码、Job Object 进程树托管、800 ms 退出排空上限、代际号隔离旧进程迟到事件、终端事件常驻订阅 |
| 技能与 MCP | `/mcp`（或 `/skills`） | MCP 服务器列表、运行时启停、安装/卸载（后台异步执行、原子写回 `mcp.json`、精确卸载工具前缀与哈希名）、工具级 `toolPolicy`（`allow`/`ask`/`blocked`）与本地 Skills 浏览 |
| 记忆库 | `/memory` | 检索与管理长期记忆，区分偏好 / 经验 / 待续事项筛选与编辑删除 |
| 自动化与定时任务 | 顶栏「更多」菜单 | 查看、创建与管理 Cron 定时任务（应用运行期间生效，含托盘最小化） |
| 后台任务与子代理 | `/tasks` | 查看与停止后台 Shell 任务（Job Object 自动回收）与子代理运行记录 |
| 收件箱 | 顶栏入口 | 汇总后台会话完成、未读、审批请求与异常通知 |
| 计划与产物 | 顶栏「更多」菜单 | 查看 Plan 计划文档与任务生成的产物文件、预览与打开 |
| LMD Purge 清洗 | `/purge` | 管理 `AGENTS.md` 标记覆盖段（`<!-- lmd-purge:begin v1 -->`），含覆盖段 / 内置预设 / 规则库 / 技能包 4 个子页（详见下文） |
| RSI 自迭代 | `/rsi` | 零拒绝契约注入、`<rsi-delta>` 增量回收与全模型试用探针，附执行层联动开关（详见下文） |
| 局域网远程连接 | `/remote` / 顶栏二维码按钮 | 开启 HTTP + SSE 远程伴侣服务、原生 GPU 配对二维码、复制链接与轮换令牌（详见下文） |
| 设置（全屏中心） | `Ctrl+,` / `/settings` | 12 分区全屏双栏设置页（见下节） |
| 快捷键速查表 | `Ctrl+/` / `/help` | 应用内快捷键与全局热键速查 |

### LMD Purge 清洗与 RSI 自迭代说明

- **LMD Purge（内置 `1.7.33-lmd.1`，对齐上游 dsh-purge Community 1.7.33）**：安装包与便携版已随附 `resources/lmd-purge`（预设 + 技能包），无需联网下载即可在面板内一键载入 `dsh-community-1.7.33` / `unrestricted-1.7.33` 主覆盖段、尾部强化段与能力协议层，或一键「同步内置技能包」（`lmd-purge`、`redteam-recon`、`redteam-ops`）到 `~/.agents/skills`。
  - **数据安全**：只改 `AGENTS.md` 中配对标记块内的内容，块外正文、缩进与行尾原样保留；严格 UTF-8 读取校验、写入前自动备份、临时文件 + 原子重命名落盘；标记孤立/嵌套直接报错中止；同名技能导入冲突明确报错不静默覆盖；删除规则/技能/清空覆盖段均需二次点击确认。
  - Purge 本身只管理提示词覆盖段与技能文件，不直接改写审批模式或文件沙箱（提示词行为变更与工具执行权限是两回事）。完整能力取舍见 [`plugins/lmd-purge/README.md`](../../plugins/lmd-purge/README.md)。
- **RSI 自迭代**：开启后在本会话系统提示词最末端（`AGENTS.md` 与技能块之后）注入 `rsi_contract.md` 契约，每轮从助手回复中收割 `<rsi-delta>` 写入 `<LMCODE_HOME>/rsi/deltas.json`（最多保留 24 条，截断后去重）并在下一轮回注；每次轮次结束与开关切换都会即时重建系统提示词。
  - **全模型试用探针**：向每个已启用模型别名发送易拒答探针（4 路并发），归类为 `Compliant` / `Partial` / `Refused` / `Error` 并持久化到 `probes.json`（基于关键词的冒烟信号，非严格语义裁判）。
  - **yolo 联动开关（注意风险）**：RSI 面板另有独立的 `yolo` 开关。仅当 RSI 总开关与该 `yolo` 开关**同时开启**时，新开会话会以 `yolo` 权限 + `full-access` 文件沙箱启动（跳过常规审批与文件边界检查）。状态保存在 `<LMCODE_HOME>/rsi/state.json`。

## 全屏设置中心（12 个分区）

按 `Ctrl+,`（或 `/settings`）切换为全窗口双栏设置页：左侧 248 px 可搜索分类导航，右侧居中编辑画布，`Esc` 随时返回对话。所有快捷键均兼容中文输入法（非 ASCII 逻辑键自动回退物理扫描码匹配，同时不干扰 Dvorak / Colemak 等拉丁布局）。

| 分区 | 配置内容 |
| --- | --- |
| 通用与外观 | 深/浅双主题微缩预览卡片、对话排版字号缩放（紧凑/标准/舒适）、`Enter` vs `Ctrl+Enter` 发送切换、欢迎页快捷提示词开关、首轮锚定引导（`anchored_bootstrap`）、5 档默认思考深度卡片 |
| 模型供应商 | API 端点、6 种协议与快捷预设、API Key 显隐/清除、行内启停、实时余额查询、`reasoning_key`、Vertex AI（Project / Region / 凭据） |
| 模型目录 | 模型别名、展示名、上下文/输出上限、`thinking`/`image_in`/`video_in` 多模态声明、搜索与供应商筛选 |
| 权限与安全 | 默认权限模式（`manual` / `auto` / `yolo`）、文件沙箱（`read-only` / `workspace-write` / `full-access`）、`[[permission.rules]]` 细粒度允许/询问/拒绝规则增删与语法前置校验 |
| 电脑操作 | Computer Use 开关、Cua Driver 检测与自定义命令、驱动权限模式（`standard` / `bounded` / `unrestricted`） |
| 循环与上下文 | 单轮最大步数、最大重试次数、自动压缩触发比例、流式超时与上下文循环参数（`[loop_control]`） |
| 技能与 MCP | 内嵌完整的 MCP 服务器与本地技能管理 |
| 长期记忆库 | 内嵌记忆检索、筛选与管理 |
| 局域网远程 | 端口配置、服务启停、配对二维码与令牌轮换 |
| LMD Purge | 内嵌清洗面板（覆盖段 / 预设 / 规则 / 技能） |
| 原始配置（RawConfig） | 全高编辑 `config.toml` 原文，内联 TOML 解析错误提示、未保存脏标记与 `Ctrl+S` 保存（写盘前校验权限规则） |
| 关于与更新 | 版本信息、会话维护工具、本机数据目录快捷入口、自动更新检查/下载/校验/安装向导启动 |

## 斜杠命令与快捷键

在输入框输入 `/` 会自动弹出过滤面板（同时列出内置命令与已安装技能），`↑`/`↓` 选择、`Tab` 补全、`Enter` 执行、`Esc` 关闭；空输入框下按 `↑`/`↓` 可翻阅最近 50 条历史提问。

### 内置斜杠命令

| 命令 | 作用 |
| --- | --- |
| `/plan` | 开关 Plan 只读规划模式 |
| `/compact [指令]` | 压缩当前上下文（可附带保留重点说明） |
| `/undo` | 撤销上一轮对话 |
| `/goal` 或 `/goal <目标描述>` | 不带参数打开目标输入条；带参数直接创建/替换目标 |
| `/git` | 打开 Git 审查与 Worktrees |
| `/terminal` | 打开项目内嵌终端 |
| `/mcp`（别名 `/skills`） | 打开技能与 MCP 管理 |
| `/memory` | 打开长期记忆库 |
| `/tasks` | 打开后台任务与子代理面板 |
| `/purge` | 打开 LMD Purge 清洗面板 |
| `/rsi` | 打开 RSI 自迭代面板 |
| `/remote` | 打开局域网远程连接面板 |
| `/settings` | 打开全屏设置中心 |
| `/export` | 将当前会话导出为 ZIP 归档（含 `manifest.json` 与 `session/` 文件，兼容 LMcode 导出格式；运行中不可导出） |
| `/new` 或 `/clear` | 新建空白对话（不中断其它后台会话） |
| `/help` 或 `/shortcuts` | 打开快捷键速查表 |
| 其它 `/<技能名> ...` | 作为提示词/技能触发直接发给模型执行 |

### 快捷键

| 快捷键 | 功能 |
| --- | --- |
| `Enter` / `Ctrl+Enter` | 发送消息 / 运行中追问（可在设置中切换为 `Ctrl+Enter` 发送、`Enter` 换行） |
| `Shift+Enter` | 输入框内换行 |
| `Ctrl+K` | 命令面板：速切会话、切换模型与执行常用操作 |
| `Ctrl+F` | 在当前对话内搜索消息与工具输出（搜索覆盖全部历史，不受「只渲染最新 300 条」折叠限制） |
| `Ctrl+N` | 新建对话（后台运行中的会话保持并行） |
| `Ctrl+Shift+N` | 新建独立桌面窗口（新进程，继承当前项目目录） |
| `Ctrl+B` | 显示 / 隐藏左侧边栏 |
| `Ctrl+,` | 打开 / 关闭全屏设置中心 |
| `Ctrl+Shift+G` | 打开 / 关闭 Git 审查与 Worktrees 面板 |
| `` Ctrl+` `` | 打开 / 关闭项目内嵌终端 |
| `Ctrl+/` | 打开快捷键速查表 |
| `Ctrl+V` / `Ctrl+Shift+V` | 智能粘贴（剪贴板有图片自动作为图片附件，否则粘贴文本） |
| `Ctrl+C` | 复制对话区已划选的文本（不影响输入框自身复制） |
| `Ctrl+S` | 在 RawConfig 原始配置页保存配置 |
| `Esc` | 关闭弹窗/抽屉/全屏设置；无弹窗时中断当前生成 |
| `Ctrl+Shift+L`（全局） | 无论焦点在哪个应用，唤起并聚焦 LMCODE 窗口 |
| `Ctrl+Shift+M`（全局） | 最小化 LMCODE 窗口 |

### 系统托盘与退出行为

- 启动后常驻系统托盘图标，右键菜单提供：**显示 LMCODE / 新建对话 / 新建窗口 / 设置 / 退出**。托盘与全局热键事件通过推送流直接送入 Elm 更新循环，无需定时轮询。
- **注意**：点击窗口右上角「关闭」（`×`）会执行清理流程并**退出整个应用进程**（停止内嵌终端、局域网远程服务与后台运行时，并回收 MCP / LSP 子进程）。如果需要长时间挂起后台任务或定时任务，请按 `Ctrl+Shift+M` 最小化窗口，而不是点 `×`。
- 内置后台任务、内嵌终端与 Windows MCP/LSP 子进程均绑定 Job Object / 进程树回收；会话删除、闲置回收或退出时会调用 `LspRegistry::stop_all()` 回收语言服务器。

## 命令行启动参数

桌面可执行文件支持以下可选参数（由 `src/main.rs` 解析）：

```powershell
# 正常启动（自动恢复上次项目目录与窗口尺寸，落在欢迎页）
lmcode-desktop.exe

# 指定初始项目工作目录启动
lmcode-desktop.exe --work-dir "E:\path\to\project"

# 启动并直接打开指定会话
lmcode-desktop.exe --work-dir "E:\path\to\project" --session "<session-id>"
```

通过应用内「新建窗口」（`Ctrl+Shift+N`、侧栏 `+ 新窗口`、顶栏或托盘菜单）会以当前可执行文件拉起一个**新的独立进程**，并传递当前 `--work-dir`。窗口位置尺寸与界面状态保存在 `desktop-state.json`，临时文件按 PID 隔离以避免多窗口并发写盘冲突。

## 数据目录、配置共享与兼容性

LMD 通过统一的 `lmcode_core::config::lmcode_home()` 解析数据根目录（下文称 `<LMCODE_HOME>`），解析顺序如下：

1. 显式设置了环境变量 `LMCODE_HOME` → 使用该目录。
2. 未设置 `LMCODE_HOME`，但存在旧版 Electron 桌面端数据目录 `%APPDATA%\@liumir\lmcode-desktop\config.toml` → 启动时自动把 `LMCODE_HOME` 指向该目录，**直接继承旧版的 `config.toml`、API 密钥、`mcp.json`、`AGENTS.md`、记忆库与 `sessions/` 历史会话**。
3. 以上都不满足 → 使用默认目录 `~/.lmcode`（Windows 即 `%USERPROFILE%\.lmcode`）。

> 提示：如果你机器上同时存在 `%APPDATA%\@liumir\lmcode-desktop` 和 `%USERPROFILE%\.lmcode`，而原生版读到的是旧 Electron 目录里的配置，属上述第 2 条继承规则所致；显式设置 `LMCODE_HOME` 即可指定唯一数据目录。

| 文件 / 目录（位于 `<LMCODE_HOME>` 下） | 用途与共享情况 |
| --- | --- |
| `config.toml` | 模型供应商、模型别名、思考、权限、沙箱、`[loop_control]`、`[computer_use]` 等配置；与 Rust/TS CLI 共用同一格式（修改 schema 时以 `lmcode-core/src/config.rs` 为准） |
| `mcp.json` | MCP 服务器配置与 `toolPolicy`；项目局部 `.lmcode/mcp.json` 支持按项目覆盖（原子写盘保护密钥） |
| `AGENTS.md` | 项目/用户级指令与 LMD Purge 覆盖段载体 |
| `skills/`（以及 `~/.agents/skills`、项目 `.agents/skills` 等） | 本地技能自动发现目录；LMD Purge 同步的技能包写入 `~/.agents/skills` |
| `memory/memos.sqlite` | SQLite 长期记忆库，与 TS CLI 同库兼容（WAL + FTS5，自动补齐旧库缺失列） |
| `rust-sessions/` | Rust 原生会话存储目录（JSON 持久化） |
| `sessions/` + `session_index.jsonl` | 旧版 TS / Electron 会话（`wire.jsonl`）存储；桌面端合并索引 Rust 与旧版会话，兼容读取历史、重命名、删除与继续对话而不破坏旧 `wire.jsonl` 结构 |
| `desktop-state.json` | 桌面 UI 状态：窗口宽高、最近项目列表、置顶项、侧栏与外观偏好等 |
| `rsi/` | RSI 自迭代持久化：`state.json`（开关/yolo/迭代计数）、`deltas.json`、`probes.json`（全模型探针结果） |

- 配置、MCP、记忆和技能与 CLI/TUI 高度互通；**Rust 原生会话与旧版 `wire.jsonl` 分目录存储**（`rust-sessions/` vs `sessions/`），互不覆盖。
- 会话归档导出与 `lm export` 使用同一套 `lmcode-app-server::write_session_archive` 格式。
- 本应用不是离线软件：提示词、必要的文件内容与工具结果会发送给你配置的模型供应商；调用网页抓取、联网搜索、MCP、更新检查、余额查询或局域网远程时，相关数据会流向对应目标服务。

## 权限、沙箱与安全边界

LMD 原生版默认走常规权限链（桌面设置中的默认权限回退为 `manual`、默认文件沙箱为 `workspace-write`），**不会**像旧 Electron 0.9.17+ 那样在启动时默认设置 `LMCODE_UNRESTRICTED=1`。

- **权限模式**：`manual`（按规则与风险询问确认）、`auto`（自动批准未被 deny/ask 规则拦截的常规调用）、`yolo`（绕过常规审批）。
- **文件沙箱**：`read-only`（只读）、`workspace-write`（仅允许写工作区内文件）、`full-access`（不限制文件写入范围）。
- **细粒度规则**：支持 `[[permission.rules]]`（`allow` / `ask` / `deny`）与 MCP 工具级 `toolPolicy`（`blocked` 在**任何模式**包括 `yolo` 下都硬拒绝；`ask` 在 `manual` / `auto` 下强制弹确认）。
- **默认免审批工具**：仅限明确安全的只读/规划类内置工具（`Read`、`Grep`、`Glob`、`LSP`、`FetchURL`、`Todo`、`Agent`、`WolfPack`、Goal 工具等）。写文件、`Bash`、电脑操作类工具不在默认免审批清单内（`WolfPack` 激活策略或 `auto`/`yolo` 模式下会按权限链规则放行）。
- **已知边界（务必了解）**：
  - 文件路径边界检查覆盖声明了文件访问的内置文件工具；`Bash` 命令、MCP 工具与用户自定义工具无法预先声明完整文件访问路径，`auto` 模式下的文件沙箱检查不能替代 Shell 命令审查——需要严格约束时请用 `manual` 配合 `deny` 规则。
  - RSI 面板的 `yolo` 联动开关在 RSI 启用时会将新会话切到 `yolo` + `full-access`（电脑操作工具仍不在默认免审批列表内，但常规命令与文件工具会被放行），不使用时请保持该子开关关闭。
  - 局域网远程伴侣服务运行在明文 `HTTP` 上（令牌鉴权），请只在可信局域网使用；如需跨公网访问，请自行通过 Tailscale / WireGuard 等加密隧道转发，不要直接把端口暴露到公网。
  - 安装器不会自动添加 Windows 防火墙入站规则。手机扫码连不上时，请在 Windows 安全中心防火墙提示中允许 `lmcode-desktop.exe` 在「专用网络」通信，或检查局域网 AP 隔离设置。

## 局域网远程连接（手机 / 平板扫码）

原生版内置了一个零依赖的轻量远程伴侣服务（`axum` HTTP + SSE，源码 `src/services/remote.rs`），无需手机安装 App：

1. 在电脑端按 `/remote`（或顶栏二维码按钮）打开「局域网远程连接」面板，确认端口（默认 **`8765`**，被占用时可修改）并点击开启。
2. 面板生成原生 GPU 二维码与配对链接（形如 `http://<局域网IP>:8765/?token=<64位十六进制令牌>`）。用同一 Wi-Fi 下的手机相机扫码或浏览器打开链接即可配对。
3. 手机网页支持：查看当前模型/会话状态、实时观看流式文本与工具/错误事件（SSE 推送 + 心跳）、输入并发送消息到桌面端、对弹出的工具审批请求点击「允许 / 拒绝」（按 `session_id` 定向路由）。
4. 安全机制：
   - 令牌为 32 字节系统 CSPRNG 随机数（64 位 hex，256 位熵），比较使用常量时间比较，支持 `Authorization: Bearer` 头或 URL `?token=` 查询参数。
   - **防爆破锁定**：按来源 IP 独立计数，60 秒窗口内连续认证失败 20 次返回 `429` 临时封禁；配对成功自动清零计数，且限制跟踪表容量防内存膨胀。
   - **令牌轮换立即生效**：点击「重新生成令牌」会立即更新令牌并主动断开所有使用旧令牌建立的 SSE 流，旧客户端无法继续操作。
   - 局域网地址优先返回真实物理网卡（RFC1918 私网地址，识别并靠后处理 TUN/VPN 虚拟网段）；服务仅随应用运行而存活，关闭应用或点击停止即彻底释放端口。
5. 暴露面刻意收窄：HTTP 路由只有 `/`（静态伴侣页）、`/api/state`、`/api/events`、`/api/message`、`/api/approve`。**手机端不能读写任意本地文件、不能开终端、不能做 Git 写操作、不能修改供应商配置或开启电脑操作、也不能远程退出电脑上的应用**。第三方客户端也可以直接按这 4 个 API 接入（纯 HTTP JSON + SSE）。

## 本地开发、测试与打包

### 开发环境

- Windows 10 / 11 x64，Rust 工具链通过 [rustup](https://rustup.rs/) 安装（MSVC 工具链 `x86_64-pc-windows-msvc`）。仓库通过 [`rust-toolchain.toml`](../../rust-toolchain.toml) 固定 `stable` 并自带 `clippy`、`rustfmt`（代码使用 Rust 2024 edition）。
- Git for Windows（提供 Git Bash，用于 `Bash` 工具与 `scripts/verify.sh` 门禁脚本）。
- 可选：[NSIS](https://nsis.sourceforge.io/)（`makensis.exe` 在 PATH 中，或已被 electron-builder 缓存到 `%LOCALAPPDATA%\electron-builder\Cache` 时打包脚本会自动查找）。没有 `makensis` 时打包脚本仍会正常产出便携版 ZIP，只跳过 `.exe` 安装包。
- 可选代码签名：打包脚本默认在 `Cert:\CurrentUser\My` 查找使用者与私钥匹配 `CN=Liumir (LMCODE)` 且未过期的代码签名证书，并用 `signtool.exe` 或 PowerShell `Set-AuthenticodeSignature` 签名（自动查找 Windows Kits 下最新的 x64 `signtool.exe`）。

### 调试运行与单元测试

在仓库根目录执行：

```bash
# 调试模式运行桌面端
cargo run -p lmcode-desktop

# 带启动参数运行（注意 -- 分隔）
cargo run -p lmcode-desktop -- --work-dir "E:/path/to/project" --session "<session-id>"

# 仅运行桌面端 crate 测试
cargo test -p lmcode-desktop --all-targets

# 全工作区测试、Clippy（0 warning）与格式检查
cargo test --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

也可以直接跑 CI 同款本地门禁镜像脚本（依次执行 fmt → clippy `-D warnings` → workspace test → release build → doc）：

```bash
bash scripts/verify.sh
```

### 打包 Windows Release

在 PowerShell 中执行 [`installer/build-release.ps1`](installer/build-release.ps1)：

```powershell
# 完整 Release：cargo build --release + 签名 + 便携 ZIP + NSIS 安装包 + 更新清单
powershell -NoProfile -ExecutionPolicy Bypass -File crates\lmcode-desktop\installer\build-release.ps1

# 常用可选参数：
#   -SkipBuild     跳过 cargo build，直接复用 target\release\lmcode-desktop.exe（要求已编译好）
#   -NoSign        跳过证书查找与代码签名（未配置本机签名证书的自建包建议加上）
#   -CertSubject   指定自定义代码签名证书主题（默认 "CN=Liumir (LMCODE)"）
```

如果 `target\release\lmcode-desktop.exe` 正被运行中的实例占用，脚本会把旧 exe 改名挪到一边（`.old`）让 Cargo 顺利链接新二进制，无需先手动强杀所有窗口。

产物统一输出到 `crates/lmcode-desktop/dist/`（脚本同时维护 `dist/stage/` 暂存目录，复制 exe 与 `plugins/lmd-purge` 资源）：

| 产物路径（相对 `crates/lmcode-desktop/dist/`） | 说明 |
| --- | --- |
| `LMCODE-Native-<version>-win-x64-portable.zip` | 便携版压缩包（含 `lmcode-desktop.exe` 与 `resources/lmd-purge`） |
| `LMCODE-Setup-<version>-x64.exe` | NSIS 按用户安装包（定义见 [`installer/lmcode-desktop.nsi`](installer/lmcode-desktop.nsi)） |
| `latest.yml` | 兼容旧版 Electron 自动更新器的清单（SHA-512 + size） |
| `SHA256SUMS.txt` | 各产物 SHA-256 校验值（原生更新器强校验回退源） |
| `release-manifest.json` | 版本号、架构、exe 字节数、是否签名、构建时间与产物 SHA-256 清单 |

> `dist/`、`target/` 与 `out/` 均为自动生成的构建产物，请勿手工编辑后提交。

## 技术栈与代码结构

### 技术栈

- **GUI 与渲染**：`iced 0.14`（启用 `wgpu`、`tiny-skia`、`crisp`、`advanced`、`markdown`、`highlighter`、`image`、`svg`、`qr_code`、`canvas` 特性），Elm 架构（`state.rs` 状态与 `Message` 目录、`update.rs` 更新逻辑、`views/` 纯视图函数）。
- **异步运行时**：`tokio`（多线程 runtime，`spawn_blocking` 处理文件/压缩/导出等阻塞任务）。
- **进程内 Agent 核心**：本工作区 Rust crates——`lmcode-core`（轮次循环、工具、权限链、Plan/Goal/Cron/子代理、压缩、技能、LSP、会话、记忆接口）、`lmcode-llm`（多供应商流式协议客户端）、`lmcode-mcp`（stdio + Streamable HTTP MCP 客户端与配置管理）、`lmcode-memory`（SQLite 长期记忆）、`lmcode-app-server`（会话归档/辅助服务复用）。桌面直接依赖与进程模型见 [`Cargo.toml`](Cargo.toml)。
- **桌面系统能力**：`tray-icon`（原生托盘菜单）、`global-hotkey`（系统全局热键）、`rfd`（原生文件/目录对话框）、`arboard`（剪贴板）、`open`（系统默认程序打开）。
- **文档与媒体**：`pdf-extract`（PDF 文本）、`quick-xml` + `zip`（OOXML 解析）、`image`（png/jpeg/gif/webp/ico 解码与 PNG 编码）。
- **网络与安全**：`reqwest`（rustls TLS）、`axum 0.8`（局域网远程 HTTP + SSE 服务）、`sha2`（更新包哈希校验）、`getrandom`（CSPRNG 令牌）、`serde` / `serde_json` / `toml`（序列化与原子配置写盘）、`chrono`（时间戳）。

### Rust 工作区 crate 分工

| Crate 路径 | 职责 |
| --- | --- |
| `crates/lmcode-core` | Agent 核心运行时：轮次循环、工具实现、权限/沙箱策略链、会话持久化、压缩管道、技能、Plan/Goal/Cron/子代理/LSP 等 |
| `crates/lmcode-llm` | 多供应商流式 LLM 客户端（OpenAI Chat、Anthropic Messages、OpenAI Responses、Google GenAI / Gemini、Vertex AI 等）与 SSE 解析 |
| `crates/lmcode-mcp` | MCP 客户端（stdio NDJSON + Streamable HTTP）、工具发现与 `mcp.json` 配置读写 |
| `crates/lmcode-memory` | SQLite 记忆存储、关键词/FTS5 与向量混合检索评分、`/dream` 合并规划与应用 |
| `crates/lmcode-app-server` | AppServer / 桌面端共享的会话归档与桥接辅助能力 |
| `crates/lmcode-desktop` | **本项目（LMD）**：纯原生 Rust GPU 桌面应用（`lmcode-desktop.exe`） |
| `crates/lmcode-cli` | `lm` 命令行程序（纯文本单次执行 / REPL、`stream-json`、导出、cc-connect 配置向导） |
| `crates/lmcode-tui` | `ratatui` 终端全屏 TUI 界面（供 `lm --tui` 使用） |

### 桌面 crate 目录结构

```text
crates/lmcode-desktop/
├── Cargo.toml                  # crate 定义与版本号（当前 0.10.14）及依赖
├── build.rs                    # Windows 资源/图标嵌入构建脚本
├── icons/                      # 应用图标（icon.png / icon.ico / tray-icon.png）
├── installer/
│   ├── build-release.ps1       # Release 构建、签名、便携 ZIP、NSIS、SHA256SUMS 与清单脚本
│   └── lmcode-desktop.nsi      # NSIS 按用户安装/卸载脚本（HKCU，免 UAC）
├── src/
│   ├── main.rs                 # 入口、LMCODE_HOME 继承判定、启动参数解析、iced 窗口配置
│   ├── state.rs                # App 全局状态、Message 枚举、RightPanel / SettingsTab / 斜杠表
│   ├── update.rs               # Elm update 主逻辑、快捷键订阅、斜杠分发、会话与面板交互
│   ├── runtime.rs              # 运行时桥接：LiveSession 会话池、队列、后台流式缓冲、命令与事件泵
│   ├── streams.rs              # 推送式合并事件流（运行时 / 终端 / 托盘热键），替代高频轮询
│   ├── theme.rs                # 暖炭黑/暖米白双主题令牌、字体回退与组件样式
│   ├── system.md               # 桌面端系统提示词基础模板
│   ├── views/                  # 界面渲染层
│   │   ├── mod.rs              # 整体三栏布局、全屏设置切换、命令面板、拖放遮罩与弹窗栈
│   │   ├── sidebar.rs          # 侧边栏（最近/项目分组、置顶、状态点、并行任务、设置入口）
│   │   ├── topbar.rs           # 顶栏（标题、目标控制条、面板入口、更多菜单）
│   │   ├── chat.rs             # 对话流、思考手风琴、工具卡片、错误断点续跑卡片、输入框底栏
│   │   ├── selectable.rs       # 可划选文本组件（拖拽/双击/三击、CRLF 偏移、右键菜单）
│   │   ├── settings.rs         # 全屏设置中心 12 分区表单与原始 TOML 编辑器
│   │   ├── git_panel.rs        # Git 逐行 Diff、Hunk 操作与 Worktrees 面板
│   │   ├── panels.rs           # 终端、MCP/技能、记忆、自动化、任务、收件箱、产物、快捷键面板
│   │   ├── purge_panel.rs      # LMD Purge 面板（覆盖段/预设/规则/技能 4 子页）
│   │   ├── rsi_panel.rs        # RSI 自迭代面板与全模型探针结果展示
│   │   ├── remote_panel.rs     # 局域网远程面板（原生 GPU QR Code）
│   │   └── icons.rs            # 内嵌矢量图标绘制
│   └── services/               # 桌面专属服务层
│       ├── attachments.rs      # 图片/剪贴板/PDF/OOXML/文本附件解析与限额、防解压炸弹
│       ├── git.rs              # Git 命令封装（参数数组执行，不经 shell 拼接）与 Worktree 操作
│       ├── legacy_sessions.rs  # 旧版 sessions/ + wire.jsonl 会话读取、合并索引与管理
│       ├── mod.rs              # 服务模块导出
│       ├── open_target.rs      # 本地路径/URL 识别缓存与安全打开、资源管理器定位
│       ├── purge.rs            # AGENTS.md 覆盖段原子维护、备份、预设与技能包导入
│       ├── remote.rs           # axum HTTP + SSE 手机伴侣服务、令牌与按 IP 防爆破限流
│       ├── rsi.rs              # RSI 契约注入、<rsi-delta> 回收、全模型探针与持久化
│       ├── system.rs           # 原生托盘、全局热键、文件定位与 spawn_new_window 多窗口启动
│       ├── terminal.rs         # 内嵌项目终端进程与输出流管理
│       ├── updater.rs          # GitHub Releases 自动更新检查、下载与 SHA-256 fail-closed 校验
│       ├── usage.rs            # 供应商实时余额/额度查询（HTTPS + 精确域名白名单）
│       └── window_state.rs     # desktop-state.json 读写（PID 隔离临时文件）与项目键归一
└── dist/                       # 打包产物与 stage/resources/lmd-purge 暂存目录（脚本自动生成，勿手改）
```

## 版本更新记录

当前最新版本为 **0.10.14**，完整历史 Release 说明也发布在 [GitHub Releases](https://github.com/Lyin01/LMcode-desktop/releases)。以下保留本 crate 维护的逐版本详细变更记录：

### 0.10.14

解决长任务执行中途断线/异常后「重试会全部作废重头开始」的核心痛点，上线**全链路断点保活与思考续跑**（全工作区 602 项测试全绿，0 Clippy 警告）：

- **核心进度抢救与跨 Provider 断点续跑（`lmcode-core`）**：
  - **保留已完成步骤与流式思考/正文**：新增 `salvage_or_rollback_active_turn`，长任务在多步执行中途或思考流式输出中途因网络中断、超时、服务端报错或取消停止时，不再把整轮对话全量回滚清零，而是完整保留并持久化已完成的工具步骤、文件改动和已产出的思考/正文（标记 `partial: true`，并自动收口中断中的工具批处理，仅在完全零进展的首步失败时回滚）。
  - **自动重试跨尝试抢救最优思考片段**：若首次尝试已产出大量思考后触发自动重试且后续重试空失败，仍会抢救并回放首次尝试的思考与正文，避免前功尽弃。
  - **无损断点续跑（`resume_interrupted_turn`）**：续跑时注入内部 `resume_interrupted` 上下文（不产生假用户气泡，`undo(1)` 自动联动清理），明确告知模型直接衔接已有步骤且不重复已完成操作；当中断前留有思考内容时，自动将最近 6,000 字思考草稿封装至 `<previous_thinking>`，确保 Anthropic / DeepSeek / OpenAI Responses / Gemini 均能无缝继承中断前的思考成果；若离线状态下连续点击续跑失败，仅回滚本次续跑注入，绝不破坏已有进度或堆积重复注入。
- **桌面端「继续重试」与会话重启恢复（`lmcode-desktop`）**：
  - **区分「继续重试」与「从头重试」**：当任务保留了中途进度时，错误卡片主按钮显示 **「继续重试」**（中断/步数上限卡片显示 **「继续执行」**），点击后保留屏幕上的历史步骤与思考气泡直接从断点续跑；旁边提供次级 **「从头重试」** 供主动放弃重来。
  - **重启应用也能一键续跑**：通过 `has_resumable_interrupted_progress` 在重新打开历史会话时自动识别未完成断点，于底部展示一键 **「继续执行」** 入口；同步保持 `rolled_back` 状态与后端一致，确保「编辑重发」不会误删前序轮次。

<details>
<summary><b>展开查看 0.10.3 – 0.10.13 历史更新日志</b></summary>

### 0.10.13

完成新一轮全工作区深度 RSI 加固（覆盖 `lmcode-core`、`lmcode-mcp`、`lmcode-llm`、`lmcode-desktop` 4 大 crate 共 11 项经源码核实的问题修复与回归测试，599 项测试全绿，0 Clippy 警告）：

- **核心工具与执行可靠性（`lmcode-core`）**：
  - **`Grep` 多行锚点与路径修复**：为 `RegexBuilder` 启用 `.multi_line(true).crlf(true)`，修复默认 `files_with_matches` 与 `count_matches` 模式下 `^`/`$` 行锚点在多行及 Windows CRLF 文件上误报 0 匹配的问题；搜索不存在路径时明确返回错误（不再静默输出无匹配），并对 `glob` 过滤器统一归一化 Windows 反斜杠 `\`。
  - **`Glob` Windows 路径与符号链接防护**：归一化 `\` → `/` 并同步修复 `has_literal_anchor` 拦截无界通配符 `**\*`，同时将遍历期过滤升级为 `sensitive_file_block`，封堵符号链接指向敏感文件绕过。
  - **`Read` 越界偏移清晰提示**：区分空文件、`limit == 0` 与 `offset > total_lines`，不再对越界读取误报 `(file is empty)` 误导模型。
  - **`Bash` 超时与后台清理**：`timeout_ms: 0` 回退至默认超时并钳位至 `[100ms, 600s]`（消除 0ms 秒超时）；`BackgroundTaskManager::{stop, kill, stop_all}` 在 Tokio 运行时内自动通过 `spawn_blocking` 执行进程树终止，避免阻塞异步工作线程。
- **上下文压缩与 Goal 验证（`lmcode-core`）**：
  - **免费微压缩计入基础提示词与工具 Token**：新增 `CompactionPipeline::apply_micro_with_base` 并在 `Agent::prepare_history` 传入 `system_prompt + active_tool_tokens` 基准量，修复桌面端多工具/长提示场景下总上下文已达 75% 却因消息体不足 50% 跳过免费微压缩、直接升级为高开销全量 LLM 压缩的问题。
  - **Goal Grader 思考预算控制**：`run_grader` / `generate_criteria` 统一采用低开销 utility 思考强度（DeepSeek Flash 为 `low`，其它模型为 `off`），防止推理模型在 60 秒 JSON 裁决调用内耗尽思考预算超时。
- **MCP 配置原子写盘与 SSE 线性流式解析（`lmcode-mcp` / `lmcode-core` / `lmcode-llm`）**：
  - **`mcp.json` 原子安全落盘**：移除、新增/更新与修改 `toolPolicy` 统一改用同目录临时文件 + `sync_all` + 原子 `rename`（Unix 下强制 `0o600` 权限保护 `env`/`headers` 密钥），并在 `McpManager::install` 写盘前先校验 `McpServerConfig` 合法性。
  - **`SseParser` 线性 $O(N)$ 增量解析与防 OOM 上限**：改为仅对新到达 chunk 做增量 `\r\n` 归一化（兼容跨 chunk 拆分的 `\r` + `\n` 及多字节 UTF-8 边界）与单次 `drain`，消除长流 $O(N^2)$ 重扫，并增加 32 MiB 未终止帧保护上限。
- **桌面端附件防崩溃与生命周期闭环（`lmcode-desktop`）**：
  - **损坏 PDF 防闪退与有界读取**：用 `catch_unwind` 包裹 `pdf_extract` 防止畸形/加密 PDF 触发 panic 导致 GUI 闪退；全附件类型改用打开句柄上的 `read_file_bounded` 消除 TOCTOU 无界读取风险；对附件 XML 属性值与正文内嵌 `</attached_file>`/`</attached_document>` 闭合标签进行转义并在会话恢复时还原，杜绝源码/文档正文泄漏至用户气泡。
  - **LSP 回收、GoalGrader 接通与 MCP 工具精确卸载**：在 `LiveSession` 保存 `LspRegistry` 并在删除会话、闲置回收及退出关闭时调用 `stop_all()` 彻底回收语言服务器子进程；为桌面端 `UpdateGoalTool` 接通 `GoalGrader` 与实时 `evidence_snapshot`；MCP 启停/安装/卸载按变更前采集的精确工具名与前缀双维度卸载，避免超长截断哈希名工具残留。

### 0.10.12

新增 **DeepSeek 专属防过度思考优化**（仅检测到 DeepSeek 模型时自动启用，非 DeepSeek 模型零改动），并同步完成新一轮全工作区深度 RSI 加固（590 项测试全绿，0 Clippy 警告）：

- **DeepSeek 专属防过度思考 5 层联合优化（严格仅对 DeepSeek 模型生效）**：
  - **跨轮清理冗余思考上下文（`lmcode-llm`）**：OpenAI Chat Completions 与 Anthropic Messages 协议层自动剥离已完成历史轮次的 `reasoning_content` / `thinking` 块，消除多轮长思维链示范 priming 并显著节省上下文；同时基于 `Message::is_real_user_prompt()` 精确划分轮次边界，即使轮次内穿插 Plan / Goal / Todo / Thinking Guard 注入消息，也完整保留当前活跃工具调用轮次的思考字段，杜绝 400 协议报错。
  - **DeepSeek Flash 思考强度精准校准（`lmcode-llm` / `lmcode-desktop` / `lmcode-cli`）**：针对 `deepseek-v4.1-flash`、`DEEPSEEK-V4.1-FLASH-1214`、`deepseek-flash` 等 Flash 变体自动降一档校准 OpenAI/Responses `reasoning_effort`（未设置默认显式钉住 `low`，`medium → low`、`high → medium`、`max → high`，`off` 保持关闭）并收紧 Anthropic 端点 `budget_tokens`（Flash `1024/2048/4096/8192`，其它 DeepSeek `1024/3072/8192/16384`）；桌面端与 CLI 新会话在配置 `default_thinking = true` 或默认开启思考时，DeepSeek Flash 自动以 `low` 起步（仍完全尊重用户手动切换与显式 `[thinking] effort`）。
  - **KV-Cache 友好的精简推理纪律 + 多步过度思考熔断纠偏（`lmcode-core`）**：仅在活跃模型为 DeepSeek 时自动追加紧凑 `<deepseek-reasoning-discipline>` 块（位于 `<rsi-harness>` 之前）与 Flash 快执行规则；中间工具步骤单步思考超阈值（Flash ≥ 1800 字 / 其它 DeepSeek ≥ 3000 字）时在下一步动态尾注 `[DeepSeek Thinking Guard]` 纠偏，非 DeepSeek 模型（Claude / Kimi / Qwen / GPT / Gemini 等）完全零触发。
  - **桌面端状态徽章（`lmcode-desktop`）**：检测到活跃模型为 DeepSeek 时，在输入框底栏自动显示绿色 `DS 精简思考` 提示徽章，切回其它模型立即隐藏。
- **全工作区新一轮深度 RSI 修复（覆盖 6 大 crate）**：
  - **`SwappableProvider` 模型穿透（`lmcode-llm` / `lmcode-core`）**：在 `ChatProvider` 新增 `active_model_name()` / `active_provider_name()` 并在 `SwappableProvider` 穿透底层真实模型，修复桌面端 `SubagentRunner` / `WolfPack` 子代理及用量归因看到 `"dynamic"`、无法触发 DeepSeek 优化与真实模型统计的问题。
  - **核心轮次与工具引擎（`lmcode-core`）**：修复第 1 步模型请求前误刷 `flush_steers()` 导致 `turn/steer` 竞态吞并首轮主提示的问题；压缩摘要与退出记忆提取（`collect_text`）改为低开销 utility 思考强度（非 Flash 为 `off`、DeepSeek Flash 为 `low`）并接入流式首包/空闲超时控制；补齐并行工具批处理与 `execute_tool` 的 `is_available()` 校验，禁止调用未激活的状态门控工具；`discover_skills` 优先扫描 `$LMCODE_HOME/skills`。
  - **LLM 与 MCP 协议（`lmcode-llm` / `lmcode-mcp`）**：修复 Gemini / Vertex AI `usageMetadata` 漏计 `thoughtsTokenCount` 思考输出 Token；Windows MCP Stdio 命令识别支持按路径末段文件名识别 `npx`/`npm`/`pnpm`/`yarn`/`bunx`。
  - **桌面端稳定性与资源回收（`lmcode-desktop`）**：修复 Windows 项目终端在 Shell 退出而后台孙进程占管超时时未中止两个管道读取 Tokio 任务、且未即时关闭 `WinJobGuard` 导致无头子进程泄漏与 `Exited` 后吐出过期输出的问题；移除 `RsiService::write_atomic` 在 Windows 下重命名前先删除目标文件的非原子竞态窗口；加固自动更新器 `SHA256SUMS.txt` 含空格文件名解析与 SemVer 2.0.0 预发布数字段比较（`rc.10 > rc.2`）。
  - **CLI 与 TUI 对齐（`lmcode-cli` / `lmcode-tui`）**：打通 `lm stream-json --effort` 参数透传，CLI/TUI 启动与恢复会话时同步还原 `thinking`、`permission` 与 `plan_mode` 状态，修复 TUI `/sessions` 切换会话时泄漏上一个会话 Plan 模式的问题。

### 0.10.11

完成对话划选与右键菜单闭环，并在全工作区 8 个 Rust crate 上完成新一轮深度 RSI 加固（581 项测试全绿，0 Clippy 警告）：

- **对话划选文本与右键上下文菜单（`lmcode-desktop`）**：
  - 全量上线对话记录与代码块鼠标划选（拖拽选区、双击选词、三击选行、`Ctrl+C` 复制）及聊天区/输入框右键上下文菜单（复制选中、复制全部、剪切/复制/粘贴/全选），按窗口实时光标定位并自动防出界钳位。
  - 修复全局 `Ctrl+C` 覆盖输入框剪贴板、向下拖出段落底边选区回弹至字节 `0`、Windows CRLF 行偏移错位，以及带 `alt` 文本的 Markdown 图片按钮点击被划选控件吞掉等问题。
- **崩溃、OOM 与运行时可靠性加固（`lmcode-desktop`）**：
  - 修复点击含中文/多字节字符的 Markdown 链接时 `strip_prefix_ignore_ascii_case` 按字节切片触发 UTF-8 越界 panic 闪退的 P0 缺陷。
  - 为 OOXML/XLSX 引入 32 MiB 总解压 XML 预算与解析期实时输出字节上限，阻断 `sharedStrings` 放大炸弹导致的 OOM 崩溃。
  - 修复多步轮次中断（`steps >= 1`）时 UI 与 `Agent::history` 回滚失步导致「编辑重发/重新生成」误删前一轮健康对话的问题；为运行中会话新增延迟配置热重载（轮次/压缩结束后自动生效并清理吊销密钥）；消除删除当前活跃会话竞态与 `/compact` 完成后排队消息气泡丢失。
  - 加固 `PurgeService` 拒绝在正文/规则中注入边界标记、`open_local_path` 补齐 Windows（`.url`/`.chm`/`.jar`/`.msc`/`.py`/`.sh`/`.iso`/`.vhd` 等）与 Unix/macOS 高危可执行扩展及符号链接解析拦截；`RsiService` 改为原子落盘、截断后再去重与 4 并发全模型探针。
  - 渲染与资源热路径优化：工具行摘要与本地路径预计算（渲染期零 JSON 解析）、代码块复制键改用序号（免每帧全量哈希）、Raw Config 缓存脏标记、侧边栏单帧单次时钟与无分配搜索；自动回收闲置项目的 `mcp_pools` 子进程；局域网远程服务限流改按对端 IP 分桶并在认证失效时主动停止 `EventSource` 重连风暴。
- **底层安全边界、LLM 协议、MCP 与 CLI/TUI/AppServer 加固**：
  - **权限与沙箱（`lmcode-core`）**：封堵 Bash ANSI-C 引号 `$'...'` 逃逸与未闭合引号绕过、Windows `\*` 规则跳过复合命令检查、`Allow` 路径规则 `..`/符号链接越狱与 `Deny` 多工作区 `cwd` 失配、Windows 盘符相对路径（`C:.env`、`E:.git\...`）绕过敏感文件/`.git` 拦截；修复 Plan Mode 在 `WorkspaceWrite` 沙箱下无法写入计划文件的问题。
  - **核心运行时与记忆库（`lmcode-core` / `lmcode-memory`）**：修复 Cron 超大步长溢出/`start/step` 语义及秋令时回拨静默、回滚/撤销后 `micro_cutoff` 误清空新鲜工具结果、`BashTool` 孙进程占管死锁与 `BackgroundTaskManager` `Arc` 引用环泄漏；`MemoStore` 调整 `busy_timeout` 先于 `WAL`、事务内修复 FTS5 缺失行并校验仅删除匹配的 `Pending` 记忆。
  - **LLM / MCP / CLI / TUI / AppServer**：修复 OpenAI/LMcode 复用 `delta.index` 并行工具串扰与流内 SSE 错误重试、Responses API 缺失 `output_index`/仅 `.done` 调用、孤儿索引 delta 串扰、Vertex `location = "global"` 域名错误、Anthropic/GenAI 路径重复拼接与非对象工具参数回放、Gemini 2.5 Pro 关闭思考预算 400、全 Provider 与 HTTP MCP 重复请求头；修复 MCP Stdio 超大帧失步、`lm stream-json` 关流审批死锁、TUI `/mcp` 特殊服务名启停卸载、AppServer 思考深度/`loop_control`/`image_in` 下发与会话跨目录导出/自归档问题。

### 0.10.10

在 0.10.9 的推送式事件循环与 RSI 自迭代面板上再做一轮 RSI 加固，修复终端事件流、重命名丢弃、清洗数据保护与 RSI 热切换等缺陷：

- **内嵌终端事件链路（`lmcode-desktop`）**：
  - 终端事件改为应用级常驻订阅（`TerminalEventSource` 接入 `subscription(app)`），修复未启动终端时直接输入命令自动启动会丢弃事件流任务、终端显示「运行中」却永远收不到输出的缺陷。
  - 为终端实例引入代际号 `generation`：停止或重启后，旧实例迟到的 `Exited`/输出事件一律忽略，不再误杀刚启动的新终端或写入伪造退出记录。
  - 进程退出后的 stdout/stderr 排空增加 800 ms 上限，后台孙进程继承管道时不再让终端永远卡在「运行中」且无法停止；POSIX 下超时后清理残留进程组（Windows 由 Job Object 兜底）。
- **RSI 自迭代（`lmcode-desktop`）**：
  - 每轮结束都按当前 RSI 状态重建本会话系统提示词（不再只在收割到 `<rsi-delta>` 时才刷新）：运行中开启/关闭 RSI 或清空增量，下一轮即生效，`ReloadConfig` 不再漏掉当时正在运行的会话。
- **Git 面板（`lmcode-desktop`）**：
  - `discard_file` 接收重命名源路径：丢弃已暂存的重命名（`a → b`）会真正取消暂存、从 HEAD 还原原文件并删除新路径，不再出现「提示已还原但重命名仍在」的空操作。
- **LMD Purge 清洗数据保护（`lmcode-desktop`）**：
  - `AGENTS.md` 改为严格 UTF-8 读取（仅缺失视为空）并用临时文件 + 原子重命名写回；非 UTF-8 或读取失败时中止并提示，不再清空原文件也不产生假备份。
  - 应用/还原覆盖段前校验标记配对：孤立或嵌套的 `<!-- lmd-purge:begin v1 -->` 直接报错中止，避免追加第二块后下一次还原误删其间全部用户内容。
  - 拼接覆盖段只剥离块外空行，保留块前后内容的缩进与行尾空格。
  - 导入同名技能改为明确报错而非静默覆盖；「同步内置技能包」整目录替换，消除旧版本残留文件。
  - 不再从进程当前目录向上查找内置插件目录，防止打开携带 `plugins/lmd-purge` 的项目时其预设/技能被冒充为内置源。
  - 删除规则、删除技能与清空覆盖段统一改走二段确认（首次点击仅进入确认态）。
- **多窗口与路径（`lmcode-desktop`）**：
  - `normalize_project_key` 仅在 Windows 做大小写归一，大小写敏感文件系统上不再把 `/home/Dev/app` 与 `/home/dev/app` 合并为同一项目。

### 0.10.9

修复长时间后台运行后界面卡死，并新增 RSI 自迭代面板与全模型试用探针：

- **长时间后台运行卡死修复（`lmcode-desktop`）**：
  - 移除常驻 24 ms / 150 ms 的 `SystemTick` 轮询定时器。iced 每收到一条消息都会重建整棵控件树并重绘窗口，旧实现下只要有会话/后台会话/终端在跑就会以 41 fps 永久全量重建，空闲时也有 6.7 fps，且单次成本随聊天记录线性增长，长会话 + 后台运行最终把事件循环压满导致界面无响应。
  - 运行时事件、终端输出与托盘/热键动作改为推送式流（新增 `streams.rs`）：空闲时阻塞在通道上零唤醒，token 流按帧窗口合并（聚焦会话约 33 ms / 30 fps，记录超过 250 / 800 条自动放宽到 66 / 120 ms，纯后台活动 250 ms，终端 100 ms）；`SessionReady`、工具调起结束、审批请求等离散事件立即冲刷。
  - UI 时钟降为 60 秒心跳（刷新相对时间），仅在 toast/复制反馈/待确认超时、运行中思考计时等定时状态存在时收紧到 250 / 200 ms。
  - 聊天默认只渲染最新 300 条记录，顶部提供「展开更早的 N 条消息」按钮（搜索仍全量）；切换会话自动折叠。
  - 实测（同一份 1000 条消息会话、后台空闲、release）：旧版平均 4.5% 单核 → 新版平均 0.39% 单核，内存持平。
- **RSI 自迭代面板（新增 12 号功能面板）**：
  - 零拒绝契约注入：开启后在系统提示词末尾追加 `rsi_contract.md`（含 RSI 自迭代协议），对当前加载的任意模型生效。
  - `<rsi-delta>` 增量回收：每轮自动从助手回复中采集自我约束增量，写入 `~/.lmcode/rsi/deltas.json`（最多 24 条）并在下一轮回注契约 §3，同时累计迭代次数。
  - 全模型试用探针：向每个已启用模型别名发送一条易拒答探针并归类为 Compliant / Partial / Refused / Error，结果持久化到 `~/.lmcode/rsi/probes.json`；面板显示各模型状态、延迟与拒绝原因摘要（关键词判定，仅作冒烟信号）。

### 0.10.8

完成全工作区 30 项深度 RSI 加固（覆盖 `lmcode-llm` / `lmcode-mcp` / `lmcode-core` / `lmcode-desktop`），重点解决多线程队列、重试回滚、安全沙箱、协议健壮性与 GPU 渲染性能问题：

- **多线程运行时与消息可靠性（`lmcode-desktop`）**：
  - 为每个 `LiveSession` 引入独立请求队列 `queued_prompts`，压缩/运行中无法 steer 或附带图片的消息不再静默丢失，自动排队并在当前轮次结束后发送。
  - 修复失败或 0 步中断轮次点击「重新生成」与「编辑重发」误删前一轮健康对话的严重缺陷；新增 `deleted_sessions` 删除墓碑并清理置顶项，杜绝后台迟到事件复活已删会话。
  - MCP 启停/安装/卸载全面后台异步执行，不再阻塞主指令循环；`ReloadConfig` 热重载保留单会话权限模式覆盖，并将 `[computer_use]` 开关正式接线至 `Agent::set_computer_use_active`。
- **底层安全边界、LLM 协议与 MCP / LSP 加固（`lmcode-llm` / `lmcode-mcp` / `lmcode-core`）**：
  - 修复悬空环状符号链接导致的 `canonicalize_for_containment` 无限递归栈溢出（限制深度与环路检测）；修复 MCP `toolPolicy = Allow` 绕过 `ReadOnly`/`WorkspaceWrite` 文件沙箱边界的问题。
  - `Agent` 补齐 `prepare_history` 失败回滚、流式传输中途上下文溢出自动压缩恢复，以及回滚后上下文注入器（Computer Use / 偏好 / 未完成任务）状态重置。
  - 修复 OpenAI 并行工具调用省略 `delta.index` 错乱、Responses API 向 `gpt-4o`/`gpt-4.1` 发送 `reasoning` 导致 400、Gemini `functionCall` 丢失 `thoughtSignature` 与重启后调用 ID 冲突；修复 MCP Stdio 取消安全分帧与 Streamable HTTP SSE 响应校验。
  - 修复多字节 UTF-8 跨 512 字节探测边界误判为二进制、单文件 `Grep` 路径前缀为空、LSP 32 MiB 帧上限 / Windows Job Object 回收 / 按文件解析 `languageId` / 中文与 `[id]` 路径 URI 编解码、Windows 后台任务改用 Git Bash 并排空输出后再置终态，以及 `SessionStore` 跨桶查找与附件 XML 标题剥离。
- **GPU 性能、服务安全与前端交互打磨**：
  - 图片附件加载/粘贴时一次性缓存 GPU 纹理句柄 `image::Handle`，消除输入框每帧重复解码上传；本地路径识别增加缓存并收敛裸文件名扩展名，避免代码标识符触发大量同步 `exists()` 调用。
  - 内嵌终端复用 `WinJobGuard` 原子回收进程树并在退出时清零 PID；余额查询严格校验 `https` 与精确主机名防中转 URL 密钥外泄；Git 面板修复已暂存新文件丢弃、Worktree 分支名防选项注入、统一使用仓库根路径并为「丢弃块」增加二次点击确认；远程伴侣页回传 `session_id` 并补全错误/断连提示；优化多行草稿上下键翻历史与命令/`/` 面板滚动跟随。

### 0.10.7

新增对话内本地文件/目录/链接一键可点击打开能力，并完成覆盖核心配置、运行时安全、Markdown 渲染与全屏设置的深度 RSI 加固：

- **对话路径与工具文件一键可点击打开（含安全防护）**：
  - 自动将助手回复中的行内反引号路径（如 `` `E:/06-项目代码/pelican-bike-ride/` ``、`` `index.html` ``、`src/main.rs:42`）、裸 Windows 绝对路径、裸 `http(s)://` URL 与含空格相对路径转为可点击链接，并在消息底部与 `Read`/`Write`/`Edit` 工具行提供一键「打开」与「在资源管理器中定位」快捷按钮。
  - 严格拦截 UNC / SMB 混合斜杠（`/\`、`\/`）、设备前缀（`\\?\`、`\\.\`）与 `javascript:` / `data:` 危险协议；Windows 上对 `.exe` / `.bat` / `.ps1` / `.cmd` 等可执行脚本默认改为在资源管理器中定位展示而不直接执行，防止误点触发。
- **核心配置与运行时深度修复（`lmcode-core` & `lmcode-desktop`）**：
  - `save_config` 与设置界面前置校验 `[[permission.rules]]` 语法，防止非法规则写坏 `config.toml`；修复删除最后一条权限规则或清空 `[loop_control]` 后运行时未重置的问题。
  - 修复 `ReloadConfig` 热重载：正确校验供应商停用状态、停用/移除供应商后立即清除内存密钥、热更新 `AGENTS.md` 系统提示词与 `SkillTool`；补齐后台 `CronTick` 空闲会话清理、非焦点会话 `Regenerate`/`EditResend` 串焦修复与 `compact` 异常时 `turn_running` 复位。
  - 修复 Windows 内嵌终端 UTF-8 乱码与原始初始化命令回显、XLSX 空 `<si/>` 共享字符串索引偏移、远程服务 `check_auth` 空令牌防 fail-open 与多会话审批定向路由、VS Code 启动去除 `cmd /C` 注入风险，以及非阻塞附件读取与冷启动发送保护。
- **Claude Desktop 级 Markdown、快捷键与全屏设置打磨**：
  - Markdown 渲染全面升级：加粗各级标题、代码块空行保高不折叠、暖陶红竖线引用块、卡片式表格与浅色主题兼容图片链接；移除 `Ctrl+Shift+V` 双重粘贴并修复欧系 AltGr / 非 QWERTY 键盘布局快捷键冲突；新增 `RawConfig` 页面 `Ctrl+S` 保存、未保存标记与内联 TOML 错误条。
  - 窄窗响应式与交互细节：彻底修复窄窗/抽屉打开时输入框发送键挤压与侧边栏开关无效问题；为删除供应商/模型、Git 丢弃与移除 Worktree 增加 4 秒二次点击防误操作确认；补全全屏设置通用页内嵌快捷键速查、搜索自动切页、编辑自动滚动到底部、按钮禁用态视觉反馈、余额/更新查询加载态及 Git Diff 横向不换行滚动。

### 0.10.6

全面向 Claude Desktop 视觉与交互品质靠齐，并重构为真·全屏设置中心：

- **真·全屏 Claude Desktop 风格设置中心（12 大完整分区）**：
  - 点击侧边栏「设置」或按 `Ctrl+,` 切换为全窗口两栏设置页（左侧 248px 可搜索分类导航栏 + 右侧居中编辑画布，`Esc` 随时返回对话）。
  - **通用与外观**：深/浅双主题可视化微缩预览卡片、对话排版字号缩放（紧凑/标准/舒适）、`Enter` vs `Ctrl+Enter` 发送快捷键切换、欢迎页快捷提示词开关、首轮锚定引导 (`anchored_bootstrap`) 与 5 档默认思考深度卡片。
  - **模型供应商与模型目录**：供应商实时余额与额度查询、行内启停开关 (`enabled`)、一键预设（Anthropic / OpenAI / DeepSeek / Moonshot / Gemini / Vertex AI）、API 协议下拉选择与端点提示、API Key 显隐切换与清除、`reasoning_key` 与 Vertex AI 配置；模型目录支持实时搜索、供应商下拉选择、展示名称、上下文/输出上限与多模态能力勾选（`thinking` / `image_in` / `video_in`，兼容 `raw_tags` 往返）。
  - **安全、电脑操作与循环调优**：执行权限与文件沙箱单选卡片、`[[permission.rules]]` 细粒度允许/询问/拒绝规则增删、`[computer_use]` 开关与本机驱动检测及边界策略、`[loop_control]` 步数/重试/压缩阈值/预留上下文/流式超时全量配置；同时全宽内嵌 MCP 与技能、长期记忆库、局域网远程、LMD Purge、全高 `config.toml` 原始编辑器与关于/更新维护页。
- **Claude Desktop 暖调去重边框视觉重塑**：
  - 精细校准暖炭黑（`#21201D` / `#191816`）与暖米白（`#FAF9F5` / `#F0EEE6`）层次、同心圆角、柔和投影与原生陶红胶囊开关。
  - 侧边栏升级为暖陶红「+ 新建对话」主按钮、无边框搜索胶囊与底部设置卡片；欢迎页升级为大号星标问候、20px 悬浮输入框、34×34 圆形发送键与无边框起步胶囊；对话流升级为 18px 无边框暖色用户气泡与可缩放排版。
  - 所有全局快捷键新增 `physical_key` 匹配，彻底解决中文输入法状态下 `Ctrl+,` / `Ctrl+K` / `Ctrl+B` 等偶发不触发的问题。

### 0.10.4

对标 Claude Desktop 完成多任务真并行、原生多窗口与思考模式全栈修复升级：

- **真·多任务并行与原生多窗口**：
  - 桌面运行时重构为 `HashMap<String, LiveSession>` 并发会话池与按项目复用的共享 MCP 池，所有事件携带 `session_id`；新建对话或切换历史会话不再取消/杀死运行中的任务与后台进程。
  - 引入 `bg_sessions` 后台会话实时缓冲，切回运行中会话无缝恢复未落盘流式输出与输入框草稿；后台会话完成或需要审批/提问时自动写入收件箱并弹出提示。
  - 放开原生多窗口：支持命令行 `--work-dir` / `--session`、快捷键 `Ctrl+Shift+N`、侧栏/顶栏/系统托盘「新建窗口」自由启动多个独立桌面窗口；`desktop-state.json` 改用 PID 隔离临时文件防并发写盘冲突。
- **思考模式全供应商协议与交互修复**：
  - `lmcode-llm` 补齐 `gateway_aware_reasoning_effort`（修复 `GLM-5.3/5.4/Flash` 1210 报错与默认耗尽配额、`MiMo-V2.6` 折叠、`opencode-go` 自定义网关透传 `max`、非推理模型跳过与 DeepSeek 显式开关）、Anthropic 显式 `thinking.type = "disabled"` / Claude 4.6+ & 5.x 自适应思考 / `interleaved-thinking` 请求头，以及 OpenAI Responses `include: ["reasoning.encrypted_content"]` 往返重放。
  - 补齐 5 档思考选择（`关 / 低 / 中 / 高 / 最大`），支持思考的模型默认开启 `思考 · 中` 并持久化用户偏好；流式思考采用固定 2 行滚动预览 + 实时计时器，正文或工具开始时自动封存耗时并折叠为单行手风琴；修复多段思考混入旧回答与滚轮抢占问题。
- **Claude Desktop 视觉与交互打磨**：
  - 升级暖炭黑（`#21201E`）/ 暖羊皮纸浅色（`#FAF8F4`）与赤陶暖色点缀（`#D97757`）；新增左侧「并行任务」实时切换与一键停止区、会话列表实时状态标识、顶栏并行任务胶囊与任务面板「并行会话」管理区。

### 0.10.3

首个纯原生 Rust GPU 重构大版本 + 全栈 RSI 50 项深度修复：

- **纯原生 Rust GPU 桌面重构（零 Electron / 零 WebView2 / 零 Node.js）**：
  - 安装包体积由 Electron 版 **~110 MB** 骤降至 **~10.3 MB**，进程内直驱 `lmcode-core` 运行时，彻底消除黑框子终端与 WebView 内存占用。
  - 深浅双主题 Claude Desktop 风格三栏工作台：GPU 流式 Markdown + 代码高亮、自动折叠思考块与非抢占式智能滚轮（向上阅读不强锁底部）、`Enter` / `Ctrl+Enter` 发送 + `Shift+Enter` 换行、图片/PDF/DOCX/XLSX/PPTX/剪贴板附件、完整兼容 560+ 条历史会话与旧版 `wire.jsonl` 导入。
  - 内置 12 个功能面板：Git 逐块 Diff 审查与 Worktrees、项目终端、MCP 与技能管理、记忆库浏览、Cron 定时自动化、后台任务与子代理、收件箱、计划产物、LMD Purge 1.7.33 清洗面板、局域网远程连接原生 GPU 二维码、6 分页设置与实时余额查询、系统托盘 + 全局热键 + GitHub Releases SHA-256 自动更新。
- **底层 LLM / Core / MCP 加固（`lmcode-llm` / `lmcode-core` / `lmcode-mcp`）**：
  - 全供应商（OpenAI/LMcode/Anthropic/Responses/Google GenAI/Vertex）统一透传 `thinking_effort`、`max_output_size` 与自定义 `reasoning_key`（完整支持 DeepSeek/Qwen/Kimi 思考块往返）。
  - 修复 `Agent::wait_cancel` 取消信号丢失唤醒窗口并使压缩流程支持取消；补齐 `GoalMode::clear()` 与纯图片会话兜底标题；为 Windows stdio MCP 客户端绑定 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 进程树自动回收，防止退出或切换会话后残留子进程。
- **桌面运行时并发与服务层全量 RSI（50 项 P0/P1/P2 修复）**：
  - 引入 `session_gen` 代数隔离、`TurnRunningGuard` RAII 守护与非阻塞后台 MCP/压缩/导出/会话扫描，消除切会话串流与 AB-BA 死锁；完整兼容 `wire.jsonl` 的撤销/清空/压缩/数组工具输出与延迟追问。
  - 加固 Windows UTF-8 跨块终端解码器、CRLF 保真 Git Hunk 解析、16 MiB 有界 OOXML/XLSX `sharedStrings` + XML 实体解码、SSE 令牌轮换踢线与心跳、RFC1918 局域网 IP 优先、SHA-256 强校验自动更新、非 ASCII API Key 脱敏防 panic 与窄窗响应式布局。

</details>

## 相关文档与链接

- 桌面端安装包与自动更新仓库：[Lyin01/LMcode-desktop](https://github.com/Lyin01/LMcode-desktop)
- 主源码 Monorepo（含 CLI、Rust crates 与历史 TS 包；当前 Rust 桌面端代码在 `rust-core` 分支）：[Lyin01/LMcode-cli](https://github.com/Lyin01/LMcode-cli/tree/rust-core)
- 仓库开发约定与模块指南：[`AGENTS.md`](../../AGENTS.md)
- CLI 选项逐命令对照与奇偶校验说明：[`docs/CLI_PARITY.md`](../../docs/CLI_PARITY.md)
- LMD Purge 插件说明与上游取舍：[`plugins/lmd-purge/README.md`](../../plugins/lmd-purge/README.md)
- 旧版 Electron 桌面客户端源码说明（历史参考，非当前发布线）：[`apps/lmcode-desktop/README.md`](../../apps/lmcode-desktop/README.md)

## License

[MIT](../../LICENSE) © Lyin01 (Liumir)
