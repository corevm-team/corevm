import axios from 'axios'
import { useEffect, useLayoutEffect, useRef, useState } from 'react'
import { Link } from 'react-router-dom'
import Button from '../components/Button'
import api from '../api/client'

type Series = {
  id: number, scope: string, target_id: string, metric: string, unit: string
  age_s: number | null, last_ts: number | null, value: number | null, status: string, samples: number, missing: number
  baseline: { lower: number, median: number, upper: number } | null
  forecast: { limit: number, lead_s: number, earliest_s: number, latest_s: number | null, method: string } | null
  alarm: { triggered: boolean, acknowledged: boolean, reason: string } | null
}
type Overview = {
  now: number, min_samples: number, stale_after_s: number, series: Series[]
  sources: { scope: string, available: boolean, reason: string | null }[]
}
type Point = { ts: number, min: number, max: number, avg: number, count: number }
const de = navigator.language.startsWith('de')
const t = (german: string, english: string) => de ? german : english
const labels = new Map([
  ['cluster', 'Cluster'], ['host', 'Host'], ['vm', 'VM'], ['coresan', 'CoreSAN'], ['corenet', 'CoreNET'], ['vgpu', 'vGPU'],
  ['cpu_usage_pct', t('CPU-Auslastung', 'CPU usage')],
  ['ram_used_pct', t('Arbeitsspeicher', 'Memory')], ['used_pct', t('Belegung', 'Usage')], ['uptime_s', t('Laufzeit', 'Uptime')],
  ['running', t('Läuft', 'Running')], ['active_sessions', t('Aktive Sitzungen', 'Active sessions')], ['link_used_pct', t('Auslastung', 'Link usage')],
  ['missing', t('Messwert fehlt', 'Missing value')], ['warming', t('Zu wenige Messwerte', 'Warming up')],
  ['anomaly', t('Abweichung', 'Anomaly')], ['forecast', t('Grenzwert prüfen', 'Check limit')],
  ['stale', t('Veraltet', 'Stale')], ['normal', t('Unauffällig', 'Normal')],
])
const label = (key: string) => labels.get(key) || key.replaceAll('_', ' ')
const date = (seconds: number) => new Date(seconds * 1000).toLocaleString()
const number = new Intl.NumberFormat(undefined, { maximumFractionDigits: 2 })
function value(n: number | null, unit: string) {
  if (n === null || !Number.isFinite(n)) return '—'
  if (unit === 'bool' && (n === 0 || n === 1)) return n ? t('Ja', 'Yes') : t('Nein', 'No')
  return number.format(n) + (['count', 'bool'].includes(unit) ? '' : ' ' + unit)
}
function duration(seconds: number) {
  if (seconds < 60) return value(seconds, 's')
  return seconds < 3600 ? value(seconds / 60, 'min') : value(seconds / 3600, 'h')
}

function History({ series }: { series: Series }) {
  const [points, setPoints] = useState<Point[]>()
  const [error, setError] = useState(false)
  const [attempt, retry] = useState(0)
  useEffect(() => {
    const controller = new AbortController()
    api.get('/api/operations/history', { signal: controller.signal, timeout: 10000,
      params: { id: series.id, bucket_s: 300, limit: 144 } }).then(({ data }) => {
      if (data?.id !== series.id || data.bucket_s !== 300 || !Array.isArray(data.points)) throw new Error()
      if (!controller.signal.aborted) setPoints(data.points)
    }).catch(() => { if (!controller.signal.aborted) setError(true) })
    return () => controller.abort()
  }, [series.id, attempt])
  if (error) return <p role="alert">{t('Verlauf nicht verfügbar.', 'History unavailable.')} <button className="text-vmm-accent"
    onClick={() => { setError(false); retry(attempt + 1) }}>{t('Erneut lesen', 'Retry')}</button></p>
  if (!points) return <p role="status">{t('Lädt…', 'Loading…')}</p>
  if (!points.length) return <p>{t('Kein Verlauf vorhanden.', 'No history available.')}</p>
  return <div tabIndex={0} role="region" aria-label={t('Zeitverlauf', 'History')} className="max-h-60 overflow-y-auto tabular-nums">
    <p>{t('5 Minuten je Intervall. Leere Intervalle fehlen.', 'Five-minute intervals. Empty intervals are omitted.')}</p>
    <ul className="divide-y divide-vmm-border">{points.map(p => <li key={p.ts} className="py-2 flex flex-wrap justify-between gap-2">
      <span>{date(p.ts)} · {p.count} {t('Werte', 'samples')}</span>
      <span>{t('Mittel', 'Average')} {value(p.avg, series.unit)} · Min {value(p.min, series.unit)} · Max {value(p.max, series.unit)}</span>
    </li>)}</ul>
  </div>
}

