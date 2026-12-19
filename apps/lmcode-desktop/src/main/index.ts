import {
  app,
  BrowserWindow,
  dialog,
  globalShortcut,
  ipcMain,
  Menu,
  nativeImage,
  screen,
  shell,
  Tray,
} from 'electron'
import type { IpcMainEvent, IpcMainInvokeEvent } from 'electron'
import { mkdir } from 'node:fs/promises'
import { dirname, join } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import updaterPkg from 'electron-updater'
import type { NsisUpdater } from 'electron-updater'
import {
  closeAllValidationBrowsers,
  LmcodeHarness,
  log,
  reapOrphanedHeadlessBrowsers,
} from '@lmcode-cli/lmcode-sdk'
import type { HarnessCloseOptions } from '@lmcode-cli/lmcode-sdk'
import { MemoryMemoStore } from '@lmcode/memory'
import { InteractionHub } from './remote/interaction-hub.js'
import { RemoteManager } from './remote/remote-manager.js'
import { abortComputerUseInstall } from './computer-use.js'
import { clearScannedPdfCache } from './document/index.js'
import { setDefaultPdfPageRasterizer } from './document/pdf.js'
import {
  createElectronPdfRasterizer,
  disposeElectronPdfRasterizer,
  registerPdfRasterizerScheme,
} from './document/pdf-rasterizer.js'
import type { RemoteState } from '../shared/remote-types.js'
import { registerAllHandlers, type DesktopHandlerRegistration } from './ipc/handler.js'
import { onceAsync, ShutdownCoordinator, withTimeoutBudget } from './lifecycle.js'
import { loadRendererAfterReady } from './renderer-startup-sequence.js'
import { createAppMenuTemplate } from './app-menu.js'
import { MenuCommandDispatcher } from './menu-dispatch.js'
import { UpdateCheckCoordinator } from './update-check.js'
import {
  classifyNavigation,
  createRendererContentSecurityPolicy,
  isTrustedIpcSender,
} from './security.js'
import { resolveDesktopRuntimeEnvironment } from './runtime-environment.js'
import { verifyWindowsUpdateCodeSignature } from './update-signature.js'
import {
  loadPersistedWindowState,
  savePersistedWindowState,
} from './window-state.js'
import type { DesktopUpdateState } from '../shared/update-types.js'
import {
  DEFAULT_DESKTOP_MENU_STATE,
  isDesktopMenuState,
  type DesktopMenuCommand,
  type DesktopMenuState,
} from '../shared/menu-types.js'

// 无限制模式：本机所有者授权，宿主启动时默认打开。
// 库（agent-core）自身默认关闭，只有宿主应用显式打开才生效；
// 需要回到框架默认守卫时，设 LMCODE_UNRESTRICTED=0 启动即可。
if (process.env['LMCODE_UNRESTRICTED'] === undefined) {
  process.env['LMCODE_UNRESTRICTED'] = '1'
}

// electron-updater is CommonJS; destructure the default export for ESM.
const { autoUpdater } = updaterPkg

const __filename = fileURLToPath(import.meta.url)
const __dirname = join(__filename, '..')

// Built-in mobile page for the remote service, emitted next to the bundled
// main process by scripts/build.mjs (`out/remote-app/`) and shipped through
// electron-builder's `files: out/**/*`. Scanning the pairing QR opens it.
const remoteWebRoot = fileURLToPath(new URL('../remote-app/', import.meta.url))

// Must run before app.whenReady() so the isolated scanned-PDF rasterizer can
// load pdf.js ES modules, worker, CMaps and WASM decoders without network access.
registerPdfRasterizerScheme()

const defaultUserDataDir = app.getPath('userData')
const runtimeEnvironment = resolveDesktopRuntimeEnvironment({
  isPackaged: app.isPackaged,
  defaultUserDataDir,
  nodeEnv: process.env['NODE_ENV'],
  rendererUrl: process.env['ELECTRON_RENDERER_URL'],
})
if (runtimeEnvironment.userDataDir !== defaultUserDataDir) {
  app.setPath('userData', runtimeEnvironment.userDataDir)
}
if (process.platform === 'win32') {
  app.setAppUserModelId('com.lmcode.desktop')
}
if (!runtimeEnvironment.isDevelopment) {
  process.env['NODE_ENV'] = 'production'
  delete process.env['ELECTRON_RENDERER_URL']
  app.commandLine.removeSwitch('remote-debugging-port')
  app.commandLine.removeSwitch('inspect')
  app.commandLine.removeSwitch('inspect-brk')
  app.commandLine.appendSwitch('disable-extensions')
}

