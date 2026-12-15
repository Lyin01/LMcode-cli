import type { Event, PermissionMode } from '@lmcode-cli/lmcode-sdk'
import type { DocumentSourceFormat } from '../../shared/file-types'
import type { ThinkingEffort } from '@/lib/thinking'

export type {
  ApprovalRequestPayload,
  ApprovalResponsePayload,
  InteractionSettledPayload,
  PendingInteraction,
  QuestionRequestPayload,
  QuestionResponsePayload,
  SessionEventPayload,
} from '../../shared/ipc-types'

export type WorkEntry =
  | {
      readonly kind: 'thinking'
      readonly id: string
      readonly text: string
      readonly state: 'streaming' | 'complete'
    }
  | {
      readonly kind: 'tool'
      readonly toolCallId: string
    }

export type TimelineSegment =
  | {
      readonly kind: 'work'
      readonly id: string
      readonly entries: readonly WorkEntry[]
      readonly startedAt?: number
      readonly endedAt?: number
    }
  | {
      readonly kind: 'text'
      readonly id: string
      readonly text: string
    }

export interface Message {
  id: string
  role: 'user' | 'assistant' | 'system' | 'tool'
  content: string
  timestamp: number
  thinking?: string
  thinkingState?: 'streaming' | 'complete' | 'hidden'
  toolCalls?: ToolCallInfo[]
  /** Chronological work/text segments mirroring Antigravity's interleaved workflow timeline. */
  segments?: TimelineSegment[]
  /** Visual flavor for system notices: an error (red) or a neutral notice. */
  variant?: 'error' | 'notice'
  attachments?: readonly UserAttachment[]
}

export interface UserAttachment {
  readonly id: string
  readonly kind: 'text' | 'image'
  readonly name: string
  readonly filePath?: string
  readonly sizeBytes?: number
  readonly truncated?: boolean
  readonly previewUrl?: string
  /** Set when content or rasterized pages came from an Excel/Word/PDF document. */
  readonly sourceFormat?: DocumentSourceFormat
  /** Total page count when a scanned PDF was rasterized into page images. */
  readonly pageCount?: number
  /** Rendered page count when a scanned PDF was capped by page/size budget. */
  readonly renderedPageCount?: number
}

export interface ToolCallInfo {
  id: string
  toolName: string
  args: string
  status: 'pending' | 'running' | 'completed' | 'failed'
  result?: string
  /**
   * Image parts carried by the tool result (a computer-use screenshot, for
   * example). Kept beside `result` instead of inside it: serializing these
   * into the text would put hundreds of kilobytes of base64 in the card.
   */
  resultImages?: string[]
  progress?: string
  /** 工具调用开始时间（tool.call.started 事件），用于耗时显示。 */
  startedAt?: number
  /** 工具调用结束时间（tool.result 事件）。 */
  endedAt?: number
}

export interface TokenUsageSummary {
  readonly inputTokens: number
  readonly outputTokens: number
  readonly cacheReadTokens: number
  readonly cacheWriteTokens: number
}

export interface SessionInfo {
  id: string
  title?: string
  workDir: string
  createdAt: number
  updatedAt: number
  /** 最近一次用户提问，用于侧栏搜索。 */
  lastPrompt?: string
  model?: string
  thinkingLevel: ThinkingEffort
  permission: PermissionMode
  contextTokens: number
  maxContextTokens: number
  usage?: TokenUsageSummary
  isStreaming: boolean
}

export interface QueuedUserMessage {
  readonly id: string
  readonly text: string
  readonly createdAt: number
  readonly attachments: readonly UserAttachment[]
}

export type AgentEvent = Event
