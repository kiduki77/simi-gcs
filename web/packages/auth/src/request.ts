/**
 * The one way the screens call the GCS API. Every refusal becomes an `ApiError` carrying the server's error envelope,
 * and a 401 on a signed-in screen ends the session here, so no screen has to notice an expired cookie itself.
 */
import { passwordChangeRequired, sessionLost } from './store'

/** The code `ApiError` carries when the request never got an answer from the GCS. */
export const UNREACHABLE = 'gcs_unreachable'

const PASSWORD_CHANGE_REQUIRED = 'password_change_required'

export class ApiError extends Error {
  readonly status: number
  readonly code: string
  readonly params: Readonly<Record<string, unknown>>

  constructor(status: number, code: string, params: Readonly<Record<string, unknown>> = {}) {
    super(code)
    this.name = 'ApiError'
    this.status = status
    this.code = code
    this.params = params
  }
}

function envelopeOf(status: number, body: unknown): ApiError {
  if (typeof body === 'object' && body !== null) {
    const { code, params } = body as { code?: unknown; params?: unknown }
    if (typeof code === 'string') {
      const facts = typeof params === 'object' && params !== null ? (params as Record<string, unknown>) : {}
      return new ApiError(status, code, facts)
    }
  }
  return new ApiError(status, status >= 500 ? 'internal_error' : 'request_failed')
}

/**
 * Sends a request on the session cookie and returns the parsed JSON body, or `undefined` for 204.
 * Throws `ApiError`. A 401 also ends the session, and a 403 `password_change_required` blocks every screen but the
 * password change.
 */
export async function apiRequest<T>(path: string, init: RequestInit = {}): Promise<T> {
  const headers = new Headers(init.headers)
  if (typeof init.body === 'string' && !headers.has('content-type')) headers.set('content-type', 'application/json')
  let response: Response
  try {
    response = await fetch(path, { ...init, headers, credentials: 'same-origin' })
  } catch {
    throw new ApiError(0, UNREACHABLE)
  }
  if (response.status === 204) return undefined as T
  const body: unknown = await response.json().catch(() => null)
  if (response.ok) return body as T
  const error = envelopeOf(response.status, body)
  if (response.status === 401) sessionLost()
  if (error.code === PASSWORD_CHANGE_REQUIRED) passwordChangeRequired()
  throw error
}