// Last-resort guards: a stray listener or background write failure must not
// take the whole desktop app down while sessions are streaming. The failure
// still lands in the runtime log for diagnostics.
process.on('unhandledRejection', (reason) => {
  log.error('desktop main unhandled rejection', reason)
})
process.on('uncaughtException', (error) => {
  log.error('desktop main uncaught exception', error)
})

const appStartedAt = Date.now()

let mainWindow: BrowserWindow | null = null
let harness: LmcodeHarness | null = null
let tray: Tray | null = null
let isQuitting = false
let launchUpdateTimer: NodeJS.Timeout | null = null
let trustedRendererUrl: string | null = null
let handlerRegistration: DesktopHandlerRegistration | null = null
let handlerCleanup: Promise<void> | null = null
let harnessInitialization: Promise<void> | null = null
let desktopMenuState: DesktopMenuState = DEFAULT_DESKTOP_MENU_STATE
let menuStateListener: ((event: IpcMainEvent, state: unknown) => void) | null = null

// Shared app-lifetime singletons: the interaction hub (renderer + remote
// surfaces fan out to the same hub), the memory store (shared by the desktop
// IPC layer and the remote bridge) and the remote service manager. All three
// survive window recreation and are torn down only in closeRuntime.
let interactionHub: InteractionHub | null = null
let memoryStore: MemoryMemoStore | null = null
let remoteManager: RemoteManager | null = null

function pushRemoteStateToRenderer(state: RemoteState): void {
  if (mainWindow === null || mainWindow.isDestroyed()) return
  try {
    mainWindow.webContents.send('lmcode:remoteStateChanged', state)
  } catch {
    // Renderer teardown can race the destroyed check.
  }
}

// ── Shutdown budget ────────────────────────────────────────────────────
//
// The desktop quits with exit-time memory extraction disabled (that LLM
// round-trip was observed at ~11s per session, capped at 30s) — memories are
// still preserved by compaction-time and idle extraction. Cleanup remaining
// (session/terminal teardown, logger flush) is local and fast, but stays
// best-effort with a hard budget, and a watchdog force-exits if anything
// still hangs.
const RUNTIME_CLOSE_BUDGET_MS = 3_000
const SHUTDOWN_WATCHDOG_MS = 6_000
let shutdownWatchdog: NodeJS.Timeout | null = null

function armShutdownWatchdog(): void {
  if (shutdownWatchdog !== null) return
  shutdownWatchdog = setTimeout(() => {
    log.warn('desktop shutdown watchdog exceeded')
    app.exit(0)
  }, SHUTDOWN_WATCHDOG_MS)
  // Never let the watchdog itself keep the process alive.
  shutdownWatchdog.unref()
}

// ── Tray icon ─────────────────────────────────────────────────────────

function createTrayIcon(): Electron.NativeImage {
  // out/main/index.js → out/resources/tray-icon.png (copied by scripts/build.mjs).
  const iconPath = join(__dirname, '../resources/tray-icon.png')
  const img = nativeImage.createFromPath(iconPath)
  if (img.isEmpty()) {
    log.warn('desktop tray icon unavailable')
    return nativeImage.createEmpty()
  }
  return img.resize({ width: 16, height: 16 })
}

function showMainWindow(): void {
  if (mainWindow === null || mainWindow.isDestroyed()) {
    const loadRenderer = createWindow()
    void loadRendererAfterReady(
      attachHandlersToCurrentWindow(),
      loadRenderer,
      () => isQuitting,
    ).catch((error: unknown) => {
      log.error('desktop handler attach after tray restore failed', error)
    })
    return
  }
  if (mainWindow.isMinimized()) mainWindow.restore()
  mainWindow.show()
  mainWindow.focus()
}

function createTray(): void {
  const icon = createTrayIcon()
  if (icon.isEmpty()) {
    log.warn('desktop tray skipped: icon unavailable')
    return
  }
  if (tray !== null) {
    tray.destroy()
    tray = null
  }
  tray = new Tray(icon)
  tray.setToolTip('LMCODE')

  const contextMenu = Menu.buildFromTemplate([
    {
      label: '显示 LMCODE',
      click: () => {
        showMainWindow()
      },
    },
    {
      label: '新建会话',
      click: () => dispatchMenuCommand('new-conversation'),
    },
    {
      label: '自动化',
      click: () => dispatchMenuCommand('show-automations'),
    },
    {
      label: '设置',
      click: () => dispatchMenuCommand('show-settings'),
    },
    { type: 'separator' },
    {
      label: '退出',
      click: () => {
        isQuitting = true
        app.quit()
      },
    },
  ])

  tray.setContextMenu(contextMenu)

  // Click tray icon → toggle window visibility
  tray.on('click', () => {
    if (mainWindow !== null && !mainWindow.isDestroyed() && mainWindow.isVisible()) {
      mainWindow.hide()
    } else {
      showMainWindow()
    }
  })
}

