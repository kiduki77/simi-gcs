import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiError, apiRequest, checkSession, login, logout, useSessionStore, type Me } from './index'

const operator: Me = { id: 2, username: 'pilot', role: 'operator', must_change: false }

function reply(status: number, body?: unknown): Response {
  return new Response(body === undefined ? null : JSON.stringify(body), {
    status,
    headers: { 'content-type': 'application/json' },
  })
}

function envelope(status: number, code: string, params: Record<string, unknown> = {}): Response {
  return reply(status, { code, status, params })
}

const fetchMock = vi.fn<typeof fetch>()

beforeEach(() => {
  vi.stubGlobal('fetch', fetchMock)
  useSessionStore.setState({ session: { kind: 'checking' } })
})

afterEach(() => {
  fetchMock.mockReset()
  vi.unstubAllGlobals()
})

const kind = () => useSessionStore.getState().session.kind

describe('session', () => {
  it('a cookie the server does not know starts signed out, not expired', async () => {
    fetchMock.mockResolvedValueOnce(envelope(401, 'unauthorized'))
    await checkSession()
    expect(useSessionStore.getState().session).toEqual({ kind: 'signed_out', expired: false })
  })

  it('a server that cannot answer the check is not mistaken for a logged-out user', async () => {
    fetchMock.mockResolvedValueOnce(envelope(503, 'storage_unavailable'))
    await checkSession()
    const session = useSessionStore.getState().session
    expect(session.kind).toBe('check_failed')
    expect(session.kind === 'check_failed' && session.error.code).toBe('storage_unavailable')
  })

  it('logging in signs in, and any later 401 ends the session as expired', async () => {
    fetchMock.mockResolvedValueOnce(reply(200, operator))
    await login('pilot', 'correct horse')
    expect(useSessionStore.getState().session).toEqual({ kind: 'signed_in', me: operator })

    fetchMock.mockResolvedValueOnce(envelope(401, 'session_expired'))
    await expect(apiRequest('/api/ops/v1/vehicles')).rejects.toMatchObject({ status: 401, code: 'session_expired' })
    expect(useSessionStore.getState().session).toEqual({ kind: 'signed_out', expired: true })
  })

  it('a wrong password is an error, not a session change', async () => {
    useSessionStore.setState({ session: { kind: 'signed_out', expired: false } })
    fetchMock.mockResolvedValueOnce(envelope(401, 'invalid_credentials'))
    await expect(login('pilot', 'nope')).rejects.toMatchObject({ code: 'invalid_credentials' })
    expect(useSessionStore.getState().session).toEqual({ kind: 'signed_out', expired: false })
  })

  it('an account that must change its password reaches only the password change', async () => {
    fetchMock.mockResolvedValueOnce(reply(200, { ...operator, must_change: true }))
    await checkSession()
    expect(kind()).toBe('password_change')

    useSessionStore.setState({ session: { kind: 'signed_in', me: operator } })
    fetchMock.mockResolvedValueOnce(envelope(403, 'password_change_required'))
    await expect(apiRequest('/api/ops/v1/vehicles')).rejects.toBeInstanceOf(ApiError)
    expect(kind()).toBe('password_change')
  })

  it('logging out of a session the server already ended still logs out', async () => {
    useSessionStore.setState({ session: { kind: 'signed_in', me: operator } })
    fetchMock.mockResolvedValueOnce(envelope(401, 'session_expired'))
    await logout()
    expect(useSessionStore.getState().session).toEqual({ kind: 'signed_out', expired: false })
  })

  it('a request that never reached the GCS is told apart from a refusal', async () => {
    fetchMock.mockRejectedValueOnce(new TypeError('Failed to fetch'))
    await expect(apiRequest('/api/auth/v1/me')).rejects.toMatchObject({ status: 0, code: 'gcs_unreachable' })
  })

  it('an error without an envelope is named by its status', async () => {
    fetchMock.mockResolvedValueOnce(new Response('Bad Gateway', { status: 502 }))
    await expect(apiRequest('/api/auth/v1/me')).rejects.toMatchObject({ status: 502, code: 'internal_error' })
  })
})
