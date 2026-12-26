import { useState } from 'react'
import { Link, useNavigate } from 'react-router-dom'
import Button from '../components/Button'
import TextInput from '../components/TextInput'
import Select from '../components/Select'
import { StepHeading, Review } from '../components/Guide'
import useAccess from '../hooks/useAccess'
import useInventoryRefresh from '../hooks/useInventoryRefresh'
import { useClusterStore } from '../stores/clusterStore'
import api from '../api/client'

function hostOrigin(address: string) {
  try {
    const url = new URL(address)
    if (url.protocol === 'https:' && url.pathname === '/' && !url.search && !url.hash && !url.username && !url.password) return url.origin
  } catch { /* Incomplete address */ }
  return ''
}

export default function ClusterSetup() {
  const { admin } = useAccess()
  const { clusters, fetchClusters, fetchHosts, backendMode } = useClusterStore()
  const state = useInventoryRefresh(fetchClusters, 0)
  const navigate = useNavigate()
  const [step, setStep] = useState(0)
  const [existing, setExisting] = useState('')
  const [name, setName] = useState('')
  const [address, setAddress] = useState('')
  const [user, setUser] = useState('admin')
  const [password, setPassword] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const origin = hostOrigin(address)
  const clusterName = existing ? clusters.find(c => c.id === existing)?.name : name.trim()
  const register = !!existing || !!address.trim()

  if (!admin || backendMode !== 'cluster') return <p>Cluster setup requires a cluster administrator.</p>
  if (state === 'loading') return <p role="status">Loading clusters…</p>
  if (state === 'error') return <p role="alert">Cannot load clusters. <Link className="text-vmm-accent" to="/">Return to overview</Link></p>

  async function next() {
    setError('')
    if (!clusterName) return setError('Enter a cluster name or select an existing cluster.')
    if (!existing && clusters.some(c => c.name.toLowerCase() === clusterName.toLowerCase())) return setError('This cluster already exists. Select it from the list.')
    if (step > 0 && register && !origin) return setError('Enter the HTTPS address of the host, including its port. Use the direct form for other connection options.')
    if (step > 0 && register && (!user.trim() || !password)) return setError('Enter the host administrator and password.')
    if (step < 2) return setStep(step + 1)
    setBusy(true)
    let id = existing
    try {
      if (!id) {
        const { data } = await api.post<{ id: string }>('/api/clusters', { name: clusterName, description: '' })
        id = data.id
        if (!id) throw new Error('Missing cluster ID')
        await fetchClusters().catch(() => {})
      }
      if (register) {
        await api.post('/api/hosts', { address: origin, cluster_id: id, admin_username: user.trim(), admin_password: password })
        await fetchHosts().catch(() => {})
      }
      navigate(`/cluster/detail/${id}`, { replace: true })
    } catch {
      if (id && !existing) {
        navigate(`/cluster/hosts/add?cluster=${encodeURIComponent(id)}`, { replace: true, state: { registrationFailed: true } })
      } else {
        setError(id ? 'Registration could not be confirmed. Check Hosts before trying again.' : 'Creation could not be confirmed. Check Clusters before trying again.')
      }
    } finally { setBusy(false) }
  }

  return <div className="max-w-3xl space-y-5">
    <div className="flex flex-wrap gap-3 justify-between items-center">
      <h1 className="text-2xl">Cluster setup</h1>
      {!busy && <Link className="text-sm text-vmm-accent" to={existing ? '/cluster/hosts/add?cluster=' + encodeURIComponent(existing) : '/cluster/settings'}>Use direct form</Link>}
    </div>
    <StepHeading steps={['Choose a cluster', 'Connect a host', 'Review setup']} index={step}>
      {['A cluster groups hosts that run your virtual machines.', 'Use a trusted host address. Registration transfers management to this cluster.', 'Check the destination before applying. If registration fails, a newly created cluster will remain.'][step]}
    </StepHeading>
    <form className="space-y-4 text-sm" onSubmit={e => { e.preventDefault(); if (!busy) void next() }}>
      {step === 0 && <>
        {!!clusters.length && <label className="block">Destination
          <Select value={existing} onChange={e => setExisting(e.target.value)}
            options={[{ value: '', label: 'New cluster' }, ...clusters.map(c => ({ value: c.id, label: c.name }))]} />
        </label>}
        {!existing && <label className="block">Cluster name<TextInput value={name} placeholder="Production" onChange={e => setName(e.target.value)} /></label>}
      </>}
      {step === 1 && <>
        {!existing && <p className="text-vmm-text-dim">Leave the address blank to add hosts later.</p>}
        <label className="block">Host address<TextInput value={address} placeholder="https://host.example:8443" onChange={e => { setAddress(e.target.value); setPassword('') }} /></label>
        {register && <div className="grid sm:grid-cols-2 gap-3">
          <label>Host administrator<TextInput value={user} autoComplete="username" onChange={e => setUser(e.target.value)} /></label>
          <label>Password<TextInput type="password" autoComplete="current-password" value={password} onChange={e => setPassword(e.target.value)} /></label>
        </div>}
      </>}
      {step === 2 && <Review rows={[
        [existing ? 'Existing cluster' : 'New cluster', clusterName],
        ['Host', register ? origin : 'Add later'], ['Administrator', register ? user : '—'],
      ]} />}
      {error && <p role="alert" className="text-vmm-danger">{error}</p>}
      <div className="flex flex-wrap gap-2 justify-end">
        <Button type="button" variant="ghost" disabled={busy} onClick={() => navigate('/')}>Cancel</Button>
        {step > 0 && <Button type="button" variant="outline" disabled={busy} onClick={() => { setStep(step - 1); setError('') }}>Back</Button>}
        <Button type="submit" disabled={busy}>{busy ? 'Applying…' : step < 2 ? 'Next' : existing ? 'Register host' : register ? 'Create cluster and register host' : 'Create cluster'}</Button>
      </div>
    </form>
  </div>
}
