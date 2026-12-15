/**
 * /mcp — MCP 服务器管理面板。
 *
 * 查看已安装的 MCP 服务器状态，一键安装推荐服务器。 */

import * as path from 'node:path';

import {
  Container,
  matchesKey,
  Key,
  truncateToWidth,
  visibleWidth,
  type Focusable,
} from '@earendil-works/pi-tui';
import type { McpServerInfo, McpToolPolicy, Session } from '@lmcode-cli/lmcode-sdk';
import chalk from 'chalk';

import { getDataDir } from '#/utils/paths';
import type { ColorPalette } from '#/tui/theme/colors';
import {
  McpConfigFileError,
  type EffectiveMcpServerConfig,
  type RemoveEffectiveMcpServerResult,
  loadEffectiveMcpServers,
  removeEffectiveMcpServer,
  updateEffectiveMcpServer,
  upsertUserMcpServer,
} from '#/tui/utils/mcp-config';
import { printableChar } from '#/tui/utils/printable-key';
import { sanitizeTerminalLine } from '#/tui/utils/render-text';
import { MCP_RECOMMENDED_STARTUP_TIMEOUT_MS } from '../constant/lmcode-tui';
import { SELECT_POINTER } from '../constant/symbols';
import type { SlashCommandHost } from './dispatch';

// ─── 内置推荐列表 ──────────────────────────────────────────────────────

interface McpRecommendation {
  name: string;
  displayName: string;
  description: string;
  command: string;
  args: string[];
  /** If true, only available on macOS */
  macOnly?: boolean;
}

const RECOMMENDED: McpRecommendation[] = [
  {
    name: 'peekaboo',
    displayName: 'Peekaboo',
    description: 'macOS 桌面自动化：截图/点击/键入/滚动/窗口管理（Background delivery，无需聚焦）',
    command: 'npx',
    args: ['-y', '@steipete/peekaboo', 'mcp'],
    macOnly: true,
  },
  {
    name: 'chrome-devtools',
    displayName: 'Chrome DevTools',
    description: '浏览器自动化：46 个工具，支持导航/点击/填表/截图/性能分析/内存调试/扩展管理',
    command: 'npx',
    args: ['-y', 'chrome-devtools-mcp@latest', '--no-usage-statistics'],
  },
];

// ─── 状态映射 ─────────────────────────────────────────────────────────

const STATUS_LABELS: Record<string, string> = {
  pending: '⏳ 连接中',
  connected: '🔌 已连接',
  failed: '❌ 失败',
  disabled: '⏸ 已停用',
  'needs-auth': '🔐 需授权',
};

type McpPolicyChoice = 'inherit' | 'allow' | 'ask' | 'blocked';

const POLICY_CYCLE: readonly McpPolicyChoice[] = ['inherit', 'allow', 'ask', 'blocked'];

const POLICY_LABELS: Record<McpPolicyChoice, string> = {
  inherit: '策略:跟随全局',
  allow: '策略:放行',
  ask: '策略:询问',
  blocked: '策略:阻止',
};

function isMcpPolicyChoice(value: string): value is McpPolicyChoice {
  return value === 'inherit' || value === 'allow' || value === 'ask' || value === 'blocked';
}

function policyChoiceOf(policy: McpToolPolicy | undefined): McpPolicyChoice {
  return policy?.default ?? 'inherit';
}

function nextPolicyChoice(current: McpPolicyChoice): McpPolicyChoice {
  const index = POLICY_CYCLE.indexOf(current);
  return POLICY_CYCLE[(index + 1) % POLICY_CYCLE.length] ?? 'inherit';
}

function buildNextToolPolicy(
  existing: McpToolPolicy | undefined,
  choice: McpPolicyChoice,
): McpToolPolicy | undefined {
  const tools =
    existing?.tools !== undefined && Object.keys(existing.tools).length > 0
      ? existing.tools
      : undefined;
  if (choice === 'inherit') {
    return tools !== undefined ? { tools } : undefined;
  }
  return tools !== undefined ? { default: choice, tools } : { default: choice };
}

