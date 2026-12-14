import type { Component, Focusable } from '@earendil-works/pi-tui';
import type {
  LmcodeHarness,
  Session,
} from '@lmcode-cli/lmcode-sdk';
import { MemoryMemoStore, type MemoryMemoSummary } from '@lmcode/memory';
import { getDataDir } from '#/utils/paths';
import type { TUIState } from '../tui-state';
import type { LivePaneState } from '../types';
import { ApprovalPanelComponent, type ApprovalPanelResponse } from '../components/dialogs/approval-panel';
import { ApprovalPreviewViewer, type ApprovalPreviewBlock } from '../components/dialogs/approval-preview';
import { HelpPanelComponent, type HelpPanelCommand } from '../components/dialogs/help-panel';
import { MemoryPickerComponent } from '../components/dialogs/memory-picker';
import { SessionPickerComponent, type SessionRow } from '../components/dialogs/session-picker';
import { QuestionDialogComponent } from '../components/dialogs/question-dialog';
import { formatMemoryMemoForInjection } from '../commands/memory';
import { notifyTerminalOnce } from '../utils/terminal-notification';
import { adaptPanelResponse } from '../reverse-rpc/approval/adapter';
import type { ApprovalController } from '../reverse-rpc/approval/controller';
import type { QuestionController } from '../reverse-rpc/question/controller';
import type { ApprovalPanelData, QuestionPanelData } from '../reverse-rpc/types';

export interface DialogManagerHost {
  readonly state: TUIState;
  readonly approvalController: ApprovalController;
  readonly questionController: QuestionController;
  readonly harness: LmcodeHarness;

  showError(message: string): void;
  showStatus(message: string, color?: string): void;
  sendNormalUserInput(text: string): void;
  resumeSession(sessionId: string): Promise<boolean>;
  switchToSession(session: Session, message: string): Promise<void>;
  deleteSession(sessionId: string): Promise<void>;
  fetchSessions(): Promise<void>;
  getSessions(): SessionRow[];
  getIsLoadingSessions(): boolean;
  getCurrentSessionId(): string;
  getCurrentWorkDir(): string;
  toggleToolOutputExpansion(): void;
  togglePlanExpansion(): void;
  patchLivePane(patch: Partial<LivePaneState>): void;
  readonly tasksBrowserController: { close(): void };
}

/**
 * Encapsulates all dialog / picker / panel operations.
 */
export class DialogManager {
  private activeApprovalPanel: ApprovalPanelComponent | undefined;
  private readonly memoryStore = new MemoryMemoStore(getDataDir());
  private approvalPreview:
    | {
        component: ApprovalPreviewViewer;
        savedChildren: readonly Component[];
        panel: ApprovalPanelComponent;
      }
    | undefined;
  private suspendedDialog:
    | {
        activeDialog: TUIState['activeDialog'];
        children: readonly Component[];
      }
    | undefined;

  constructor(private readonly host: DialogManagerHost) {}

  async dispose(): Promise<void> {
    await this.memoryStore.close();
  }

  // =========================================================================
  // Editor replacement primitives
  // =========================================================================
  private mountEditorReplacement(panel: Component & Focusable): void {
    const outgoing = this.host.state.editorContainer.children[0] as
      | (Component & { cleanup?: () => void })
      | undefined;
    if (outgoing !== undefined && outgoing !== panel) outgoing.cleanup?.();
    this.host.state.editorContainer.clear();
    this.host.state.editorContainer.addChild(panel);
    this.host.state.ui.setFocus(panel);
    this.host.state.ui.requestRender();
  }

  private restoreEditor(): void {
    const outgoing = this.host.state.editorContainer.children[0] as
      | (Component & { cleanup?: () => void })
      | undefined;
    if (outgoing !== undefined && outgoing !== this.host.state.editor) outgoing.cleanup?.();
    this.host.state.editorContainer.clear();
    this.host.state.editorContainer.addChild(this.host.state.editor);
    this.host.state.ui.setFocus(this.host.state.editor);
    this.host.state.ui.requestRender();
  }

  /**
   * Capture the dialog currently occupying the editor container so a modal
   * approval/question panel can restore it afterwards. A fullscreen overlay
   * (tasks browser) owns the UI tree outright — mounting into the detached
   * editor container would leave the panel invisible and the agent waiting
   * forever, so it is closed first.
   */
  private suspendCurrentDialog(): void {
    if (this.suspendedDialog !== undefined) return;
    if (this.host.state.tasksBrowser !== undefined) {
      this.host.tasksBrowserController.close();
    }
    this.suspendedDialog = {
      activeDialog: this.host.state.activeDialog,
      children: [...this.host.state.editorContainer.children],
    };
  }