function Reading({ row, snapshot, outdated }: { row: Series, snapshot: Overview, outdated: boolean }) {
  const [history, setHistory] = useState(false)
  const f = row.forecast
  const weak = row.samples < snapshot.min_samples || row.missing > 0 || row.status === 'warming' || f?.latest_s === null
  const absent = row.value == null || row.status === 'missing'
  const stale = outdated || row.status === 'stale' || row.age_s == null || row.age_s < 0 || row.age_s > snapshot.stale_after_s
  return <details className="p-4 space-y-3 text-sm" id={'series-' + row.id}>
    <summary className="cursor-pointer rounded">
      <span className="font-medium">{label(row.metric)} · {row.target_id}</span>
      <span className="block sm:inline sm:ml-4 tabular-nums">{absent ? '—' : value(row.value, row.unit)} · {label(absent ? 'missing' : stale ? 'stale' : row.status)}</span>
      {row.age_s != null && row.age_s >= 0 && <span className="text-vmm-text-dim"> · {t('Alter', 'Age')} {duration(row.age_s)}</span>}
      {weak && <span className="block text-vmm-warning">{t('Geringe Aussagekraft', 'Low confidence')}</span>}
    </summary>
    {row.last_ts != null && <p>{t('Zuletzt gemessen', 'Last measured')} · {date(row.last_ts)}</p>}
    <p>{row.samples} {t('Messwerte', 'samples')} · {row.missing} {t('Lücken', 'gaps')}</p>
    {row.baseline && <p>{t('Üblicher Bereich', 'Typical range')} · {value(row.baseline.lower, row.unit)} – {value(row.baseline.upper, row.unit)}</p>}
    {row.alarm?.triggered && <p className="text-vmm-warning">{row.alarm.reason} · {row.alarm.acknowledged ? t('Bestätigt', 'Acknowledged') : t('Offen', 'Open')}</p>}
    {f && !absent && !stale ? <p>{t('Prognose', 'Forecast')} · {value(f.limit, row.unit)} {t('in etwa', 'in about')} {duration(f.lead_s)}
      {' · '}{t('frühestens in', 'earliest in')} {duration(f.earliest_s)}
      {' · '}{f.latest_s == null ? t('Obergrenze offen', 'No upper bound') : t('spätestens in ', 'latest in ') + duration(f.latest_s)}
    </p> : <p>{t('Keine aktuelle Prognose', 'No current forecast')}</p>}
    <button className="text-vmm-accent cursor-pointer" aria-expanded={history} onClick={() => setHistory(!history)}>
      {t('Zeitverlauf', 'History')}
    </button>
    {history && <History series={row} />}
  </details>
}