// ─── Handler ──────────────────────────────────────────────────────────

export async function handleMcpCommand(
  host: SlashCommandHost,
  args: string,
): Promise<void> {
  if (!host.session) {
    host.showError('请先创建或恢复一个会话。');
    return;
  }
  const trimmed = args.trim();
  if (trimmed.length > 0) {
    const tokens = trimmed.split(/\s+/);
    if (tokens[0]?.toLowerCase() === 'policy') {
      await handleMcpPolicySubcommand(host, tokens.slice(1));
      return;
    }
  }
  await openMcpPanel(host);
}

async function handleMcpPolicySubcommand(
  host: SlashCommandHost,
  args: readonly string[],
): Promise<void> {
  const serverName = args[0];
  const rawMode = args[1]?.toLowerCase();
  if (serverName === undefined || rawMode === undefined || !isMcpPolicyChoice(rawMode)) {
    host.showError('用法：/mcp policy <服务器名> <inherit|allow|ask|blocked>');
    return;
  }
  const servers = await loadServers(host);
  const server = servers.find((item) => item.name === serverName);
  if (server === undefined) {
    host.showError(`未找到 MCP 服务器「${sanitizeDesc(serverName)}」。`);
    return;
  }
  await applyMcpPolicy(host, server, rawMode);
}

// ─── 主面板 ───────────────────────────────────────────────────────────

interface McpRow {
  kind: 'installed' | 'recommended';
  name: string;
  label: string;
  status?: string;
  toolCount?: number;
  toolPolicy?: McpToolPolicy;
  error?: string;
  description?: string;
  alreadyInstalled?: boolean;
  source?: McpRowSource;
}

interface ConfigMcpRowSource {
  readonly kind: 'config';
  readonly effective: EffectiveMcpServerConfig;
}

interface PluginMcpRowSource {
  readonly kind: 'plugin';
  readonly pluginId: string;
  readonly serverName: string;
}

type McpRowSource = ConfigMcpRowSource | PluginMcpRowSource;

interface McpServerView {
  readonly name: string;
  readonly status: string;
  readonly toolCount: number;
  readonly toolPolicy?: McpToolPolicy;
  readonly error?: string;
  readonly source?: McpRowSource;
}

async function openMcpPanel(host: SlashCommandHost): Promise<void> {
  const servers = await loadServers(host);
  const rows = buildRows(servers, host.session?.workDir ?? host.state.appState.workDir);
  const connectedCount = servers.filter((s) => s.status === 'connected').length;

  let picker: McpPickerComponent;

  const sessionAtOpen = host.session;
  const canRemountPicker = (): boolean =>
    host.session === sessionAtOpen &&
    host.state.activeDialog === null &&
    host.state.editorContainer.children[0] === host.state.editor;

  const refreshPanel = async () => {
    const s = await loadServers(host);
    const r = buildRows(s, host.session?.workDir ?? host.state.appState.workDir);
    const cc = s.filter((x) => x.status === 'connected').length;
    picker.refresh(r, `MCP 管理（${cc}/${s.length} 已连接）`);
    if (canRemountPicker()) {
      host.mountEditorReplacement(picker);
    }
  };

  picker = new McpPickerComponent({
    title: `MCP 管理（${connectedCount}/${servers.length} 已连接）`,
    rows,
    colors: host.state.theme.colors,
    onEnter: (row) => {
      void (async () => {
        host.restoreEditor();
        await handleEnter(host, row);
        await refreshPanel();
      })().catch((error: unknown) => {
        const msg = sanitizeDesc(error instanceof Error ? error.message : String(error));
        host.showError(`MCP 操作失败：${msg}`);
      });
    },
    onCyclePolicy: (row) => {
      void (async () => {
        host.restoreEditor();
        const nextChoice = nextPolicyChoice(policyChoiceOf(row.toolPolicy));
        await applyMcpPolicy(
          host,
          {
            name: row.name,
            toolPolicy: row.toolPolicy,
            source: row.source,
          },
          nextChoice,
        );
        await refreshPanel();
      })().catch((error: unknown) => {
        const msg = sanitizeDesc(error instanceof Error ? error.message : String(error));
        host.showError(`更新 MCP 策略失败：${msg}`);
      });
    },
    onDelete: (row) => {
      void (async () => {
        host.restoreEditor();
        await handleDelete(host, row);
        await refreshPanel();
      })().catch((error: unknown) => {
        const msg = sanitizeDesc(error instanceof Error ? error.message : String(error));
        host.showError(`MCP 卸载失败：${msg}`);
      });
    },
    onCancel: () => {
      host.restoreEditor();
    },
  });

  host.mountEditorReplacement(picker);
}

