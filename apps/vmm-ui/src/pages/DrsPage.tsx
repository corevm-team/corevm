import { useEffect, useState } from 'react'
import { Activity, ArrowRight, Check, X, Plus, Trash2, ToggleLeft, ToggleRight } from 'lucide-react'
import api from '../api/client'
import { useClusterStore } from '../stores/clusterStore'
import Card from '../components/Card'
import SectionLabel from '../components/SectionLabel'
import Button from '../components/Button'
import TextInput from '../components/TextInput'
import Select from '../components/Select'
import Badge from '../components/Badge'
import ConfirmDialog from '../components/ConfirmDialog'
import { toast } from '../stores/toastStore'
import { errorMessage } from '../utils/errors'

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
  const { drsRecommendations, fetchDrsRecommendations, applyDrsRecommendation, dismissDrsRecommendation, clusters, fetchClusters } = useClusterStore()
  const [rules, setRules] = useState<DrsRule[]>([])
  const [showCreateRule, setShowCreateRule] = useState(false)
  const [confirmDelete, setConfirmDelete] = useState<DrsRule | null>(null)
  const [newRule, setNewRule] = useState({ cluster_id: '', name: '', metric: 'cpu_usage', threshold: 80, action: 'recommend', cooldown_secs: 3600, priority: 'medium' })

  const fetchRules = () => api.get<DrsRule[]>('/api/drs/rules').then(({ data }) => setRules(data)).catch(() => {})

  useEffect(() => {
    fetchDrsRecommendations()
    fetchRules()
    fetchClusters()
  }, [])

  useEffect(() => {
    if (clusters.length > 0 && !newRule.cluster_id) setNewRule(r => ({ ...r, cluster_id: clusters[0].id }))
  }, [clusters])

  const handleCreateRule = async (e: React.FormEvent) => {
    e.preventDefault()
    try {
      await api.post('/api/drs/rules', newRule)
      setShowCreateRule(false)
      setNewRule({ cluster_id: clusters[0]?.id || '', name: '', metric: 'cpu_usage', threshold: 80, action: 'recommend', cooldown_secs: 3600, priority: 'medium' })
      fetchRules()
    } catch (e) {
      toast.error(errorMessage(e))
    }
  }

  const toggleRule = async (rule: DrsRule) => {
    try {
      await api.put(`/api/drs/rules/${rule.id}`, { enabled: !rule.enabled })
      fetchRules()
    } catch (e) {
      toast.error(errorMessage(e))
    }
  }

  const deleteRule = async (id: number) => {
    try {
      await api.delete(`/api/drs/rules/${id}`)
      fetchRules()
    } catch (e) {
      toast.error(errorMessage(e))
    }
  }

  const priorityTone = (p: string): 'danger' | 'warning' => {
    switch (p) {
      case 'high':
      case 'critical':
        return 'danger'
      default:
        return 'warning'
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
        <p className="text-sm text-vmm-text-muted mt-1">Configure rules and review migration recommendations</p>
      </div>

      {/* ── Rules Section ──────────────────────────────────────────── */}
      <div>
        <div className="flex items-center justify-between mb-3">
          <SectionLabel>Rules</SectionLabel>
          <Button size="sm" variant="ghost" icon={<Plus size={12} />} onClick={() => setShowCreateRule(true)}>Add Rule</Button>
        </div>

        {showCreateRule && (
          <Card>
            <form onSubmit={handleCreateRule} className="p-4 space-y-3">
              <div className="grid grid-cols-2 sm:grid-cols-3 gap-3">
                <TextInput type="text" value={newRule.name} onChange={e => setNewRule({ ...newRule, name: e.target.value })}
                  placeholder="Rule name" required />
                <Select value={newRule.cluster_id} onChange={e => setNewRule({ ...newRule, cluster_id: e.target.value })}
                  options={clusters.map(c => ({ value: c.id, label: c.name }))} />
                <Select value={newRule.metric} onChange={e => setNewRule({ ...newRule, metric: e.target.value })}
                  options={[
                    { value: 'cpu_usage', label: 'CPU Usage' },
                    { value: 'ram_usage', label: 'RAM Usage' },
                    { value: 'vm_count_imbalance', label: 'VM Count Imbalance' },
                  ]} />
                <div className="flex items-center gap-2">
                  <span className="text-xs text-vmm-text-muted whitespace-nowrap">Threshold:</span>
                  <TextInput type="number" min={1} max={100} value={newRule.threshold}
                    onChange={e => setNewRule({ ...newRule, threshold: parseInt(e.target.value) || 80 })}
                    className="w-20" />
                  <span className="text-xs text-vmm-text-muted">%</span>
                </div>
                <Select value={newRule.action} onChange={e => setNewRule({ ...newRule, action: e.target.value })}
                  options={[
                    { value: 'recommend', label: 'Recommend (manual)' },
                    { value: 'auto_migrate', label: 'Auto-migrate' },
                  ]} />
                <Select value={newRule.priority} onChange={e => setNewRule({ ...newRule, priority: e.target.value })}
                  options={[
                    { value: 'low', label: 'Low' },
                    { value: 'medium', label: 'Medium' },
                    { value: 'high', label: 'High' },
                    { value: 'critical', label: 'Critical' },
                  ]} />
              </div>
              <div className="flex gap-2 justify-end">
                <Button type="button" variant="ghost" onClick={() => setShowCreateRule(false)}>Cancel</Button>
                <Button type="submit">Create Rule</Button>
              </div>
            </form>
          </Card>
        )}

        <div className="space-y-2">
          {rules.map(rule => (
            <Card key={rule.id}>
              <div className="p-3 flex items-center gap-3">
                <button onClick={() => toggleRule(rule)} className="flex-shrink-0">
                  {rule.enabled
                    ? <ToggleRight size={20} className="text-vmm-success" />
                    : <ToggleLeft size={20} className="text-vmm-text-muted" />
                  }
                </button>
                <div className="flex-1 min-w-0">
                  <div className="flex items-center gap-2">
                    <span className={`text-sm font-medium ${rule.enabled ? 'text-vmm-text' : 'text-vmm-text-muted line-through'}`}>
                      {rule.name}
                    </span>
                    <Badge tone={priorityTone(rule.priority)} size="sm">{rule.priority}</Badge>
                  </div>
                  <div className="text-xs text-vmm-text-muted mt-0.5">
                    {metricLabel(rule.metric)} &gt; {rule.threshold}% &rarr; {rule.action === 'auto_migrate' ? 'Auto-migrate' : 'Recommend'}
                    &nbsp;&bull;&nbsp;Cooldown: {Math.round(rule.cooldown_secs / 60)}min
                  </div>
                </div>
                <button onClick={() => setConfirmDelete(rule)} className="text-vmm-text-muted hover:text-vmm-danger flex-shrink-0">
                  <Trash2 size={14} />
                </button>
              </div>
            </Card>
          ))}
          {rules.length === 0 && !showCreateRule && (
            <div className="text-xs text-vmm-text-muted text-center py-4">
              No DRS rules configured. Default thresholds (CPU 80%, RAM 90%) are used.
            </div>
          )}
        </div>
      </div>

      {/* ── Recommendations Section ────────────────────────────────── */}
      <div>
        <SectionLabel>Pending Recommendations</SectionLabel>
        <div className="space-y-3 mt-3">
          {drsRecommendations.map(rec => (
            <Card key={rec.id}>
              <div className="p-4">
                <div className="flex items-center justify-between mb-2">
                  <div className="flex items-center gap-2">
                    <Badge tone={priorityTone(rec.priority)}>{rec.priority}</Badge>
                    <span className="text-sm font-medium text-vmm-text">Move VM "{rec.vm_name}"</span>
                  </div>
                  <div className="flex gap-2">
                    <Button size="sm" variant="ghost" icon={<Check size={12} />} onClick={() => applyDrsRecommendation(rec.id)}>Apply</Button>
                    <Button size="sm" variant="ghost" icon={<X size={12} />} onClick={() => dismissDrsRecommendation(rec.id)}>Dismiss</Button>
                  </div>
                </div>
                <div className="flex items-center gap-2 text-sm text-vmm-text-dim">
                  <span>{rec.source_host_name}</span>
                  <ArrowRight size={14} className="text-vmm-text-muted" />
                  <span>{rec.target_host_name}</span>
                </div>
                <p className="text-xs text-vmm-text-muted mt-1">{rec.reason}</p>
              </div>
            </Card>
          ))}
          {drsRecommendations.length === 0 && (
            <div className="text-center text-vmm-text-muted py-8">
              <Activity size={28} className="mx-auto mb-2 opacity-30" />
              No recommendations — cluster is balanced
            </div>
          )}
        </div>
      </div>

      <ConfirmDialog
        open={confirmDelete !== null}
        title="Delete DRS Rule"
        message={confirmDelete ? `Delete the rule "${confirmDelete.name}"?` : ''}
        confirmLabel="Delete"
        danger
        onConfirm={() => {
          if (confirmDelete) deleteRule(confirmDelete.id)
          setConfirmDelete(null)
        }}
        onCancel={() => setConfirmDelete(null)}
      />
    </div>
  )
}
