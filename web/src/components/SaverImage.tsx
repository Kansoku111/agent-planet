// A picture that, with the data saver on (Settings → スマホ on a phone), waits for a tap instead
// of downloading with the conversation.
import { useState, type ImgHTMLAttributes, type MouseEvent } from 'react'
import { Image } from 'lucide-react'
import { useStore } from '../store'

/** Pictures tapped open in this page, so they stay open when the conversation renders again. */
const opened = new Set<string>()

export function SaverImage(props: ImgHTMLAttributes<HTMLImageElement> & { src: string }) {
  const saver = useStore((state) => state.dataSaver)
  const [open, setOpen] = useState(() => opened.has(props.src))
  if (!saver || open) return <img {...props} />
  const show = (event: MouseEvent) => {
    // Inside a file link: the tap opens the picture, not the file menu.
    event.preventDefault()
    event.stopPropagation()
    opened.add(props.src)
    setOpen(true)
  }
  return (
    <button type="button" className="saver-image" onClick={show}>
      <Image size={14} />
      <span>{props.alt || '画像'}</span>
    </button>
  )
}
