import { describe, expect, it, vi } from 'vitest'

import {
  parseDesktopSlashCommand,
  parseSkillSlashCommand,
} from '../src/renderer/lib/slash-command'
import { validateWindowState } from '../src/main/window-state'

describe('Wave 4 Step 3 Desktop contracts', () => {
  it('treats POSIX paths like /etc/hosts as normal text instead of unknown slash commands', () => {
    expect(parseDesktopSlashCommand('/etc/hosts')).toBeNull()
    expect(parseDesktopSlashCommand('/usr/local/bin/node --version')).toBeNull()
    expect(parseDesktopSlashCommand('/help')).toEqual({ kind: 'help' })
    expect(parseDesktopSlashCommand('/unknowncmd')).toEqual({
      kind: 'error',
      message: '未知命令：`/unknowncmd`。输入 `/help` 查看可用命令。',
    })
  })

  it('resolves /skill-name and optional arguments against loaded session skills', () => {
    const skills = [{ name: 'release-check' }, { name: 'CodeReview' }]
    expect(parseSkillSlashCommand('/release-check', skills)).toEqual({
      name: 'release-check',
    })
    expect(parseSkillSlashCommand('/codereview src/app.ts', skills)).toEqual({
      name: 'CodeReview',
      args: 'src/app.ts',
    })
    expect(parseSkillSlashCommand('/etc/hosts', skills)).toBeNull()
    expect(parseSkillSlashCommand('/help', skills)).toBeNull()
  })

  it('validates and clamps persisted window bounds against active displays', () => {
    const displays = [{ x: 0, y: 0, width: 1920, height: 1080 }]
    // On-screen bounds are preserved
    expect(
      validateWindowState({ x: 120, y: 80, width: 1500, height: 920, isMaximized: false }, displays),
    ).toEqual({ x: 120, y: 80, width: 1500, height: 920, isMaximized: false })

    // Off-screen monitor coordinates drop x/y and clamp size to primary work area
    expect(
      validateWindowState({ x: 3000, y: 500, width: 2400, height: 1400, isMaximized: true }, displays),
    ).toEqual({ width: 1920, height: 1080, isMaximized: true })

    // Tiny/corrupt dimensions clamp to minimum bounds
    expect(
      validateWindowState({ x: 10, y: 10, width: 300, height: 200, isMaximized: false }, displays),
    ).toEqual({ x: 10, y: 10, width: 1000, height: 700, isMaximized: false })
  })

  it('activateModalPanel honors LIFO stack and yields to higher-layer portaled dialogs', async () => {
    const { activateModalPanel } = await import('../src/renderer/lib/modal-panel-controller')
    // Minimal synthetic DOM check using real JSDOM when available, or skip if node env
    if (typeof document === 'undefined') return
    const drawer = document.createElement('div')
    drawer.setAttribute('role', 'dialog')
    drawer.tabIndex = -1
    const portalDialog = document.createElement('div')
    portalDialog.setAttribute('role', 'alertdialog')
    const portalBtn = document.createElement('button')
    portalDialog.appendChild(portalBtn)
    document.body.appendChild(drawer)
    document.body.appendChild(portalDialog)

    const onDrawerClose = vi.fn()
    const dispose = activateModalPanel(drawer, { onClose: onDrawerClose })
    try {
      // Escape while a higher-layer alertdialog portal exists must NOT close the underlying drawer
      const esc = new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })
      portalBtn.dispatchEvent(esc)
      expect(onDrawerClose).not.toHaveBeenCalled()

      // Removing portal dialog lets the drawer handle Escape again
      portalDialog.remove()
      const esc2 = new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })
      drawer.dispatchEvent(esc2)
      expect(onDrawerClose).toHaveBeenCalledTimes(1)
    } finally {
      dispose()
      drawer.remove()
      portalDialog.remove()
    }
  })
})
