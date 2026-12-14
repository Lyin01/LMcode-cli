import { readFileSync, renameSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'

export interface PersistedWindowState {
  readonly x?: number
  readonly y?: number
  readonly width: number
  readonly height: number
  readonly isMaximized: boolean
}

export interface DisplayWorkArea {
  readonly x: number
  readonly y: number
  readonly width: number
  readonly height: number
}

const DEFAULT_WIDTH = 1400
const DEFAULT_HEIGHT = 900
const MIN_WIDTH = 1000
const MIN_HEIGHT = 700
const WINDOW_STATE_FILENAME = 'window-state.json'

function isFiniteInt(value: unknown): value is number {
  return typeof value === 'number' && Number.isFinite(value)
}

function overlapsDisplay(
  bounds: { x: number; y: number; width: number; height: number },
  area: DisplayWorkArea,
): boolean {
  const overlapX = Math.min(bounds.x + bounds.width, area.x + area.width) - Math.max(bounds.x, area.x)
  const overlapY = Math.min(bounds.y + bounds.height, area.y + area.height) - Math.max(bounds.y, area.y)
  return overlapX >= 120 && overlapY >= 80
}

export function validateWindowState(
  raw: unknown,
  workAreas: readonly DisplayWorkArea[],
): PersistedWindowState {
  const fallback: PersistedWindowState = {
    width: DEFAULT_WIDTH,
    height: DEFAULT_HEIGHT,
    isMaximized: false,
  }
  if (typeof raw !== 'object' || raw === null || Array.isArray(raw)) {
    return fallback
  }
  const record = raw as Record<string, unknown>
  const width = isFiniteInt(record['width']) ? Math.max(MIN_WIDTH, Math.round(record['width'])) : DEFAULT_WIDTH
  const height = isFiniteInt(record['height']) ? Math.max(MIN_HEIGHT, Math.round(record['height'])) : DEFAULT_HEIGHT
  const isMaximized = record['isMaximized'] === true
  const x = isFiniteInt(record['x']) ? Math.round(record['x']) : undefined
  const y = isFiniteInt(record['y']) ? Math.round(record['y']) : undefined

  if (x === undefined || y === undefined || workAreas.length === 0) {
    return { width, height, isMaximized }
  }

  const candidate = { x, y, width, height }
  const matchedArea = workAreas.find((area) => overlapsDisplay(candidate, area))
  if (matchedArea !== undefined) {
    const clampedWidth = Math.min(width, Math.max(MIN_WIDTH, matchedArea.width))
    const clampedHeight = Math.min(height, Math.max(MIN_HEIGHT, matchedArea.height))
    const clampedX = Math.max(
      matchedArea.x - clampedWidth + 120,
      Math.min(x, matchedArea.x + matchedArea.width - 120),
    )
    const clampedY = Math.max(
      matchedArea.y,
      Math.min(y, matchedArea.y + matchedArea.height - 80),
    )
    return {
      x: clampedX,
      y: clampedY,
      width: clampedWidth,
      height: clampedHeight,
      isMaximized,
    }
  }

  // Saved position fell off all currently connected displays (e.g. unplugged
  // external monitor): keep size clamped to primary work area and let Electron center it.
  const primary = workAreas[0]!
  return {
    width: Math.min(width, Math.max(MIN_WIDTH, primary.width)),
    height: Math.min(height, Math.max(MIN_HEIGHT, primary.height)),
    isMaximized,
  }
}

export function loadPersistedWindowState(
  userDataDir: string,
  workAreas: readonly DisplayWorkArea[],
): PersistedWindowState {
  try {
    const raw = readFileSync(join(userDataDir, WINDOW_STATE_FILENAME), 'utf-8')
    return validateWindowState(JSON.parse(raw), workAreas)
  } catch {
    return validateWindowState(null, workAreas)
  }
}

export function savePersistedWindowState(
  userDataDir: string,
  state: PersistedWindowState,
): void {
  const target = join(userDataDir, WINDOW_STATE_FILENAME)
  const tmp = `${target}.${String(process.pid)}.tmp`
  try {
    writeFileSync(tmp, JSON.stringify(state, null, 2), 'utf-8')
    renameSync(tmp, target)
  } catch {
    // Best-effort persistence: never disrupt window resize/close.
  }
}
