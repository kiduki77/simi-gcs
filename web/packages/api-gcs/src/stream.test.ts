import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { connectStream, streamUrl, useStreamStore, type OpsFrame } from './stream'

class FakeSocket {
  onmessage: ((event: MessageEvent) => void) | null = null
  onclose: ((event: CloseEvent) => void) | null = null
  closedWith: number | null = null

  constructor(readonly openedAt: number) {}

  frame(frame: OpsFrame) {
    this.onmessage?.({ data: JSON.stringify({ type: 'snapshot', data: frame }) } as MessageEvent)
  }

  drop(code = 1006) {
    this.onclose?.({ code } as CloseEvent)
  }

  close(code: number) {
    this.closedWith = code
  }
}

const frame: OpsFrame = { server_time: { mono_ms: 1, wall_ms: 1 }, vehicles: [], alerts: [] }

let sockets: FakeSocket[] = []
const onUnauthorized = vi.fn()
const onForbidden = vi.fn()

function connect() {
  return connectStream({
    url: 'ws://gcs/api/gcs/v1/stream',
    onUnauthorized,
    onForbidden,
    openSocket: () => {
      const socket = new FakeSocket(Date.now())
      sockets.push(socket)
      return socket as unknown as WebSocket
    },
  })
}

/** Milliseconds between successive connection attempts. */
function gaps(): number[] {
  return sockets.slice(1).map((socket, i) => socket.openedAt - sockets[i]!.openedAt)
}

beforeEach(() => {
  vi.useFakeTimers()
  sockets = []
})

afterEach(() => {
  vi.useRealTimers()
  onUnauthorized.mockReset()
  onForbidden.mockReset()
})

const latest = () => sockets[sockets.length - 1]!

describe('stream_reconnect_backoff', () => {
  it('waits 0.5 s, then twice as long after each failed attempt, up to 5 s', () => {
    const stop = connect()
    for (let attempt = 0; attempt < 7; attempt += 1) {
      latest().drop()
      vi.runOnlyPendingTimers()
    }
    expect(gaps()).toEqual([500, 1000, 2000, 4000, 5000, 5000, 5000])
    stop()
  })

  it('starts again from 0.5 s once a frame has arrived', () => {
    const stop = connect()
    latest().drop()
    vi.runOnlyPendingTimers()
    latest().drop()
    vi.runOnlyPendingTimers()
    latest().frame(frame)
    latest().drop()
    vi.runOnlyPendingTimers()
    expect(gaps()).toEqual([500, 1000, 500])
    stop()
  })

  it('a socket the server accepts and closes at once still backs off', () => {
    const stop = connect()
    for (let attempt = 0; attempt < 3; attempt += 1) {
      latest().drop(1011)
      vi.runOnlyPendingTimers()
    }
    expect(gaps()).toEqual([500, 1000, 2000])
    stop()
  })

  it('a close with 4401 ends the session and does not reconnect', () => {
    connect()
    latest().drop(4401)
    vi.advanceTimersByTime(60_000)
    expect(onUnauthorized).toHaveBeenCalledOnce()
    expect(sockets).toHaveLength(1)
  })

  it('a close with 4403 goes to the password change and does not reconnect', () => {
    connect()
    latest().drop(4403)
    vi.advanceTimersByTime(60_000)
    expect(onForbidden).toHaveBeenCalledOnce()
    expect(onUnauthorized).not.toHaveBeenCalled()
    expect(sockets).toHaveLength(1)
  })

  it('stopping closes the socket, cancels the pending retry, and forgets the frame', () => {
    const stop = connect()
    latest().frame(frame)
    expect(useStreamStore.getState().frame).toEqual(frame)
    latest().drop()
    stop()
    vi.advanceTimersByTime(60_000)
    expect(sockets).toHaveLength(1)
    expect(useStreamStore.getState()).toEqual({ frame: null, heardAt: null })

    const again = connect()
    again()
    expect(latest().closedWith).toBe(1000)
  })
})

describe('streamUrl', () => {
  it('uses wss under https and ws otherwise, on the page host', () => {
    expect(streamUrl({ protocol: 'https:', host: 'gcs.local:8443' })).toBe('wss://gcs.local:8443/api/gcs/v1/stream')
    expect(streamUrl({ protocol: 'http:', host: '127.0.0.1:8080' })).toBe('ws://127.0.0.1:8080/api/gcs/v1/stream')
  })
})