// ─── 数据加载 ─────────────────────────────────────────────────────────

async function loadServers(
  host: SlashCommandHost,
): Promise<readonly McpServerView[]> {
  const session = host.session;
  if (!session) return [];
  let servers: readonly McpServerInfo[];
  try {
    servers = await session.listMcpServers();
  } catch (error) {
    const msg = sanitizeDesc(error instanceof Error ? error.message : String(error));
    host.showError(`加载 MCP 服务器失败：${msg}`);
    return [];
  }

  const sources = new Map<string, McpRowSource>();
  try {
    const effective = await loadEffectiveMcpServers({
      dataDir: getDataDir(),
      workDir: session.workDir,
    });
    for (const [name, config] of effective) {
      sources.set(name, { kind: 'config', effective: config });
    }
  } catch (error) {
    host.showError(`读取 MCP 配置来源失败：${formatMcpConfigError(error, session.workDir)}`);
  }

  const pluginSources = await loadPluginMcpSources(host, session);
  for (const [name, source] of pluginSources) {
    sources.set(name, source);
  }
  return servers.map((server) => ({
    ...server,
    source: sources.get(server.name),
  }));
}

async function loadPluginMcpSources(
  host: SlashCommandHost,
  session: Session,
): Promise<ReadonlyMap<string, PluginMcpRowSource>> {
  const sources = new Map<string, PluginMcpRowSource>();
  try {
    const plugins = await session.listPlugins();
    const infos = await Promise.all(
      plugins
        .filter((plugin) => plugin.mcpServerCount > 0)
        .map((plugin) => session.getPluginInfo(plugin.id)),
    );
    for (const info of infos) {
      for (const server of info.mcpServers) {
        if (!server.enabled) continue;
        sources.set(server.runtimeName, {
          kind: 'plugin',
          pluginId: info.id,
          serverName: server.name,
        });
      }
    }
  } catch (error) {
    const msg = sanitizeDesc(error instanceof Error ? error.message : String(error));
    host.showError(`读取 MCP 插件来源失败：${msg}`);
  }
  return sources;
}

/** Strip escapes and collapse whitespace so untrusted text cannot spoof single-line rendering. */
function sanitizeDesc(s: string): string {
  return sanitizeTerminalLine(s).replace(/\s+/g, ' ').trim();
}

function describeMcpSource(source: McpRowSource | undefined, workDir: string): string {
  if (source === undefined) return '运行时来源';
  if (source.kind === 'plugin') return `插件 ${source.pluginId}`;
  if (source.effective.source.scope === 'user') return '用户配置';
  const relativePath = path.relative(workDir, source.effective.source.filePath);
  const displayPath = sanitizeDesc(relativePath.replaceAll('\\', '/'));
  return `项目配置 ${displayPath.length > 0 ? displayPath : '.lmcode/mcp.json'}`;
}

function formatMcpConfigError(error: unknown, workDir: string): string {
  if (error instanceof McpConfigFileError) {
    const relativePath = path.relative(workDir, error.filePath).replaceAll('\\', '/');
    const displayPath = relativePath.startsWith('..')
      ? path.resolve(error.filePath) === path.resolve(getDataDir(), 'mcp.json')
        ? '用户 mcp.json'
        : relativePath
      : relativePath;
    return sanitizeDesc(`${displayPath}: ${error.message}`);
  }
  return sanitizeDesc(error instanceof Error ? error.message : String(error));
}

