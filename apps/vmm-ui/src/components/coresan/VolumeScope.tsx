import { Fragment, useEffect, useState, type ReactNode } from 'react'
import { useNavigate, useParams, useSearchParams } from 'react-router-dom'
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
  const [local, setLocal] = useState('')
  const [state, setState] = useState<'loading' | 'ready' | 'error'>('loading')
  const [attempt, retry] = useState(0)
  useEffect(() => {
    if (backendMode !== 'cluster') return
    let active = true
    fetchClusters().then(() => { if (active) setState('ready') })
      .catch(() => { if (active) setState('error') })
    return () => { active = false }
  }, [backendMode, fetchClusters, attempt])

  if (backendMode !== 'cluster') return children('')
  if (state === 'loading') return <p role="status">Loading clusters…</p>
  if (state === 'error' || !clusters.length) return <div role="alert">
    {state === 'error' ? 'Cannot load clusters.' : 'No clusters available.'}
    <Button onClick={() => { setState('loading'); retry(n => n + 1) }}>Retry</Button>
  </div>
  const requested = picker ? inherited || local : query.get('cluster_id')
  const selected = requested ? clusters.find(c => c.id === requested) : clusters.length === 1 ? clusters[0] : undefined
  return <>
    <label className="block text-sm max-w-lg mb-3">CoreSAN cluster
      <Select aria-label="CoreSAN cluster" value={selected?.id || ''} disabled={!!inherited}
        options={[{ value: '', label: 'Choose a cluster' }, ...clusters.map(c => ({ value: c.id, label: c.name + ' · ' + c.id }))]}
        onChange={event => {
          const id = event.target.value
          if (picker) setLocal(id)
          else if (volumeId && selected) navigate('/storage/coresan' + (id ? '?' + new URLSearchParams({ cluster_id: id }) : ''))
          else setQuery(id ? { cluster_id: id } : {})
        }} />
    </label>
    {selected ? <Fragment key={selected.id}>{children(selected.id)}</Fragment>
      : requested ? <p role="alert">This cluster is unavailable. Check your access and the cluster selection.</p>
      : <p role="status">Choose a cluster to load its CoreSAN volumes.</p>}
  </>
}