// ── Global shortcuts ──────────────────────────────────────────────────

function registerShortcuts(): void {
  // CmdOrCtrl+Shift+L → 显示/聚焦窗口
  globalShortcut.register('CmdOrCtrl+Shift+L', () => {
    showMainWindow()
  })

  // CmdOrCtrl+Shift+M → 最小化窗口
  globalShortcut.register('CmdOrCtrl+Shift+M', () => {
    if (mainWindow !== null && !mainWindow.isDestroyed()) {
      mainWindow.minimize()
    }
  })
}

// ── Application menu (localized) ────────────────────────────────────────

const SOURCE_GITHUB_REPO = 'Lyin01/LMcode-cli'
const SOURCE_GITHUB_URL = `https://github.com/${SOURCE_GITHUB_REPO}`
const DESKTOP_RELEASES_URL = 'https://github.com/Lyin01/LMcode-desktop/releases'

function showAndFocus(): void {
  showMainWindow()
}

function messageBox(
  options: Electron.MessageBoxOptions,
): Promise<Electron.MessageBoxReturnValue> {
  return mainWindow !== null && !mainWindow.isDestroyed()
    ? dialog.showMessageBox(mainWindow, options)
    : dialog.showMessageBox(options)
}

const menuCommandDispatcher = new MenuCommandDispatcher()

function dispatchMenuCommand(command: DesktopMenuCommand): void {
  showAndFocus()
  const targetWindow = mainWindow
  if (targetWindow === null || targetWindow.isDestroyed()) return
  menuCommandDispatcher.dispatch(targetWindow, command)
}

// Whether the in-flight update check round was user-initiated (so we know
// whether to pop a "已是最新" / error dialog vs. staying silent on a background
// check). Tracked per round so overlapping manual/background checks cannot
// overwrite each other's attribute.
const updateChecks = new UpdateCheckCoordinator(
  () => autoUpdater.checkForUpdates(),
  (wasManual) => {
    if (wasManual) {
      pushUpdateState({
        phase: 'error',
        version: updateState.version,
        error: '检查更新超时，请稍后重试',
        manual: true,
      })
    }
  },
)
let updaterWired = false
let updateIpcRegistered = false
let updateState: DesktopUpdateState = { phase: 'idle' }
let downloadInFlight = false
let lastRendererCrashAt = 0

function setWindowProgressSafe(value: number): void {
  if (mainWindow === null || mainWindow.isDestroyed()) return
  try {
    mainWindow.setProgressBar(value)
  } catch {
    // Window teardown can race the destroyed check.
  }
}

function pushUpdateState(next: DesktopUpdateState): void {
  updateState = next
  if (mainWindow === null || mainWindow.isDestroyed()) return
  try {
    mainWindow.webContents.send('lmcode:updateStateChanged', next)
  } catch {
    // Renderer teardown can race the destroyed check.
  }
}

function verifyTrustedUpdateIpc(event: IpcMainInvokeEvent): void {
  const targetWindow = mainWindow
  if (
    targetWindow === null ||
    trustedRendererUrl === null ||
    !isTrustedIpcSender(event, targetWindow.webContents, trustedRendererUrl)
  ) {
    throw new Error('Untrusted IPC sender')
  }
}

function registerUpdateIpcHandlers(): void {
  if (updateIpcRegistered) return
  updateIpcRegistered = true

  ipcMain.handle('lmcode:getUpdateState', (event): DesktopUpdateState => {
    verifyTrustedUpdateIpc(event)
    return updateState
  })

  ipcMain.handle('lmcode:downloadUpdate', async (event): Promise<void> => {
    verifyTrustedUpdateIpc(event)
    if (
      !app.isPackaged ||
      downloadInFlight ||
      (updateState.phase !== 'available' && updateState.phase !== 'error')
    ) {
      return
    }
    downloadInFlight = true
    pushUpdateState({
      phase: 'downloading',
      version: updateState.version,
      percent: 0,
    })
    try {
      await autoUpdater.downloadUpdate()
    } catch (error) {
      downloadInFlight = false
      setWindowProgressSafe(-1)
      pushUpdateState({
        phase: 'error',
        version: updateState.version,
        error: error instanceof Error ? error.message : String(error),
        manual: true,
      })
    }
  })

  ipcMain.handle('lmcode:installUpdate', async (event): Promise<void> => {
    verifyTrustedUpdateIpc(event)
    if (!app.isPackaged || updateState.phase !== 'ready') return
    isQuitting = true
    await cleanupApplication().catch((error: unknown) => {
      log.error('desktop pre-install cleanup failed', error)
    })
    autoUpdater.quitAndInstall()
  })
}

