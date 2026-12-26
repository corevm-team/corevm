import { useClusterStore } from '../../stores/clusterStore'

export default function ClusterIdentity({ id }: { id?: string | null }) {
  const name = useClusterStore(state => state.clusters.find(c => c.id === id)?.name)
  if (!id) return null
  return <span className="block text-sm wrap-anywhere">Cluster · {name && name + ' · '}{id}</span>
}
