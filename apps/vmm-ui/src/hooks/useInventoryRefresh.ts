import { useEffect, useState } from 'react'

export default function useInventoryRefresh(load: () => Promise<void>, interval = 0, revision = 0) {
  const [state, setState] = useState<'loading' | 'ready' | 'error'>('loading')
  useEffect(() => {
    let active = true
    let timer: number
    async function refresh() {
      try {
        await load()
        if (active) setState('ready')
      } catch {
        if (active) setState('error')
      } finally {
        if (active && interval) timer = window.setTimeout(refresh, interval)
      }
    }
    refresh()
    return () => { active = false; clearTimeout(timer) }
  }, [load, interval, revision])
  return state
}
