// Unsent text a message field keeps while its view is away. A field is keyed by
// what it writes to (a task, a team child), so going to another session and
// back finds the text where it was left. Kept in memory: a reload clears it.
import { useEffect, useReducer, useRef, type KeyboardEvent } from 'react'

const drafts = new Map<string, string>()
// Fields showing a key: text put in from elsewhere (an improvement's request) shows at once.
const listeners = new Map<string, Set<() => void>>()

export const getDraft = (key: string) => drafts.get(key) ?? ''

/** The field of an Rpi task, or of the new task (`new`). */
export const composerDraftKey = (threadId?: string) => `compose:${threadId ?? 'new'}`

// Files live in the mounted composer, not the text map. Its uploads and sends can
// overlap, and can outlive the view, so each releases only its own hold.
const newComposerHolds = new Set<symbol>()

export function holdNewComposer(key: string) {
  if (key !== composerDraftKey()) return
  const hold = Symbol()
  newComposerHolds.add(hold)
  return () => { newComposerHolds.delete(hold) }
}

export const newComposerInUse = () => newComposerHolds.size > 0 || getDraft(composerDraftKey()) !== ''

/** A key pressed while an IME is composing (Japanese input confirms with Enter): it must not send or save. */
export const imeComposing = (event: KeyboardEvent) => event.nativeEvent.isComposing || event.keyCode === 229

export function setDraft(key: string, value: string) {
  if (value) drafts.set(key, value)
  else drafts.delete(key)
  listeners.get(key)?.forEach((listener) => listener())
}

/** The text of the field for `key`, read from the store on each render, so a new key never shows the old text. */
export function useDraft(key: string) {
  const [, redraw] = useReducer((count: number) => count + 1, 0)
  useEffect(() => {
    let set = listeners.get(key)
    if (!set) listeners.set(key, (set = new Set()))
    set.add(redraw)
    return () => {
      set.delete(redraw)
      if (!set.size && listeners.get(key) === set) listeners.delete(key)
    }
  }, [key])
  return [getDraft(key), (value: string) => setDraft(key, value)] as const
}

/**
 * A message field whose send button keeps the keyboard up. Text the IME has not
 * confirmed yet (iOS live conversion keeps a whole sentence so) stays with the
 * keyboard, and iOS writes it back after the send empties the field. `confirm`,
 * called as the button is pressed, settles it into the field first by moving
 * the focus away and straight back.
 */
export function useImeField() {
  const field = useRef<HTMLTextAreaElement>(null)
  const composing = useRef(false)
  const confirm = () => {
    const element = field.current
    if (!composing.current || !element) return
    composing.current = false
    element.blur()
    element.focus({ preventScroll: true })
  }
  const fieldProps = {
    ref: field,
    onCompositionStart: () => { composing.current = true },
    onCompositionEnd: () => { composing.current = false },
  }
  return { fieldProps, confirm }
}
