import { useState } from 'react'
import { Link } from 'react-router-dom'
import axios from 'axios'
import api from '../api/client'
import type { Cluster, Host } from '../api/types'
import { useClusterStore } from '../stores/clusterStore'
import Button from './Button'

const de = navigator.language.startsWith('de')
const t = (german: string, english: string) => de ? german : english
const panel = 'rounded-xl border border-vmm-border bg-vmm-surface p-4 text-sm space-y-3 wrap-anywhere'
const field = 'w-full rounded-lg border border-vmm-border-light p-2 bg-vmm-bg mt-1'
const unknown = t('Speichern unbestätigt. Bitte den aktuellen Stand neu laden.', 'Save unconfirmed. Reload the current settings.')
const saved = t('Einstellungen gespeichert.', 'Settings saved.')

export function ClusterDrsSettings({ cluster }: { cluster: Cluster }) {
  const [busy, setBusy] = useState(false)
  const [message, setMessage] = useState('')
  const fetchClusters = useClusterStore(state => state.fetchClusters)
  const enabled = cluster.drs_enabled
  async function change() {
    if (busy) return
    setBusy(true)
    setMessage('')
    try {
      const { data } = await api.put('/api/clusters/' + encodeURIComponent(cluster.id), { drs_enabled: !enabled }, { timeout: 10000 })
      await fetchClusters()
      const current = useClusterStore.getState().clusters.find(item => item.id === cluster.id)
      setMessage(data?.ok === true && current?.drs_enabled === !enabled ? saved : unknown)
    } catch { setMessage(unknown) }
    finally { setBusy(false) }
  }
  return <details className={panel} lang={de ? 'de' : 'en'}>
    <summary className="cursor-pointer font-medium">{t('Lastverteilung (DRS)', 'Load balancing (DRS)')}</summary>
    <p>{t('DRS prüft die Last der Hosts. Stellen Sie die Teilnahme für jede VM in ihrer Übersicht ein.',
      'DRS checks host load. Choose how each VM participates on its overview page.')}</p>
    <div className="flex flex-wrap gap-4 items-center">
      <Button disabled={busy || message === unknown} onClick={change}>{enabled ? t('DRS ausschalten', 'Turn off DRS') : t('DRS einschalten', 'Turn on DRS')}</Button>
      {message === unknown && <Button variant="outline" onClick={() => window.location.reload()}>{t('Neu laden', 'Reload settings')}</Button>}
      <Link to="/cluster/drs" className="text-vmm-accent">{t('Empfehlungen ansehen', 'View recommendations')}</Link>
    </div>
    {message && <p role="status">{message}</p>}
  </details>
}

type Rule = {
  mode: 'manual' | 'automatic' | 'excluded'
  cpu_threshold_pct: number
  ram_threshold_pct: number
  cooldown_secs: number
  allowed_host_ids: string[]
}
type Report = Rule & { last_reason: string | null, last_blocker: string | null, last_evaluated_at: string | null }
const range = (n: number, max: number, min = 1) => Number.isInteger(n) && n >= min && n <= max
function valid(rule: Rule) {
  return rule && ['manual', 'automatic', 'excluded'].includes(rule.mode) &&
    range(rule.cpu_threshold_pct, 100) && range(rule.ram_threshold_pct, 100) && range(rule.cooldown_secs, 86400, 60) &&
    Array.isArray(rule.allowed_host_ids) && rule.allowed_host_ids.every(id => typeof id === 'string' && id.trim()) &&
    new Set(rule.allowed_host_ids).size === rule.allowed_host_ids.length
}
function values({ mode, cpu_threshold_pct, ram_threshold_pct, cooldown_secs, allowed_host_ids }: Rule): Rule {
  return { mode, cpu_threshold_pct, ram_threshold_pct, cooldown_secs, allowed_host_ids: [...allowed_host_ids].sort() }
}

