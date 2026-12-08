import type { components } from '@simi/api-auth'
import { create } from 'zustand'
import type { ApiError } from './request'

export type Me = components['schemas']['Me']

/** Where the screen stands with the server. Only `signed_in` reaches the app screens. */
export type Session =
  | { readonly kind: 'checking' }
  | { readonly kind: 'check_failed'; readonly error: ApiError }
  /** `expired` is true when a signed-in session ended without the user logging out. */
  | { readonly kind: 'signed_out'; readonly expired: boolean }
  | { readonly kind: 'signed_in'; readonly me: Me }
  /** The user must set a new password before any other screen (G3-02). */
  | { readonly kind: 'password_change'; readonly me: Me }

export const useSessionStore = create<{ session: Session }>(() => ({ session: { kind: 'checking' } }))

function set(session: Session): void {
  useSessionStore.setState({ session })
}

export function sessionChecking(): void {
  set({ kind: 'checking' })
}

export function checkFailed(error: ApiError): void {
  set({ kind: 'check_failed', error })
}

export function signedIn(me: Me): void {
  set(me.must_change ? { kind: 'password_change', me } : { kind: 'signed_in', me })
}

export function signedOut(): void {
  set({ kind: 'signed_out', expired: false })
}

/** The server no longer knows the session: a 401, or the stream closed with 4401. */
export function sessionLost(): void {
  const { session } = useSessionStore.getState()
  if (session.kind === 'signed_in' || session.kind === 'password_change') set({ kind: 'signed_out', expired: true })
}

export function passwordChangeRequired(): void {
  const { session } = useSessionStore.getState()
  if (session.kind === 'signed_in') set({ kind: 'password_change', me: { ...session.me, must_change: true } })
}
