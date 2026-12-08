import { useSessionStore, type Me } from '@simi/auth'
import { LanguageProvider } from '@simi/i18n'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, fireEvent, render, screen } from '@testing-library/react'
import { createMemoryRouter, RouterProvider } from 'react-router'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { BASENAME, routes } from './routes'

/** A GCS with one account, `pilot` / `correct horse`, that answers like the real auth routes. */
class FakeGcs {
  adminExists = true
  signedIn = false

  readonly fetch = vi.fn(async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
    const path = String(input)
    const method = init?.method ?? 'GET'
    const body = typeof init?.body === 'string' ? (JSON.parse(init.body) as Record<string, string>) : {}
    if (path === '/api/auth/v1/me') return this.signedIn ? json(200, pilot) : refusal(401, 'unauthorized')
    if (path === '/api/auth/v1/first-admin' && method === 'GET') return json(200, { needed: !this.adminExists })
    if (path === '/api/auth/v1/first-admin' && method === 'POST') {
      if (body.install_token !== 'token-123') return refusal(403, 'install_token_invalid')
      this.adminExists = true
      this.signedIn = true
      return json(201, { ...pilot, username: body.username, role: 'admin' })
    }
    if (path === '/api/auth/v1/login') {
      if (body.username !== 'pilot' || body.password !== 'correct horse') return refusal(401, 'invalid_credentials')
      this.signedIn = true
      return json(200, pilot)
    }
    if (path === '/api/auth/v1/logout') {
      this.signedIn = false
      return new Response(null, { status: 204 })
    }
    return refusal(404, 'not_found')
  })
}

class FakeSocket {
  static opened: FakeSocket[] = []
  onmessage: ((event: MessageEvent) => void) | null = null
  onclose: ((event: CloseEvent) => void) | null = null

  constructor(readonly url: string) {
    FakeSocket.opened.push(this)
  }

  close() {}

  frame() {
    this.onmessage?.({
      data: JSON.stringify({ type: 'snapshot', data: { server_time: { mono_ms: 0, wall_ms: 0 }, vehicles: [], alerts: [] } }),
    } as MessageEvent)
  }
}

const pilot: Me = { id: 2, username: 'pilot', role: 'operator', must_change: false }

function json(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } })
}

function refusal(status: number, code: string): Response {
  return json(status, { code, status, params: {} })
}

let gcs: FakeGcs

beforeEach(() => {
  gcs = new FakeGcs()
  FakeSocket.opened = []
  vi.stubGlobal('fetch', gcs.fetch)
  vi.stubGlobal('WebSocket', FakeSocket)
  useSessionStore.setState({ session: { kind: 'checking' } })
})

afterEach(() => {
  vi.useRealTimers()
  vi.unstubAllGlobals()
})

function openAt(path: string) {
  const router = createMemoryRouter(routes, { basename: BASENAME, initialEntries: [path] })
  render(
    <QueryClientProvider client={new QueryClient()}>
      <LanguageProvider language="ko">
        <RouterProvider router={router} />
      </LanguageProvider>
    </QueryClientProvider>,
  )
  return router
}

async function logIn(username: string, password: string) {
  fireEvent.change(await screen.findByLabelText('아이디'), { target: { value: username } })
  fireEvent.change(screen.getByLabelText('비밀번호'), { target: { value: password } })
  fireEvent.click(screen.getByRole('button', { name: '로그인' }))
}

const latestSocket = () => FakeSocket.opened[FakeSocket.opened.length - 1]!

describe('login and the app shell', () => {
  it('sends a visitor to the login screen and back to the address they asked for', async () => {
    const router = openAt('/gcs/review')
    expect(await screen.findByRole('heading', { name: '로그인' })).toBeInTheDocument()
    expect(router.state.location.pathname).toBe('/gcs/login')

    await logIn('pilot', 'correct horse')
    expect(await screen.findByRole('heading', { level: 1, name: '검토' })).toBeInTheDocument()
    expect(router.state.location.pathname).toBe('/gcs/review')
  })

  it('shows a wrong password in place without a retry button', async () => {
    openAt('/gcs/ops')
    await logIn('pilot', 'wrong')
    expect(await screen.findByRole('alert')).toHaveTextContent('아이디나 비밀번호가 맞지 않습니다')
    expect(screen.queryByRole('button', { name: '다시 시도' })).toBeNull()
  })

  it('creates the first admin and lands on the empty operations screen with the rail', async () => {
    gcs.adminExists = false
    const router = openAt('/gcs/')
    expect(await screen.findByRole('heading', { name: '첫 관리자 만들기' })).toBeInTheDocument()
    fireEvent.change(screen.getByLabelText('아이디'), { target: { value: 'admin' } })
    fireEvent.change(screen.getByLabelText('비밀번호'), { target: { value: 'correct horse' } })
    fireEvent.change(screen.getByLabelText('설치 토큰'), { target: { value: ' token-123\n' } })
    fireEvent.click(screen.getByRole('button', { name: '관리자 만들기' }))

    expect(await screen.findByRole('heading', { level: 1, name: '운용' })).toBeInTheDocument()
    expect(router.state.location.pathname).toBe('/gcs/ops')
    const rail = screen.getByRole('navigation', { name: '화면' })
    for (const name of ['운용', '계획', '검토', '기체', 'AI', '설정', '계정']) {
      expect(rail).toHaveTextContent(name)
    }
    expect(latestSocket().url).toMatch(/\/api\/gcs\/v1\/stream$/)
  })

  it('a stream closed with 4401 ends the session and returns to login with a notice', async () => {
    gcs.signedIn = true
    const router = openAt('/gcs/ops')
    expect(await screen.findByRole('heading', { level: 1, name: '운용' })).toBeInTheDocument()
    gcs.signedIn = false
    act(() => latestSocket().onclose?.({ code: 4401 } as CloseEvent))

    expect(await screen.findByText('세션이 끝났습니다. 다시 로그인하세요.')).toBeInTheDocument()
    expect(router.state.location.pathname).toBe('/gcs/login')
    expect(router.state.location.search).toBe('?next=%2Fops')
  })

  it('logging out from the account menu returns to login', async () => {
    gcs.signedIn = true
    openAt('/gcs/ops')
    fireEvent.click(await screen.findByRole('button', { name: '계정' }))
    expect(await screen.findByText('운용자')).toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: '로그아웃' }))
    expect(await screen.findByRole('heading', { name: '로그인' })).toBeInTheDocument()
    expect(screen.queryByText('세션이 끝났습니다. 다시 로그인하세요.')).toBeNull()
  })

  it('shows the GCS lost banner after 5 s without a frame and clears it on the next frame', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true })
    gcs.signedIn = true
    openAt('/gcs/ops')
    expect(await screen.findByRole('heading', { level: 1, name: '운용' })).toBeInTheDocument()
    act(() => latestSocket().frame())
    expect(screen.getByRole('status')).toHaveTextContent('GCS 연결됨')

    act(() => vi.advanceTimersByTime(6_000))
    expect(screen.getByRole('alert')).toHaveTextContent('모든 실시간 값이 멈춰 있습니다')

    act(() => {
      latestSocket().frame()
      vi.advanceTimersByTime(1_000)
    })
    expect(screen.queryByRole('alert')).toBeNull()
  })
})
