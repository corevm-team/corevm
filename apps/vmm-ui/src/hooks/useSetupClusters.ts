import { useCallback, useState } from 'react'
import { useClusterStore } from '../stores/clusterStore'
import useInventoryRefresh from './useInventoryRefresh'

export default function useSetupClusters(enabled: boolean) {
  const fetchClusters = useClusterStore(s => s.fetchClusters)
  const load = useCallback(async () => {
    if (enabled) await fetchClusters()
  }, [enabled, fetchClusters])
  const initial = useInventoryRefresh(load)
  const [retry, setRetry] = useState<'loading' | 'ready' | 'error'>()
  async function reload() {
    setRetry('loading')
    try {
      await load()
      setRetry('ready')
    } catch {
      setRetry('error')
    }
  }
  return { state: retry ?? initial, reload }
}
