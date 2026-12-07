/**
 * Floating toast queue. At most three, newest on top, five seconds each; the component keeps the time.
 * It holds a copy of the event (a bundle is a synthetic event whose id changes when the alert clears).
 * A repeat replaces the copy and keeps the timer.
 * The event type belongs to the app, so each app creates its queue with createToastQueue.
 */
import { create } from 'zustand'

export const TOAST_MS = 5_000

export const MAX_TOASTS = 3

export interface ToastEntry<E> {
  readonly id: string
  readonly event: E
}

export interface ToastQueueState<E> {
  toasts: readonly ToastEntry<E>[]
  show: (event: E, id?: string) => boolean
  dismiss: (id: string) => void
  dismissAll: () => void
}

export function createToastQueue<E extends { readonly id: string }>() {
  return create<ToastQueueState<E>>((set, get) => ({
    toasts: [],

    show: (event, id = event.id) => {
      const current = get().toasts
      if (current.some((toast) => toast.id === id)) {
        set({ toasts: current.map((toast) => (toast.id === id ? { id, event } : toast)) })
        return false
      }
      set({ toasts: [{ id, event }, ...current].slice(0, MAX_TOASTS) })
      return true
    },

    dismiss: (id) => {
      const current = get().toasts
      if (!current.some((toast) => toast.id === id)) return
      set({ toasts: current.filter((toast) => toast.id !== id) })
    },

    dismissAll: () => {
      if (get().toasts.length > 0) set({ toasts: [] })
    },
  }))
}