/**
 * Register electron-updater event handlers once. Updates surface via
 * non-blocking IPC state (`lmcode:updateStateChanged`) into the in-app footer
 * pill so streaming work is never interrupted by modal OS popups.
 */
function setupAutoUpdater(): void {
  if (updaterWired) return
  updaterWired = true

  autoUpdater.autoDownload = false // user triggers download from the non-blocking pill
  autoUpdater.autoInstallOnAppQuit = true
  if (process.platform === 'win32') {
    const windowsUpdater = autoUpdater as NsisUpdater
    windowsUpdater.verifyUpdateCodeSignature = verifyWindowsUpdateCodeSignature
  }

  autoUpdater.on('update-available', (info) => {
    // Preserve active download or already-downloaded ready state when a manual
    // update check runs for the same (or in-flight) update.
    if (downloadInFlight || updateState.phase === 'downloading') return
    if (updateState.phase === 'ready' && updateState.version === info.version) return
    pushUpdateState({
      phase: 'available',
      version: info.version,
      manual: updateChecks.isManual,
    })
  })

  autoUpdater.on('update-not-available', () => {
    const manual = updateChecks.isManual
    pushUpdateState({ phase: 'up-to-date', version: app.getVersion(), manual })
    if (manual) {
      void messageBox({
        type: 'info',
        title: '检测更新',
        message: '已是最新版本',
        detail: `当前版本 v${app.getVersion()}`,
        buttons: ['确定'],
      })
    }
  })

  autoUpdater.on('download-progress', (p) => {
    const percent = Math.min(Math.max(p.percent, 0), 100)
    setWindowProgressSafe(percent / 100)
    pushUpdateState({
      phase: 'downloading',
      version: updateState.version,
      percent,
    })
  })

  autoUpdater.on('update-downloaded', (info) => {
    downloadInFlight = false
    setWindowProgressSafe(-1)
    pushUpdateState({
      phase: 'ready',
      version: info.version,
    })
  })

  autoUpdater.on('error', (err) => {
    downloadInFlight = false
    setWindowProgressSafe(-1)
    pushUpdateState({
      phase: 'error',
      version: updateState.version,
      error: err?.message ?? String(err),
      manual: updateChecks.isManual,
    })
  })
}

/**
 * Trigger an update check. In dev (unpackaged) electron-updater can't run, so we
 * just report the current version. `manual` = from the menu (report all results);
 * background checks stay silent unless an update exists.
 */
async function checkForUpdates(manual: boolean): Promise<void> {
  if (!app.isPackaged) {
    if (manual) {
      await messageBox({
        type: 'info',
        title: '检测更新',
        message: '开发模式下不检查更新',
        detail: `仅打包安装版支持自动更新。当前版本 v${app.getVersion()}`,
        buttons: ['确定'],
      })
    }
    return
  }
  // Errors surface via the 'error' event handler; the coordinator swallows
  // the rejection to avoid an unhandled promise + a duplicate dialog.
  updateChecks.check(manual)
}

function showAbout(): void {
  void messageBox({
    type: 'info',
    title: '关于 LMCODE',
    message: 'LMCODE Desktop',
    detail:
      `版本 v${app.getVersion()}\n` +
      `Electron ${process.versions.electron} · Chromium ${process.versions.chrome} · Node ${process.versions.node}\n\n` +
      `基于 LMCODE CLI 的桌面客户端。\n${SOURCE_GITHUB_URL}`,
    buttons: ['确定'],
  })
}

function installApplicationMenu(): void {
  const openExternal = (url: string): void => {
    void shell.openExternal(url).catch(() => {})
  }
  const template = createAppMenuTemplate({
    appName: app.name,
    // The unpackaged one-click build is still a user-facing app. Only expose
    // reload/devtools when the dedicated development launcher opts in.
    isDevelopment: runtimeEnvironment.devToolsEnabled,
    isMac: process.platform === 'darwin',
    state: desktopMenuState,
    actions: {
      dispatch: dispatchMenuCommand,
      hideWindow: () => {
        if (tray === null) mainWindow?.close()
        else mainWindow?.hide()
      },
      quit: () => {
        isQuitting = true
        app.quit()
      },
      checkForUpdates: () => void checkForUpdates(true),
      showAbout,
      openDocumentation: () =>
        openExternal(`${SOURCE_GITHUB_URL}/tree/main/apps/lmcode-desktop`),
      openChangelog: () => openExternal(DESKTOP_RELEASES_URL),
      reportIssue: () => openExternal(`${SOURCE_GITHUB_URL}/issues/new`),
      openDataDirectory: () => void shell.openPath(app.getPath('userData')),
    },
  })
  Menu.setApplicationMenu(Menu.buildFromTemplate(template))
}

