import { visibleWidth } from '@earendil-works/pi-tui';
import type { McpServerInfo, McpToolPolicy } from '@lmcode-cli/lmcode-sdk';
import chalk from 'chalk';

import type { ColorPalette } from '#/tui/theme/colors';
import { sanitizeTerminalLine } from '#/tui/utils/render-text';

export interface McpStatusReportOptions {
  readonly colors: ColorPalette;
  readonly servers: readonly McpServerInfo[];
}

const STATUS_PRIORITY: Record<McpServerInfo['status'], number> = {
  failed: 0,
  'needs-auth': 1,
  pending: 2,
  connected: 3,
  disabled: 4,
};

const STATUS_LABEL: Record<McpServerInfo['status'], string> = {
  connected: '已连接',
  pending: '等待中',
  'needs-auth': '需认证',
  failed: '失败',
  disabled: '已禁用',
};

const SUMMARY_ORDER: readonly McpServerInfo['status'][] = [
  'connected',
  'pending',
  'needs-auth',
  'failed',
  'disabled',
];

function statusPainter(
  status: McpServerInfo['status'],
  colors: ColorPalette,
): (text: string) => string {
  switch (status) {
    case 'connected':
      return chalk.hex(colors.success);
    case 'failed':
      return chalk.hex(colors.error);
    case 'needs-auth':
    case 'pending':
      return chalk.hex(colors.warning);
    case 'disabled':
      return chalk.hex(colors.textDim);
  }
}

function formatToolCount(server: McpServerInfo): string {
  if (server.status === 'disabled') return '—';
  return `${server.toolCount} tool${server.toolCount === 1 ? '' : 's'}`;
}

function formatToolsAvailable(count: number): string {
  return `${count} 个 tool 可用`;
}

function sortedServers(servers: readonly McpServerInfo[]): McpServerInfo[] {
  return servers.toSorted(
    (a, b) =>
      STATUS_PRIORITY[a.status] - STATUS_PRIORITY[b.status] || a.name.localeCompare(b.name),
  );
}

function buildSummary(servers: readonly McpServerInfo[]): string {
  const counts: Partial<Record<McpServerInfo['status'], number>> = {};
  let toolsAvailable = 0;
  for (const server of servers) {
    counts[server.status] = (counts[server.status] ?? 0) + 1;
    if (server.status === 'connected') toolsAvailable += server.toolCount;
  }
  const parts: string[] = [];
  for (const status of SUMMARY_ORDER) {
    const n = counts[status];
    if (n === undefined || n === 0) continue;
    parts.push(`${n} ${STATUS_LABEL[status]}`);
  }
  parts.push(formatToolsAvailable(toolsAvailable));
  return parts.join(' · ');
}

function formatToolPolicy(policy: McpToolPolicy | undefined): string {
  switch (policy?.default) {
    case 'allow':
      return '放行';
    case 'ask':
      return '询问';
    case 'blocked':
      return '阻止';
    default:
      return '跟随全局';
  }
}

function padVisible(text: string, targetWidth: number): string {
  const pad = targetWidth - visibleWidth(text);
  return pad > 0 ? `${text}${' '.repeat(pad)}` : text;
}

export function buildMcpStatusReportLines(options: McpStatusReportOptions): string[] {
  const servers = sortedServers(options.servers);
  const colors = options.colors;
  const accent = chalk.hex(colors.primary).bold;
  const muted = chalk.hex(colors.textDim);
  const value = chalk.hex(colors.text);
  const error = chalk.hex(colors.error);

  const lines: string[] = [accent('服务器')];

  if (servers.length === 0) {
    lines.push(muted('  未配置 MCP 服务器。运行 /mcp 添加一个。'));
    return lines;
  }

  const rows = servers.map((server) => ({
    server,
    name: sanitizeTerminalLine(server.name),
    status: STATUS_LABEL[server.status],
    transport: sanitizeTerminalLine(server.transport),
    policy: formatToolPolicy(server.toolPolicy),
  }));

  const nameWidth = Math.max(visibleWidth('名称'), ...rows.map((r) => visibleWidth(r.name)));
  const statusWidth = Math.max(visibleWidth('状态'), ...rows.map((r) => visibleWidth(r.status)));
  const transportWidth = Math.max(
    visibleWidth('传输方式'),
    ...rows.map((r) => visibleWidth(r.transport)),
  );
  const policyWidth = Math.max(visibleWidth('策略'), ...rows.map((r) => visibleWidth(r.policy)));

  lines.push(
    `  ${muted(padVisible('名称', nameWidth))}  ${muted(padVisible('状态', statusWidth))}  ${muted(
      padVisible('传输方式', transportWidth),
    )}  ${muted(padVisible('策略', policyWidth))}  ${muted('工具')}`,
  );

  for (const row of rows) {
    const { server } = row;
    const status = statusPainter(server.status, colors)(padVisible(row.status, statusWidth));
    lines.push(
      `  ${value(padVisible(row.name, nameWidth))}  ${status}  ${muted(
        padVisible(row.transport, transportWidth),
      )}  ${muted(padVisible(row.policy, policyWidth))}  ${value(formatToolCount(server))}`,
    );

    if (
      server.status === 'failed' &&
      server.error !== undefined &&
      server.error.trim().length > 0
    ) {
      lines.push(`    ${muted('错误：')} ${error(sanitizeTerminalLine(server.error))}`);
    }
    if (server.status === 'needs-auth') {
      lines.push(`    ${muted('操作：')} ${value(`运行 /mcp 管理服务器。`)}`);
    }
  }

  lines.push('');
  lines.push(`  ${value(buildSummary(servers))}`);

  return lines;
}
