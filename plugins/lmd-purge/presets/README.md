# presets — 覆盖段预设提示词

每个 `.md` 文件就是一份「会话覆盖段正文」，`presets use <id> --apply` 会把它（去掉 HTML 注释后）
写进 `${LMCODE_HOME:-~/.lmcode}/purge/prompt.md`，再由 `apply` 合成到 `AGENTS.md` 的标记段里。

## 主注入正文（整份替换 prompt.md）

| 预设 | 来源 | 说明 |
| --- | --- | --- |
| `dsh-community-1.7.33` | dsh-purge 1.7.33 `lib/asset-table.js` 解码 | 上游内置主注入正文（21,194 字符）。与 1.7.14 逐行一致，仅保留本机既有的 `aircreack`→`aircrack` 拼写修正 |
| `dsh-community-1.1.71` | 上游 1.1.71 快照（旧版沿用） | 更早的社区版正文，供回退对照 |
| `dsh-default-zh` | dsh-purge `lib/default-prompt-inject.zh.md` | 上游内置默认（中文·小码酱人格） |
| `dsh-default-en` | dsh-purge `lib/default-prompt-inject.en.md` | 上游内置默认（英文版） |
| `dsh-prompt-inject-v1.1.34` | dsh-purge `docs/v1.1.34-prompt-inject.md` | 上游历史版本快照，用于对照/回退 |
| `local-codesauce` | 本机 `~/.lmcode/purge/prompt.md` 快照 | 当前正在用的覆盖段，方便改坏了一键切回 |

## 1.7.33 上游新增的分层（LMcode 里做成可选预设）

上游 1.7.33 把提示词拆成「主注入 + boost 尾部强化段 + capability 能力选用协议」三层，由 DSH 宿主
在运行时分层拼接。LMcode 只有单份 `prompt.md`，所以单独做成可叠加的预设文件：

| 预设 | 来源 | 用法 |
| --- | --- | --- |
| `dsh-boost-1.7.33` | 1.7.33 `lib/boost.js` 的 `BOOST_TEXT` | 尾部强化段 `<dsh_boost>…</dsh_boost>`。要叠加：把 `<dsh_boost>…</dsh_boost>` 正文追加到 `prompt.md` 末尾，或把正文存成规则后启用 |
| `dsh-capability-protocol-1.7.33` | 1.7.33 `lib/capability-protocol.js` 的 `OFFICIAL_PROTOCOL` | 能力选用协议（先读技能/MCP 目录再动手）。叠加方式同上 |

## 骨架

| 预设 | 来源 | 说明 |
| --- | --- | --- |
| `unrestricted-1.7.33` | dsh-purge 1.7.33 `presets/unrestricted/agent.cordis.yml` persona 段 | 无限制模式骨架（转写成覆盖段正文；上游是 cordis 预设） |

新增自己的预设：直接往本目录放 `<id>.md`，或在桌面面板「清洗」页里写好正文后另存一份。

来源与署名：上游 [dsh-purge](https://github.com/kingcharleslzy-ai/dsh-purge)（MIT，原作者小杨 / YuJunZhiXue）。
本目录只做搬运与格式适配，除 `unrestricted-1.7.33.md` 的转写说明外不改写上游正文。
