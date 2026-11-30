import { imeComposing } from '../drafts'

/** A name edited in place: Enter or leaving the field saves, Escape puts the saved name back. */
export function RenameInput({ className, label, value, saved, onChange, onSave, onCancel }: {
  className: string
  label: string
  value: string
  saved: string
  onChange: (value: string) => void
  onSave: () => void | Promise<void>
  onCancel: () => void
}) {
  return (
    <input
      className={className}
      autoFocus
      value={value}
      onChange={(event) => onChange(event.target.value)}
      onBlur={() => void onSave()}
      onKeyDown={(event) => {
        if (imeComposing(event)) return
        if (event.key === 'Enter') void onSave()
        if (event.key === 'Escape') {
          onChange(saved)
          onCancel()
        }
      }}
      aria-label={label}
    />
  )
}
