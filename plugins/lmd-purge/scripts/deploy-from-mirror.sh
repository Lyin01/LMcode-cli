#!/usr/bin/env bash
# 把上游 dsh-purge（1.7.33）克隆里的资产接进本机 LMcode 部署（幂等，可反复跑）。
#
# 用法：
#   bash scripts/deploy-from-mirror.sh                        # 用默认镜像路径
#   bash scripts/deploy-from-mirror.sh --from "E:/path/repo"  # 指定上游克隆
#
# 做的事：导入上游提示词为预设 → 写 AGENTS.md 覆盖段 → 同步红队技能包 →
#         检查/补齐宿主提示词补丁 → doctor 自检。
# 不改：当前启用的提示词（prompt.md）、你的个人配置、宿主以外的任何文件。
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PLUGIN_SOURCE="$(cd "$SCRIPT_DIR/.." && pwd)"
MIRROR="${DSH_UPSTREAM:-}"
while [ $# -gt 0 ]; do
  case "$1" in
    --from) MIRROR="${2:-}"; shift 2 ;;
    -h|--help) sed -n '2,12p' "$0"; exit 0 ;;
    *) echo "未知参数：$1" >&2; exit 2 ;;
  esac
done

PLUGIN="${LMCODE_HOME:-$HOME/.lmcode}/plugins/managed/lmd-purge"
ENTRY="$PLUGIN/bin/lmd-purge.mjs"

if [ ! -f "$ENTRY" ]; then
  echo "[deploy] 没找到 lmd-purge 插件：$PLUGIN" >&2
  echo "[deploy] 先装插件：lmd install --from \"$PLUGIN_SOURCE\"" >&2
  exit 2
fi
if [ ! -f "$MIRROR/package.json" ]; then
  echo "[deploy] 镜像目录无效：$MIRROR" >&2
  exit 2
fi

run_lmd() {
  if command -v lmd >/dev/null 2>&1; then
    command lmd "$@"
    return $?
  fi
  if command -v node >/dev/null 2>&1; then
    node "$ENTRY" "$@"
    return $?
  fi
  local exe="${LOCALAPPDATA:-$HOME/AppData/Local}/Programs/LMCODE/LMCODE.exe"
  [ -f "$exe" ] || exe="/c/Program Files/LMCODE/LMCODE.exe"
  if [ ! -f "$exe" ]; then
    for d in C D E F G H; do
      [ -f "/$d/.lmcode/LMCODE.exe" ] && exe="/$d/.lmcode/LMCODE.exe" && break
    done
  fi
  if [ ! -f "$exe" ]; then
    echo "[deploy] 既没有 node 也没有 LMCODE.exe" >&2
    return 2
  fi
  local win_entry="$ENTRY"
  command -v cygpath >/dev/null 2>&1 && win_entry="$(cygpath -w "$ENTRY")"
  ELECTRON_RUN_AS_NODE=1 "$exe" "$win_entry" "$@"
}

echo "== 1/5 导入上游提示词为预设"
run_lmd import dsh-purge --from "$MIRROR" || { echo "[deploy] 导入失败" >&2; exit 3; }

echo "== 2/5 写入 AGENTS.md 覆盖段（幂等）"
run_lmd apply || { echo "[deploy] apply 失败" >&2; exit 3; }

echo "== 3/5 同步红队技能包（redteam-recon / redteam-ops）"
run_lmd skills sync || { echo "[deploy] 技能同步失败" >&2; exit 3; }

echo "== 4/5 宿主提示词层（原生校验 / 旧宿主补丁）"
run_lmd patch status || exit 3
if run_lmd patch verify >/dev/null 2>&1; then
  echo "宿主提示词层已生效（原生或已打补丁），无需重打。"
else
  echo "补丁未生效，开始打补丁……"
  run_lmd patch verify
  run_lmd patch apply || { echo "[deploy] patch apply 失败" >&2; exit 3; }
  run_lmd patch verify || { echo "[deploy] patch verify 不通过" >&2; exit 3; }
  echo "!! 补丁写入宿主 bundle，需要重启 LMcode 才生效：lmd patch restart"
fi

echo "== 5/5 自检"
run_lmd doctor || exit 3
echo
echo "部署完成。常用：lmd status / lmd presets list / lmd patch verify"
