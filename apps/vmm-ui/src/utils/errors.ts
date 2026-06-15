import axios from 'axios'

/**
 * Turn any thrown value (axios error, fetch Response error, raw Error) into a
 * concise, user-safe message. Falls back to a generic message rather than
 * leaking raw backend internals (stack traces, paths) to the UI.
 */
export function errorMessage(err: unknown, fallback = 'Something went wrong. Please try again.'): string {
  if (axios.isAxiosError(err)) {
    const data = err.response?.data as { error?: string; message?: string } | undefined
    const msg = data?.error || data?.message
    if (typeof msg === 'string' && msg.trim()) return msg
    if (err.response?.status === 401) return 'Your session has expired. Please sign in again.'
    if (err.response?.status === 403) return 'You do not have permission to perform this action.'
    if (err.code === 'ERR_NETWORK') return 'Cannot reach the server. Check your connection.'
    return fallback
  }
  if (err instanceof Error && err.message) return err.message
  if (typeof err === 'string' && err.trim()) return err
  return fallback
}
