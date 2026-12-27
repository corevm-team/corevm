// A numeric state is the scheduled delay in seconds.
export type Connection = 'connecting' | 'connected' | 'retrying' | 'offline' | 'expired' | 'changed' | number

export function consoleReconnect(token: string, report: (state: Connection) => void, connect: () => void, close: () => void) {
  let timer: ReturnType<typeof setTimeout> | undefined
  let probe: AbortController | undefined
  let delay = 2
  let stopped = false
  let active = false
  let openedAt: number | undefined

  function cancelTimer() {
    clearTimeout(timer)
    timer = undefined
  }

  function stop(reason?: 'expired' | 'changed') {
    if (stopped) return
    stopped = true
    cancelTimer()
    probe?.abort()
    window.removeEventListener('storage', checkSession)
    window.removeEventListener('offline', offline)
    window.removeEventListener('online', online)
    if (reason) {
      report(reason)
      if (active) close()
    }
  }

  function checkSession() {
    if (localStorage.getItem('vmm_token') !== token) stop('changed')
    return !stopped
  }

  function offline() {
    if (stopped) return
    if (active) close()
    cancelTimer()
    report('offline')
  }

  function online() {
    if (!active && !probe && timer === undefined && checkSession()) void retry(true)
  }

  function start() {
    if (active || probe || !checkSession()) return
    cancelTimer()
    if (!navigator.onLine) return offline()
    active = true
    connect()
  }

  // Upgrade failures hide their HTTP status. Only a separate 401 proves rejection.
  async function retry(immediate = false) {
    if (!checkSession() || active || probe) return
    if (!navigator.onLine) return offline()
    report('retrying')
    const controller = new AbortController()
    probe = controller
    const timeout = setTimeout(() => controller.abort(), 5000)
    let unauthorized = false
    try {
      // Avoid the API interceptor's automatic redirect on 401.
      const response = await fetch('/api/auth/me', {
        headers: { Authorization: 'Bearer ' + token }, cache: 'no-store', redirect: 'error', signal: controller.signal,
      })
      unauthorized = response.status === 401
    } catch {
      // Inconclusive probes use the same backoff as other connection failures.
    } finally {
      clearTimeout(timeout)
      probe = undefined
    }
    if (!checkSession()) return
    if (unauthorized) return stop('expired')
    if (!navigator.onLine) return offline()
    if (immediate) return start()
    report(delay)
    timer = setTimeout(retryNow, delay * 1000)
    delay = Math.min(30, delay * 2)
  }

  function retryNow() {
    if (timer === undefined) return
    report('retrying')
    start()
  }

  window.addEventListener('storage', checkSession)
  window.addEventListener('offline', offline)
  window.addEventListener('online', online)
  return {
    start, retryNow, dispose: () => stop(),
    opened() {
      if (!checkSession()) return
      openedAt = performance.now()
      report('connected')
    },
    disconnected() {
      active = false
      if (openedAt !== undefined && performance.now() - openedAt >= 30_000) delay = 2
      openedAt = undefined
      void retry()
    },
  }
}
