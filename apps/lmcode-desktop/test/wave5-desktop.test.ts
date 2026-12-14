import { describe, expect, it } from 'vitest'
import {
  assertRemoteSafeConfigPatch,
  assertRemoteSafeMcpConfig,
} from '../src/main/remote/remote-guards'
import { isUnsafeShellOpenPath } from '../src/shared/open-path-guard'
import { validateWindowState } from '../src/main/window-state'
import { AnsiStateParser } from '../src/renderer/lib/ansi'
import { parseDesktopSlashCommand } from '../src/renderer/lib/slash-command'
import { useInboxStore } from '../src/renderer/stores/inbox-store'
import { activateModalPanel } from '../src/renderer/lib/modal-panel-controller'

describe('Wave 5 Desktop security & UX contracts', () => {
  it('blocks toolPolicy/env/cwd in remote MCP add and unrestricted in remote config.set', () => {
    expect(() =>
      assertRemoteSafeMcpConfig({
        url: 'https://mcp.example/mcp',
        toolPolicy: { default: 'allow' },
      }),
    ).toThrow(/toolPolicy/)
    expect(() =>
      assertRemoteSafeMcpConfig({
        url: 'https://mcp.example/mcp',
        env: { SECRET: '1' },
      }),
    ).toThrow(/environment/)
    expect(() =>
      assertRemoteSafeMcpConfig({
        url: 'https://mcp.example/mcp',
        cwd: '/tmp',
      }),
    ).toThrow(/local process/)
    expect(() => assertRemoteSafeConfigPatch({ unrestricted: true })).toThrow(/unrestricted/)
  })

  it('blocks cross-platform 1-click executable and launcher extensions in openPath guard', () => {
    for (const file of [
      '/tmp/run.command',
      '/tmp/install.sh',
      '/tmp/evil.app',
      '/tmp/disk.dmg',
      '/tmp/app.appimage',
      'C:\\Users\\a\\pkg.msixbundle',
      'C:\\Users\\a\\script.py',
      'C:\\Users\\a\\img.iso',
      'C:\\Users\\a\\conn.rdp',
    ]) {
      expect(isUnsafeShellOpenPath(file)).toBe(true)
    }
    expect(isUnsafeShellOpenPath('/tmp/notes.md')).toBe(false)
  })

  it('clamps restored oversized and off-top windows onto the matched display workArea', () => {
    const state = validateWindowState(
      { x: 10, y: -500, width: 2400, height: 1400, isMaximized: false },
      [{ x: 0, y: 0, width: 1366, height: 768 }],
    )
    expect(state.width).toBeLessThanOrEqual(1366)
    expect(state.height).toBeLessThanOrEqual(768)
    expect(state.y).toBeGreaterThanOrEqual(0)
  })

  it('handles split bare ESC and strips OSC sequences in O(N) AnsiStateParser', () => {
    const parser = new AnsiStateParser()
    const s1 = parser.push('hello\u001B')
    const s2 = parser.push('[31mred\u001B]0;window title\u0007plain')
    expect(s1.map((s) => s.text).join('')).toBe('hello')
    expect(s2.map((s) => s.text).join('')).toBe('redplain')
    expect(s2[0]?.fg).toBe('#cc0000')
  })

  it('does not treat POSIX paths as desktop slash commands', () => {
    expect(parseDesktopSlashCommand('/etc/hosts check')).toBeNull()
    expect(parseDesktopSlashCommand('/api/v1/users')).toBeNull()
    expect(parseDesktopSlashCommand('/clear')).not.toBeNull()
  })

  it('removes inbox notifications for deleted sessions', () => {
    useInboxStore.getState().clear()
    useInboxStore.getState().add({
      type: 'task-finished',
      sessionId: 'sess-del',
      title: 'Done',
    })
    useInboxStore.getState().add({
      type: 'task-finished',
      sessionId: 'sess-keep',
      title: 'Keep',
    })
    useInboxStore.getState().removeBySession('sess-del')
    expect(useInboxStore.getState().items.map((i) => i.sessionId)).toEqual(['sess-keep'])
    useInboxStore.getState().clear()
  })

  it('falls back to panel focus when [data-lm-autofocus] target is disabled', () => {
    let focusedTarget = ''
    const disabledBtn = {
      disabled: true,
      focus: () => {
        focusedTarget = 'disabled-btn'
      },
      hasAttribute: (name: string) => name === 'disabled',
      getAttribute: () => null,
    }
    const panel = {
      focus: () => {
        focusedTarget = 'panel'
      },
      contains: () => false,
      querySelector: () => disabledBtn,
      querySelectorAll: () => [],
      hasAttribute: () => false,
      getAttribute: () => null,
    }
    const doc = {
      activeElement: null,
      body: null,
      addEventListener: () => {},
      removeEventListener: () => {},
      querySelectorAll: () => [],
    }
    const dispose = activateModalPanel(panel as unknown as HTMLElement, {
      document: doc as unknown as Document,
    })
    expect(focusedTarget).toBe('panel')
    dispose()
  })
})