function buildRows(
  servers: readonly McpServerView[],
  workDir: string,
): McpRow[] {
  const rows: McpRow[] = [];
  const installedNames = new Set(servers.map((server) => server.name));

  if (servers.length > 0) {
    rows.push({ kind: 'installed', name: '', label: '── 已安装 ──', status: '__section' });
    for (const s of servers) {
      const statusLabel = STATUS_LABELS[s.status] ?? s.status;
      const toolInfo = s.status === 'connected' ? `${s.toolCount} tools` : '';
      const policyInfo = POLICY_LABELS[policyChoiceOf(s.toolPolicy)];
      const sourceInfo = describeMcpSource(s.source, workDir);
      const errorInfo = s.error ? ` — ${sanitizeDesc(s.error)}` : '';
      rows.push({
        kind: 'installed',
        name: s.name,
        label: sanitizeDesc(s.name) || '（未命名）',
        status: s.status,
        toolCount: s.toolCount,
        toolPolicy: s.toolPolicy,
        error: s.error,
        description: [statusLabel, toolInfo, policyInfo, sourceInfo, errorInfo]
          .filter(Boolean)
          .join('  '),
        source: s.source,
      });
    }
  } else {
    rows.push({
      kind: 'installed', name: '', label: '暂无已安装的 MCP 服务器', status: '__empty',
    });
  }

  rows.push({ kind: 'recommended', name: '', label: '── 推荐 MCP（Enter 安装）──', status: '__section' });
  for (const rec of RECOMMENDED) {
    const alreadyInstalled = installedNames.has(rec.name);
    const platformUnavailable = rec.macOnly && process.platform !== 'darwin';
    rows.push({
      kind: 'recommended',
      name: rec.name,
      label: rec.displayName,
      description: platformUnavailable
        ? `${rec.description}  [仅支持 macOS]`
        : alreadyInstalled
          ? `${rec.description}  [已安装]`
          : `${rec.description}  [Enter 安装]`,
      alreadyInstalled: alreadyInstalled || platformUnavailable,
    });
  }

  return rows;
}

// ─── 动作处理 ────────────────────────────────────────────────────────

async function handleEnter(
  host: SlashCommandHost,
  row: McpRow,
): Promise<void> {
  if (row.kind === 'recommended') {
    if (row.alreadyInstalled) {
      host.showStatus(`${row.label} 已安装，无需重复安装。`);
      return;
    }
    const rec = RECOMMENDED.find((r) => r.name === row.name);
    if (!rec) return;
    await installMcp(host, rec);
  } else if (row.kind === 'installed' && row.status && row.status !== '__section' && row.status !== '__empty') {
    if (row.status === 'connected') {
      await disableMcp(host, row.name);
    } else {
      await enableMcp(host, row.name);
    }
  }
}

async function handleDelete(
  host: SlashCommandHost,
  row: McpRow,
): Promise<void> {
  if (row.kind !== 'installed' || !row.status || row.status === '__section' || row.status === '__empty') {
    return;
  }
  if (row.source === undefined) {
    host.showError(`无法卸载 ${row.label}：该服务器不来自 MCP 配置或插件。`);
    return;
  }
  const source = describeMcpSource(row.source, host.session?.workDir ?? host.state.appState.workDir);
  const confirmed = await confirmAction(host, `确认从 ${source} 中移除 "${row.label}"？`);
  if (!confirmed) return;
  await uninstallMcp(host, row);
}

async function confirmAction(host: SlashCommandHost, title: string): Promise<boolean> {
  return new Promise<boolean>((resolve) => {
    const picker = new McpPickerComponent({
      title,
      rows: [
        { kind: 'installed', name: 'no', label: '取消' },
        { kind: 'installed', name: 'yes', label: '是，卸载' },
      ],
      colors: host.state.theme.colors,
      onEnter: (r) => {
        host.restoreEditor();
        resolve(r.name === 'yes');
      },
      onDelete: () => {
        host.restoreEditor();
        resolve(false);
      },
      onCancel: () => {
        host.restoreEditor();
        resolve(false);
      },
    });
    host.mountEditorReplacement(picker);
  });
}

