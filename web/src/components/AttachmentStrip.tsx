import { FileText, Loader2, X } from 'lucide-react'
import { isImageAttachment } from '../store'
import type { Attachment } from '../types'

/** The files waiting above a message field, each with its own remove button. */
export function AttachmentStrip({ attachments, uploading, onRemove }: {
  attachments: Attachment[]
  uploading: number
  onRemove: (file: string) => void
}) {
  if (!attachments.length && uploading <= 0) return null
  return (
    <div className="attachments">
      {attachments.map((attachment) => (
        <div key={attachment.file} className={`attachment ${isImageAttachment(attachment) ? '' : 'file'}`} title={attachment.name}>
          {isImageAttachment(attachment)
            ? <img src={attachment.previewUrl} alt={attachment.name || '添付画像'} />
            : <><FileText size={18} /><span className="attachment-name">{attachment.name || 'ファイル'}</span></>}
          <button type="button" className="attachment-remove" aria-label="添付を外す" onClick={() => onRemove(attachment.file)}>
            <X size={12} />
          </button>
        </div>
      ))}
      {uploading > 0 && <div className="attachment loading"><Loader2 size={16} className="spin" /></div>}
    </div>
  )
}