function registerMenuStateListener(): void {
  if (menuStateListener !== null) return
  menuStateListener = (event, state): void => {
    const targetWindow = mainWindow
    if (
      targetWindow === null ||
      trustedRendererUrl === null ||
      !isTrustedIpcSender(event, targetWindow.webContents, trustedRendererUrl) ||
      !isDesktopMenuState(state)
    ) return

    if (
      desktopMenuState.hasActiveSession === state.hasActiveSession &&
      desktopMenuState.canFindInConversation === state.canFindInConversation &&
      desktopMenuState.sidebarOpen === state.sidebarOpen &&
      desktopMenuState.canGoPrevious === state.canGoPrevious &&
      desktopMenuState.canGoNext === state.canGoNext
    ) return

    desktopMenuState = state
    installApplicationMenu()
  }
  ipcMain.on('lmcode:updateMenuState', menuStateListener)
}

function unregisterMenuStateListener(): void {
  if (menuStateListener === null) return
  ipcMain.removeListener('lmcode:updateMenuState', menuStateListener)
  menuStateListener = null
}

// ── Window ─────────────────────────────────────────────────────────────

function createWindow(): () => Promise<void> {
  const savedWindowState = loadPersistedWindowState(
    runtimeEnvironment.userDataDir,
    screen.getAllDisplays().map((display) => display.workArea),
  )

  mainWindow = new BrowserWindow({
    width: savedWindowState.width,
    height: savedWindowState.height,
    ...(savedWindowState.x !== undefined && savedWindowState.y !== undefined
      ? { x: savedWindowState.x, y: savedWindowState.y }
      : {}),
    minWidth: 1000,
    minHeight: 700,
    show: false,
    titleBarStyle: 'default',
    icon: join(__dirname, '../resources/icon.png'),
    webPreferences: {
      preload: join(__dirname, '../preload/index.cjs'),
      contextIsolation: true,
      nodeIntegration: false,
      sandbox: true,
      devTools: runtimeEnvironment.devToolsEnabled,
      webSecurity: true,
      allowRunningInsecureContent: false,
      webviewTag: false,
      navigateOnDragDrop: false,
      // Keep the renderer fully active while hidden in the tray so streaming
      // responses and event updates are not throttled/paused.
      backgroundThrottling: false,
    },
  })

  let persistBoundsTimer: NodeJS.Timeout | null = null
  const persistCurrentWindowState = (): void => {
    const win = mainWindow
    if (win === null || win.isDestroyed() || win.isMinimized()) return
    const isMaximized = win.isMaximized()
    const bounds = isMaximized ? win.getNormalBounds() : win.getBounds()
    savePersistedWindowState(runtimeEnvironment.userDataDir, {
      x: bounds.x,
      y: bounds.y,
      width: bounds.width,
      height: bounds.height,
      isMaximized,
    })
  }
  const schedulePersistWindowState = (): void => {
    if (persistBoundsTimer !== null) clearTimeout(persistBoundsTimer)
    persistBoundsTimer = setTimeout(() => {
      persistBoundsTimer = null
      persistCurrentWindowState()
    }, 300)
    persistBoundsTimer.unref()
  }
  mainWindow.on('resize', schedulePersistWindowState)
  mainWindow.on('move', schedulePersistWindowState)
  mainWindow.on('maximize', schedulePersistWindowState)
  mainWindow.on('unmaximize', schedulePersistWindowState)

  const rendererFile = join(__dirname, '../renderer/index.html')
  const rendererUrl = runtimeEnvironment.rendererUrl ?? pathToFileURL(rendererFile).href
  trustedRendererUrl = rendererUrl

  const rendererSession = mainWindow.webContents.session
  const contentSecurityPolicy = createRendererContentSecurityPolicy(
    rendererUrl,
    runtimeEnvironment.isDevelopment,
  )
  rendererSession.webRequest.onHeadersReceived((details, callback) => {
    if (details.resourceType !== 'mainFrame') {
      callback({ responseHeaders: details.responseHeaders })
      return
    }
    callback({
      responseHeaders: {
        ...details.responseHeaders,
        'Content-Security-Policy': [contentSecurityPolicy],
      },
    })
  })
  rendererSession.setPermissionCheckHandler(() => false)
  rendererSession.setPermissionRequestHandler((_webContents, _permission, callback) => {
    callback(false)
  })

  const openExternal = (url: string): void => {
    void shell.openExternal(url).catch(() => {})
  }

  const handleNavigation = (event: Electron.Event, url: string): void => {
    const action = classifyNavigation(url, rendererUrl)
    if (action === 'allow-local') return

    event.preventDefault()
    if (action === 'open-external') openExternal(url)
  }

  // New windows are never created. Safe web links are delegated to the OS;
  // file/custom-protocol/javascript URLs are denied without being launched.
  mainWindow.webContents.setWindowOpenHandler(({ url }) => {
    if (classifyNavigation(url, rendererUrl) === 'open-external') {
      openExternal(url)
    }
    return { action: 'deny' }
  })
  mainWindow.webContents.on('will-navigate', handleNavigation)
  mainWindow.webContents.on('will-redirect', handleNavigation)
  mainWindow.webContents.on('will-attach-webview', (event) => {
    event.preventDefault()
  })

  // Do not load the renderer yet: its first IPC invocations would race the
  // handler registration in initHarness(). The loader is returned to the
  // caller, which runs it through loadRendererAfterReady() once the runtime
  // is up.
  const windowToLoad = mainWindow
  const loadRenderer = async (): Promise<void> => {
    if (windowToLoad.isDestroyed()) return
    if (runtimeEnvironment.rendererUrl !== undefined) {
      await windowToLoad.loadURL(runtimeEnvironment.rendererUrl).catch((error: unknown) => {
        log.error('desktop renderer URL failed to load', error)
      })
    } else {
      await windowToLoad.loadFile(rendererFile).catch((error: unknown) => {
        log.error('desktop renderer file failed to load', error)
      })
    }
  }

  // Crash resilience: auto-reload once on unexpected renderer crash; if it
  // crashes again within 60s, stop auto-looping and let the user choose.
  windowToLoad.webContents.on('render-process-gone', (_event, details) => {
    if (isQuitting || details.reason === 'clean-exit') return
    log.error('desktop renderer process gone', {
      reason: details.reason,
      exitCode: details.exitCode,
    })
    const now = Date.now()
    if (now - lastRendererCrashAt > 60_000) {
      lastRendererCrashAt = now
      void loadRenderer()
      return
    }
    void messageBox({
      type: 'error',
      title: '界面进程异常退出',
      message: `LMCODE 渲染进程意外退出（${details.reason}）`,
      detail: '后台会话状态已保留。是否重新加载界面？',
      buttons: ['重新加载', '退出应用'],
      defaultId: 0,
      cancelId: 1,
    }).then(({ response }) => {
      if (response === 0) {
        lastRendererCrashAt = Date.now()
        void loadRenderer()
      } else {
        isQuitting = true
        app.quit()
      }
    })
  })

  windowToLoad.on('unresponsive', () => {
    log.warn('desktop window became unresponsive')
  })

  // Show window when ready to avoid visual flash
  mainWindow.on('ready-to-show', () => {
    if (savedWindowState.isMaximized) {
      mainWindow?.maximize()
    }
    mainWindow?.show()
  })

  // Close to tray instead of quitting (unless isQuitting flag is set).
  // Without a tray icon there is nothing to restore from, so allow the close.
  mainWindow.on('close', (event) => {
    if (persistBoundsTimer !== null) {
      clearTimeout(persistBoundsTimer)
      persistBoundsTimer = null
    }
    persistCurrentWindowState()
    if (!isQuitting && tray !== null) {
      event.preventDefault()
      mainWindow?.hide()
    }
  })

  mainWindow.on('closed', () => {
    if (persistBoundsTimer !== null) {
      clearTimeout(persistBoundsTimer)
      persistBoundsTimer = null
    }
    disposeElectronPdfRasterizer()
    mainWindow = null
  })
  return loadRenderer
}

