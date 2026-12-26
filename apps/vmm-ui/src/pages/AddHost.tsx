import { createDestination, hostOrigin, setupError } from '../api/clusterSetup'
import useSetupClusters from '../hooks/useSetupClusters'
import useAccess from '../hooks/useAccess'
import { useState, useEffect, useRef } from 'react'
import { Link, useNavigate, useSearchParams } from 'react-router-dom'
import { ArrowLeft, Server, Plus, Loader, Wifi, Boxes, Workflow } from 'lucide-react'
import { useClusterStore } from '../stores/clusterStore'
import api from '../api/client'
import type { DiscoveredNode } from '../api/types'
import Card from '../components/Card'

export default function AddHost() {
  const { admin } = useAccess()
  const navigate = useNavigate()
  const [params] = useSearchParams()
  const { registerHost, clusters, backendMode } = useClusterStore()
  const allowed = admin && backendMode === 'cluster'
  const { state, reload } = useSetupClusters(allowed)
  const [discoveryFailed, setDiscoveryFailed] = useState(false)
  const [address, setAddress] = useState('')
  const [clusterId, setClusterId] = useState(params.get('cluster') || '')
  const [adminUser, setAdminUser] = useState('admin')
  const [adminPass, setAdminPass] = useState('')
  const [error, setError] = useState('')
  const [loading, setLoading] = useState(false)
  const [probeStatus, setProbeStatus] = useState('')
  const [results, setResults] = useState<{ address: string; ok: boolean; error?: string }[]>([])

  // Cluster creation (when no clusters exist)
  const [newClusterName, setNewClusterName] = useState('Default Cluster')
  const [confirmedCluster, setConfirmedCluster] = useState('')
  const notice = useRef<HTMLDivElement>(null)
  useEffect(() => {
    if (error) notice.current?.focus()
  }, [error])
  const [creatingCluster, setCreatingCluster] = useState(false)

  // Auto-discovered nodes
  const [discovered, setDiscovered] = useState<DiscoveredNode[]>([])

  useEffect(() => {
    if (!allowed) return
    // Poll for discovered nodes
    const load = () => {
      api.get<DiscoveredNode[]>('/api/discovery/servers')
        .then(({ data }) => {
          if (!Array.isArray(data) || data.some(node => typeof node?.address !== 'string')) throw new Error('Invalid discovery data')
          setDiscovered(data)
          setDiscoveryFailed(false)
        })
        .catch(() => { setDiscovered([]); setDiscoveryFailed(true) })
    }
    load()
    const timer = setInterval(load, 5000)
    return () => clearInterval(timer)
  }, [allowed])

  const selectedCluster = clusterId || (clusters.length === 1 ? clusters[0].id : '')
  const validCluster = state === 'ready' && clusters.some(cluster => cluster.id === selectedCluster)
  if (!allowed) return <p>Registering a host requires a cluster administrator.</p>

  function changeAddress(value: string) {
    setAddress(value)
    setAdminPass('')
    setResults([])
    setError('')
  }

  async function resolveAddress(input: string) {
    if (input.includes('://')) return hostOrigin(input, true)
    const endpoint = new URL('https://' + input)
    const host = endpoint.hostname
    const port = input.match(/:(\d+)$/)?.[1] || '8443'
    for (const protocol of ['https', 'http']) {
      const url = hostOrigin(protocol + '://' + host + ':' + port, true)
      setProbeStatus('Trying ' + url + '…')
      const response = await fetch(url + '/api/system/info', {
        signal: AbortSignal.timeout(3000), credentials: 'omit', redirect: 'error',
      }).catch(() => null)
      if (response?.ok) return url
    }
    return ''
  }

  async function handleSubmit(e: React.FormEvent) {
    e.preventDefault()
    if (loading || !validCluster) return
    setError('')
    setResults([])
    const addresses = address.split(',').map(a => a.trim())
    const normalized = addresses.map(a => a.includes('://') ? hostOrigin(a, true) :
      a && !a.includes('/') && !a.endsWith(':') && hostOrigin('https://' + a))
    if (normalized.some(a => !a)) return setError('Enter a hostname, IP or HTTP(S) address without paths or credentials. Check every comma-separated entry.')
    if (new Set(normalized).size !== normalized.length) return setError('Remove duplicate addresses before registering.')
    if (!adminUser.trim() || !adminPass) return setError('Enter the host administrator and password.')

    setLoading(true)
    const registerResults: typeof results = []
    const sent = new Set<string>()
    for (const addr of addresses) {
      try {
        const resolved = await resolveAddress(addr)
        if (!resolved) {
          registerResults.push({ address: addr, ok: false, error: 'Browser detection failed. Check the port or supply a full HTTPS URL for the controller.' })
          continue
        }
        if (!addr.includes('://') && resolved.startsWith('http:')) {
          registerResults.push({ address: addr, ok: false, error: 'Only HTTP responded. Verify HTTPS first. To use unencrypted HTTP explicitly, enter ' + resolved })
          continue
        }
        if (sent.has(resolved)) continue
        sent.add(resolved)
        setProbeStatus('Registering ' + resolved + '…')
        await registerHost(resolved, selectedCluster, adminUser.trim(), adminPass)
        registerResults.push({ address: addr, ok: true })
      } catch (failure) {
        registerResults.push({ address: addr, ok: false, error: setupError(failure, 'host') })
      }
    }
    setAdminPass('')
    setProbeStatus('')
    setLoading(false)
    const failed = registerResults.filter(r => !r.ok)
    if (!failed.length) return navigate('/cluster/hosts')
    setResults(registerResults)
    setAddress(failed.map(r => r.address).join(', '))
    setError('Only unconfirmed addresses remain in the form. Review the results and re-enter the password.')
  }

  const selectDiscovered = (node: DiscoveredNode) => {
    const current = address.split(',').map(a => a.trim()).filter(Boolean)
    const idx = current.indexOf(node.address)
    if (idx >= 0) {
      current.splice(idx, 1)
    } else {
      current.push(node.address)
    }
    changeAddress(current.join(', '))
  }

  return (
    <div className="space-y-5 max-w-2xl wrap-anywhere">
      <div className="flex items-center gap-3">
        <button disabled={loading || creatingCluster} aria-label="Back to hosts" onClick={() => navigate('/cluster/hosts')} className="text-vmm-text-muted hover:text-vmm-text cursor-pointer">
          <ArrowLeft size={20} />
        </button>
        <h1 className="text-2xl font-bold text-vmm-text">Add Host to Cluster</h1>
      </div>

      {discoveryFailed && <p role="status" className="text-sm text-vmm-warning">Discovery unavailable. Enter a host manually or wait for the next scan.</p>}
      {/* Auto-discovered nodes */}
      {discovered.length > 0 && (
        <Card>
          <div className="flex items-center gap-2 mb-3">
            <Wifi size={14} className="text-vmm-success" />
            <span className="text-xs font-semibold tracking-widest text-vmm-text-muted uppercase">
              Discovered on Network
            </span>
            <span className="text-[10px] text-vmm-success bg-vmm-success/10 px-2 py-0.5 rounded-full font-bold">
              {discovered.length} found
            </span>
          </div>
          <div className="space-y-2">
            {discovered.map(node => (
              <button
                disabled={loading || creatingCluster} key={node.address}
                onClick={() => selectDiscovered(node)}
                className={`w-full flex items-center gap-3 p-3 rounded-lg border text-left transition-colors cursor-pointer
                  ${address.split(',').map(a => a.trim()).includes(node.address)
                    ? 'border-vmm-accent bg-vmm-accent/5'
                    : 'border-vmm-border hover:border-vmm-accent/30 hover:bg-vmm-surface-hover'}`}
              >
                <Server size={16} className={address.split(',').map(a => a.trim()).includes(node.address) ? 'text-vmm-accent' : 'text-vmm-text-muted'} />
                <div className="flex-1 min-w-0">
                  <div className="flex items-center gap-2">
                    <span className="text-sm font-medium text-vmm-text">{node.hostname}</span>
                    <span className="text-[10px] text-vmm-text-muted">v{node.version}</span>
                    {node.san_volumes > 0 && (
                      <span className="inline-flex items-center gap-0.5 text-[10px] text-vmm-accent bg-vmm-accent/10 px-1.5 py-0.5 rounded font-bold">
                        <Boxes size={8} /> SAN
                      </span>
                    )}
                  </div>
                  <div className="text-xs text-vmm-text-muted truncate">{node.address}</div>
                </div>
                <span className="text-xs text-vmm-text-muted">{node.age_secs}s ago</span>
              </button>
            ))}
          </div>
        </Card>
      )}

      <Card>
        <form onSubmit={handleSubmit} noValidate>
          <fieldset disabled={loading || creatingCluster} className="space-y-5 min-w-0">
            <p className="text-sm text-vmm-text-muted">
              Register a vmm-server instance as a managed host.
              {discovered.length > 0
                ? ' Select a discovered node above, or enter an address manually.'
                : ' Enter the IP address or hostname — the connection will be detected automatically.'}
            </p>

            {error && (
              <div role="alert" tabIndex={-1} ref={notice} className="bg-vmm-danger/10 border border-vmm-danger/30 text-vmm-danger rounded-lg p-3 text-sm whitespace-pre-line">
                {error}
              </div>
            )}

            {results.length > 0 && (
              <div className="space-y-1">
                <Link className="text-sm text-vmm-accent" target="_blank" rel="noopener" to="/cluster/hosts">Check Hosts in a new tab</Link>
                {results.map((r, i) => (
                  <div key={i} className={`flex flex-wrap items-center gap-2 text-sm px-3 py-1.5 rounded-lg ${
                    r.ok ? 'bg-vmm-success/10 text-vmm-success' : 'bg-vmm-danger/10 text-vmm-danger'
                  }`}>
                    <span>{r.ok ? '\u2713' : '\u2717'}</span>
                    <span className="font-medium">{r.address}</span>
                    {r.error && <span className="text-xs opacity-75">— {r.error}</span>}
                  </div>
                ))}
              </div>
            )}

            <div className="space-y-4">
              <div>
                <label htmlFor="host-address" className="block text-sm font-medium text-vmm-text mb-1">Host Address</label>
                <input id="host-address"
                  type="text" value={address} onChange={e => changeAddress(e.target.value)}
                  placeholder="192.168.1.10, 192.168.1.11, 192.168.1.12"
                  className="w-full px-3 py-2 bg-vmm-bg border border-vmm-border rounded-lg text-vmm-text text-sm
                    focus:ring-1 focus:ring-vmm-accent focus:border-vmm-accent"
                  required
                />
                <p className="text-xs text-vmm-text-muted mt-1">
                  Separate hosts with commas. Use a trusted HTTPS URL to skip browser detection. Bare hosts use HTTPS then HTTP on port 8443 unless a port is given. HTTP is unencrypted.
                </p>
                {probeStatus && (
                  <p role="status" className="text-xs text-vmm-accent mt-1 flex items-center gap-1.5">
                    {loading && <Loader size={10} className="animate-spin" />}
                    {probeStatus}
                  </p>
                )}
              </div>

              <div>
                {state === 'loading' ? <p role="status">Loading clusters…</p> : state === 'error' ? (
                  <div className="space-y-2 text-sm">
                    <p role="alert">Cannot load clusters. Check the controller connection and administrator permissions.</p>
                    <button type="button" className="text-vmm-accent" onClick={reload}>Reload clusters</button>
                  </div>
                ) : confirmedCluster && !clusters.length ? (
                  <div className="space-y-2 text-sm">
                    <p role="status">Cluster created. Reload the inventory to confirm the destination before registering hosts.</p>
                    <button type="button" className="text-vmm-accent" onClick={reload}>Reload clusters</button>
                  </div>
                ) : clusters.length > 0 ? (
                  <>
                  <label htmlFor="host-cluster" className="block text-sm font-medium text-vmm-text mb-1">Cluster</label>
                  <select id="host-cluster"
                    value={validCluster ? selectedCluster : ''} onChange={e => { setClusterId(e.target.value); setAdminPass('') }}
                    className="w-full px-3 py-2 bg-vmm-bg border border-vmm-border rounded-lg text-vmm-text text-sm"
                    required
                  >
                    {!validCluster && <option value="">Select an available cluster</option>}
                    {clusters.map(c => (
                      <option key={c.id} value={c.id}>{c.name}</option>
                    ))}
                  </select>
                  {!validCluster && <p role="alert">{clusterId ? 'This cluster is unavailable. Select an available cluster.' : 'Select a destination cluster.'}</p>}
                  </>
                ) : (
                  <div className="space-y-3">
                    <div className="flex items-center gap-2 p-3 rounded-lg bg-vmm-warning/5 border border-vmm-warning/20">
                      <Workflow size={14} className="text-vmm-warning shrink-0" />
                      <p className="text-xs text-vmm-text-dim">
                        No cluster exists yet. Create one to register hosts.
                      </p>
                    </div>
                    <div className="flex flex-wrap items-center gap-2">
                      <input
                        type="text" value={newClusterName} onChange={e => setNewClusterName(e.target.value)}
                        aria-label="Cluster name" placeholder="Cluster name"
                        className="min-w-0 flex-1 basis-36 px-3 py-2 bg-vmm-bg border border-vmm-border rounded-lg text-vmm-text text-sm"
                      />
                      <button
                        type="button"
                        disabled={creatingCluster || !newClusterName.trim()}
                        onClick={async () => {
                          setCreatingCluster(true)
                          try {
                            setError('')
                            const id = await createDestination(newClusterName)
                            setConfirmedCluster(id)
                            setClusterId(id)
                          } catch (failure) {
                            setError(setupError(failure, 'cluster'))
                          } finally {
                            await reload()
                            setCreatingCluster(false)
                          }
                        }}
                        className="flex items-center gap-1.5 px-4 py-2 bg-vmm-accent hover:bg-vmm-accent-hover text-white
                          rounded-lg text-sm font-medium transition-colors disabled:opacity-50 cursor-pointer whitespace-nowrap"
                      >
                        <Plus size={14} /> {creatingCluster ? 'Creating...' : 'Create Cluster'}
                      </button>
                    </div>
                  </div>
                )}
              </div>

              <div className="border-t border-vmm-border pt-4">
                <h3 className="text-sm font-semibold text-vmm-text mb-3 flex items-center gap-2">
                  <Server size={14} /> Host Admin Credentials
                </h3>
                <p className="text-xs text-vmm-text-muted mb-3">
                  These credentials are sent to each selected host. Verify every address first. The portal clears the password after each attempt.
                </p>

                <div className="grid sm:grid-cols-2 gap-4">
                  <div>
                    <label htmlFor="host-user" className="block text-sm font-medium text-vmm-text mb-1">Username</label>
                    <input id="host-user"
                      type="text" value={adminUser} onChange={e => { setAdminUser(e.target.value); setAdminPass('') }}
                      className="w-full px-3 py-2 bg-vmm-bg border border-vmm-border rounded-lg text-vmm-text text-sm"
                      required
                    />
                  </div>
                  <div>
                    <label htmlFor="host-password" className="block text-sm font-medium text-vmm-text mb-1">Password</label>
                    <input id="host-password"
                      type="password" value={adminPass} onChange={e => setAdminPass(e.target.value)}
                      className="w-full px-3 py-2 bg-vmm-bg border border-vmm-border rounded-lg text-vmm-text text-sm"
                      required
                    />
                  </div>
                </div>
              </div>
            </div>

            <div className="flex justify-end pt-2">
              <button
                type="submit" disabled={loading || !validCluster}
                className="flex items-center gap-2 px-6 py-2.5 bg-vmm-accent hover:bg-vmm-accent-hover text-white
                  rounded-lg text-sm font-medium transition-colors disabled:opacity-50 cursor-pointer"
              >
                <Plus size={16} /> {loading ? 'Registering...' : 'Register Host'}
              </button>
            </div>
          </fieldset>
        </form>
      </Card>
    </div>
  )
}
