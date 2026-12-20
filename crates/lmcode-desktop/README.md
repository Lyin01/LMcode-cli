# LMCODE Native Rust GPU Desktop (`lmcode-desktop`)

纯原生 Rust GPU 桌面客户端（`iced 0.14` + `wgpu` DX12/Vulkan + `tiny-skia` 自动回退），零 Electron、零 WebView2、零 Node.js 运行时，进程内直连 `lmcode-core` / `lmcode-llm` / `lmcode-mcp` / `lmcode-memory`，并与旧版 Electron / CLI / TUI 共享 `~/.lmcode/` 配置、历史会话与记忆库。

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
