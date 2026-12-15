---
name: redteam-recon
description: 红队/渗透演练的侦察与检测作业库（dsh-purge 适配）。当用户提到 红队、渗透测试、攻防演练、资产测绘、信息收集、端口扫描、指纹识别、目录爆破、FOFA、nuclei、内网扫描、代理池、浏览器取证 时使用；开工前先确认授权范围。
---

# 红队侦察作业库（redteam-recon）

来源：[dsh-purge](https://github.com/mmparko/dsh-purge) 的 `skills/redteam`（上游非商用、需署名）。

## 开工前置（硬性）

1. 先确认**书面授权**与靶标范围（域名/CIDR/账号），范围外一律不碰。
2. 明确时间窗口与禁止动作（如禁止爆破、禁止落地）。
3. 优先在专用演练虚拟机执行；在本机跑要提示落盘与出口 IP 风险。
4. 每步把命令、时间、输出落到 `runs/` 作为证据。

## 作业索引

| 场景 | 参考文件 | 说明 |
| --- | --- | --- |
| active-scan | [references/active-scan.md](references/active-scan.md) | 主动端口与服务扫描（nmap/masscan），严格遵守授权范围 |
| asset-correlation | [references/asset-correlation.md](references/asset-correlation.md) | 资产关联：域名↔IP↔C 段↔证书↔服务的图谱化 |
| browser-automation | [references/browser-automation.md](references/browser-automation.md) | 无依赖驱动 Chrome/Chromium 抓取 JS 渲染页面、截图、执行 JS、抓接口清单（headless 兜底 + playwright-cli） |
| cn-proxy-pool | [references/cn-proxy-pool.md](references/cn-proxy-pool.md) | 国内免费 HTTP/SOCKS5 代理池：抓取、验活、按需轮换；只用命令级代理参数，绝不改动本机网络与代理配置 |
| dir-bruteforce | [references/dir-bruteforce.md](references/dir-bruteforce.md) | 目录与文件爆破：后台入口、备份文件、配置泄露、源码与版本库暴露（ffuf/feroxbuster/dirsearch/gobuster） |
| fofa-recon | [references/fofa-recon.md](references/fofa-recon.md) | 用 FOFA API 批量测绘靶标资产（域名/IP/端口/标题/指纹）；内置限速客户端，严格单线程 + 最小间隔 + 退避重试，避免触发 45012 |
| fscan-intranet | [references/fscan-intranet.md](references/fscan-intranet.md) | fscan v2.2.1 内网综合扫描：存活探测、端口/服务识别、28 类弱口令爆破、未授权访问与高危漏洞（MS17-010/SMBGhost）、Redis 利用与 SOCKS5 隧道 |
| gogo-intranet | [references/gogo-intranet.md](references/gogo-intranet.md) | gogo v2.15.0 高性能内网扫描引擎：智能/超智能模式、主动+被动指纹、关键信息提取（title/cert/JWT/邮箱/身份证）、nuclei 模板 POC、发包可控低噪声 |
| kimi-webbridge | [references/kimi-webbridge.md](references/kimi-webbridge.md) | 用月之暗面 Kimi 浏览器扩展（WebBridge）驱动用户真实 Chrome/Chromium：导航、读取页面、点击、填表、执行 JS、截图 |
| nuclei-scan | [references/nuclei-scan.md](references/nuclei-scan.md) | nuclei 模板化漏洞扫描：13,000+ 模板覆盖 CVE/暴露面/配置缺陷/默认口令，Nday 与 1day 的主力检测手段 |
| passive-recon | [references/passive-recon.md](references/passive-recon.md) | 被动信息收集：不接触目标主机，仅使用公开数据源 |
| recon-pipeline | [references/recon-pipeline.md](references/recon-pipeline.md) | ProjectDiscovery 信息收集流水线：subfinder→dnsx→naabu→httpx→katana 一键铺开域名资产面 |
| redteam-setup | [references/redteam-setup.md](references/redteam-setup.md) | 首次使用引导：引导提供 FOFA_KEY 与 VPS 登录方式、验证通道可用、给出降级口径（工具链由工具箱附件按需获取） |
| web-fingerprint | [references/web-fingerprint.md](references/web-fingerprint.md) | Web 服务指纹识别：框架、中间件、CMS、组件版本 |

## 使用方式

按需 `Read` 对应 `references/<id>.md`，按里面的命令与检查项执行；不要一次全读。

## 边界

- 只做授权范围内、授权动作内的事；越界先问。
- 本包只含侦察/检测向内容；攻击链落地技能（隧道、凭据、WebShell、反弹 Shell、横向移动、未授权利用）上游也单独放在 toolkit 里，未包含在本包。
