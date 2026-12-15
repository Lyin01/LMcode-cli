import { contextBridge, ipcRenderer, webUtils } from 'electron'
import type {
  BackgroundTaskInfo,
  CronJobInfo,
  LmcodeConfig,
  LmcodeConfigPatch,
  McpToolPolicy,
  PermissionMode,
  SessionStatus,
} from '@lmcode-cli/lmcode-sdk'
import type {
  ApprovalRequestPayload,
  ApprovalResponsePayload,
  CompactSessionOutcome,
  DesktopCreateSessionOptions,
  DesktopNotificationPayload,
  InteractionSettledPayload,
  QuestionRequestPayload,
  QuestionResponsePayload,
  SessionEventPayload,
} from '../shared/ipc-types.js'
import type { TerminalOutputPayload } from '../shared/terminal-types.js'
import type {
  DesktopPromptRequest,
  FileAttachmentPreview,
  TextAttachment,
} from '../shared/file-types.js'
import type {
  DesktopMenuCommandPayload,
  DesktopMenuState,
} from '../shared/menu-types.js'
import type { GitDiscardScope, GitHunkActionInput } from '../shared/git-types.js'
import type { ProviderUsageSnapshot } from '../shared/provider-usage-types.js'
import type { RemoteState } from '../shared/remote-types.js'
import type { DesktopUpdateState } from '../shared/update-types.js'