// ── Harness ────────────────────────────────────────────────────────────

async function initHarness(): Promise<void> {
  // Sentinel workspace for "不在项目中工作" sessions: ensure it exists before
  // any no-project session can be pointed at it.
  await mkdir(runtimeEnvironment.noProjectWorkDir, { recursive: true })

  // Every runtime profile owns one complete data boundary: provider credentials,
  // sessions/SQLite, memories and logs all live below the same profile-specific
  // userData directory. Never fall back to the CLI config or another profile.
  harness = new LmcodeHarness({
    homeDir: runtimeEnvironment.userDataDir,
    configPath: runtimeEnvironment.configPath,
    uiMode: 'desktop',
  })

  // Ensure config file exists
  await harness.ensureConfigFile()
  log.info('desktop runtime initialized', {
    environment: runtimeEnvironment.name,
    version: app.getVersion(),
  })

  // One-time migration: default the Anchored Bootstrap on for the DeepSeek-
  // oriented desktop runtime. It anchors the FIRST model request on a minimal
  // tool catalog with no AGENTS.md/skill-context injection (stabilizing the
  // DeepSeek reasoning trajectory), then promotes to the full catalog after
  // the first tool call or assistant reply. Users can toggle it in Settings.
  try {
    const currentConfig = await harness.getConfig()
    if (currentConfig.anchoredBootstrap === undefined) {
      await harness.setConfig({
        anchoredBootstrap: { enabled: true, providers: ['deepseek'] },
      })
      log.info('anchored-bootstrap default enabled for desktop runtime')
    }
  } catch (error) {
    log.warn('anchored-bootstrap default migration skipped', { error })
  }

  // App-lifetime singletons: the interaction hub is shared by the renderer
  // surface and the remote bridge, and the memory store is shared by the IPC
  // layer and the remote bridge. The remote service is opt-in and stays off
  // until the user enables it in settings.
  interactionHub = new InteractionHub()
  memoryStore = new MemoryMemoStore(dirname(runtimeEnvironment.configPath))
  remoteManager = new RemoteManager({
    harness,
    hub: interactionHub,
    memoryStore,
    configDir: runtimeEnvironment.userDataDir,
    webRoot: remoteWebRoot,
    version: app.getVersion(),
    noProjectWorkDir: runtimeEnvironment.noProjectWorkDir,
    logger: log,
    onStateChange: pushRemoteStateToRenderer,
    onConfigChanged: () => handlerRegistration?.invalidateProviderUsage(),
  })
  await remoteManager.init()

  // Register all IPC handlers
  await attachHandlersToCurrentWindow()
}

