import { readFile } from 'node:fs/promises';
import { homedir } from 'node:os';
import { dirname, isAbsolute, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  LMCODE_PLUGIN_MARKETPLACE_URL,
  LMCODE_PLUGIN_MARKETPLACE_URL_ENV,
} from '#/constant/app';

export const PLUGIN_MARKETPLACE_TIERS = ['official', 'curated'] as const;

export type PluginMarketplaceTier = (typeof PLUGIN_MARKETPLACE_TIERS)[number];

export interface PluginMarketplaceEntry {
  readonly id: string;
  readonly displayName: string;
  readonly source: string;
  readonly tier?: PluginMarketplaceTier;
  readonly version?: string;
  readonly description?: string;
  readonly homepage?: string;
  readonly keywords?: readonly string[];
}

export interface PluginMarketplace {
  readonly source: string;
  readonly version?: string;
  readonly plugins: readonly PluginMarketplaceEntry[];
}

interface MarketplaceLocation {
  readonly raw: string;
  readonly kind: 'remote' | 'local';
  readonly resolved: string;
}

export interface LoadPluginMarketplaceOptions {
  readonly workDir: string;
  readonly source?: string;
  readonly fetchImpl?: typeof fetch;
}

export async function loadPluginMarketplace(
  options: LoadPluginMarketplaceOptions,
): Promise<PluginMarketplace> {
  const location = resolveMarketplaceLocation(
    options.source ?? process.env[LMCODE_PLUGIN_MARKETPLACE_URL_ENV] ?? LMCODE_PLUGIN_MARKETPLACE_URL,
    options.workDir,
  );
  const raw = await readMarketplaceText(location, options.fetchImpl ?? fetch);
  return parsePluginMarketplace(raw, location);
}

export function parsePluginMarketplace(raw: string, location: MarketplaceLocation): PluginMarketplace {
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch (error) {
    throw new Error(`插件市场不是有效的 JSON: ${formatParseError(error)}`, {
      cause: error,
    });
  }

  if (!isRecord(parsed)) {
    throw new TypeError('插件市场必须是一个对象.');
  }
  const rawPlugins = parsed['plugins'];
  if (!Array.isArray(rawPlugins)) {
    throw new TypeError('插件市场必须包含 "plugins" 数组.');
  }

  return {
    source: location.resolved,
    version: stringField(parsed, 'version'),
    plugins: rawPlugins.map((entry, index) => parseMarketplaceEntry(entry, index, location)),
  };
}

const MARKETPLACE_FETCH_TIMEOUT_MS = 15_000;
const MARKETPLACE_MAX_BYTES = 2 * 1024 * 1024;

function resolveMarketplaceLocation(source: string, workDir: string): MarketplaceLocation {
  const trimmed = source.trim();
  if (trimmed.length === 0) {
    throw new Error(`${LMCODE_PLUGIN_MARKETPLACE_URL_ENV} 不能为空.`);
  }
  if (trimmed.startsWith('https://')) {
    return { raw: trimmed, kind: 'remote', resolved: trimmed };
  }
  if (trimmed.startsWith('http://')) {
    throw new Error('远程插件市场必须使用 HTTPS URL.');
  }
  if (trimmed.startsWith('file://')) {
    const path = fileURLToPath(trimmed);
    return { raw: trimmed, kind: 'local', resolved: path };
  }
  return { raw: trimmed, kind: 'local', resolved: resolveLocalPath(trimmed, workDir) };
}

async function readMarketplaceText(
  location: MarketplaceLocation,
  fetchImpl: typeof fetch,
): Promise<string> {
  if (location.kind === 'local') {
    return readFile(location.resolved, 'utf8');
  }
  const response =
    fetchImpl === fetch
      ? await fetchImpl(location.resolved, {
          signal: AbortSignal.timeout(MARKETPLACE_FETCH_TIMEOUT_MS),
        })
      : await fetchImpl(location.resolved);
  if (!response.ok) {
    throw new Error(`插件市场返回 HTTP ${response.status}`);
  }
  const contentLengthRaw = response.headers?.get?.('content-length');
  if (contentLengthRaw !== null && contentLengthRaw !== undefined) {
    const cl = Number(contentLengthRaw);
    if (Number.isFinite(cl) && cl > MARKETPLACE_MAX_BYTES) {
      throw new Error(`插件市场响应过大 (${String(cl)} bytes).`);
    }
  }
  const text = await response.text();
  if (Buffer.byteLength(text, 'utf8') > MARKETPLACE_MAX_BYTES) {
    throw new Error(`插件市场响应过大 (exceeds ${String(MARKETPLACE_MAX_BYTES)} bytes).`);
  }
  return text;
}

