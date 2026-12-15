import type { ParsedSlashInput } from './types';

export function parseSlashInput(input: string): ParsedSlashInput | null {
  const normalized = input.trimStart();
  if (!normalized.startsWith('/')) return null;
  const trimmed = normalized.slice(1).trim();
  if (trimmed.length === 0) return null;
  const wsMatch = /\s/.exec(trimmed);
  const name = wsMatch === null ? trimmed : trimmed.slice(0, wsMatch.index);
  const args = wsMatch === null ? '' : trimmed.slice(wsMatch.index).trim();
  if (name.includes('/')) return null;
  return { name, args };
}
