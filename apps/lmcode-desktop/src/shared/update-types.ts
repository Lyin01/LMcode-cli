export type DesktopUpdatePhase =
  | 'idle'
  | 'checking'
  | 'available'
  | 'downloading'
  | 'ready'
  | 'up-to-date'
  | 'error'

export interface DesktopUpdateState {
  readonly phase: DesktopUpdatePhase
  readonly version?: string
  readonly percent?: number
  readonly error?: string
  readonly manual?: boolean
}
