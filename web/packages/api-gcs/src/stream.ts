/**
 * The app stream client, `/api/gcs/v1/stream`. One connection feeds one store; screens read it through selectors.
 * The client reconnects from 0.5 s doubling to 5 s. A close with 4401 (session over) or 4403 (refused) is final and is
 * handed to the caller instead. Whether the GCS is reachable is the one state the screen judges itself: no frame for
 * 5 s means the connection is lost, whatever the socket says.
 */
import { useEffect, useState } from 'react'
import { create } from 'zustand'
import type { components } from './index'

export type OpsFrame = components['schemas']['OpsFrame']
type GcsStreamMessage = components['schemas']['GcsStreamMessage']

export const STREAM_PATH = '/api/gcs/v1/stream'
export const RECONNECT_FIRST_MS = 500
export const RECONNECT_MAX_MS = 5_000
export const FRAME_SILENCE_MS = 5_000
export const CLOSE_UNAUTHORIZED = 4401
export const CLOSE_FORBIDDEN = 4403

export interface StreamState {
  /** The newest frame, kept while reconnecting so the screen can show the last known values as frozen. */
  readonly frame: OpsFrame | null
  /** Client clock (ms) of the newest frame, or of the moment the client started waiting for the first one. */
  readonly heardAt: number | null
}

export const useStreamStore = create<StreamState>(() => ({ frame: null, heardAt: null }))

export function reconnectDelayMs(failures: number): number {
  return Math.min(RECONNECT_FIRST_MS * 2 ** failures, RECONNECT_MAX_MS)
}

export function streamUrl(location: Pick<Location, 'protocol' | 'host'>): string {
  return `${location.protocol === 'https:' ? 'wss:' : 'ws:'}//${location.host}${STREAM_PATH}`
}

export interface StreamOptions {
  readonly url: string
  /** The session ended (close 4401). The client does not reconnect. */
  readonly onUnauthorized: () => void
  /** The server refused the session (close 4403), as when the password must change. The client does not reconnect. */
  readonly onForbidden: () => void
  readonly now?: () => number
  readonly openSocket?: (url: string) => WebSocket
}

/** Connects and keeps the store fed until the returned function is called. */
export function connectStream(options: StreamOptions): () => void {
  const now = options.now ?? Date.now
  const openSocket = options.openSocket ?? ((url: string) => new WebSocket(url))
  let failures = 0
  let socket: WebSocket | null = null
  let retry: ReturnType<typeof setTimeout> | null = null
  let stopped = false

  useStreamStore.setState({ heardAt: now() })

  const open = () => {
    retry = null
    const current = openSocket(options.url)
    socket = current
    current.onmessage = (event: MessageEvent) => {
      if (typeof event.data !== 'string') return
      const message = JSON.parse(event.data) as GcsStreamMessage
      if (message.type !== 'snapshot') return
      // Reset only once a frame arrives: a server that accepts and then closes at once must still back off.
      failures = 0
      useStreamStore.setState({ frame: message.data, heardAt: now() })
    }
    current.onclose = (event: CloseEvent) => {
      if (stopped || socket !== current) return
      socket = null
      if (event.code === CLOSE_UNAUTHORIZED) return options.onUnauthorized()
      if (event.code === CLOSE_FORBIDDEN) return options.onForbidden()
      retry = setTimeout(open, reconnectDelayMs(failures))
      failures += 1
    }
  }

  open()
  return () => {
    stopped = true
    if (retry !== null) clearTimeout(retry)
    socket?.close(1000)
    socket = null
    useStreamStore.setState({ frame: null, heardAt: null })
  }
}

/** Whether the GCS is lost by the 5 s rule, judged again every second. */
export function useGcsLost(now: () => number = Date.now): boolean {
  const heardAt = useStreamStore((state) => state.heardAt)
  const [clock, setClock] = useState(now)
  useEffect(() => {
    const tick = setInterval(() => setClock(now()), 1_000)
    return () => clearInterval(tick)
  }, [now])
  return heardAt !== null && Math.max(clock, heardAt) - heardAt >= FRAME_SILENCE_MS
}