// ─── MCP 操作 ────────────────────────────────────────────────────────

async function installMcp(host: SlashCommandHost, rec: McpRecommendation): Promise<void> {
  const session = host.session;
  if (!session) return;

  const spinner = host.showProgressSpinner(`正在安装 ${rec.displayName}...`);

  spinner.setLabel(`正在配置 ${rec.displayName}...`);
  try {
    await upsertUserMcpServer(
      { dataDir: getDataDir(), workDir: session.workDir },
      rec.name,
      {
        transport: 'stdio',
        command: rec.command,
        args: rec.args,
        startupTimeoutMs: MCP_RECOMMENDED_STARTUP_TIMEOUT_MS,
      },
    );
    await session.addMcpServer(rec.name, {
      transport: 'stdio',
      command: rec.command,
      args: rec.args,
      startupTimeoutMs: MCP_RECOMMENDED_STARTUP_TIMEOUT_MS,
    });
    spinner.stop({ ok: true, label: `${rec.displayName} 安装成功并已启动。` });
  } catch (error) {
    spinner.stop({ ok: false, label: `${rec.displayName} 安装失败。` });
    const msg = formatMcpConfigError(error, session.workDir);
    const hint = msg.includes('Timed out') || msg.includes('ETIMEDOUT') || msg.includes('ENOTFOUND')
      ? '网络超时，建议检查网络或开启加速后重试。'
      : '';
    host.showError(hint ? `安装失败：${msg} ${hint}` : `安装失败：${msg}`);
  }
}

async function applyMcpPolicy(
  host: SlashCommandHost,
  target: Pick<McpServerView, 'name' | 'toolPolicy' | 'source'>,
  choice: McpPolicyChoice,
): Promise<void> {
  const session = host.session;
  if (!session) return;
  const label = sanitizeDesc(target.name) || '（未命名）';
  const nextPolicy = buildNextToolPolicy(target.toolPolicy, choice);
  try {
    await session.setMcpToolPolicy(target.name, nextPolicy);
  } catch (error) {
    const msg = sanitizeDesc(error instanceof Error ? error.message : String(error));
    host.showError(`更新 ${label} 策略失败：${msg}`);
    return;
  }

  if (target.source?.kind === 'config') {
    try {
      await updateEffectiveMcpServer(
        { dataDir: getDataDir(), workDir: session.workDir },
        target.name,
        (current) => {
          const next = { ...current };
          if (nextPolicy === undefined) {
            delete next['toolPolicy'];
          } else {
            next['toolPolicy'] = nextPolicy;
          }
          return next;
        },
        {
          filePath: target.source.effective.source.filePath,
          config: target.source.effective.config,
        },
      );
      host.showStatus(`${label} 已切换为 ${POLICY_LABELS[choice]}（已保存到配置）。`);
    } catch (error) {
      host.showError(
        `${label} 运行时策略已生效，但写入配置失败：${formatMcpConfigError(error, session.workDir)}`,
      );
    }
    return;
  }

  host.showStatus(`${label} 已切换为 ${POLICY_LABELS[choice]}（仅当前会话生效）。`);
}

async function disableMcp(host: SlashCommandHost, name: string): Promise<void> {
  const session = host.session;
  if (!session) return;
  try {
    await session.stopMcpServer(name);
    host.showStatus(`${sanitizeDesc(name)} 已停用。`);
  } catch (error) {
    host.showError(
      `停用失败: ${sanitizeDesc(error instanceof Error ? error.message : String(error))}`,
    );
  }
}

async function enableMcp(host: SlashCommandHost, name: string): Promise<void> {
  const session = host.session;
  if (!session) return;
  try {
    await session.reconnectMcpServer(name);
    host.showStatus(`${sanitizeDesc(name)} 已检测到安装，正在启动...`);
  } catch (error) {
    host.showError(
      `启动失败: ${sanitizeDesc(error instanceof Error ? error.message : String(error))}`,
    );
  }
}