// ── App lifecycle ──────────────────────────────────────────────────────

function closeHandlerRegistration(): Promise<void> {
  if (handlerCleanup !== null) return handlerCleanup
  const registration = handlerRegistration
  handlerRegistration = null
  if (registration === null) return Promise.resolve()

  const cleanup = registration.close()
  handlerCleanup = cleanup
  void cleanup.then(
    () => {
      if (handlerCleanup === cleanup) handlerCleanup = null
    },
    () => {
      if (handlerCleanup === cleanup) handlerCleanup = null
    },
  )
  return cleanup
}

async function attachHandlersToCurrentWindow(): Promise<void> {
  if (handlerCleanup !== null) {
    await handlerCleanup.catch((error: unknown) => {
      log.error('desktop previous window cleanup failed', error)
    })
  }
  if (
    handlerRegistration !== null ||
    harness === null ||
    mainWindow === null ||
    trustedRendererUrl === null ||
    isQuitting
  ) return
  handlerRegistration = registerAllHandlers(
    harness,
    mainWindow,
    trustedRendererUrl,
    log,
    runtimeEnvironment.noProjectWorkDir,
    interactionHub ?? undefined,
    remoteManager ?? undefined,
    memoryStore ?? undefined,
  )
}

const closeRuntime = onceAsync(async (options?: HarnessCloseOptions): Promise<void> => {
  if (harnessInitialization !== null) {
    await harnessInitialization.catch(() => {
      // Startup owns its failure; still close resources it managed to create.
    })
  }

  const currentHarness = harness
  harness = null

  const errors: unknown[] = []
  // Close IPC, remote, and harness sessions first so no in-flight memory
  // lookup or write can hit a closed SQLite handle, then close memoryStore.
  // Cap the primary teardown at a sub-budget so memoryStore.close() still runs
  // before the outer shutdown budget or watchdog terminates the process.
  const primaryTeardown = Promise.allSettled([
    closeHandlerRegistration(),
    remoteManager?.close(),
    currentHarness?.close(options),
  ])
  const primaryBudgetMs = Math.floor(RUNTIME_CLOSE_BUDGET_MS * 0.7)
  const primaryOutcome = await withTimeoutBudget(primaryTeardown, primaryBudgetMs)
  if (primaryOutcome === 'budget-exceeded') {
    log.warn('desktop runtime primary teardown exceeded sub-budget; closing memory store', {
      budgetMs: primaryBudgetMs,
    })
    void primaryTeardown.then((results) => {
      for (const result of results) {
        if (result.status === 'rejected') {
          log.error('desktop late teardown failure', result.reason)
        }
      }
    })
  } else {
    for (const result of await primaryTeardown) {
      if (result.status === 'rejected') errors.push(result.reason)
    }
  }
  if (memoryStore !== null) {
    try {
      await memoryStore.close()
    } catch (error) {
      errors.push(error)
    }
  }
  if (errors.length > 0) throw new AggregateError(errors, 'Failed to close desktop runtime')
})

