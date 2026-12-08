import { useSessionStore, type Me, type PendingSignup, type User } from '@simi/auth'
import { LanguageProvider } from '@simi/i18n'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { createMemoryRouter, RouterProvider } from 'react-router'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { BASENAME, routes } from '../../routes'

const PASSWORD = 'correct horse'

function account(id: number, username: string, role: User['role']): User {
  return {
    id,
    username,
    role,
    must_change: false,
    name: '',
    organization: '',
    contact: '',
    created_at: '2026-12-08T00:00:00Z',
  }
}

/** A GCS whose accounts routes keep state like the real ones, for one admin and whoever signs up. */
class FakeGcs {
  users: User[] = [account(1, 'admin', 'admin')]
  requests: (PendingSignup & { password: string })[] = []
  signedIn: User | null = null
  refuse: { path: string; status: number; code: string; params?: object } | null = null
  readonly calls: { method: string; path: string; body: unknown }[] = []

  readonly fetch = vi.fn(async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
    const path = String(input)
    const method = init?.method ?? 'GET'
    const body = typeof init?.body === 'string' ? (JSON.parse(init.body) as Record<string, string>) : {}
    this.calls.push({ method, path, body })
    if (this.refuse?.path === path && method !== 'GET') {
      return json(this.refuse.status, { code: this.refuse.code, status: this.refuse.status, params: this.refuse.params ?? {} })
    }
    const me = (user: User): Me => ({ id: user.id, username: user.username, role: user.role, must_change: user.must_change })
    if (path === '/api/auth/v1/me') return this.signedIn ? json(200, me(this.signedIn)) : refusal(401, 'unauthorized')
    if (path === '/api/auth/v1/first-admin') return json(200, { needed: false })
    if (path === '/api/auth/v1/login') {
      const user = this.users.find((u) => u.username === body.username)
      if (user === undefined || body.password !== PASSWORD) return refusal(401, 'invalid_credentials')
      this.signedIn = user
      return json(200, me(user))
    }
    if (path === '/api/auth/v1/signup') {
      const field = (name: string) => body[name] ?? ''
      this.requests.push({
        id: 7,
        username: field('username'),
        name: field('name'),
        organization: field('organization'),
        contact: field('contact'),
        password: field('password'),
        created_at: '2026-12-08T01:00:00Z',
      })
      return new Response(null, { status: 201 })
    }
    if (path === '/api/auth/v1/users') {
      return json(200, { users: this.users, signup_requests: this.requests.map(({ password: _, ...r }) => r) })
    }
    const approve = /^\/api\/auth\/v1\/signup-requests\/(\d+)\/approve$/.exec(path)
    if (approve !== null) {
      const request = this.requests.find((r) => r.id === Number(approve[1]))!
      this.requests = this.requests.filter((r) => r !== request)
      const user = { ...account(2, request.username, 'operator'), name: request.name }
      this.users.push(user)
      return json(201, user)
    }
    const user = /^\/api\/auth\/v1\/users\/(\d+)$/.exec(path)
    if (user !== null && method === 'DELETE') {
      this.users = this.users.filter((u) => u.id !== Number(user[1]))
      return new Response(null, { status: 204 })
    }
    if (/^\/api\/auth\/v1\/users\/\d+\/reset-password$/.test(path)) return new Response(null, { status: 204 })
    return refusal(404, 'not_found')
  })
}

class FakeSocket {
  onmessage: ((event: MessageEvent) => void) | null = null
  onclose: ((event: CloseEvent) => void) | null = null
  close() {}
}

function json(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } })
}

function refusal(status: number, code: string): Response {
  return json(status, { code, status, params: {} })
}

let gcs: FakeGcs

beforeEach(() => {
  gcs = new FakeGcs()
  vi.stubGlobal('fetch', gcs.fetch)
  vi.stubGlobal('WebSocket', FakeSocket)
  useSessionStore.setState({ session: { kind: 'checking' } })
})

afterEach(() => {
  vi.unstubAllGlobals()
})

function openAt(path: string) {
  useSessionStore.setState({ session: { kind: 'checking' } })
  const router = createMemoryRouter(routes, { basename: BASENAME, initialEntries: [path] })
  render(
    <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
      <LanguageProvider language="ko">
        <RouterProvider router={router} />
      </LanguageProvider>
    </QueryClientProvider>,
  )
  return router
}

async function fillSignup(fields: Record<string, string>) {
  fireEvent.click(await screen.findByRole('button', { name: '가입 신청' }))
  expect(await screen.findByRole('heading', { name: '가입 신청' })).toBeInTheDocument()
  for (const [label, value] of Object.entries(fields)) {
    fireEvent.change(screen.getByLabelText(label), { target: { value } })
  }
  fireEvent.click(screen.getByRole('button', { name: '신청하기' }))
}

