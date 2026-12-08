import type { components } from '@simi/api-auth'
import { useEffect } from 'react'
import { ApiError, apiRequest } from './request'
import {
  checkFailed,
  sessionChecking,
  signedIn,
  signedOut,
  useSessionStore,
  type Me,
  type Session,
} from './store'

export const AUTH = '/api/auth/v1'

export type FirstAdminRequest = components['schemas']['FirstAdminRequest']

let checking: Promise<void> | null = null

/** Asks the server who the cookie belongs to. Concurrent calls share one request. */
export function checkSession(): Promise<void> {
  checking ??= (async () => {
    sessionChecking()
    try {
      signedIn(await apiRequest<Me>(`${AUTH}/me`))
    } catch (error) {
      if (error instanceof ApiError && error.status === 401) signedOut()
      else checkFailed(error instanceof ApiError ? error : new ApiError(0, 'internal_error'))
    } finally {
      checking = null
    }
  })()
  return checking
}

/** Reads the session again without leaving the current screen, as after a stream close 4403. */
export async function refreshSession(): Promise<void> {
  signedIn(await apiRequest<Me>(`${AUTH}/me`))
}

export async function login(username: string, password: string): Promise<void> {
  signedIn(await apiRequest<Me>(`${AUTH}/login`, { method: 'POST', body: JSON.stringify({ username, password }) }))
}

export async function createFirstAdmin(request: FirstAdminRequest): Promise<void> {
  signedIn(await apiRequest<Me>(`${AUTH}/first-admin`, { method: 'POST', body: JSON.stringify(request) }))
}

/** Whether the server has no admin yet, so the login screen offers to create the first one. */
export async function firstAdminNeeded(): Promise<boolean> {
  const status = await apiRequest<components['schemas']['FirstAdminStatus']>(`${AUTH}/first-admin`)
  return status.needed
}

export async function logout(): Promise<void> {
  try {
    await apiRequest<void>(`${AUTH}/logout`, { method: 'POST' })
  } catch (error) {
    // A session the server already ended is logged out all the same.
    if (!(error instanceof ApiError && error.status === 401)) throw error
  }
  signedOut()
}

/** The current session. The first caller starts the check against the server. */
export function useSession(): Session {
  const session = useSessionStore((state) => state.session)
  const unchecked = session.kind === 'checking'
  useEffect(() => {
    if (unchecked) void checkSession()
  }, [unchecked])
  return session
}
