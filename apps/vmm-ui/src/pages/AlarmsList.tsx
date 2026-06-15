import { useEffect } from 'react'
import { Bell, AlertTriangle, Check } from 'lucide-react'
import { useClusterStore } from '../stores/clusterStore'
import Card from '../components/Card'
import PageHeader from '../components/PageHeader'
import EmptyState from '../components/EmptyState'
import Badge from '../components/Badge'
import Button from '../components/Button'

export default function AlarmsList() {
  const { alarms, fetchAlarms, acknowledgeAlarm } = useClusterStore()

  useEffect(() => { fetchAlarms() }, [])

  const active = alarms.filter(a => a.triggered && !a.acknowledged)
  const acknowledged = alarms.filter(a => a.acknowledged)
  const cleared = alarms.filter(a => !a.triggered && !a.acknowledged)

  const severityTone = (s: string): 'danger' | 'warning' | 'neutral' => {
    switch (s) {
      case 'critical': return 'danger'
      case 'warning': return 'warning'
      default: return 'neutral'
    }
  }

  return (
    <div className="space-y-5">
      <PageHeader
        title="Alarms"
        subtitle={`${active.length} active • ${acknowledged.length} acknowledged • ${cleared.length} cleared`}
      />

      {active.length > 0 && (
        <div className="space-y-2">
          <h3 className="text-sm font-semibold text-vmm-danger flex items-center gap-2">
            <AlertTriangle size={14} /> Active Alarms
          </h3>
          {active.map(alarm => (
            <Card key={alarm.id}>
              <div className="p-3 flex items-center gap-3">
                <Badge tone={severityTone(alarm.severity)} size="sm">{alarm.severity}</Badge>
                <div className="flex-1">
                  <div className="text-sm font-medium text-vmm-text">{alarm.name}</div>
                  <div className="text-xs text-vmm-text-muted">
                    {alarm.condition_type} on {alarm.target_type}:{alarm.target_id?.substring(0, 8) ?? '—'}
                    {alarm.threshold && ` (threshold: ${alarm.threshold}%)`}
                  </div>
                  {alarm.triggered_at && (
                    <div className="text-[10px] text-vmm-text-muted mt-0.5">
                      Triggered: {new Date(alarm.triggered_at).toLocaleString()}
                    </div>
                  )}
                </div>
                <Button size="sm" variant="ghost" icon={<Check size={12} />} onClick={() => acknowledgeAlarm(alarm.id)}>
                  Acknowledge
                </Button>
              </div>
            </Card>
          ))}
        </div>
      )}

      {active.length === 0 && (
        <EmptyState icon={Bell} title="No active alarms" />
      )}

      {acknowledged.length > 0 && (
        <div className="space-y-2">
          <h3 className="text-sm font-semibold text-vmm-text-muted">Acknowledged</h3>
          {acknowledged.map(alarm => (
            <Card key={alarm.id}>
              <div className="p-3 flex items-center gap-3 opacity-60">
                <Badge tone="neutral" size="sm">{alarm.severity}</Badge>
                <div className="flex-1">
                  <div className="text-sm text-vmm-text">{alarm.name}</div>
                  <div className="text-xs text-vmm-text-muted">{alarm.condition_type} on {alarm.target_type}</div>
                </div>
                <Check size={14} className="text-vmm-success" />
              </div>
            </Card>
          ))}
        </div>
      )}
    </div>
  )
}