  private resumeSuspendedDialog(): void {
    const suspended = this.suspendedDialog;
    this.suspendedDialog = undefined;
    if (suspended === undefined) {
      this.restoreEditor();
      return;
    }
    this.host.state.activeDialog = suspended.activeDialog;
    this.host.state.editorContainer.clear();
    for (const child of suspended.children) {
      this.host.state.editorContainer.addChild(child);
    }
    const focusTarget = (suspended.children[0] ??
      this.host.state.editor) as Component & Focusable;
    this.host.state.ui.setFocus(focusTarget);
    this.host.state.ui.requestRender();
  }

  // =========================================================================
  // Help panel
  // =========================================================================
  showHelpPanel(commands: readonly HelpPanelCommand[]): void {
    this.host.state.activeDialog = 'help';
    this.mountEditorReplacement(
      new HelpPanelComponent({
        commands,
        colors: this.host.state.theme.colors,
        onClose: () => {
          this.hideHelpPanel();
        },
      }),
    );
  }

  hideHelpPanel(): void {
    this.host.state.activeDialog = null;
    this.restoreEditor();
  }

  // =========================================================================
  // Session picker
  // =========================================================================
  async showSessionPicker(): Promise<void> {
    await this.host.fetchSessions();
    this.host.state.activeDialog = 'session-picker';
    this.mountSessionPicker(() => {
      this.host.state.activeDialog = null;
      this.restoreEditor();
    });
  }

  hideSessionPicker(): void {
    this.host.state.activeDialog = null;
    this.restoreEditor();
  }

  private mountSessionPicker(onCancel: () => void): void {
    this.mountEditorReplacement(
      new SessionPickerComponent({
        sessions: this.host.getSessions(),
        loading: this.host.getIsLoadingSessions(),
        currentSessionId: this.host.getCurrentSessionId(),
        colors: this.host.state.theme.colors,
        onSelect: (pickerId: string) => {
          const row = this.host.getSessions().find((s) => s.id === pickerId);
          const isCc = row?.metadata?.['source'] === 'cc-connect';
          const realId = isCc ? (row!.metadata!['agentSessionId'] as string) : pickerId;

          void this.host.resumeSession(realId).then(async (switched) => {
            if (switched) {
              this.hideSessionPicker();
              return;
            }
            if (isCc) {
              try {
                const session = await this.host.harness.createSession({
                  id: realId,
                  workDir: this.host.getCurrentWorkDir(),
                  model: this.host.state.appState.model,
                  permission: this.host.state.appState.permissionMode,
                });
                if (session) {
                  await this.host.switchToSession(session, `已连接 CC 会话 (${session.id})。`);
                  this.hideSessionPicker();
                }
              } catch {
                this.host.showError(`创建会话失败`);
              }
            }
          }).catch((error: unknown) => {
            const detail = error instanceof Error ? error.message : String(error);
            this.host.showError(`恢复会话失败：${detail}`);
          });
        },
        onCancel,
        onDelete: (sessionId: string) => {
          const row = this.host.getSessions().find((s) => s.id === sessionId);
          if (row?.metadata?.['source'] === 'cc-connect') {
            this.host.showStatus('CC 会话由 cc-connect 管理，请在聊天通道中操作。');
            return;
          }
          void this.host.deleteSession(sessionId).then(async () => {
            await this.host.fetchSessions();
            if (this.host.getSessions().length === 0) {
              this.hideSessionPicker();
            } else if (this.host.state.activeDialog === 'session-picker') {
              this.mountSessionPicker(onCancel);
            }
          }).catch((error: unknown) => {
            const detail = error instanceof Error ? error.message : String(error);
            this.host.showError(`删除会话失败：${detail}`);
          });
        },
      }),
    );
  }