describe('signup and user management', () => {
  it('a visitor signs up, the admin approves, and the visitor logs in', async () => {
    openAt('/gcs/login')
    await fillSignup({ 아이디: 'newbie', 비밀번호: PASSWORD, 이름: '김조종', 연락처: '010-1234-5678' })
    expect(await screen.findByText('신청을 받았습니다')).toBeInTheDocument()
    cleanup()

    gcs.signedIn = gcs.users[0]!
    openAt('/gcs/ops?settings=security')
    const dialog = await screen.findByRole('dialog', { name: '사용자' })
    expect(await within(dialog).findByText('가입 신청 1건')).toBeInTheDocument()
    expect(within(dialog).getByText('김조종 · 010-1234-5678')).toBeInTheDocument()
    fireEvent.click(within(dialog).getByRole('button', { name: '승인' }))
    expect(await within(dialog).findByText('기다리는 신청이 없습니다.')).toBeInTheDocument()
    expect(within(dialog).getByText('newbie')).toBeInTheDocument()
    expect(gcs.calls).toContainEqual({ method: 'POST', path: '/api/auth/v1/signup-requests/7/approve', body: {} })
    cleanup()

    gcs.signedIn = null
    openAt('/gcs/login')
    fireEvent.change(await screen.findByLabelText('아이디'), { target: { value: 'newbie' } })
    fireEvent.change(screen.getByLabelText('비밀번호'), { target: { value: PASSWORD } })
    fireEvent.click(screen.getByRole('button', { name: '로그인' }))
    expect(await screen.findByRole('heading', { level: 1, name: '운용' })).toBeInTheDocument()
  })

  it('shows each field the server refused in place', async () => {
    gcs.refuse = {
      path: '/api/auth/v1/signup',
      status: 422,
      code: 'invalid_signup',
      params: {
        errors: [
          { field: 'password', code: 'too_short' },
          { field: 'contact', code: 'required' },
        ],
      },
    }
    openAt('/gcs/login')
    await fillSignup({ 아이디: 'newbie', 비밀번호: 'short', 이름: '김조종' })
    expect(await screen.findByText('너무 짧습니다. 8자 이상이어야 합니다.')).toBeInTheDocument()
    expect(screen.getByLabelText('비밀번호')).toHaveAttribute('aria-invalid', 'true')
    expect(screen.getByLabelText('연락처')).toHaveAccessibleDescription('채워야 합니다.')
    expect(screen.getByLabelText('이름')).toHaveAttribute('aria-invalid', 'false')
  })

  it('shows the last admin refusal and deletes or resets another account', async () => {
    gcs.users.push(account(2, 'pilot', 'operator'))
    gcs.signedIn = gcs.users[0]!
    gcs.refuse = { path: '/api/auth/v1/users/1', status: 409, code: 'last_admin' }
    openAt('/gcs/ops?settings=security')
    const dialog = await screen.findByRole('dialog', { name: '사용자' })
    const rows = await within(dialog).findAllByRole('row')
    const adminRow = rows.find((row) => within(row).queryByText('admin') !== null)!
    const pilotRow = rows.find((row) => within(row).queryByText('pilot') !== null)!
    expect(within(adminRow).queryByRole('button', { name: '비밀번호 재설정' })).toBeNull()

    fireEvent.click(within(adminRow).getByRole('button', { name: '삭제' }))
    fireEvent.click(within(await screen.findByRole('alertdialog')).getByRole('button', { name: '삭제' }))
    expect(await screen.findByText(/마지막 관리자는/)).toBeInTheDocument()

    fireEvent.click(within(pilotRow).getByRole('button', { name: '비밀번호 재설정' }))
    fireEvent.change(await screen.findByLabelText('임시 비밀번호'), { target: { value: 'temporary pass' } })
    fireEvent.click(within(screen.getByRole('dialog', { name: 'pilot 비밀번호 재설정' })).getByRole('button', { name: '비밀번호 재설정' }))
    await waitFor(() =>
      expect(gcs.calls).toContainEqual({
        method: 'POST',
        path: '/api/auth/v1/users/2/reset-password',
        body: { password: 'temporary pass' },
      }),
    )

    fireEvent.click(within(pilotRow).getByRole('button', { name: '삭제' }))
    fireEvent.click(within(await screen.findByRole('alertdialog')).getByRole('button', { name: '삭제' }))
    await waitFor(() => expect(within(dialog).queryByText('pilot')).toBeNull())
  })

  it('an operator never sees the users', async () => {
    gcs.users.push(account(2, 'pilot', 'operator'))
    gcs.signedIn = gcs.users[1]!
    openAt('/gcs/ops?settings=security')
    expect(await screen.findByRole('heading', { level: 1, name: '운용' })).toBeInTheDocument()
    expect(screen.queryByRole('dialog')).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: '계정' }))
    expect(await screen.findByText('운용자')).toBeInTheDocument()
    expect(screen.queryByText('사용자 관리')).toBeNull()
    expect(gcs.calls.some((call) => call.path === '/api/auth/v1/users')).toBe(false)
  })
})
