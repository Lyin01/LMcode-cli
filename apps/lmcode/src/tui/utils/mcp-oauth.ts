import { isIP } from 'node:net';

import {
  MCP_OAUTH_AUTHORIZATION_URL_TOOL_UPDATE,
  type McpOAuthAuthorizationUrlUpdateData,
  type ToolProgressEvent,
  type ToolUpdate,
} from '@lmcode-cli/lmcode-sdk';

import { sanitizeTerminalLine } from './render-text';

export type OpenUrl = (url: string) => void;

const MAX_AUTH_URL_SET_SIZE = 200;

export class McpOAuthAuthorizationUrlOpener {
  private readonly openedAuthorizationUrls = new Set<string>();

  constructor(private readonly openUrl: OpenUrl) {}

  /** Returns the server name if a new authorization URL was opened. */
  handleToolProgress(
    event: Pick<ToolProgressEvent, 'toolCallId' | 'update'>,
  ): { serverName: string } | undefined {
    const update = parseMcpOAuthAuthorizationUrlUpdate(event.update);
    if (update === undefined) return undefined;
    const key = `${event.toolCallId}\0${update.authorizationUrl}`;
    if (this.openedAuthorizationUrls.has(key)) return undefined;
    if (this.openedAuthorizationUrls.size >= MAX_AUTH_URL_SET_SIZE) {
      // Clear oldest half to prevent unbounded growth.
      const entries = [...this.openedAuthorizationUrls];
      for (let i = 0; i < entries.length / 2; i++) {
        this.openedAuthorizationUrls.delete(entries[i]!);
      }
    }
    this.openedAuthorizationUrls.add(key);
    this.openUrl(update.authorizationUrl);
    return { serverName: update.serverName };
  }
}

