import { create } from 'zustand'

export type ToastKind = 'success' | 'error' | 'info' | 'warning'

export interface Toast {
  id: number
  kind: ToastKind
  message: string
  title?: string
}

interface ToastState {
  toasts: Toast[]
  push: (kind: ToastKind, message: string, title?: string) => number
  dismiss: (id: number) => void
}

let counter = 0
const DEFAULT_TTL = 5000

export const useToastStore = create<ToastState>((set) => ({
  toasts: [],
  push: (kind, message, title) => {
    const id = ++counter
    set((s) => ({ toasts: [...s.toasts, { id, kind, message, title }] }))
    // Errors linger a little longer so they can be read.
    const ttl = kind === 'error' ? 8000 : DEFAULT_TTL
    setTimeout(() => {
      set((s) => ({ toasts: s.toasts.filter((t) => t.id !== id) }))
    }, ttl)
    return id
  },
  dismiss: (id) => set((s) => ({ toasts: s.toasts.filter((t) => t.id !== id) })),
}))

/**
 * Convenience API usable from anywhere (including non-component modules).
 * Prefer this over native alert() for user feedback.
 */
export const toast = {
  success: (message: string, title?: string) => useToastStore.getState().push('success', message, title),
  error: (message: string, title?: string) => useToastStore.getState().push('error', message, title),
  info: (message: string, title?: string) => useToastStore.getState().push('info', message, title),
  warning: (message: string, title?: string) => useToastStore.getState().push('warning', message, title),
}