async function uninstallMcp(host: SlashCommandHost, row: McpRow): Promise<void> {
  const session = host.session;
  if (!session) return;
  const source = row.source;
  if (source === undefined) return;

  if (source.kind === 'plugin') {
    try {
      await session.setPluginMcpServerEnabled(source.pluginId, source.serverName, false);
      await session.removeMcpServer(row.name);
      host.showStatus(`${row.label} 已在插件 ${source.pluginId} 中停用。`);
    } catch (error) {
      host.showError(
        `停用失败: ${sanitizeDesc(error instanceof Error ? error.message : String(error))}`,
      );
    }
    return;
  }

  let result: RemoveEffectiveMcpServerResult;
  try {
    result = await removeEffectiveMcpServer(
      { dataDir: getDataDir(), workDir: session.workDir },
      row.name,
      {
        filePath: source.effective.source.filePath,
        config: source.effective.config,
      },
    );
  } catch (error) {
    host.showError(`卸载失败: ${formatMcpConfigError(error, session.workDir)}`);
    return;
  }
  if (result.removed === undefined) {
    host.showError(`卸载失败: ${row.label} 的配置来源已发生变化。`);
    return;
  }

  try {
    if (result.next === undefined) {
      await session.removeMcpServer(row.name);
      host.showStatus(`${row.label} 已从 ${describeMcpSource(source, session.workDir)} 中移除。`);
      return;
    }
    await session.addMcpServer(row.name, { ...result.next.config });
    const nextSource: ConfigMcpRowSource = { kind: 'config', effective: result.next };
    host.showStatus(
      `${row.label} 的覆盖已移除，现使用${describeMcpSource(nextSource, session.workDir)}。`,
    );
  } catch (error) {
    const message = sanitizeDesc(error instanceof Error ? error.message : String(error));
    host.showError(`配置已更新，但刷新 ${row.label} 运行时失败: ${message}`);
  }
}

// ─── 自定义选择组件 ──────────────────────────────────────────────────

const ELLIPSIS = '…';

interface McpPickerOptions {
  title: string;
  rows: McpRow[];
  colors: ColorPalette;
  onEnter: (row: McpRow) => void;
  onCyclePolicy?: (row: McpRow) => void;
  onDelete: (row: McpRow) => void;
  onCancel: () => void;
}

class McpPickerComponent extends Container implements Focusable {
  focused = false;
  private selectedIndex = 0;
  private colors: ColorPalette;
  private title: string;
  private rows: McpRow[];
  private onEnter: (row: McpRow) => void;
  private onCyclePolicy: ((row: McpRow) => void) | undefined;
  private onDelete: (row: McpRow) => void;
  private onCancel: () => void;
  private maxVisible = 12;

  constructor(opts: McpPickerOptions) {
    super();
    this.title = opts.title;
    this.rows = opts.rows;
    this.colors = opts.colors;
    this.onEnter = opts.onEnter;
    this.onCyclePolicy = opts.onCyclePolicy;
    this.onDelete = opts.onDelete;
    this.onCancel = opts.onCancel;
    // Skip section headers for initial selection
    while (
      this.selectedIndex < this.rows.length &&
      this.rows[this.selectedIndex]?.status === '__section'
    ) {
      this.selectedIndex++;
    }
  }

  refresh(rows: McpRow[], title: string): void {
    this.rows = rows;
    this.title = title;
    if (
      this.selectedIndex >= rows.length ||
      rows[this.selectedIndex]?.status === '__section' ||
      rows[this.selectedIndex]?.status === '__empty'
    ) {
      this.selectedIndex = 0;
      while (
        this.selectedIndex < rows.length &&
        (rows[this.selectedIndex]?.status === '__section' ||
          rows[this.selectedIndex]?.status === '__empty')
      ) {
        this.selectedIndex++;
      }
    }
  }