export function parseMcpOAuthAuthorizationUrlUpdate(
  update: ToolUpdate,
): McpOAuthAuthorizationUrlUpdateData | undefined {
  if (update.kind !== 'custom') return undefined;
  if (update.customKind !== MCP_OAUTH_AUTHORIZATION_URL_TOOL_UPDATE) return undefined;
  const data = update.customData;
  if (!isRecord(data)) return undefined;
  const rawServerName = data['serverName'];
  const authorizationUrl = data['authorizationUrl'];
  if (typeof rawServerName !== 'string' || rawServerName.length === 0) return undefined;
  if (typeof authorizationUrl !== 'string' || authorizationUrl.length === 0) return undefined;
  if (!isPublicHttpsUrl(authorizationUrl)) return undefined;
  const serverName = sanitizeTerminalLine(rawServerName);
  if (serverName.length === 0) return undefined;
  return { serverName, authorizationUrl };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function isBlockedIpv4(ip: string): boolean {
  const parts = ip.split('.').map((part) => Number(part));
  if (parts.length !== 4 || parts.some((n) => !Number.isInteger(n) || n < 0 || n > 255)) {
    return true;
  }
  const [a = 0, b = 0] = parts;
  if (a === 0 || a === 10 || a === 127) return true;
  if (a === 100 && b >= 64 && b <= 127) return true; // CGNAT
  if (a === 169 && b === 254) return true; // link-local / cloud metadata
  if (a === 172 && b >= 16 && b <= 31) return true; // RFC1918
  if (a === 192 && b === 168) return true; // RFC1918
  if (a >= 224) return true; // multicast / reserved
  return false;
}

function parseIpv6Hextets(raw: string): number[] | undefined {
  let body = raw.startsWith('[') && raw.endsWith(']') ? raw.slice(1, -1).toLowerCase() : raw.toLowerCase();
  // Strip zone id if present
  const zoneIdx = body.indexOf('%');
  if (zoneIdx >= 0) body = body.slice(0, zoneIdx);
  // Convert trailing dotted IPv4 (e.g. ::ffff:127.0.0.1) into two hex groups.
  const lastColon = body.lastIndexOf(':');
  if (lastColon >= 0 && body.slice(lastColon + 1).includes('.')) {
    const v4 = body.slice(lastColon + 1);
    const octets = v4.split('.').map((part) => Number(part));
    if (octets.length !== 4 || octets.some((n) => !Number.isInteger(n) || n < 0 || n > 255)) {
      return undefined;
    }
    const hi = ((octets[0]! << 8) | octets[1]!).toString(16);
    const lo = ((octets[2]! << 8) | octets[3]!).toString(16);
    body = `${body.slice(0, lastColon + 1)}${hi}:${lo}`;
  }
  const halves = body.split('::');
  if (halves.length > 2) return undefined;
  const parsePart = (part: string): number[] | undefined => {
    if (part.length === 0) return [];
    const out: number[] = [];
    for (const seg of part.split(':')) {
      if (!/^[0-9a-f]{1,4}$/.test(seg)) return undefined;
      out.push(Number.parseInt(seg, 16));
    }
    return out;
  };
  const left = parsePart(halves[0]!);
  if (!left) return undefined;
  if (halves.length === 1) {
    return left.length === 8 ? left : undefined;
  }
  const right = parsePart(halves[1]!);
  if (!right) return undefined;
  const missing = 8 - left.length - right.length;
  if (missing < 1) return undefined;
  return [...left, ...Array.from({ length: missing }, () => 0), ...right];
}

function isBlockedIpv6(rawHost: string): boolean {
  const h = parseIpv6Hextets(rawHost);
  if (!h) return true;
  const [h0 = 0, h1 = 0, h2 = 0, h3 = 0, h4 = 0, h5 = 0, h6 = 0, h7 = 0] = h;
  const allZeroPrefix = h0 === 0 && h1 === 0 && h2 === 0 && h3 === 0 && h4 === 0;
  // Unspecified :: and loopback ::1
  if (allZeroPrefix && h5 === 0 && h6 === 0 && (h7 === 0 || h7 === 1)) return true;
  // IPv4-mapped ::ffff:0:0/96 and deprecated IPv4-compatible ::/96
  if (allZeroPrefix && (h5 === 0xffff || h5 === 0)) {
    const ipv4 = `${h6 >> 8}.${h6 & 0xff}.${h7 >> 8}.${h7 & 0xff}`;
    return isBlockedIpv4(ipv4);
  }
  // IPv4-translated ::ffff:0:0:0/96
  if (h0 === 0 && h1 === 0 && h2 === 0 && h3 === 0 && h4 === 0xffff && h5 === 0) return true;
  // NAT64 64:ff9b::/96 and 64:ff9b:1::/48
  if (h0 === 0x0064 && h1 === 0xff9b && (h2 === 0x0001 || (h2 === 0 && h3 === 0 && h4 === 0 && h5 === 0))) {
    return true;
  }
  if (h0 === 0x2002 || (h0 === 0x2001 && h1 === 0x0000)) return true; // 6to4 / Teredo
  if (h0 === 0x2001 && h1 === 0x0db8) return true; // documentation
  if (h0 === 0x0100 && h1 === 0 && h2 === 0 && h3 === 0) return true; // discard 100::/64
  if ((h0 & 0xfe00) === 0xfc00) return true; // fc00::/7 ULA
  if ((h0 & 0xffc0) === 0xfe80 || (h0 & 0xffc0) === 0xfec0) return true; // link/site-local
  if ((h0 & 0xff00) === 0xff00) return true; // multicast
  return false;
}

function isPublicHttpsUrl(value: string): boolean {
  if (/[\s\p{Cc}]/u.test(value)) return false;
  try {
    const url = new URL(value);
    if (url.protocol !== 'https:') return false;
    if (url.username.length > 0 || url.password.length > 0) return false;
    const rawHost = url.hostname.toLowerCase();
    const host = rawHost.replace(/\.+$/, '');
    if (host.length === 0) return false;
    if (
      host === 'localhost' ||
      host.endsWith('.localhost') ||
      host.endsWith('.local') ||
      host.endsWith('.internal')
    ) {
      return false;
    }
    const bare = host.startsWith('[') && host.endsWith(']') ? host.slice(1, -1) : host;
    const ipKind = isIP(bare);
    if (ipKind === 4) return !isBlockedIpv4(bare);
    if (ipKind === 6) return !isBlockedIpv6(host);
    // Reject single-label intranet hostnames without a public TLD dot.
    return host.includes('.');
  } catch {
    return false;
  }
}