export function VmDrsSettings({ vm, cluster }: { vm: string, cluster: string }) {
  const path = '/api/vms/' + encodeURIComponent(vm) + '/drs'
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const [confirmed, setConfirmed] = useState(false)
  const [report, setReport] = useState<Report>()
  const [draft, setDraft] = useState<Rule>()
  const [hosts, setHosts] = useState<Host[]>([])
  const [enabled, setEnabled] = useState<boolean>()
  const options = { timeout: 10000 }
  const matches = (id: string) => hosts.filter(h => h.id === id).length === 1
  const missing = draft?.allowed_host_ids.some(id => !matches(id))
  const changed = report && draft && JSON.stringify(values(report)) !== JSON.stringify(values(draft))
  async function load() {
    if (busy) return
    setBusy(true)
    setError('')
    setConfirmed(false)
    try {
      const [rule, inventory, groups] = await Promise.all([
        api.get<Report>(path, options), api.get<Host[]>('/api/hosts', options), api.get<Cluster[]>('/api/clusters', options),
      ])
      const group = groups.data.find(item => item.id === cluster)
      if (!group || !valid(rule.data)) throw new Error()
      setEnabled(group.drs_enabled)
      setHosts(inventory.data.filter(host => host.cluster_id === cluster))
      setReport(rule.data)
      setDraft(values(rule.data))
    } catch (e) {
      setError(axios.isAxiosError(e) && e.response?.status === 403
        ? t('Keine Berechtigung für diese Regel.', 'You cannot access this rule.')
        : t('Regel nicht verfügbar. Cluster und VM prüfen.', 'Rule unavailable. Check the cluster and VM.'))
    } finally { setBusy(false) }
  }
  async function save() {
    if (busy || !draft || !valid(draft) || !changed || missing || error) return
    setBusy(true)
    setConfirmed(false)
    try {
      const { data } = await api.put<Report>(path, values(draft), options)
      if (!valid(data) || JSON.stringify(values(data)) !== JSON.stringify(values(draft))) throw new Error()
      setReport(data)
      setDraft(values(data))
      setConfirmed(true)
    } catch (e) {
      if (axios.isAxiosError(e) && [400, 422].includes(e.response?.status ?? 0)) {
        setError(t('Regel abgelehnt. Grenzwerte und Ziele prüfen.', 'Rule rejected. Check thresholds and destinations.'))
      } else setError(unknown)
    } finally { setBusy(false) }
  }
  function edit(changes: Partial<Rule>) {
    if (draft) setDraft({ ...draft, ...changes })
    setConfirmed(false)
  }
  return <details className={panel} lang={de ? 'de' : 'en'} onToggle={event => {
    if (event.currentTarget.open && !report && !error) void load()
  }}>
    <summary className="cursor-pointer font-medium">{t('Lastverteilung (DRS)', 'Load balancing (DRS)')}</summary>
    {busy && <p role="status">{t('Bitte warten…', 'Please wait…')}</p>}
    {error && <><p role="alert">{error}</p><Button variant="outline" disabled={busy} onClick={load}>{t('Neu laden', 'Reload settings')}</Button></>}
    {draft && report && !error && <>
      {enabled !== true && <Link className="block text-vmm-accent" to={'/cluster/detail/' + encodeURIComponent(cluster)}>
        {enabled === false ? t('DRS ist im Cluster aus. Cluster öffnen', 'Cluster DRS is off. Open cluster') : t('Clusterstatus prüfen', 'Check cluster status')}
      </Link>}
      <fieldset disabled={busy} className="space-y-3">
        <label className="block">{t('Modus für diese VM', 'Mode for this VM')}
          <select className={field} value={draft.mode} onChange={event => edit({ mode: event.target.value as Rule['mode'] })}>
            <option value="manual">{t('Nur empfehlen', 'Recommend only')}</option>
            <option value="automatic">{t('Automatisch', 'Automatic')}</option>
            <option value="excluded">{t('Ausschließen', 'Exclude')}</option>
          </select>
        </label>
        {draft.mode === 'automatic' && <p>{t('Automatik erfordert Clusterfreigabe und bestätigte CoreSAN-Live-Migration. Speichern startet keine Migration.',
          'Automatic moves require cluster approval and verified CoreSAN live migration. Saving does not start a migration.')}</p>}
        {draft.mode !== 'excluded' && <details className="space-y-3">
          <summary className="cursor-pointer text-vmm-accent">{t('Regeln und Zielhosts', 'Rules and destinations')}</summary>
          <p>{t('Ein Grenzwert genügt.', 'Either threshold is enough.')}</p>
          {(['cpu_threshold_pct', 'ram_threshold_pct', 'cooldown_secs'] as const).map((key, index) =>
            <label key={key} className="block">{['CPU (%)', 'RAM (%)', t('Wartezeit (s)', 'Cooldown (s)')][index]}
              <input type="number" min={index === 2 ? 60 : 1} max={index === 2 ? 86400 : 100} className={field}
                value={draft[key] || ''} onChange={e => edit({ [key]: Number(e.target.value) })} />
            </label>)}
          <p>{t('Ohne Auswahl sind alle geeigneten Hosts erlaubt.', 'Leave unchecked to allow all eligible hosts.')}</p>
          {hosts.filter(host => matches(host.id)).map(host => <label key={host.id} className="flex gap-2 items-center">
            <input type="checkbox" checked={draft.allowed_host_ids.includes(host.id)} onChange={e => edit({ allowed_host_ids:
              e.target.checked ? [...draft.allowed_host_ids, host.id] : draft.allowed_host_ids.filter(id => id !== host.id) })} />
            {hosts.some(h => h.hostname === host.hostname && h.id !== host.id) ? host.hostname + ' · ' + host.id : host.hostname}
          </label>)}
        </details>}
        {missing && <p role="alert">{t('Zielhost nicht eindeutig. Hostinventar prüfen.', 'Destination unclear. Check host inventory.')}</p>}
        {!valid(draft) && <p role="alert">{t('Ganze Werte für CPU/RAM (1–100) und Wartezeit (60–86400) angeben.', 'Use whole percentages (1–100) and cooldown seconds (60–86400).')}</p>}
        <Button disabled={!changed || !valid(draft) || missing} onClick={save}>{t('Regel speichern', 'Save rule')}</Button>
      </fieldset>
      {confirmed && <p role="status">{saved}</p>}
      {report.last_reason && <p>{t('Grund', 'Reason')} · {report.last_reason}</p>}
      {report.last_blocker && <p className="text-vmm-warning">{t('Sperre', 'Blocked')} · {report.last_blocker}</p>}
      {report.last_evaluated_at && <p className="text-vmm-text-dim">{t('Letzte Prüfung', 'Last checked')} · {report.last_evaluated_at}</p>}
    </>}
  </details>
}