function parseMarketplaceEntry(
  value: unknown,
  index: number,
  location: MarketplaceLocation,
): PluginMarketplaceEntry {
  if (!isRecord(value)) {
    throw new TypeError(`插件市场条目 ${index + 1} 必须是一个对象.`);
  }
  const id = requiredString(value, 'id', index);
  const source = stringField(value, 'source') ??
    stringField(value, 'url') ??
    stringField(value, 'downloadUrl');
  if (source === undefined) {
    throw new Error(`插件市场条目 ${id} 必须定义 "source".`);
  }
  return {
    id,
    displayName: stringField(value, 'displayName') ?? stringField(value, 'name') ?? id,
    source: resolveEntrySource(source, location),
    tier: parseMarketplaceTier(value, id),
    version: stringField(value, 'version'),
    description: stringField(value, 'description') ?? stringField(value, 'shortDescription'),
    homepage: stringField(value, 'homepage') ?? stringField(value, 'websiteURL'),
    keywords: stringArrayField(value, 'keywords'),
  };
}

function parseMarketplaceTier(
  value: Record<string, unknown>,
  id: string,
): PluginMarketplaceTier | undefined {
  const raw = value['tier'];
  if (raw === undefined) return undefined;
  if (typeof raw !== 'string') {
    throw new TypeError(`插件市场条目 ${id} "tier" 必须是字符串.`);
  }
  const tier = raw.trim();
  if (tier.length === 0) return undefined;
  if ((PLUGIN_MARKETPLACE_TIERS as readonly string[]).includes(tier)) {
    return tier as PluginMarketplaceTier;
  }
  throw new Error(
    `插件市场条目 ${id} "tier" 必须是以下之一: ${PLUGIN_MARKETPLACE_TIERS.join(', ')}.`,
  );
}

function resolveEntrySource(source: string, location: MarketplaceLocation): string {
  const trimmed = source.trim();
  if (location.kind === 'remote') {
    if (
      trimmed.startsWith('file://') ||
      trimmed.startsWith('http://') ||
      trimmed.startsWith('~/') ||
      trimmed === '~' ||
      trimmed.startsWith('\\\\') ||
      /^[A-Za-z]:[\\/]/.test(trimmed) ||
      isAbsolute(trimmed)
    ) {
      throw new Error(`远程插件市场条目不能指向本地、UNC 或非 HTTPS 来源: ${trimmed}`);
    }
    const resolved = new URL(trimmed, location.resolved);
    if (resolved.protocol !== 'https:') {
      throw new Error(`远程插件市场条目必须使用 HTTPS URL: ${resolved.toString()}`);
    }
    return resolved.toString();
  }
  if (
    trimmed.startsWith('http://') ||
    trimmed.startsWith('https://') ||
    trimmed.startsWith('~/') ||
    trimmed === '~' ||
    isAbsolute(trimmed)
  ) {
    return trimmed;
  }
  if (trimmed.startsWith('file://')) return fileURLToPath(trimmed);
  return resolve(dirname(location.resolved), trimmed);
}

function resolveLocalPath(input: string, workDir: string): string {
  if (input === '~') return homedir();
  if (input.startsWith('~/')) return join(homedir(), input.slice(2));
  return isAbsolute(input) ? input : resolve(workDir, input);
}

function requiredString(value: Record<string, unknown>, field: string, index: number): string {
  const result = stringField(value, field);
  if (result === undefined) {
    throw new Error(`插件市场条目 ${index + 1} 必须定义 "${field}".`);
  }
  return result;
}

function stringField(value: Record<string, unknown>, field: string): string | undefined {
  const raw = value[field];
  if (typeof raw !== 'string') return undefined;
  const trimmed = raw.trim();
  return trimmed.length > 0 ? trimmed : undefined;
}

function stringArrayField(
  value: Record<string, unknown>,
  field: string,
): readonly string[] | undefined {
  const raw = value[field];
  if (!Array.isArray(raw)) return undefined;
  const out = raw
    .filter((item): item is string => typeof item === 'string')
    .map((item) => item.trim())
    .filter((item) => item.length > 0);
  return out.length > 0 ? out : undefined;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function formatParseError(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
