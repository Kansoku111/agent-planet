import { useState, type CSSProperties } from 'react'
import { PROJECT_COLORS, PROJECT_COLOR_ORDER, projectColor } from '../projectColors'
import { act, getState } from '../store'
import { workspaceLabel } from '../util'
import { Modal } from './Modal'

/** The colors the other listed projects show, each with the name of one that has it. */
function takenColors(path: string) {
  const server = getState().server
  const taken = new Map<number, string>()
  if (!server) return taken
  const myPc = server.app.myPc
  const { workspaces, hiddenProjects, projectColors, projectNames } = server.settings
  const tasks = [...server.threads, ...(server.terminals ?? []), ...(server.codexTasks ?? [])]
  for (const other of new Set([myPc, ...workspaces, ...tasks.map((task) => task.workspace)])) {
    if (!other || other === path || (other !== myPc && hiddenProjects?.includes(other))) continue
    taken.set(projectColor(projectColors, other), workspaceLabel(other, myPc, projectNames))
  }
  return taken
}

export function ProjectColorDialog({ path, label, selected, onClose }: {
  path: string
  label: string
  selected: number
  onClose: () => void
}) {
  const [saving, setSaving] = useState(false)
  const taken = takenColors(path)
  // With more projects than colors, they have to be shared.
  const full = PROJECT_COLORS.every((_, index) => taken.has(index))
  const save = async (color: number) => {
    setSaving(true)
    const result = await act('project.color', { path, color })
    setSaving(false)
    if (result !== null) onClose()
  }
  return (
    <Modal title={`${label}の色変更`} onClose={onClose} width={320}>
      <div className="modal-body project-color-palette" aria-label="プロジェクトの色">
        {PROJECT_COLOR_ORDER.map((index) => {
          const { name, hue, saturation, lightness } = PROJECT_COLORS[index]
          const owner = full || selected === index ? undefined : taken.get(index)
          const title = owner === undefined ? name : `${name}（${owner}で使用中）`
          return (
            <button key={index} type="button" className="project-color-swatch"
              style={{ '--swatch-color': `hsl(${hue} ${saturation}% ${lightness}%)` } as CSSProperties}
              title={title} aria-label={title}
              aria-pressed={selected === index} disabled={saving || owner !== undefined}
              data-taken={owner !== undefined || undefined}
              onClick={() => void save(index)} />
          )
        })}
        <button type="button" className="button project-color-none" aria-pressed={selected === -1}
          disabled={saving} onClick={() => void save(-1)}>色なし</button>
      </div>
    </Modal>
  )
}
