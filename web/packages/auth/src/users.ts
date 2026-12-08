/** Signup and the admin's user management (PLT-03, PLT-04). */
import type { components } from '@simi/api-auth'
import { ApiError, apiRequest } from './request'
import { AUTH } from './session'

type Schemas = components['schemas']

export type AccountRole = Schemas['AccountRole']
export type User = Schemas['User']
export type PendingSignup = Schemas['PendingSignup']
export type UserDirectory = Schemas['UserDirectory']
export type SignupRequest = Schemas['SignupRequest']
export type SignupField = Schemas['SignupField']
export type FieldError = Schemas['FieldError']

/** Always resolves the same way whether or not the username is taken; the server does not say. */
export async function signUp(request: SignupRequest): Promise<void> {
  await apiRequest<void>(`${AUTH}/signup`, { method: 'POST', body: JSON.stringify(request) })
}

/** The per-field reasons of a 422 `invalid_signup`, or none for any other error. */
export function signupFieldErrors(error: unknown): readonly FieldError[] {
  if (!(error instanceof ApiError) || error.code !== 'invalid_signup') return []
  const errors = (error.params as Partial<Schemas['SignupFieldErrors']>).errors
  return Array.isArray(errors) ? errors : []
}

export function listUsers(): Promise<UserDirectory> {
  return apiRequest<UserDirectory>(`${AUTH}/users`)
}

export function setUserRole(id: number, role: AccountRole): Promise<User> {
  return apiRequest<User>(`${AUTH}/users/${id}`, { method: 'PATCH', body: JSON.stringify({ role }) })
}

export async function resetUserPassword(id: number, password: string): Promise<void> {
  await apiRequest<void>(`${AUTH}/users/${id}/reset-password`, { method: 'POST', body: JSON.stringify({ password }) })
}

export async function deleteUser(id: number): Promise<void> {
  await apiRequest<void>(`${AUTH}/users/${id}`, { method: 'DELETE' })
}

export function approveSignup(id: number): Promise<User> {
  return apiRequest<User>(`${AUTH}/signup-requests/${id}/approve`, { method: 'POST' })
}

export async function rejectSignup(id: number): Promise<void> {
  await apiRequest<void>(`${AUTH}/signup-requests/${id}/reject`, { method: 'POST' })
}
