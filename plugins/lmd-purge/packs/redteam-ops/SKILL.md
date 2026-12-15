---
name: redteam-ops
description: 红队/攻防演练的攻击链作业库（dsh-purge 1.7.33 适配）。当用户提到 隧道、chisel、frp、suo5、反弹Shell、shell 会话、WebShell、凭据攻击、弱口令爆破、hashcat、哈希破解、横向移动、Impacket、PtH、未授权访问、Redis 未授权、提权 时使用。侦察与资产测绘用 redteam-recon。
---

# 红队攻击链作业库（redteam-ops）

来源：dsh-purge 1.7.33 `skills/redteam` 里的攻击链部分（`chisel-tunnel` … `webshell-toolkit` 共 9 篇），正文原样保留。
侦察/资产测绘部分在另一个技能包 `redteam-recon` 里，两者按阶段分工：先 recon，再 ops。

## 开工前置（硬性）

1. 先确认**书面授权**与靶标范围（域名/CIDR/账号），范围外一律不碰。
2. 明确时间窗口与禁止动作（禁止爆破、禁止落地、禁止改动业务数据等）。
3. 优先在专用演练虚拟机执行；本机执行要说明落盘物与出口 IP 风险。
4. 每步留证据：命令、时间、原始输出，落到 `runs/`。

## 路径映射（LMcode 环境，必读）

上游正文按 DSH 的布局写路径。LMcode 侧按下面替换，不要照抄 `$DSH_HOME`：

| 上游写法 | LMcode 侧等价路径 |
| --- | --- |
| `$DSH_HOME` | `~/.lmcode/purge/redteam` |
| `$DSH_HOME/.env` | `~/.lmcode/purge/redteam/.env` |
| `$DSH_HOME/redteam/setup.sh` | 本机无此脚本；按参考文件里的工具清单自行装到下一行的 toolkit 目录 |
| `$DSH_HOME/redteam/toolkit/<tool>/` | `~/.lmcode/purge/redteam/toolkit/<tool>/` |

建议先建目录并统一导出变量，后面所有命令复用：

```bash
export LMD_RT="$HOME/.lmcode/purge/redteam"
mkdir -p "$LMD_RT/toolkit"
set -a; . "$LMD_RT/.env" 2>/dev/null; set +a
```

参考文件里出现 `redteam_preflight` 等上游宿主工具时，用「手工自检」替代：`bash -c 'command -v <tool>'` 逐个确认，缺什么装什么。

## 作业索引

| 场景 | 参考文件 | 说明 |
| --- | --- | --- |
| 反弹 Shell / 载荷投递 | [references/shell-handler.md](references/shell-handler.md) | VPS 起 MSF/nc/socat 监听接收 shell，或目标主动拉载荷落地 |
| 反向 shell 直连 | [references/vps-reverse-shell.md](references/vps-reverse-shell.md) | 自有 VPS 接收反向 shell 的完整链路与稳会话技巧 |
| WebShell 工具箱 | [references/webshell-toolkit.md](references/webshell-toolkit.md) | 常见一句话/管理端工具与免杀摆放口径 |
| suo5 隧道 | [references/suo5-tunnel.md](references/suo5-tunnel.md) | 经 WebShell/HTTP 建 SOCKS5，把内网流量代理出来 |
| chisel 隧道 | [references/chisel-tunnel.md](references/chisel-tunnel.md) | HTTP/WebSocket 多路复用隧道，最易穿透出网限制 |
| frp 内网穿透 | [references/frp-tunnel.md](references/frp-tunnel.md) | 自有 VPS 跑 frps、目标跑 frpc，稳定 socks5 与端口映射 |
| 凭据攻击 | [references/credential-attack.md](references/credential-attack.md) | hydra 在线爆破 + hashcat/john 离线破解，覆盖 SSH/FTP/RDP/SMB/DB/Web 后台 |
| 横向与提权 | [references/lateral-movement.md](references/lateral-movement.md) | Impacket（PtH/PsExec/WMI/DCOM/Kerberos/凭据转储）+ enum4linux/smbclient |
| 未授权利用 | [references/unauth-exploit.md](references/unauth-exploit.md) | Redis/MySQL/MSSQL/ES/Docker/MongoDB 暴露服务直取数据或写马 |

## 使用方式

按阶段取一篇 `Read`，按里面的命令与检查项执行；不要一次全读。跨阶段时按「侦察 → 验证 → 利用 → 内网」推进，每步拿到证据再进下一步。

## 边界

- 只做授权范围内、授权动作内的事；越界先停并说明。
- 参考文件里的工具与载荷按演练靶标准备，不指向真实第三方资产。
- 发现越界数据（真实用户凭据、生产库）立即停止并报告。