  handleInput(data: string): void {
    if (matchesKey(data, Key.escape)) {
      this.onCancel();
      return;
    }
    if (matchesKey(data, Key.enter)) {
      const row = this.rows[this.selectedIndex];
      if (row && row.status !== '__section' && row.status !== '__empty') {
        this.onEnter(row);
      }
      return;
    }
    if (matchesKey(data, Key.up)) {
      this.selectedIndex = this.prevSelectable(this.selectedIndex);
      return;
    }
    if (matchesKey(data, Key.down)) {
      this.selectedIndex = this.nextSelectable(this.selectedIndex);
      return;
    }
    const key = printableChar(data).toLowerCase();
    if (key === 'p' && this.onCyclePolicy !== undefined) {
      const row = this.rows[this.selectedIndex];
      if (
        row &&
        row.kind === 'installed' &&
        row.status &&
        row.status !== '__section' &&
        row.status !== '__empty'
      ) {
        this.onCyclePolicy(row);
      }
      return;
    }
    if (key === 'd') {
      const row = this.rows[this.selectedIndex];
      if (row && row.kind === 'installed' && row.status && row.status !== '__section' && row.status !== '__empty') {
        this.onDelete(row);
      }
      return;
    }
  }

  private prevSelectable(from: number): number {
    let i = from - 1;
    while (i >= 0) {
      const row = this.rows[i];
      if (row && row.status !== '__section' && row.status !== '__empty') return i;
      i--;
    }
    return from;
  }

  private nextSelectable(from: number): number {
    let i = from + 1;
    while (i < this.rows.length) {
      const row = this.rows[i];
      if (row && row.status !== '__section' && row.status !== '__empty') return i;
      i++;
    }
    return from;
  }

  override render(width: number): string[] {
    const colors = this.colors;
    const lines: string[] = [];

    // Header
    lines.push(chalk.hex(colors.primary)('─'.repeat(width)));
    lines.push(chalk.hex(colors.primary).bold(truncateToWidth(this.title, width, ELLIPSIS)));

    // Hint
    const hint = 'Enter 安装/启停  p 策略  d 卸载  Esc 返回';
    lines.push(chalk.hex(colors.textMuted)(truncateToWidth(hint, width, ELLIPSIS)));
    lines.push(chalk.hex(colors.primary)('─'.repeat(width)));

    // Visible window
    const visibleStart = Math.max(
      0,
      Math.min(
        this.selectedIndex - Math.floor(this.maxVisible / 2),
        Math.max(0, this.rows.length - this.maxVisible),
      ),
    );
    const visibleRows = this.rows.slice(visibleStart, visibleStart + this.maxVisible);

    for (const [vi, row] of visibleRows.entries()) {
      const index = visibleStart + vi;
      const isSelected = index === this.selectedIndex;
      const isSection = row.status === '__section';

      if (isSection) {
        lines.push(chalk.hex(colors.textMuted)(truncateToWidth(row.label, width, ELLIPSIS)));
        continue;
      }

      if (row.status === '__empty') {
        lines.push(chalk.hex(colors.textMuted)(truncateToWidth('  ' + row.label, width, ELLIPSIS)));
        continue;
      }

      const pointer = isSelected ? SELECT_POINTER : ' ';
      const pointerColor = isSelected ? colors.primary : colors.textDim;
      const labelColor = isSelected ? colors.primary : colors.text;
      const labelStyle = isSelected ? chalk.hex(labelColor).bold : chalk.hex(labelColor);

      let line = chalk.hex(pointerColor)(pointer + ' ') + labelStyle(row.label);

      if (row.description) {
        const descColor = isSelected ? colors.textDim : colors.textMuted;
        const budget = Math.max(8, width - visibleWidth(line) - 2);
        const desc = truncateToWidth(row.description, budget, ELLIPSIS);
        if (desc.length > 0) {
          line += '  ' + chalk.hex(descColor)(desc);
        }
      }

      line = truncateToWidth(line, width, ELLIPSIS);
      lines.push(line);
    }

    lines.push(chalk.hex(colors.primary)('─'.repeat(width)));
    return lines.map((line) => truncateToWidth(line, width, ELLIPSIS));
  }
}