  // =========================================================================
  // Memory picker
  // =========================================================================
  showMemoryPicker(
    preloadedMemos?: MemoryMemoSummary[],
    preloadedTotal?: number,
  ): void {
    const hasData = preloadedMemos !== undefined;
    const memos = preloadedMemos ?? [];
    const total = preloadedTotal ?? 0;

    if (!hasData) {
      void (async () => {
        try {
          await this.memoryStore.init();
          const result = await this.memoryStore.list({ limit: 50 });
          if (this.host.state.activeDialog === 'memory-picker') {
            this.showMemoryPicker(result.memos, result.total);
          }
        } catch {
          if (this.host.state.activeDialog === 'memory-picker') {
            this.showMemoryPicker([], 0);
            this.host.showError('加载记忆失败。');
          }
        }
      })();
    }

    this.host.state.activeDialog = 'memory-picker';
    this.mountEditorReplacement(
      new MemoryPickerComponent({
        store: this.memoryStore,
        memos,
        total,
        loading: !hasData,
        colors: this.host.state.theme.colors,
        ui: this.host.state.ui,
        onCancel: () => {
          this.host.state.activeDialog = null;
          this.restoreEditor();
        },
        onInject: (memo) => {
          this.host.sendNormalUserInput(formatMemoryMemoForInjection(memo));
          this.host.showStatus(`已注入备忘录 #${memo.id}`);
          this.host.state.activeDialog = null;
          this.restoreEditor();
        },
      }),
    );
  }

  hideMemoryPicker(): void {
    this.host.state.activeDialog = null;
    this.restoreEditor();
  }

  // =========================================================================
  // Approval panel
  // =========================================================================
  showApprovalPanel(payload: ApprovalPanelData): void {
    this.suspendCurrentDialog();
    this.host.patchLivePane({ pendingApproval: { data: payload } });
    notifyTerminalOnce(this.host.state, `approval:${payload.id}`, {
      title: 'LMcode 需要审批',
      body: payload.tool_name,
    });
    const panel = new ApprovalPanelComponent(
      { data: payload },
      (response: ApprovalPanelResponse) => {
        this.host.approvalController.respond(adaptPanelResponse(response));
      },
      this.host.state.theme.colors,
      () => {
        this.host.toggleToolOutputExpansion();
      },
      () => {
        this.host.togglePlanExpansion();
      },
      (block) => {
        this.openApprovalPreview(panel, block);
      },
    );
    this.activeApprovalPanel = panel;
    this.mountEditorReplacement(panel);
  }

  hideApprovalPanel(): void {
    if (this.approvalPreview !== undefined) {
      this.closeApprovalPreview();
    }
    this.activeApprovalPanel = undefined;
    this.host.patchLivePane({ pendingApproval: null });
    this.resumeSuspendedDialog();
  }

  private openApprovalPreview(panel: ApprovalPanelComponent, block: ApprovalPreviewBlock): void {
    if (this.approvalPreview !== undefined) return;
    const savedChildren = [...this.host.state.ui.children];
    const viewer = new ApprovalPreviewViewer(
      {
        block,
        colors: this.host.state.theme.colors,
        onClose: () => {
          this.closeApprovalPreview();
        },
      },
      this.host.state.terminal,
    );
    this.host.state.ui.clear();
    this.host.state.ui.addChild(viewer);
    this.host.state.ui.setFocus(viewer);
    this.host.state.ui.requestRender(true);
    this.approvalPreview = { component: viewer, savedChildren, panel };
  }

  private closeApprovalPreview(): void {
    const preview = this.approvalPreview;
    if (preview === undefined) return;
    this.approvalPreview = undefined;
    this.host.state.ui.clear();
    for (const child of preview.savedChildren) {
      this.host.state.ui.addChild(child);
    }
    this.host.state.ui.setFocus(preview.panel);
    this.host.state.ui.requestRender(true);
  }

  // =========================================================================
  // Question dialog
  // =========================================================================
  showQuestionDialog(payload: QuestionPanelData): void {
    this.suspendCurrentDialog();
    this.host.patchLivePane({ pendingQuestion: { data: payload } });
    notifyTerminalOnce(this.host.state, `question:${payload.id}`, {
      title: 'LMcode 需要您的回答',
      body: payload.questions[0]?.question,
    });
    const dialog = new QuestionDialogComponent(
      { data: payload },
      (response) => {
        this.host.questionController.respond(response);
      },
      this.host.state.theme.colors,
      undefined,
      () => {
        this.host.toggleToolOutputExpansion();
      },
      () => {
        this.host.togglePlanExpansion();
      },
    );
    this.mountEditorReplacement(dialog);
  }

  hideQuestionDialog(): void {
    this.host.patchLivePane({ pendingQuestion: null });
    this.resumeSuspendedDialog();
  }

}
