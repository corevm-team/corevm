import ClusterIdentity from './ClusterIdentity'
import { Fragment, useEffect, useState, type ReactNode } from 'react'
import { Navigate, useNavigate, useParams, useSearchParams } from 'react-router-dom'
import { useClusterStore } from '../../stores/clusterStore'
import Select from '../Select'
import Button from '../Button'

interface Props {
  children: (clusterId: string) => ReactNode
  // A picker keeps its choice inside the dialog. Pages persist it for history and deep links.
  picker?: boolean
  inherited?: string
}

export default function VolumeScope({ children, picker, inherited }: Props) {
  const { backendMode, clusters, fetchClusters } = useClusterStore()
  const { volumeId } = useParams()
  const navigate = useNavigate()
  const [query, setQuery] = useSearchParams()
  const [local, setLocal] = useState<string>()
  const [state, setState] = useState<'loading' | 'ready' | 'error'>('loading')
  const [attempt, retry] = useState(0)
  useEffect(() => {
    if (backendMode !== 'cluster') return
    let active = true
    fetchClusters().then(() => {
      if (!active) return
      const available = useClusterStore.getState().clusters
      // Pin the initial single choice. Never recompute it from the remaining clusters.
      if (available.length) setLocal(current => current ?? (available.length === 1 ? available[0].id : ''))
      setState('ready')
    }).catch(() => { if (active) setState('error') })
    return () => { active = false }
  }, [backendMode, fetchClusters, attempt])

  if (backendMode !== 'cluster') return children('')
  if (state === 'loading') return <p role="status">Loading clusters…</p>
  if (state === 'error' || !clusters.length) return <div role="alert">
    {state === 'error' ? 'Cannot load clusters.' : 'No clusters available.'}
    <Button onClick={() => { setState('loading'); retry(n => n + 1) }}>Retry</Button>
  </div>
  if (!picker && !query.has('cluster_id') && local) {
    const pinned = new URLSearchParams(query)
    pinned.set('cluster_id', local)
    return <Navigate replace to={{ search: pinned.toString() }} />
  }
  const requested = picker ? inherited || local : query.get('cluster_id')
  const selected = clusters.find(c => c.id === requested)
  return <>
    <label className="block text-sm max-w-lg mb-3">CoreSAN cluster
      <Select aria-label="CoreSAN cluster" value={selected?.id || ''} disabled={!!inherited}
        options={[{ value: '', label: 'Choose a cluster' }, ...clusters.map(c => ({ value: c.id, label: c.name + ' · ' + c.id }))]}
        onChange={event => {
          const id = event.target.value
          if (picker) setLocal(id)
          else if (volumeId) navigate('/storage/coresan?' + new URLSearchParams({ cluster_id: id }))
          else setQuery({ cluster_id: id })
        }} />
    </label>
    {selected ? <Fragment key={selected.id}><ClusterIdentity id={selected.id} />{children(selected.id)}</Fragment>
      : requested ? <p role="alert" className="wrap-anywhere">Cluster {requested} is unavailable. Check your access and the cluster selection.</p>
      : <p role="status">Choose a cluster to load its CoreSAN volumes.</p>}
  </>
}
