// Request/reply bookkeeping is owned by one socket generation. A stale close
// or reply must never settle requests belonging to its replacement.
export class TransportError extends Error {
  readonly code = 'CONNECTION_LOST'
}

export class RequestError extends Error {
  readonly code = 'REQUEST_REJECTED'
}

/** Explain an older server when a newer UI calls an unavailable action. */
export function requestErrorMessage(error: unknown): string {
  const message = error instanceof Error ? error.message : String(error)
  return message.startsWith('unknown request:')
    ? 'Agent Planet が古いまま動いています。作業が終わってから Agent Planet を起動し直してください。'
    : message
}

type Socket = { readyState: number; send(data: string): void }
/** A result and the server's tag for it. */
type Cached = { etag: string; result: unknown }
type Pending = {
  resolve(value: unknown): void
  reject(error: Error): void
  timer?: ReturnType<typeof setTimeout>
  /** A request that keeps its result: under this key, and what was held when it was sent. */
  cache?: { key: string; held: Cached | undefined }
}

/** Results kept for `requestCached`: a few tasks' reads, the most recent ones. */
const MAX_CACHED = 12

export class RpcClient {
  private socket: Socket | null = null
  private sequence = 0
  private pending = new Map<number, Pending>()
  private cached = new Map<string, Cached>()

  attach(socket: Socket) {
    if (this.socket === socket) return
    this.rejectAll(new TransportError('接続が切り替わりました'))
    this.socket = socket
  }

  detach(socket: Socket) {
    if (this.socket !== socket) return
    this.socket = null
    this.rejectAll(new TransportError('接続が切れました'))
  }

  request<T = unknown>(type: string, params: Record<string, unknown> = {}, timeoutMs = 0): Promise<T> {
    return this.send(type, params, timeoutMs)
  }

  /**
   * As `request`, for reads that mostly answer what they answered before (a task's whole
   * conversation when it is opened again): the server leaves out a result equal to the one held
   * (`etag`), and the held one is answered.
   */
  requestCached<T = unknown>(type: string, params: Record<string, unknown> = {}): Promise<T> {
    const key = `${type}\0${JSON.stringify(params)}`
    return this.send(type, params, 0, { key, held: this.cached.get(key) })
  }

  private send<T>(type: string, params: Record<string, unknown>, timeoutMs: number, cache?: Pending['cache']): Promise<T> {
    return new Promise((resolve, reject) => {
      if (!this.socket || this.socket.readyState !== 1) {
        reject(new TransportError('サーバーに接続していません'))
        return
      }
      const id = ++this.sequence
      const entry: Pending = { resolve: (value) => resolve(value as T), reject, cache }
      this.pending.set(id, entry)
      if (timeoutMs > 0) entry.timer = setTimeout(() => {
        this.pending.delete(id)
        reject(new TransportError('受領の確認がタイムアウトしました。再接続後に確認します'))
      }, timeoutMs)
      try {
        const etag = cache ? { etag: cache.held?.etag ?? '' } : {}
        this.socket.send(JSON.stringify({ ...params, ...etag, id, type }))
      } catch {
        this.pending.delete(id)
        clearTimeout(entry.timer)
        reject(new TransportError('送信中に接続が切れました'))
      }
    })
  }

  /** Returns true for reply frames, including late replies whose request timed out. */
  receive(frame: { id?: unknown; ok?: unknown; result?: unknown; error?: unknown; etag?: unknown; same?: unknown }, socket: Socket) {
    if (this.socket !== socket || typeof frame.id !== 'number') return false
    const entry = this.pending.get(frame.id)
    if (entry) {
      this.pending.delete(frame.id)
      clearTimeout(entry.timer)
      if (frame.ok === true && entry.cache) entry.resolve(this.keep(entry.cache, frame))
      else if (frame.ok === true) entry.resolve(frame.result)
      else entry.reject(new RequestError(typeof frame.error === 'string' ? frame.error : 'リクエストに失敗しました'))
    }
    return true
  }

  /** The result of a cached read: the held one if the server says it is the same, else the new one, kept. */
  private keep({ key, held }: NonNullable<Pending['cache']>, frame: { result?: unknown; etag?: unknown; same?: unknown }) {
    const result = frame.same === true && held ? held.result : frame.result
    this.cached.delete(key)
    if (frame.same === true && held) this.cached.set(key, held)
    else if (typeof frame.etag === 'string') this.cached.set(key, { etag: frame.etag, result })
    for (const oldest of this.cached.keys()) {
      if (this.cached.size <= MAX_CACHED) break
      this.cached.delete(oldest)
    }
    return result
  }

  private rejectAll(error: Error) {
    for (const entry of this.pending.values()) {
      clearTimeout(entry.timer)
      entry.reject(error)
    }
    this.pending.clear()
  }
}
