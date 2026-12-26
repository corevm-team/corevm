import { useCallback, useEffect, useState } from 'react'
import DrsRecommendations from '../components/DrsRecommendations'
import useAccess from '../hooks/useAccess'
import { Plus, Trash2, ToggleLeft, ToggleRight } from 'lucide-react'
import api from '../api/client'
import { useClusterStore } from '../stores/clusterStore'
import Card from '../components/Card'
import SectionLabel from '../components/SectionLabel'

interface DrsRule {
  id: number
  cluster_id: string
  name: string
  enabled: boolean
  metric: string
  threshold: number
  action: string
  cooldown_secs: number
  priority: string
  created_at: string
}

export default function DrsPage() {
  const { admin } = useAccess()
  const { clusters, fetchClusters, backendMode } = useClusterStore()
  const [clusterError, setClusterError] = useState(false)
  const [ruleError, setRuleError] = useState('')
  const [rules, setRules] = useState<DrsRule[]>()
  const [showCreateRule, setShowCreateRule] = useState(false)
  const [newRule, setNewRule] = useState({ cluster_id: '', name: '', metric: 'cpu_usage', threshold: 80, action: 'recommend', cooldown_secs: 3600, priority: 'medium' })

  const fetchRules = useCallback(async () => {
    try {
      const { data } = await api.get<DrsRule[]>('/api/drs/rules')
      if (!Array.isArray(data)) throw Error('Invalid rules')
      setRules(data)
      setRuleError('')
    } catch { setRuleError('Cannot read DRS rules. Check access and refresh.') }
  }, [])

  useEffect(() => {
    if (backendMode !== 'cluster') return
    void fetchRules()
    void fetchClusters().catch(() => setClusterError(true))
  }, [backendMode, fetchClusters, fetchRules])

  if (backendMode !== 'cluster') return <p>DRS requires a cluster connection.</p>

  const handleCreateRule = async (e: React.FormEvent) => {
    e.preventDefault()
    if (!admin) return
    await api.post('/api/drs/rules', newRule)
    setShowCreateRule(false)
    setNewRule({ cluster_id: clusters[0]?.id || '', name: '', metric: 'cpu_usage', threshold: 80, action: 'recommend', cooldown_secs: 3600, priority: 'medium' })
    fetchRules()
  }

  const toggleRule = async (rule: DrsRule) => {
    if (!admin) return
    await api.put(`/api/drs/rules/${rule.id}`, { enabled: !rule.enabled })
    fetchRules()
  }

  const deleteRule = async (id: number) => {
    if (!admin || !confirm('Delete this DRS rule?')) return
    await api.delete(`/api/drs/rules/${id}`)
    fetchRules()
  }

  const priorityColor = (p: string) => {
    switch (p) {
      case 'high': return 'bg-vmm-danger/10 text-vmm-danger'
      case 'critical': return 'bg-vmm-danger/20 text-vmm-danger'
      default: return 'bg-yellow-500/10 text-yellow-400'
    }
  }

  const metricLabel = (m: string) => {
    switch (m) {
      case 'cpu_usage': return 'CPU Usage'
      case 'ram_usage': return 'RAM Usage'
      case 'vm_count_imbalance': return 'VM Count Imbalance'
      default: return m
    }
  }

  return (
    <div className="space-y-6">
      <div>
        <h1 className="text-2xl font-bold text-vmm-text">DRS — Distributed Resource Scheduler</h1>
        <p className="text-sm text-vmm-text-muted mt-1">Configure rules and review cold migration recommendations (requires downtime)</p>
      </div>

      <DrsRecommendations />

      {/* ── Rules Section ──────────────────────────────────────────── */}
      <div>
        <div className="flex items-center justify-between mb-3">
          <SectionLabel>Rules</SectionLabel>
          {admin && <button disabled={clusterError || !clusters.length} onClick={() => {
            setNewRule(r => ({ ...r, cluster_id: r.cluster_id || clusters[0]?.id || '' }))
            setShowCreateRule(true)
          }}
            className="flex items-center gap-2 px-3 py-1.5 bg-vmm-accent/10 text-vmm-accent hover:bg-vmm-accent/20 rounded-lg text-xs font-medium">
            <Plus size={12} /> Add Rule
          </button>}
        </div>
        {admin && clusterError && <p role="alert">Cannot read clusters. Reload before adding a rule.</p>}
        {!ruleError && !rules && <p role="status">Loading rules…</p>}
        {ruleError && <p role="alert">{ruleError}</p>}
        {admin && showCreateRule && (
          <Card>
            <form onSubmit={handleCreateRule} className="p-4 space-y-3">
              <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
                <input type="text" aria-label="Rule name" value={newRule.name} onChange={e => setNewRule({ ...newRule, name: e.target.value })}
                  placeholder="Rule name" required
                  className="min-w-0 px-3 py-2 bg-vmm-bg border border-vmm-border rounded-lg text-vmm-text text-sm" />
                <select aria-label="Cluster" value={newRule.cluster_id} onChange={e => setNewRule({ ...newRule, cluster_id: e.target.value })}
                  className="min-w-0 px-3 py-2 bg-vmm-bg border border-vmm-border rounded-lg text-vmm-text text-sm">
                  {clusters.map(c => <option key={c.id} value={c.id}>{c.name}</option>)}
                </select>
                <select aria-label="Metric" value={newRule.metric} onChange={e => setNewRule({ ...newRule, metric: e.target.value })}
                  className="min-w-0 px-3 py-2 bg-vmm-bg border border-vmm-border rounded-lg text-vmm-text text-sm">
                  <option value="cpu_usage">CPU Usage</option>
                  <option value="ram_usage">RAM Usage</option>
                  <option value="vm_count_imbalance">VM Count Imbalance</option>
                </select>
                <div className="flex items-center gap-2">
                  <span className="text-xs text-vmm-text-muted whitespace-nowrap">Threshold:</span>
                  <input type="number" min={1} max={100} aria-label="Threshold" value={newRule.threshold}
                    onChange={e => setNewRule({ ...newRule, threshold: parseInt(e.target.value) || 80 })}
                    className="w-20 px-2 py-2 bg-vmm-bg border border-vmm-border rounded-lg text-vmm-text text-sm" />
                  <span className="text-xs text-vmm-text-muted">%</span>
                </div>
                <select aria-label="Action" value={newRule.action} onChange={e => setNewRule({ ...newRule, action: e.target.value })}
                  className="min-w-0 px-3 py-2 bg-vmm-bg border border-vmm-border rounded-lg text-vmm-text text-sm">
                  <option value="recommend">Recommend (manual)</option>
                  <option value="auto_migrate">Auto-migrate</option>
                </select>
                <select aria-label="Priority" value={newRule.priority} onChange={e => setNewRule({ ...newRule, priority: e.target.value })}
                  className="min-w-0 px-3 py-2 bg-vmm-bg border border-vmm-border rounded-lg text-vmm-text text-sm">
                  <option value="low">Low</option>
                  <option value="medium">Medium</option>
                  <option value="high">High</option>
                  <option value="critical">Critical</option>
                </select>
              </div>
              <div className="flex gap-2 justify-end">
                <button type="button" onClick={() => setShowCreateRule(false)}
                  className="px-3 py-1.5 text-sm text-vmm-text-muted">Cancel</button>
                <button type="submit" className="px-4 py-1.5 bg-vmm-accent text-white rounded-lg text-sm font-medium">Create Rule</button>
              </div>
            </form>
          </Card>
        )}

        <div className="space-y-2">
          {rules?.map(rule => (
            <Card key={rule.id}>
              <div className="p-3 flex items-center gap-3">
                <button aria-label={(rule.enabled ? 'Disable ' : 'Enable ') + rule.name} disabled={!admin} onClick={() => toggleRule(rule)} className="flex-shrink-0">
                  {rule.enabled
                    ? <ToggleRight size={20} className="text-vmm-success" />
                    : <ToggleLeft size={20} className="text-vmm-text-muted" />
                  }
                </button>
                <div className="flex-1 min-w-0">
                  <div className="flex flex-wrap wrap-anywhere items-center gap-2">
                    <span className={`text-sm font-medium ${rule.enabled ? 'text-vmm-text' : 'text-vmm-text-muted line-through'}`}>
                      {rule.name}
                    </span>
                    <span className={`text-[10px] px-1.5 py-0.5 rounded-full uppercase ${priorityColor(rule.priority)}`}>
                      {rule.priority}
                    </span>
                  </div>
                  <div className="text-xs text-vmm-text-muted mt-0.5">
                    {metricLabel(rule.metric)} &gt; {rule.threshold}% &rarr; {rule.action === 'auto_migrate' ? 'Auto-migrate' : 'Recommend'}
                    &nbsp;&bull;&nbsp;Cooldown: {Math.round(rule.cooldown_secs / 60)}min
                  </div>
                </div>
                {admin && <button aria-label={'Delete rule ' + rule.name} onClick={() => deleteRule(rule.id)} className="text-vmm-text-muted hover:text-vmm-danger flex-shrink-0">
                  <Trash2 size={14} />
                </button>}
              </div>
            </Card>
          ))}
          {!ruleError && rules?.length === 0 && !showCreateRule && (
            <div className="text-xs text-vmm-text-muted text-center py-4">
              No DRS rules configured.
            </div>
          )}
        </div>
      </div>

    </div>
  )
}