// Custom API exposed as window.lmcodeAPI
const lmcodeAPI = {
  // ── Session management ──────────────────────────────────────────

  createSession: (opts: DesktopCreateSessionOptions) =>
    ipcRenderer.invoke('lmcode:createSession', opts),

  resumeSession: (id: string) =>
    ipcRenderer.invoke('lmcode:resumeSession', id),

  deleteSession: (id: string) =>
    ipcRenderer.invoke('lmcode:deleteSession', id),

  exportSession: (id: string) =>
    ipcRenderer.invoke('lmcode:exportSession', id),

  saveTextFile: (input: { readonly suggestedName: string; readonly content: string }) =>
    ipcRenderer.invoke('lmcode:saveTextFile', input),

  renameSession: (id: string, title: string) =>
    ipcRenderer.invoke('lmcode:renameSession', id, title),

  listSessions: () => ipcRenderer.invoke('lmcode:listSessions'),

  selectWorkDirectory: (initialDirectory?: string) =>
    ipcRenderer.invoke('lmcode:selectWorkDirectory', initialDirectory),

  getNoProjectWorkDir: (): Promise<string> =>
    ipcRenderer.invoke('lmcode:getNoProjectWorkDir'),

  // ── Chat ────────────────────────────────────────────────────────

  sendMessage: (sessionId: string, request: DesktopPromptRequest) =>
    ipcRenderer.invoke('lmcode:sendMessage', sessionId, request),

  steerMessage: (sessionId: string, request: DesktopPromptRequest) =>
    ipcRenderer.invoke('lmcode:steerMessage', sessionId, request),

  cancelResponse: (sessionId: string) =>
    ipcRenderer.invoke('lmcode:cancelResponse', sessionId),

  getSessionHistory: (sessionId: string) =>
    ipcRenderer.invoke('lmcode:getSessionHistory', sessionId),

  getSessionStatus: (sessionId: string): Promise<SessionStatus> =>
    ipcRenderer.invoke('lmcode:getSessionStatus', sessionId),

  // ── Session control ─────────────────────────────────────────────

  setModel: (sessionId: string, model: string) =>
    ipcRenderer.invoke('lmcode:setModel', sessionId, model),

  setThinking: (sessionId: string, level: string) =>
    ipcRenderer.invoke('lmcode:setThinking', sessionId, level),

  setPermission: (sessionId: string, mode: PermissionMode) =>
    ipcRenderer.invoke('lmcode:setPermission', sessionId, mode),

  createGoal: (sessionId: string, objective: string, replace = false) =>
    ipcRenderer.invoke('lmcode:createGoal', sessionId, objective, replace),

  getGoal: (sessionId: string) =>
    ipcRenderer.invoke('lmcode:getGoal', sessionId),

  updateGoalStatus: (
    sessionId: string,
    status: 'active' | 'complete' | 'paused' | 'blocked',
  ) => ipcRenderer.invoke('lmcode:updateGoalStatus', sessionId, status),

  cancelGoal: (sessionId: string) =>
    ipcRenderer.invoke('lmcode:cancelGoal', sessionId),

  setPlanMode: (sessionId: string, enabled: boolean) =>
    ipcRenderer.invoke('lmcode:setPlanMode', sessionId, enabled),

  compactSession: (sessionId: string, instruction?: string): Promise<CompactSessionOutcome> =>
    ipcRenderer.invoke('lmcode:compactSession', sessionId, instruction),

  undoHistory: (sessionId: string, count = 1) =>
    ipcRenderer.invoke('lmcode:undoHistory', sessionId, count),

  closeSession: (sessionId: string) =>
    ipcRenderer.invoke('lmcode:closeSession', sessionId),

  // ── Scheduled automations ──────────────────────────────────────

  listCronJobs: (sessionId: string): Promise<readonly CronJobInfo[]> =>
    ipcRenderer.invoke('lmcode:listCronJobs', sessionId),

  createCronJob: (
    sessionId: string,
    input: {
      readonly cron: string
      readonly prompt: string
      readonly recurring?: boolean | undefined
    },
  ): Promise<CronJobInfo> => ipcRenderer.invoke('lmcode:createCronJob', sessionId, input),

  deleteCronJob: (sessionId: string, id: string): Promise<void> =>
    ipcRenderer.invoke('lmcode:deleteCronJob', sessionId, id),

  listBackgroundTasks: (sessionId: string): Promise<readonly BackgroundTaskInfo[]> =>
    ipcRenderer.invoke('lmcode:listBackgroundTasks', sessionId),

  // ── Skills & MCP ────────────────────────────────────────────────

  listSkills: (sessionId: string) =>
    ipcRenderer.invoke('lmcode:listSkills', sessionId),

  activateSkill: (sessionId: string, name: string, args?: string) =>
    ipcRenderer.invoke('lmcode:activateSkill', sessionId, name, args),

  listMcpServers: (sessionId: string) =>
    ipcRenderer.invoke('lmcode:listMcpServers', sessionId),

  reconnectMcpServer: (sessionId: string, name: string) =>
    ipcRenderer.invoke('lmcode:reconnectMcpServer', sessionId, name),

  addMcpServer: (sessionId: string, name: string, config: Record<string, unknown>) =>
    ipcRenderer.invoke('lmcode:addMcpServer', sessionId, name, config),

  stopMcpServer: (sessionId: string, name: string) =>
    ipcRenderer.invoke('lmcode:stopMcpServer', sessionId, name),

  removeMcpServer: (sessionId: string, name: string) =>
    ipcRenderer.invoke('lmcode:removeMcpServer', sessionId, name),

  setMcpToolPolicy: (sessionId: string, name: string, policy: McpToolPolicy | null) =>
    ipcRenderer.invoke('lmcode:setMcpToolPolicy', sessionId, name, policy),

  // ── Computer use ────────────────────────────────────────────────

  getComputerUseDriver: () => ipcRenderer.invoke('lmcode:getComputerUseDriver'),

  installComputerUseDriver: () => ipcRenderer.invoke('lmcode:installComputerUseDriver'),

  getComputerUseStatus: (sessionId: string) =>
    ipcRenderer.invoke('lmcode:getComputerUseStatus', sessionId),

  setComputerUseEnabled: (sessionId: string, enabled: boolean) =>
    ipcRenderer.invoke('lmcode:setComputerUseEnabled', sessionId, enabled),

  // ── Config ──────────────────────────────────────────────────────

  getConfig: () => ipcRenderer.invoke('lmcode:getConfig'),

  getProviderUsage: (force = false): Promise<ProviderUsageSnapshot> =>
    ipcRenderer.invoke('lmcode:getProviderUsage', force),

  setConfig: (patch: LmcodeConfigPatch) => ipcRenderer.invoke('lmcode:setConfig', patch),

  removeProvider: (providerId: string): Promise<LmcodeConfig> =>
    ipcRenderer.invoke('lmcode:removeProvider', providerId),

  removeModel: (modelId: string): Promise<LmcodeConfig> =>
    ipcRenderer.invoke('lmcode:removeModel', modelId),

  // ── File operations ─────────────────────────────────────────────

  getPathForFile: (file: File): string => webUtils.getPathForFile(file),

  readFileContent: (filePath: string): Promise<TextAttachment> =>
    ipcRenderer.invoke('lmcode:readFileContent', filePath),

  readFileAttachment: (filePath: string): Promise<FileAttachmentPreview> =>
    ipcRenderer.invoke('lmcode:readFileAttachment', filePath),

  readInlineImageAttachment: (
    name: string,
    dataUrl: string,
  ): Promise<FileAttachmentPreview> =>
    ipcRenderer.invoke('lmcode:readInlineImageAttachment', name, dataUrl),

  // ── Git review ─────────────────────────────────────────────────

  getGitSnapshot: (sessionId: string) =>
    ipcRenderer.invoke('lmcode:getGitSnapshot', sessionId),

  getGitFileDiff: (sessionId: string, filePath: string) =>
    ipcRenderer.invoke('lmcode:getGitFileDiff', sessionId, filePath),

  setGitFileStaged: (sessionId: string, filePath: string, staged: boolean) =>
    ipcRenderer.invoke('lmcode:setGitFileStaged', sessionId, filePath, staged),

  setAllGitFilesStaged: (sessionId: string, staged: boolean) =>
    ipcRenderer.invoke('lmcode:setAllGitFilesStaged', sessionId, staged),

  applyGitHunkAction: (sessionId: string, input: GitHunkActionInput) =>
    ipcRenderer.invoke('lmcode:applyGitHunkAction', sessionId, input),

  discardGitFileChanges: (
    sessionId: string,
    filePath: string,
    scope: GitDiscardScope,
  ) => ipcRenderer.invoke('lmcode:discardGitFileChanges', sessionId, filePath, scope),

  discardAllGitChanges: (sessionId: string) =>
    ipcRenderer.invoke('lmcode:discardAllGitChanges', sessionId),

  commitGitChanges: (sessionId: string, message: string) =>
    ipcRenderer.invoke('lmcode:commitGitChanges', sessionId, message),

  listGitWorktrees: (sessionId: string) =>
    ipcRenderer.invoke('lmcode:listGitWorktrees', sessionId),

  createWorktreeHandoff: (sessionId: string, branchName: string) =>
    ipcRenderer.invoke('lmcode:createWorktreeHandoff', sessionId, branchName),

  handoffToWorktree: (sessionId: string, worktreePath: string) =>
    ipcRenderer.invoke('lmcode:handoffToWorktree', sessionId, worktreePath),

  // ── Project terminal ────────────────────────────────────────────

  startTerminal: (sessionId: string) =>
    ipcRenderer.invoke('lmcode:startTerminal', sessionId),

  writeTerminal: (sessionId: string, input: string) =>
    ipcRenderer.invoke('lmcode:writeTerminal', sessionId, input),

  stopTerminal: (sessionId: string) =>
    ipcRenderer.invoke('lmcode:stopTerminal', sessionId),

  // ── Remote service ────────────────────────────────────────────────

  getRemoteState: () => ipcRenderer.invoke('lmcode:getRemoteState'),

  setRemoteEnabled: (enabled: boolean) =>
    ipcRenderer.invoke('lmcode:setRemoteEnabled', enabled),

  setRemotePort: (port: number) =>
    ipcRenderer.invoke('lmcode:setRemotePort', port),

  regenerateRemoteToken: () =>
    ipcRenderer.invoke('lmcode:regenerateRemoteToken'),

  getRemoteFirewallStatus: () =>
    ipcRenderer.invoke('lmcode:getRemoteFirewallStatus'),

  repairRemoteFirewall: () =>
    ipcRenderer.invoke('lmcode:repairRemoteFirewall'),

  onRemoteStateChanged: (callback: (state: RemoteState) => void) => {
    const handler = (_event: Electron.IpcRendererEvent, state: RemoteState) => callback(state)
    ipcRenderer.on('lmcode:remoteStateChanged', handler)
    return () => {
      ipcRenderer.removeListener('lmcode:remoteStateChanged', handler)
    }
  },

  // ── Version & Auto-update ───────────────────────────────────────

  getVersion: () => ipcRenderer.invoke('lmcode:getVersion'),

  getUpdateState: (): Promise<DesktopUpdateState> =>
    ipcRenderer.invoke('lmcode:getUpdateState'),

  downloadUpdate: (): Promise<void> =>
    ipcRenderer.invoke('lmcode:downloadUpdate'),

  installUpdate: (): Promise<void> =>
    ipcRenderer.invoke('lmcode:installUpdate'),

  onUpdateStateChanged: (callback: (state: DesktopUpdateState) => void) => {
    const handler = (_event: Electron.IpcRendererEvent, state: DesktopUpdateState) => callback(state)
    ipcRenderer.on('lmcode:updateStateChanged', handler)
    return () => {
      ipcRenderer.removeListener('lmcode:updateStateChanged', handler)
    }
  },

  // ── Misc ────────────────────────────────────────────────────────

  getHomeDir: () => ipcRenderer.invoke('lmcode:getHomeDir'),

  // 点击对话里的输出文件 / 链接：用系统默认程序打开本地路径，
  // 或把 https 外链交给系统浏览器；右键菜单提供资源管理器定位与 VSCode 打开。

  openPath: (filePath: string): Promise<string> => ipcRenderer.invoke('lmcode:openPath', filePath),

  openExternal: (url: string): Promise<void> => ipcRenderer.invoke('lmcode:openExternal', url),

  showItemInFolder: (filePath: string): Promise<string> =>
    ipcRenderer.invoke('lmcode:showItemInFolder', filePath),

  openInVscode: (filePath: string): Promise<string> =>
    ipcRenderer.invoke('lmcode:openInVscode', filePath),

  // ── Event listeners (main → renderer) ───────────────────────────

  onSessionEvent: (callback: (event: SessionEventPayload) => void) => {
    const handler = (_event: Electron.IpcRendererEvent, data: SessionEventPayload) => callback(data)
    ipcRenderer.on('lmcode:sessionEvent', handler)
    return () => {
      ipcRenderer.removeListener('lmcode:sessionEvent', handler)
    }
  },

  onApprovalRequest: (callback: (data: ApprovalRequestPayload) => void) => {
    const handler = (_event: Electron.IpcRendererEvent, data: ApprovalRequestPayload) => callback(data)
    ipcRenderer.on('lmcode:approvalRequest', handler)
    return () => {
      ipcRenderer.removeListener('lmcode:approvalRequest', handler)
    }
  },

  onQuestionRequest: (callback: (data: QuestionRequestPayload) => void) => {
    const handler = (_event: Electron.IpcRendererEvent, data: QuestionRequestPayload) => callback(data)
    ipcRenderer.on('lmcode:questionRequest', handler)
    return () => {
      ipcRenderer.removeListener('lmcode:questionRequest', handler)
    }
  },

  onInteractionSettled: (callback: (data: InteractionSettledPayload) => void) => {
    const handler = (_event: Electron.IpcRendererEvent, data: InteractionSettledPayload) => callback(data)
    ipcRenderer.on('lmcode:interactionSettled', handler)
    return () => {
      ipcRenderer.removeListener('lmcode:interactionSettled', handler)
    }
  },

  onTerminalOutput: (callback: (data: TerminalOutputPayload) => void) => {
    const handler = (_event: Electron.IpcRendererEvent, data: TerminalOutputPayload) => callback(data)
    ipcRenderer.on('lmcode:terminalOutput', handler)
    return () => {
      ipcRenderer.removeListener('lmcode:terminalOutput', handler)
    }
  },

  // ── Native application menu ────────────────────────────────────

  onMenuCommand: (callback: (data: DesktopMenuCommandPayload) => void) => {
    const handler = (_event: Electron.IpcRendererEvent, data: DesktopMenuCommandPayload) =>
      callback(data)
    ipcRenderer.on('lmcode:menuCommand', handler)
    return () => {
      ipcRenderer.removeListener('lmcode:menuCommand', handler)
    }
  },

  updateMenuState: (state: DesktopMenuState) => {
    ipcRenderer.send('lmcode:updateMenuState', state)
  },

  // ── Desktop notifications ──────────────────────────────────────

  sendDesktopNotification: (payload: DesktopNotificationPayload) => {
    ipcRenderer.send('lmcode:sendNotification', payload)
  },

  // ── Approval / Question responses ───────────────────────────────

  respondApproval: (payload: ApprovalResponsePayload) =>
    ipcRenderer.invoke('lmcode:respondApproval', payload),

  respondQuestion: (payload: QuestionResponsePayload) =>
    ipcRenderer.invoke('lmcode:respondQuestion', payload),

  // ── Memory ──────────────────────────────────────────────────────

  listMemories: () => ipcRenderer.invoke('lmcode:listMemories'),

  searchMemories: (query: string) =>
    ipcRenderer.invoke('lmcode:searchMemories', query),

  deleteMemory: (id: string) =>
    ipcRenderer.invoke('lmcode:deleteMemory', id),

  // ── Background tasks ────────────────────────────────────────────

  stopTask: (sessionId: string, taskId: string) =>
    ipcRenderer.invoke('lmcode:stopTask', sessionId, taskId),

  getTaskOutput: (sessionId: string, taskId: string) =>
    ipcRenderer.invoke('lmcode:getTaskOutput', sessionId, taskId),

  // ── Purge（会话覆盖段 / 规则库 / 技能）──────────────────────────

  purgeStatus: () => ipcRenderer.invoke('lmcode:purgeStatus'),

  purgeSavePrompt: (text: string) =>
    ipcRenderer.invoke('lmcode:purgeSavePrompt', text),

  purgeClearPrompt: () => ipcRenderer.invoke('lmcode:purgeClearPrompt'),

  purgeApply: () => ipcRenderer.invoke('lmcode:purgeApply'),

  purgeRevert: (restore: boolean) =>
    ipcRenderer.invoke('lmcode:purgeRevert', restore),

  purgeSaveRule: (id: string, body: string) =>
    ipcRenderer.invoke('lmcode:purgeSaveRule', id, body),

  purgeSetRuleEnabled: (id: string, enabled: boolean) =>
    ipcRenderer.invoke('lmcode:purgeSetRuleEnabled', id, enabled),

  purgeDeleteRule: (id: string) =>
    ipcRenderer.invoke('lmcode:purgeDeleteRule', id),

  purgeListSkills: () => ipcRenderer.invoke('lmcode:purgeListSkills'),

  purgeListPresets: () => ipcRenderer.invoke('lmcode:purgeListPresets'),

  purgeUsePreset: (id: string, mode: 'replace' | 'append' | 'rule') =>
    ipcRenderer.invoke('lmcode:purgeUsePreset', id, mode),

  purgeSyncBundledSkills: () => ipcRenderer.invoke('lmcode:purgeSyncBundledSkills'),

  purgeImportSkill: () => ipcRenderer.invoke('lmcode:purgeImportSkill'),

  purgeDeleteSkill: (id: string) =>
    ipcRenderer.invoke('lmcode:purgeDeleteSkill', id),

  purgeReveal: () => ipcRenderer.invoke('lmcode:purgeReveal'),

  // ── App control ─────────────────────────────────────────────────

  quit: () => {
    ipcRenderer.send('lmcode:quit')
  },
}

contextBridge.exposeInMainWorld('lmcodeAPI', lmcodeAPI)