export default function OperationsOverview() {
  const [data, setData] = useState<Overview>()
  const [error, setError] = useState(false)
  const [attempt, reload] = useState(0)
  const [auto, setAuto] = useState(false)
  const [busy, setBusy] = useState(true)
  const anchor = useRef<{ element: HTMLElement, top: number } | null>(null)
  function refresh() {
    setBusy(true)
    reload(n => n + 1)
  }
  useEffect(() => {
    if (!auto || busy) return
    const timer = window.setTimeout(refresh, 15000)
    return () => window.clearTimeout(timer)
  }, [auto, busy])
  useLayoutEffect(() => {
    const last = anchor.current
    anchor.current = null
    if (last?.element.isConnected && document.activeElement === last.element) {
      last.element.closest('main')?.scrollBy(0, last.element.getBoundingClientRect().top - last.top)
    }
  }, [busy])
  useEffect(() => {
    const controller = new AbortController()
    api.get<Overview>('/api/operations', { timeout: 10000, signal: controller.signal }).then(({ data }) => {
      if (!Array.isArray(data?.series) || !Array.isArray(data.sources) || !Number.isFinite(data.now)) throw new Error()
      if (controller.signal.aborted) return
      setData(data)
      setError(false)
    }).catch(reason => {
      if (controller.signal.aborted) return
      if (axios.isAxiosError(reason) && [401, 403].includes(reason.response?.status ?? 0)) {
        setData(undefined)
        setAuto(false)
      }
      setError(true)
    }).finally(() => {
      if (controller.signal.aborted) return
      const element = document.activeElement
      if (element instanceof HTMLElement && element.closest('details[open]')) {
        anchor.current = { element, top: element.getBoundingClientRect().top }
      }
      setBusy(false)
    })
    return () => controller.abort()
  }, [attempt])
  const urgent = data?.series.filter(row => row.alarm?.triggered || ['anomaly', 'forecast'].includes(row.status)) || []
  const gaps = data?.series.filter(row => row.value == null || row.status === 'stale' || row.status === 'missing').length ?? 0
  const unavailable = data?.sources.filter(source => !source.available) || []
  const scopes = new Set(data?.series.map(row => row.scope))
  return <div className="max-w-4xl mx-auto space-y-6 wrap-anywhere" lang={de ? 'de' : 'en'}>
    <div className="flex items-center justify-between flex-wrap gap-3">
      <h1 className="text-2xl">{t('Betriebsübersicht', 'Operations overview')}</h1>
      <label className="flex items-center gap-2 text-sm"><input type="checkbox" checked={auto} onChange={event => setAuto(event.target.checked)} />
        {t('Alle 15 Sekunden', 'Every 15 seconds')}
      </label>
      <Button variant="outline" aria-disabled={busy} onClick={() => { if (!busy) refresh() }}>
        {t('Aktualisieren', 'Refresh')}
      </Button>
    </div>
    {error && data && <p role="alert" className="text-vmm-warning">
      {t('Aktualisierung fehlgeschlagen. Letzter Stand veraltet. Prognosen ausgeblendet.',
        'Refresh failed. Last snapshot is stale. Forecasts hidden.')}
    </p>}
    {error && !data ? <p role="alert">{t('Messreihen nicht verfügbar. Zugriff und Verbindung prüfen.', 'Metrics unavailable. Check access and connectivity.')}</p>
      : !data ? <p role="status">{t('Lädt…', 'Loading…')}</p> : <>
        <p className="text-sm text-vmm-text-dim">{t('Stand und Datenalter zum Abrufzeitpunkt', 'Snapshot and data ages at retrieval')} · {date(data.now)}</p>
        <section className="space-y-2">
          <h2 className="text-lg font-semibold">{error ? t('Letzter Stand', 'Previous snapshot') : t('Handlungsbedarf', 'Needs attention')}</h2>
          {unavailable.map(source => <p key={source.scope} className="text-vmm-warning">{label(source.scope)} · {t('Quelle fehlt', 'Source unavailable')} {source.reason}</p>)}
          {urgent.map(row => <button key={row.id} className="block text-left text-vmm-accent cursor-pointer" onClick={() => {
            const detail = document.getElementById('series-' + row.id)
            if (detail instanceof HTMLDetailsElement) {
              detail.open = true
              detail.querySelector('summary')?.focus()
            }
          }}>{error ? label('stale') : row.alarm?.triggered ? 'Alarm' : label(row.status)} · {label(row.metric)} · {row.target_id} →</button>)}
          {gaps > 0 && <p className="text-vmm-warning">{t('Fehlende oder veraltete Messreihen', 'Missing or stale metrics')} · {gaps}</p>}
          {!data.series.length ? <p>{t('Keine Messreihen gemeldet.', 'No metrics reported.')}</p>
            : !urgent.length && !unavailable.length && !gaps && <p>{t('Keine Alarme oder Abweichungen gemeldet.', 'No alarms or anomalies reported.')}</p>}
          <Link className="inline-block text-vmm-accent text-sm" to="/operations/alarms">{t('Zur Alarmliste', 'View alarms')}</Link>
        </section>
        {Array.from(scopes, scope => <section key={scope}>
          <h2 className="font-semibold mb-2">{label(scope)}</h2>
          <div className="rounded-2xl bg-vmm-surface divide-y divide-vmm-border">
            {data.series.filter(row => row.scope === scope).map(row => <Reading key={row.id} row={row} snapshot={data} outdated={error} />)}
          </div>
        </section>)}
      </>}
  </div>
}
