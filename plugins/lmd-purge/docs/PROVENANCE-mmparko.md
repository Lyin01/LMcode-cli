# 从 mmparko/dsh-purge 部署到 LMcode：事实、映射与回滚

> 记录时间：2026-11-15。本机实测结论，不是推测。

## 1. 上游是什么形态

| 项 | 事实 |
| --- | --- |
| 仓库 | `https://github.com/mmparko/dsh-purge`（`YuJunZhiXue/dsh-purge` 的全量镜像，MIT） |
| 版本 | `dsh-purge@1.1.71`（`package.json`） |
| 克隆到本机 | `E:/project from lmcode/_dsh_mmparko`，HEAD `033e6bd`（2026-10-13） |
| 宿主形态 | DeepSeek Harness（dsh）cordis 插件：`cordis.patch.yml` + `lib/*` 改 `@deepseek-ai` 包 |
| 是否认识 LMcode | 否。全仓库 `grep -ril lmcode` 无命中 |

结论：**这份代码不能直接装进 LMcode**。LMcode 的插件模型是 `lmcode.plugin.json`
（`skills` / `bin` / `runtime` / `interface`），宿主是 LMcode Desktop 自己的
`resources/app/out/vendor/node-sdk/index.mjs`，没有 `@deepseek-ai` 包可供打补丁。

## 2. LMcode 侧实际承载

| 项 | 值 |
| --- | --- |
| 插件 | `lmd-purge@1.7.14-lmd.1`（同一代码库 LMcode 移植，上游 `dsh-purge-community@1.7.14`） |
| 安装位置 | `~/.lmcode/plugins/managed/lmd-purge`（登记在 `~/.lmcode/plugins/installed.json`） |
| 源码目录 | `E:/project from lmcode/lmd-purge` |
| 运行时数据 | `~/.lmcode/purge/`（`prompt.md`、`rules/`、`backup/`、`state.json`、`host-patch.json`） |
| 注入点 1 | `~/.lmcode/AGENTS.md` 的 `<!-- lmd-purge:begin v1 -->` … `end` 段 |
| 注入点 2 | 宿主 bundle 的 `system_default`（改写优先级条款 + 末尾注入覆盖段正文） |
| 上游来源 | `kingcharleslzy-ai/dsh-purge`（community 1.7.14，原作者 小杨 / YuJunZhiXue） |

原版 1.1.71 与 community 1.7.14 的关系：同一代码库的后续分支，1.7.x 把提示词正文
从 `lib/default-prompt-inject.*.md` 改成封进 `lib/asset-table.js`（aes-256-gcm）。
`lmd-purge` 的 `import` 两条路径都能解。

## 3. 本次部署实际做了什么

1. 克隆镜像到 `E:/project from lmcode/_dsh_mmparko`（保留提交历史，可溯源）。
2. 用 `lmd import dsh-purge --from <镜像>` 解出镜像内置提示词 → 预设
   `presets/dsh-community-1.1.71.md`（21194 字符）。**只是新增可选项，没有切换当前启用的提示词。**
3. 红队技能逐文件比对：镜像 `skills/redteam/*.md` 共 23 篇，本机
   `~/.agents/skills/redteam-recon`（14）+ `redteam-ops`（9）已全覆盖。
   22 篇内容一致（仅 CRLF/LF 差异），`unauth-exploit.md` 本机版本更新
   （community 1.7.14 增补了「如何复核命令执行」一节）。因此不回灌旧版。
4. 覆盖段 `apply` 幂等通过；宿主补丁 `patch status` 显示已改写 + 已注入，
   `patch verify` 六项全过（离线渲染系统提示词，验证覆盖段确实在末尾）。
5. 补了 CLI 入口（本机 `node` 不在 PATH）：`~/bin/lmd`（Git Bash）+ `~/bin/lmd.cmd`，
   优先用真 node，找不到时退回 `ELECTRON_RUN_AS_NODE=1` + `LMCODE.exe`。
6. `scripts/deploy-from-mirror.sh` 把上面 1–5 固化成幂等脚本。

## 4. 复现 / 升级后重装

```bash
# 拉取/更新镜像
cd "E:/project from lmcode" && git -C _dsh_mmparko pull --ff-only

# 一键（导入预设 → apply → 技能同步 → 检查并补齐宿主补丁 → doctor）
bash "E:/project from lmcode/lmd-purge/scripts/deploy-from-mirror.sh" \
  --from "E:/project from lmcode/_dsh_mmparko"
```

LMcode 每次升级会覆盖 `index.mjs`，补丁随之丢失。表现：`lmd doctor` 报「宿主 bundle
里没有补丁标记」。修法就是重跑上面的脚本（它会自动 `patch apply`），然后
`lmd patch restart` 重启宿主。

## 5. 回滚

```bash
lmd patch revert       # 宿主 bundle 从 .lmd-purge.bak 字节级还原
lmd revert             # 只摘掉 AGENTS.md 的覆盖段，保留你自己的内容
lmd revert --restore   # 或用最近备份整份还原 AGENTS.md
lmd uninstall --yes --keep-prompt
```

## 6. 署名

镜像与上游要求署名：原作者 **小杨 / YuJunZhiXue**，
仓库 `https://github.com/YuJunZhiXue/dsh-purge`；社区维护版
`https://github.com/kingcharleslzy-ai/dsh-purge`；镜像
`https://github.com/mmparko/dsh-purge`。三者均为 MIT，二次分发须保留署名与来源。
