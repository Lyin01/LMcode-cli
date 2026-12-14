/**
 * Focus management for modal drawers and dialogs.
 *
 * Maintains a LIFO modal stack and respects higher-layer portaled dialogs
 * (such as Radix UI ApprovalDialog / QuestionDialog / RemoteConnectDialog),
 * so an underlying drawer never steals focus from or intercepts Escape meant
 * for a foreground dialog.
 */

const FOCUSABLE_SELECTOR = [
  'a[href]',
  'button:not([disabled])',
  'input:not([disabled]):not([type="hidden"])',
  'select:not([disabled])',
  'textarea:not([disabled])',
  '[contenteditable="true"]',
  '[tabindex]:not([tabindex="-1"])',
].join(',')

export interface ModalPanelOptions {
  /** Called when the user presses Escape while this panel is the top modal. */
  readonly onClose?: () => void
  /** Selector for the control that receives initial focus; defaults to `[data-lm-autofocus]`. */
  readonly initialFocusSelector?: string
  /** Document override for tests; defaults to the panel's ownerDocument. */
  readonly document?: Document
}

interface ActiveModalEntry {
  readonly panel: HTMLElement
  readonly doc: Document
}

const activeModalStack: ActiveModalEntry[] = []

function focusElement(element: Element | null | undefined): boolean {
  if (!element || typeof (element as HTMLElement).focus !== 'function') return false
  if (
    (element as { disabled?: boolean }).disabled === true ||
    (typeof element.hasAttribute === 'function' && element.hasAttribute('disabled')) ||
    (typeof element.getAttribute === 'function' && element.getAttribute('aria-hidden') === 'true')
  ) {
    return false
  }
  try {
    ;(element as HTMLElement).focus({ preventScroll: true })
  } catch {
    ;(element as HTMLElement).focus()
  }
  return true
}

function focusableElements(panel: HTMLElement): HTMLElement[] {
  return Array.from(panel.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)).filter(
    (element) =>
      element.getAttribute('aria-hidden') !== 'true' &&
      element.getAttribute('tabindex') !== '-1' &&
      !element.hasAttribute('disabled'),
  )
}

function isTopOfModalStack(entry: ActiveModalEntry): boolean {
  for (let i = activeModalStack.length - 1; i >= 0; i -= 1) {
    const candidate = activeModalStack[i]!
    if (candidate.doc === entry.doc) return candidate === entry
  }
  return false
}

const DOCUMENT_POSITION_FOLLOWING = 4

/**
 * Detect whether a higher-layer dialog (e.g., a Radix portal rendered later in
 * `document.body`) is open above `panel`, or whether `target` already lives
 * inside a separate dialog/alertdialog portal. Uses duck typing so headless
 * unit tests without a global DOM `Element`/`Node` class work cleanly.
 */
const HIGHER_LAYER_SELECTOR = '[role="dialog"], [role="alertdialog"], [role="menu"], [role="listbox"]'

function hasHigherLayerDialog(
  panel: HTMLElement,
  doc: Document,
  target?: Node | null,
): boolean {
  if (
    target !== null &&
    target !== undefined &&
    typeof (target as { closest?: unknown }).closest === 'function'
  ) {
    const dialogAncestor = (target as Element).closest(HIGHER_LAYER_SELECTOR)
    if (
      dialogAncestor !== null &&
      !panel.contains(dialogAncestor) &&
      (typeof dialogAncestor.contains !== 'function' || !dialogAncestor.contains(panel))
    ) {
      return true
    }
  }
  if (typeof doc.querySelectorAll !== 'function') return false
  const dialogs = doc.querySelectorAll(HIGHER_LAYER_SELECTOR)
  for (const dialog of dialogs) {
    if (
      dialog === panel ||
      panel.contains(dialog) ||
      (typeof dialog.contains === 'function' && dialog.contains(panel))
    ) {
      continue
    }
    if (dialog.getAttribute('aria-hidden') === 'true') continue
    if (typeof panel.compareDocumentPosition === 'function') {
      const relation = panel.compareDocumentPosition(dialog)
      if ((relation & DOCUMENT_POSITION_FOLLOWING) !== 0) {
        return true
      }
    }
  }
  return false
}

/**
 * Activates modal behavior on an already-mounted panel. Returns the disposer.
 * Throws if the panel is not attached to a document — callers must run this
 * from an effect, after mount.
 */
export function activateModalPanel(
  panel: HTMLElement,
  options: ModalPanelOptions = {},
): () => void {
  const documentObject = options.document ?? panel.ownerDocument
  if (!panel || !documentObject) {
    throw new TypeError('A mounted panel and document are required')
  }

  const previouslyFocused = documentObject.activeElement
  const initialFocusSelector = options.initialFocusSelector ?? '[data-lm-autofocus]'
  const entry: ActiveModalEntry = { panel, doc: documentObject }
  activeModalStack.push(entry)
  let disposed = false

  const focusInitial = (): boolean => {
    const preferred = panel.querySelector<HTMLElement>(initialFocusSelector)
    return focusElement(preferred) || focusElement(panel)
  }

  const onKeyDown = (event: KeyboardEvent): void => {
    if (!isTopOfModalStack(entry)) return
    if (hasHigherLayerDialog(panel, documentObject, event.target as Node | null)) return

    if (event.key === 'Escape') {
      event.preventDefault()
      event.stopPropagation()
      options.onClose?.()
      return
    }
    if (event.key !== 'Tab') return

    const focusable = focusableElements(panel)
    if (focusable.length === 0) {
      event.preventDefault()
      focusElement(panel)
      return
    }

    const currentIndex = focusable.indexOf(documentObject.activeElement as HTMLElement)
    const nextWraps = !event.shiftKey && (currentIndex < 0 || currentIndex === focusable.length - 1)
    const previousWraps = event.shiftKey && currentIndex <= 0
    if (nextWraps || previousWraps) {
      event.preventDefault()
      focusElement(event.shiftKey ? focusable.at(-1) : focusable[0])
    }
  }

  const onFocusIn = (event: FocusEvent): void => {
    if (!isTopOfModalStack(entry)) return
    const target = event.target as Node | null
    if (panel.contains(target)) return
    if (hasHigherLayerDialog(panel, documentObject, target)) return
    focusInitial()
  }

  documentObject.addEventListener('keydown', onKeyDown, true)
  documentObject.addEventListener('focusin', onFocusIn, true)
  if (!hasHigherLayerDialog(panel, documentObject, documentObject.activeElement)) {
    focusInitial()
  }

  return () => {
    if (disposed) return
    disposed = true
    const idx = activeModalStack.lastIndexOf(entry)
    if (idx >= 0) activeModalStack.splice(idx, 1)
    documentObject.removeEventListener('keydown', onKeyDown, true)
    documentObject.removeEventListener('focusin', onFocusIn, true)
    if (
      previouslyFocused &&
      previouslyFocused !== documentObject.body &&
      previouslyFocused.isConnected !== false &&
      !hasHigherLayerDialog(panel, documentObject, documentObject.activeElement)
    ) {
      focusElement(previouslyFocused)
    }
  }
}
