export interface TaskNotification {
  kind: string; threadId?: string; taskId?: string; title: string; status?: string; terminal?: boolean; codex?: boolean
}

export function notificationRoute(frame: TaskNotification): { view: 'codex' | 'terminal' | 'thread'; id: string } {
  return { view: frame.codex || frame.kind === 'codex' ? 'codex' : frame.terminal ? 'terminal' : 'thread', id: frame.taskId ?? frame.threadId ?? '' }
}

export function notificationText(frame: TaskNotification) {
  return frame.kind === 'approval-needed' || frame.status === 'approval' ? `承認待ち: ${frame.title}`
    : frame.kind === 'team-ask' ? `チームのリーダーが確認を求めています: ${frame.title}`
      : frame.status === 'error' ? `エラーで停止: ${frame.title}`
        : frame.status === 'cancelled' ? `停止しました: ${frame.title}` : `完了しました: ${frame.title}`
}
