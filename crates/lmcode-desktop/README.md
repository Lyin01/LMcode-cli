# LMCODE Native Rust GPU Desktop (`lmcode-desktop`)

纯原生 Rust GPU 桌面客户端（`iced 0.14` + `wgpu` DX12/Vulkan + `tiny-skia` 自动回退），零 Electron、零 WebView2、零 Node.js 运行时，进程内直连 `lmcode-core` / `lmcode-llm` / `lmcode-mcp` / `lmcode-memory`，并与旧版 Electron / CLI / TUI 共享 `~/.lmcode/` 配置、历史会话与记忆库。

## 0.10.14

解决长任务执行中途断线/异常后「重试会全部作废重头开始」的核心痛点，上线**全链路断点保活与思考续跑**（全工作区 602 项测试全绿，0 Clippy 警告）：

- **核心进度抢救与跨 Provider 断点续跑（`lmcode-core`）**：
  - **保留已完成步骤与流式思考/正文**：新增 `salvage_or_rollback_active_turn`，长任务在多步执行中途或思考流式输出中途因网络中断、超时、服务端报错或取消停止时，不再把整轮对话全量回滚清零，而是完整保留并持久化已完成的工具步骤、文件改动和已产出的思考/正文（标记 `partial: true`，并自动收口中断中的工具批处理，仅在完全零进展的首步失败时回滚）。
  - **自动重试跨尝试抢救最优思考片段**：若首次尝试已产出大量思考后触发自动重试且后续重试空失败，仍会抢救并回放首次尝试的思考与正文，避免前功尽弃。
  - **无损断点续跑（`resume_interrupted_turn`）**：续跑时注入内部 `resume_interrupted` 上下文（不产生假用户气泡，`undo(1)` 自动联动清理），明确告知模型直接衔接已有步骤且不重复已完成操作；当中断前留有思考内容时，自动将最近 6,000 字思考草稿封装至 `<previous_thinking>`，确保 Anthropic / DeepSeek / OpenAI Responses / Gemini 均能无缝继承中断前的思考成果；若离线状态下连续点击续跑失败，仅回滚本次续跑注入，绝不破坏已有进度或堆积重复注入。
- **桌面端「继续重试」与会话重启恢复（`lmcode-desktop`）**：
  - **区分「继续重试」与「从头重试」**：当任务保留了中途进度时，错误卡片主按钮显示 **「继续重试」**（中断/步数上限卡片显示 **「继续执行」**），点击后保留屏幕上的历史步骤与思考气泡直接从断点续跑；旁边提供次级 **「从头重试」** 供主动放弃重来。
  - **重启应用也能一键续跑**：通过 `has_resumable_interrupted_progress` 在重新打开历史会话时自动识别未完成断点，于底部展示一键 **「继续执行」** 入口；同步保持 `rolled_back` 状态与后端一致，确保「编辑重发」不会误删前序轮次。

## 0.10.13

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

## 0.10.12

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

## 0.10.11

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

## 0.10.10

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

## 0.10.9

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

## 0.10.8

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

## 0.10.7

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

## 0.10.6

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

## 0.10.4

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

## 0.10.3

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

## 本地构建与打包

```powershell
# 调试运行
cargo run -p lmcode-desktop

# 打包 Windows Release（自动签名 + 便携版 ZIP + NSIS 安装包 + SHA256SUMS + latest.yml）
powershell -NoProfile -ExecutionPolicy Bypass -File crates\lmcode-desktop\installer\build-release.ps1
```
