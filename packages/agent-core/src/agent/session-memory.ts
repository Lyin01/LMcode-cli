interface ToolExecutionEvent {
  type: 'tool_execution';
  toolName: string;
  argsSummary: string;
  isError: boolean;
  timestamp: number;
  step: number;
  sequence: number;
}

interface ErrorEvent {
  type: 'error';
  message: string;
  isError: true;
  timestamp: number;
  step: number;
  sequence: number;
}

type SessionEvent = ToolExecutionEvent | ErrorEvent;

const MAX_EVENTS = 50;
const MAX_SUMMARY_LENGTH = 1500;

/**
 * In-memory session running notes.
 *
 * Tracks tool executions and errors during the current session so a brief
 * summary can be injected after compaction, preventing the model from losing
 * its bearings when detailed conversation history is compressed away.
 */
export class SessionMemory {
  private events: SessionEvent[] = [];
  private nextSequence = 0;
  private lastInjectedSequence = -1;
  private postCompactionPending = false;

  /** Record a tool execution (success or failure). */
  recordToolExecution(
    toolName: string,
    argsSummary: string,
    isError: boolean,
    step: number,
  ): void {
    this.events.push({
      type: 'tool_execution',
      toolName,
      argsSummary,
      isError,
      timestamp: Date.now(),
      step,
      sequence: this.nextSequence++,
    });
    // Keep bounded to prevent unbounded growth
    if (this.events.length > MAX_EVENTS) {
      this.events = this.events.slice(-MAX_EVENTS);
    }
  }

  /** Record a session-level error. */
  recordError(message: string, step: number): void {
    this.events.push({
      type: 'error',
      message,
      isError: true,
      timestamp: Date.now(),
      step,
      sequence: this.nextSequence++,
    });
    if (this.events.length > MAX_EVENTS) {
      this.events = this.events.slice(-MAX_EVENTS);
    }
  }

  /**
   * Called after context compaction so the next step receives a fresh summary
   * of recent activity even if those events were already injected before
   * compaction stripped the detailed conversation history.
   */
  markCompacted(): void {
    if (this.events.length > 0) {
      this.postCompactionPending = true;
    }
  }

  /**
   * Consume a pending post-compaction summary (returns empty string if no
   * compaction occurred since the last summary).
   */
  consumePostCompactionSummary(): string {
    if (!this.postCompactionPending) return '';
    this.postCompactionPending = false;
    this.lastInjectedSequence =
      this.events[this.events.length - 1]?.sequence ?? this.lastInjectedSequence;
    return this.formatEvents(this.events);
  }

  /** Non-mutating recap of recent session activity (used on session close). */
  getFullRecap(): string {
    return this.formatEvents(this.events);
  }

  /** Build a markdown summary of recent activity since the last injection. */
  getSessionSummary(): string {
    const newEvents = this.events.filter(
      (event) => event.sequence > this.lastInjectedSequence,
    );
    if (newEvents.length === 0) return '';

    this.postCompactionPending = false;
    this.lastInjectedSequence =
      this.events[this.events.length - 1]?.sequence ?? this.lastInjectedSequence;

    return this.formatEvents(newEvents);
  }

  private formatEvents(source: readonly SessionEvent[]): string {
    const errors = source.filter((e): e is ErrorEvent => e.type === 'error').slice(-5);
    const toolExecs = source
      .filter((e): e is ToolExecutionEvent => e.type === 'tool_execution')
      .slice(-10);

    if (toolExecs.length === 0 && errors.length === 0) return '';

    const lines: string[] = ['## 当前会话状态', ''];

    if (errors.length > 0) {
      lines.push('### 最近错误', '');
      for (const e of errors) {
        lines.push(`- ${e.message}`);
      }
      lines.push('');
    }

    if (toolExecs.length > 0) {
      lines.push('### 最近操作', '');
      for (const e of toolExecs) {
        const status = e.isError ? '❌ 失败' : '✅';
        const file = e.argsSummary ? ` — ${e.argsSummary}` : '';
        lines.push(`- ${status} ${e.toolName}${file}`);
      }
      lines.push('');
    }

    const joined = lines.join('\n');
    return joined.length > MAX_SUMMARY_LENGTH
      ? joined.slice(0, MAX_SUMMARY_LENGTH - 3) + '...'
      : joined;
  }

  /** Reset for a new session. */
  clear(): void {
    this.events.length = 0;
    this.nextSequence = 0;
    this.lastInjectedSequence = -1;
    this.postCompactionPending = false;
  }
}