async function cleanupApplication(): Promise<void> {
  const errors: unknown[] = []
  if (launchUpdateTimer !== null) {
    clearTimeout(launchUpdateTimer)
    launchUpdateTimer = null
  }
  // A driver installation runs a vendor process tree outside the harness, so
  // stop it before the bounded runtime close instead of letting PowerShell
  // keep executing the downloaded script after the app is gone.
  try {
    abortComputerUseInstall()
  } catch (error) {
    errors.push(error)
  }
  try {
    setDefaultPdfPageRasterizer(null)
    disposeElectronPdfRasterizer()
    clearScannedPdfCache()
  } catch (error) {
    errors.push(error)
  }
  try {
    unregisterMenuStateListener()
  } catch (error) {
    errors.push(error)
  }
  try {
    globalShortcut.unregisterAll()
  } catch (error) {
    errors.push(error)
  }
  try {
    tray?.destroy()
  } catch (error) {
    errors.push(error)
  } finally {
    tray = null
  }
  // Bound the runtime close: exit-time memory extraction is skipped here so
  // teardown stays local (memories are still captured at compaction time and
  // by the idle extractor), but the close is still raced against a fixed
  // budget in case something hangs — the underlying close keeps running in
  // the background and its errors are still logged.
  const closing = (async () => {
    await closeAllValidationBrowsers().catch((error: unknown) => {
      log.warn('desktop validation browser close failed', error)
    })
    await closeRuntime({ extractMemories: false })
    await reapOrphanedHeadlessBrowsers({
      sinceMs: appStartedAt - 2_000,
      force: true,
    }).catch((error: unknown) => {
      log.warn('desktop exit headless browser sweep failed', error)
    })
  })().catch((error: unknown) => {
    log.error('desktop runtime close failed', error)
    errors.push(error)
  })
  const outcome = await withTimeoutBudget(closing, RUNTIME_CLOSE_BUDGET_MS)
  if (outcome === 'budget-exceeded') {
    log.warn('desktop runtime close budget exceeded', {
      budgetMs: RUNTIME_CLOSE_BUDGET_MS,
    })
  }
  if (errors.length > 0) throw new AggregateError(errors, 'Failed to clean up desktop application')
}

const shutdownCoordinator = new ShutdownCoordinator(
  cleanupApplication,
  () => app.quit(),
  (error) => log.error('desktop shutdown failed', error),
)

// Single-instance: launching the app again must NOT spin up a second harness
// against the same userData (sessions/SQLite) — that races the running one and
// can interrupt an in-flight task. Focus the existing window instead.
const gotSingleInstanceLock = app.requestSingleInstanceLock()
if (!gotSingleInstanceLock) {
  app.quit()
} else {
  app.on('second-instance', () => {
    showMainWindow()
  })

  void app.whenReady().then(async () => {
    setDefaultPdfPageRasterizer(createElectronPdfRasterizer())
    registerMenuStateListener()
    registerUpdateIpcHandlers()
    installApplicationMenu()
    const loadRenderer = createWindow()
    const initialization = initHarness()
    harnessInitialization = initialization
    try {
      await loadRendererAfterReady(initialization, loadRenderer, () => isQuitting)
    } finally {
      if (harnessInitialization === initialization) harnessInitialization = null
    }
    if (isQuitting) return
    createTray()
    registerShortcuts()
    setupAutoUpdater()
    // Silent background check a few seconds after launch (only speaks up if a
    // newer release exists). Dedicated repo → no false positives from the CLI.
    launchUpdateTimer = setTimeout(() => {
      launchUpdateTimer = null
      if (isQuitting) return
      void checkForUpdates(false)
    }, 5000)
    launchUpdateTimer.unref()
  }).catch((error: unknown) => {
    log.error('desktop initialization failed', error)
    app.quit()
  })
}

app.on('window-all-closed', () => {
  void closeHandlerRegistration().catch((error: unknown) => {
    log.error('desktop window resource cleanup failed', error)
  })
  if (tray === null && process.platform !== 'darwin') {
    isQuitting = true
    app.quit()
  }
})

app.on('activate', () => {
  // macOS: re-create or show window when dock icon clicked
  if (mainWindow === null) {
    const loadRenderer = createWindow()
    // Re-created windows go through the same startup barrier: the renderer
    // only loads after the handlers have been re-attached to it.
    void loadRendererAfterReady(
      attachHandlersToCurrentWindow(),
      loadRenderer,
      () => isQuitting,
    ).catch((error: unknown) => {
      log.error('desktop handler attach after window activation failed', error)
    })
    return
  }
  mainWindow.show()
  mainWindow.focus()
  void attachHandlersToCurrentWindow().catch((error: unknown) => {
    log.error('desktop handler attach after window activation failed', error)
  })
})

app.on('before-quit', (event) => {
  isQuitting = true
  armShutdownWatchdog()
  shutdownCoordinator.handleBeforeQuit(event)
})
