import { useState } from 'react'
import { Link, useNavigate } from 'react-router-dom'
import Button from '../components/Button'
import TextInput from '../components/TextInput'
import Select from '../components/Select'
import { StepHeading, Review } from '../components/Guide'
import useAccess from '../hooks/useAccess'
import useSetupClusters from '../hooks/useSetupClusters'
import { useClusterStore } from '../stores/clusterStore'
import { createDestination, hostOrigin, setupError } from '../api/clusterSetup'

export default function ClusterSetup() {
  const { admin } = useAccess()
  const { clusters, fetchClusters, registerHost, backendMode } = useClusterStore()
  const { state, reload } = useSetupClusters(admin && backendMode === 'cluster')
  const [created, setCreated] = useState('')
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
  const clusterName = existing && existing !== created ? clusters.find(c => c.id === existing)?.name : name.trim()
  const register = !!existing || !!address.trim()

  if (!admin || backendMode !== 'cluster') return <p>Cluster setup requires a cluster administrator.</p>
  if (state === 'loading') return <p role="status">Loading clusters…</p>
  if (state === 'error') return <div className="space-y-3">
    <p role="alert">Cannot load clusters. Check the controller connection and administrator permissions.</p>
    <Button onClick={reload}>Reload clusters</Button>
  </div>

  async function next() {
    setError('')
    if (existing && !clusterName) return setError('Select an available cluster.')
    if (!clusterName) return setError('Enter a cluster name or select an existing cluster.')
    if (!existing && clusters.some(c => c.name.toLowerCase() === clusterName.toLowerCase())) return setError('This cluster already exists. Select it from the list.')
    if (step > 0 && register && !origin) return setError('Enter an HTTPS host address such as https://host.example:8443 without a path or credentials.')
    if (step > 0 && register && (!user.trim() || !password)) return setError('Enter the host administrator and password.')
    if (step < 2) return setStep(step + 1)
    setBusy(true)
    let id = existing
    try {
      if (!id) {
        id = await createDestination(clusterName)
        setCreated(id)
        setExisting(id)
        void fetchClusters().catch(() => {})
      }
      if (register) await registerHost(origin, id, user.trim(), password)
      navigate('/cluster/detail/' + encodeURIComponent(id), { replace: true })
    } catch (failure) {
      setError(setupError(failure, id ? 'host' : 'cluster'))
      setPassword('')
      setStep(id ? 1 : 0)
      if (!id) await reload()
    } finally { setBusy(false) }
  }

  return <div className="max-w-3xl space-y-5">
    <div className="flex flex-wrap gap-3 justify-between items-center">
      <h1 className="text-2xl">Cluster setup</h1>
      {!busy && <Link className="text-sm text-vmm-accent" to={existing ? '/cluster/hosts/add?cluster=' + encodeURIComponent(existing) : '/cluster/settings'}>Use direct form</Link>}
    </div>
    {created && <p role="status" className="text-sm wrap-anywhere">Cluster “{name.trim()}” was created. Only host registration remains.</p>}
    <StepHeading steps={['Choose a cluster', 'Connect a host', 'Review setup']} index={step}>
      {['A cluster groups hosts that run your virtual machines.', 'Use a trusted host address. Registration transfers management to this cluster.', 'Check the destination before applying. If registration fails, a newly created cluster will remain.'][step]}
    </StepHeading>
    <form className="space-y-4 text-sm" onSubmit={e => { e.preventDefault(); if (!busy) void next() }}>
      {step === 0 && <>
        {!!clusters.length && <label className="block">Destination
          <Select value={existing} onChange={e => { setExisting(e.target.value); setPassword('') }}
            options={[{ value: '', label: 'New cluster' }, ...clusters.map(c => ({ value: c.id, label: c.name }))]} />
        </label>}
        {!existing && <label className="block">Cluster name<TextInput value={name} placeholder="Production" onChange={e => setName(e.target.value)} /></label>}
      </>}
      {step === 1 && <>
        {!existing && <p className="text-vmm-text-dim">Leave the address blank to add hosts later.</p>}
        <label className="block">Host address<TextInput value={address} placeholder="https://host.example:8443" onChange={e => { setAddress(e.target.value); setPassword('') }} /></label>
        {register && <div className="grid sm:grid-cols-2 gap-3">
          <label>Host administrator<TextInput value={user} autoComplete="username" onChange={e => { setUser(e.target.value); setPassword('') }} /></label>
          <label>Password<TextInput type="password" autoComplete="current-password" value={password} onChange={e => setPassword(e.target.value)} /></label>
        </div>}
      </>}
      {step === 2 && <Review rows={[
        [existing ? 'Existing cluster' : 'New cluster', clusterName],
        ['Host', register ? origin : 'Add later'], ['Administrator', register ? user : '—'],
      ]} />}
      {error && <p role="alert" className="text-vmm-danger">{error}</p>}
      {error && step === 1 && <Link to="/cluster/hosts" target="_blank" rel="noopener" className="inline-block text-vmm-accent">Check Hosts in a new tab</Link>}
      <div className="flex flex-wrap gap-2 justify-end">
        <Button type="button" variant="ghost" disabled={busy} onClick={() => navigate(created ? '/cluster/detail/' + encodeURIComponent(created) : '/')}>Cancel</Button>
        {step > (created ? 1 : 0) && <Button type="button" variant="outline" disabled={busy} onClick={() => { setStep(step - 1); setError('') }}>Back</Button>}
        <Button type="submit" disabled={busy}>{busy ? 'Applying…' : step < 2 ? 'Next' : existing ? 'Register host' : register ? 'Create cluster and register host' : 'Create cluster'}</Button>
      </div>
    </form>
  </div>
}
