import axios from 'axios'
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react'
import { Link, useLocation } from 'react-router-dom'
import Button from '../components/Button'
import api from '../api/client'

type Series = {
  id: number, scope: string, target_id: string, metric: string, unit: string
  age_s: number | null, last_ts: number | null, value: number | null, status: string, samples: number, missing: number
  baseline: { lower: number, median: number, upper: number } | null
  forecast: { limit: number, lead_s: number, earliest_s: number, latest_s: number | null, method: string } | null
  alarm: { triggered: boolean, acknowledged: boolean, reason: string, current_condition?: string | null } | null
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
  ['running', t('Läuft', 'Running')], ['active_sessions', t('Aktive Sitzungen', 'Active sessions')], ['link_used_pct', t('Linkauslastung', 'Link usage')],
  ['missing', t('Messwert fehlt', 'Missing value')], ['warming', t('Zu wenige Messwerte', 'Warming up')],
  ['anomaly', t('Abweichung', 'Anomaly')], ['forecast', t('Grenzwert prüfen', 'Check limit')],
  ['stale', t('Veraltet', 'Stale')], ['normal', t('Unauffällig', 'Normal')],
])
const label = (key: string) => labels.get(key) || key.replaceAll('_', ' ')
const date = (seconds: number) => new Date(seconds * 1000).toLocaleString(navigator.language)
const number = new Intl.NumberFormat(navigator.language, { maximumFractionDigits: 2 })
function value(n: number | null, unit: string) {
  if (n === null || !Number.isFinite(n)) return '—'
  if (unit === 'bool' && (n === 0 || n === 1)) return n ? t('Ja', 'Yes') : t('Nein', 'No')
  return number.format(n) + (['count', 'bool'].includes(unit) ? '' : ' ' + unit)
}
function duration(seconds: number) {
  if (seconds < 60) return value(seconds, 's')
  return seconds < 3600 ? value(seconds / 60, 'min') : value(seconds / 3600, 'h')
}

function Chart({ points, series, bucket }: { points: Point[], series: Series, bucket: number }) {
  const [index, select] = useState(points.length - 1)
  const first = points[0]
  const last = points[points.length - 1]
  const chosen = points[index]
  const percent = series.unit === '%'
  const low = Math.min(0, ...points.map(p => p.min))
  const high = Math.max(percent ? 100 : 1, ...points.map(p => p.max))
  const x = (ts: number) => first === last ? 300 : 16 + 568 * (ts - first.ts) / (last.ts - first.ts)
  const y = (v: number) => 120 - 112 * (v - low) / (high - low)
  const unit = series.unit === 'count' ? t('Sitzungen', 'sessions')
    : series.unit === 'bool' ? '' : series.unit === 's' ? t('Sekunden', 'seconds') : series.unit
  const exact = (n: number) => (de ? String(n).replace('.', ',') : String(n)) + (unit ? ' ' + unit : '')
  const samples = (count: number) => count + (count === 1 ? t(' Messwert', ' sample') : t(' Messwerte', ' samples'))
  const describe = (p: Point) => [date(p.ts), t('Mittelwert ', 'Average ') + exact(p.avg),
    'Min ' + exact(p.min), 'Max ' + exact(p.max), samples(p.count)].join(', ')
  const interval = (p: Point) => <>
    <p className="text-xs text-vmm-text-dim">{date(p.ts)}</p>
    <p className="flex flex-wrap gap-x-4 gap-y-1">
      <strong className="font-medium">{t('Mittelwert', 'Average')} {exact(p.avg)}</strong>
      <span>Min {exact(p.min)}</span><span>Max {exact(p.max)}</span>
      <span className="text-vmm-text-dim">{samples(p.count)}</span>
    </p>
  </>
  const gap = (i: number) => i > 0 && points[i].ts - points[i - 1].ts > bucket
  const gapLabel = t('Zeitlücke', 'Time gap')
  const name = label(series.metric) + ' · ' + series.target_id
  return <div className="space-y-2">
    <p className="text-xs text-vmm-text-dim">{bucket === 300 ? t('5-Minuten-Intervalle', 'Five-minute intervals')
      : t('Stunden mit Messwerten', 'Hours with readings') + ' (' + points.length + ')'}</p>
    {series.unit === 'bool' && <p>{t('0 = aus, 1 = läuft. Mittelwert = Anteil laufender Stichproben.',
      '0 = off, 1 = running. Average = fraction of samples running.')}</p>}
    <div className="flex items-stretch gap-2 text-xs">
      <div className="flex flex-col justify-between"><span>{value(high, series.unit)}</span><span>{value(low, series.unit)}</span></div>
      <svg className="flex-1 min-w-0 h-32 text-vmm-accent" role="img" aria-label={name + ' · ' + describe(chosen)}
        viewBox="0 0 600 128" preserveAspectRatio="none">
        {[8,64,120].map(v => <path key={v} d={`M0 ${v}H600`} stroke="currentColor" opacity=".16" />)}
        {points.map((p, i) => <g key={p.ts}>
          {i > 0 && !gap(i) && <line x1={x(points[i-1].ts)} y1={y(points[i-1].avg)} x2={x(p.ts)} y2={y(p.avg)}
            stroke="currentColor" strokeWidth="1.5" />}
          <line x1={x(p.ts)} x2={x(p.ts)} y1={y(p.min)} y2={y(p.max)} stroke="currentColor" strokeWidth="3" vectorEffect="non-scaling-stroke" opacity=".7" />
          <circle cx={x(p.ts)} cy={y(p.avg)} r="1.5" fill={index === i ? 'var(--color-vmm-text)' : 'currentColor'} vectorEffect="non-scaling-stroke"
            strokeWidth={index === i ? 5 : 2} stroke={index === i ? 'var(--color-vmm-text)' : 'currentColor'} />
        </g>)}
      </svg>
    </div>
    <div className="flex flex-wrap justify-between gap-2 text-xs text-vmm-text-dim">
      <p>{t('Erstes Intervall', 'First interval')}<span className="block">{date(first.ts)}</span></p>
      <p>{t('Letztes Intervall', 'Last interval')}<span className="block">{date(last.ts)}</span></p>
    </div>
    {points.length > 1 && <input type="range" min={0} max={points.length - 1} value={index} className="w-full accent-vmm-accent"
      aria-label={t('Messintervall', 'Sample interval')} aria-valuetext={(gap(index) ? gapLabel + ', ' : '') + describe(chosen)}
      onChange={event => select(Number(event.target.value))} />}
    {gap(index) && <span className="text-vmm-warning">{gapLabel}</span>}
    {interval(chosen)}
    <p className="text-xs text-vmm-text-dim">{t('Punkte zeigen den Mittelwert, Balken die Spanne. Lücken bleiben offen.',
      'Dots show the average, bars show the range. Gaps are left open.')}</p>
    <details>
      <summary className="cursor-pointer text-vmm-accent">{t('Alle Messwerte als Text', 'All values as text')}</summary>
      <ol className="divide-y divide-vmm-border">{points.map((p,i) => <li key={p.ts} className="py-2">
        {gap(i) && <p className="text-vmm-warning">{gapLabel}</p>}{interval(p)}
      </li>)}</ol>
    </details>
  </div>
}

function History({ series, now }: { series: Series, now: number }) {
  const [hours, setHours] = useState(0)
  return <>
    <label className="flex flex-wrap items-center gap-2">{t('Zeitraum', 'Period')}
      <select className="max-w-full bg-vmm-surface border border-vmm-border rounded p-2" value={hours}
        onChange={event => setHours(Number(event.target.value))}>
        <option value="0">{t('5-Minuten-Intervalle', 'Five-minute intervals')}</option>
        <option value="24">{t('Letzte 24 Stunden', 'Last 24 hours')}</option>
        <option value="168">{t('Letzte 7 Tage', 'Last 7 days')}</option>
      </select>
    </label>
    <Intervals key={hours} series={series} hours={hours} now={now} />
  </>
}

function Intervals({ series, hours, now }: { series: Series, hours: number, now: number }) {
  const bucket = hours ? 3600 : 300
  // The endpoint limits nonempty buckets. Bound the window even across gaps.
  const [asOf, setAsOf] = useState(now)
  const [points, setPoints] = useState<Point[]>()
  const [error, setError] = useState(false)
  const [attempt, retry] = useState(0)
  useEffect(() => {
    const controller = new AbortController()
    api.get('/api/operations/history', { signal: controller.signal, timeout: 10000,
      params: { id: series.id, bucket_s: bucket, limit: hours || 144 } }).then(({ data }) => {
      if (data?.id !== series.id || data.bucket_s !== bucket || !Array.isArray(data.points)) throw new Error()
      const rows: Point[] = data.points
      if (!rows.every((p, i) => p && Number.isInteger(p.ts) && Number.isInteger(p.count) && p.count > 0 &&
          [p.min, p.max, p.avg].every(Number.isFinite) && p.min <= p.avg && p.avg <= p.max &&
          (!i || p.ts - rows[i - 1].ts >= bucket))) throw new Error()
      const first = (Math.floor(asOf / bucket) + 1 - hours) * bucket
      if (!controller.signal.aborted) setPoints(hours ? rows.filter(p => p.ts >= first && p.ts <= asOf) : rows)
    }).catch(() => { if (!controller.signal.aborted) setError(true) })
    return () => controller.abort()
  }, [series.id, attempt, hours, bucket, asOf])
  if (error) return <p role="alert">{t('Verlauf nicht verfügbar.', 'History unavailable.')} <button className="text-vmm-accent"
    onClick={() => { setAsOf(now); setError(false); retry(attempt + 1) }}>{t('Erneut lesen', 'Retry')}</button></p>
  if (!points) return <p role="status">{t('Lädt…', 'Loading…')}</p>
  if (!points.length) return <p>{t('Kein Verlauf vorhanden.', 'No history available.')}</p>
  return <div tabIndex={0} role="region" aria-label={t('Zeitverlauf', 'History')} className="tabular-nums">
    <Chart points={points} series={series} bucket={bucket} />
  </div>
}

const sourceReasons = new Map([
  ['admin required', t('Nur für Administratoren sichtbar', 'Visible to administrators only')],
  ['no fresh measurements', t('Keine aktuellen Messwerte', 'No recent measurements')],
  ['no measured link samples', t('Noch keine Messwerte für die Verbindung', 'No link measurements yet')],
  ['no fresh active session report', t('Keine aktuelle Meldung zu aktiven Sitzungen', 'No recent report on active sessions')],
])

function condition(row: Series, snapshot: Overview, outdated: boolean) {
  if (outdated || row.status === 'stale' || (row.age_s != null && (row.age_s < 0 || row.age_s > snapshot.stale_after_s))) return 'stale'
  if (row.value == null || row.status === 'missing' || row.age_s == null) return 'missing'
  if (!row.alarm?.triggered) return row.status
  // Older controllers only report the status and the original incident name.
  const current = row.alarm.current_condition
  if (row.status === 'anomaly' && row.value === 100 && row.unit === '%' && (current === 'saturation' || current === undefined)) return 'saturation'
  if (row.status === 'normal') return current === 'recovering' ? 'recovering' : 'open'
  return row.status
}

const conditions = new Map([
  ['saturation', t('Voll ausgelastet', 'At full capacity')],
  ['recovering', t('Erholt sich', 'Recovering')],
  ['open', t('Alarm noch offen', 'Alarm still open')],
])
function alarmReason(row: Series, state: string) {
  if (row.metric === 'ram_used_pct' && (state === 'recovering' || state === 'open') &&
      row.baseline && Number.isFinite(row.baseline.lower) && row.value != null &&
      Number.isFinite(row.value) && row.value < row.baseline.lower) {
    return t('Die RAM-Auslastung ist unter den üblichen Bereich gesunken. Der Alarm bleibt offen, bis weitere Messungen die Entlastung bestätigen.',
      'Memory usage has fallen below the usual range. The alarm stays open until more readings confirm the drop.')
  }
  const metric = label(row.metric)
  switch (state) {
    case 'saturation': return metric + t(' ist voll ausgelastet.', ' is at full capacity.')
    case 'recovering': return t('Der Wert ist wieder normal. Der Alarm bleibt offen, bis weitere Messungen die Erholung bestätigen.',
      'The reading is back to normal. The alarm stays open until more normal readings confirm recovery.')
    case 'open': return t('Der aktuelle Wert liegt im Normalbereich.', 'The current reading is within the normal range.')
    case 'forecast': return metric + t(' könnte den Grenzwert erreichen', ' may reach its limit')
    case 'anomaly': return metric + t(' weicht vom üblichen Bereich ab', ' is outside its typical range')
    default: return t('Letzter Alarmstand. Aktuelle Lage unklar.', 'Last reported alarm. Current situation unknown.')
  }
}

function Reading({ row, snapshot, outdated }: { row: Series, snapshot: Overview, outdated: boolean }) {
  const [history, setHistory] = useState(false)
  const state = condition(row, snapshot, outdated)
  const f = state === 'forecast' ? row.forecast : null
  const weak = row.samples < snapshot.min_samples || row.missing > 0 || row.status === 'warming' || f?.latest_s === null
  return <details className="p-4 space-y-3 text-sm" id={'series-' + row.id}>
    <summary className="cursor-pointer rounded">
      <span className="font-semibold">{label(row.metric)}</span>
      <bdi className="block sm:inline sm:ml-2 text-vmm-text-dim">{row.target_id}</bdi>
      <span className="mt-1 flex flex-wrap items-baseline gap-x-3 gap-y-1">
        <strong className="font-semibold text-lg tabular-nums">{state === 'missing' ? '—' : value(row.value, row.unit)}</strong>
        <span className={row.alarm?.triggered && !outdated ? 'font-medium' : ''}>{conditions.get(state) ?? label(state)}</span>
        {row.age_s != null && row.age_s >= 0 && <span className="text-xs text-vmm-text-dim">{t('Alter', 'Age')} {duration(row.age_s)}</span>}
      </span>
      {weak && <span className="block text-vmm-warning">{t('Geringe Aussagekraft', 'Low confidence')}</span>}
    </summary>
    {row.alarm?.triggered && <div className="border-l-2 border-vmm-warning pl-3 space-y-1">
      <p>{alarmReason(row, state)}</p>
      <p className="text-xs text-vmm-text-dim">{row.alarm.acknowledged ? t('Alarm quittiert', 'Alarm acknowledged') : t('Alarm noch nicht quittiert', 'Alarm not yet acknowledged')}</p>
    </div>}
    {f && <div className="space-y-1">
      <p><strong className="font-medium">{t('Prognose', 'Forecast')}</strong> {value(f.limit, row.unit)} {t('in etwa', 'in about')} {duration(f.lead_s)}</p>
      <p className="text-xs text-vmm-text-dim flex flex-wrap gap-x-3">
        {f.earliest_s !== f.lead_s && <span>{t('Frühestens in', 'Earliest in')} {duration(f.earliest_s)}</span>}
        {f.latest_s == null ? <span>{t('Obergrenze offen', 'No upper bound')}</span>
          : f.latest_s !== f.lead_s && f.latest_s !== f.earliest_s && <span>{t('Spätestens in', 'Latest in')} {duration(f.latest_s)}</span>}
      </p>
    </div>}
    {row.last_ts != null && <p className="text-xs text-vmm-text-dim flex flex-wrap gap-x-2">
      {t('Zuletzt gemessen', 'Last measured')} <span>{date(row.last_ts)}</span>
    </p>}
    <details className="text-xs text-vmm-text-dim space-y-2">
      <summary className="cursor-pointer rounded py-1">{t('Messdetails', 'Measurement details')}</summary>
      <dl className="space-y-1">
        <div className="flex flex-wrap gap-x-2"><dt>{t('Messwerte', 'Samples')}</dt><dd>{row.samples}</dd></div>
        <div className="flex flex-wrap gap-x-2"><dt>{t('Lücken', 'Gaps')}</dt><dd>{row.missing}</dd></div>
        {row.baseline && <div className="flex flex-wrap gap-x-2"><dt>{t('Üblicher Bereich', 'Typical range')}</dt>
          <dd>{value(row.baseline.lower, row.unit)} – {value(row.baseline.upper, row.unit)}</dd></div>}
      </dl>
      {!f && <p>{t('Keine aktuelle Prognose', 'No current forecast')}</p>}
    </details>
    <button className="text-vmm-accent cursor-pointer" aria-expanded={history} onClick={() => setHistory(!history)}>
      {t('Zeitverlauf', 'History')}
    </button>
    {history && <History series={row} now={snapshot.now} />}
  </details>
}

export default function OperationsOverview() {
  const [data, setData] = useState<Overview>()
  const [error, setError] = useState(false)
  const [attempt, reload] = useState(0)
  const restored = useLocation().state?.operationsFilter
  const [query, setQuery] = useState<string>(typeof restored === 'string' ? restored : '')
  const restoreFocus = useRef(Boolean(query))
  const search = useRef<HTMLInputElement>(null)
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
    if (restoreFocus.current && search.current) {
      restoreFocus.current = false
      search.current.focus()
      search.current.scrollIntoView({ block: 'center' })
    }
    const last = anchor.current
    anchor.current = null
    if (last && !last.element.isConnected && document.activeElement === document.body) search.current?.focus()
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
        setQuery('')
        setData(undefined)
        setAuto(false)
      }
      setError(true)
    }).finally(() => {
      if (controller.signal.aborted) return
      const element = document.activeElement
      if (element instanceof HTMLElement && (element.closest('details[open]') || element === search.current || element.matches('[data-filter-alarms]'))) {
        anchor.current = { element, top: element.getBoundingClientRect().top }
      }
      setBusy(false)
    })
    return () => controller.abort()
  }, [attempt])
  const terms = query.trim().toLowerCase()
  const index = useMemo(() => data?.series.map(row => ({
    row, text: [row.target_id, row.scope, label(row.scope), row.metric, label(row.metric)].join(' ').toLowerCase(),
  })) ?? [], [data])
  const matches = useMemo(() => {
    const words = terms.split(/\s+/)
    return index.filter(item => words.every(word => item.text.includes(word))).map(item => item.row)
  }, [index, terms])
  const hiddenAlarms = index.filter(item => item.row.alarm?.triggered).length - matches.filter(row => row.alarm?.triggered).length
  const urgent = matches.filter(row => row.alarm?.triggered || ['anomaly', 'forecast'].includes(row.status))
    .sort((a, b) => Number(!!b.alarm?.triggered) - Number(!!a.alarm?.triggered))
  const gaps = matches.filter(row => row.value == null || row.status === 'stale' || row.status === 'missing').length
  const scopes = new Set(matches.map(row => row.scope))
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
        <p className="text-sm text-vmm-text-dim">{t('Stand und Datenalter zum Abrufzeitpunkt', 'Snapshot and data ages at retrieval')} <span className="inline-block">{date(data.now)}</span></p>
        <div className="text-sm space-y-2">
          <div className="flex flex-wrap items-center gap-2">
            <input ref={search} type="search" className="flex-1 w-full min-w-0 basis-56 bg-vmm-surface border border-vmm-border rounded-lg px-3 py-2"
              aria-label={t('Messreihen durchsuchen', 'Search metrics')} placeholder={t('Ziel, Messwert oder Kategorie', 'Target, metric or category')}
              value={query} onChange={event => setQuery(event.target.value)} />
            {query && <button className="text-vmm-accent py-2" onClick={() => { setQuery(''); search.current?.focus() }}>
              {t('Filter löschen', 'Clear filter')}
            </button>}
          </div>
          <div role="status">{terms && <span>{matches.length ? t('Treffer', 'Matches') + ' · ' + matches.length + ' / ' + index.length
            : t('Keine passenden Messreihen.', 'No matching metrics.')}</span>}
          </div>
          {hiddenAlarms > 0 && <Link data-filter-alarms="" className="block text-vmm-warning underline underline-offset-4"
            to="/operations/alarms" state={{ operationsFilter: query }}>
            {t('Alarme außerhalb des Filters', 'Alarms outside the filter')} · {hiddenAlarms}
          </Link>}
        </div>
        <section className="space-y-2">
          <h2 className="text-lg font-semibold">{error ? t('Letzter Stand', 'Previous snapshot') : terms ? t('Handlungsbedarf im Filter', 'Needs attention in results') : t('Handlungsbedarf', 'Needs attention')}</h2>
          {urgent.map(row => <button key={row.id} className="block text-left text-vmm-accent cursor-pointer" onClick={() => {
            const detail = document.getElementById('series-' + row.id)
            if (detail instanceof HTMLDetailsElement) {
              detail.open = true
              detail.querySelector('summary')?.focus()
              detail.scrollIntoView({ block: 'start' })
            }
          }}>
            <span className="font-medium">{error ? label('stale') : row.alarm?.triggered ? 'Alarm' : label(row.status)} {label(row.metric)}</span>
            {' '}<bdi>{row.target_id}</bdi>
            {!error && row.alarm?.triggered && <span className="block text-sm">{conditions.get(condition(row, data, error))}</span>}
          </button>)}
          {gaps > 0 && <p className="text-vmm-warning">{t('Fehlende oder veraltete Messreihen', 'Missing or stale metrics')} · {gaps}</p>}
          {!data.series.length ? <p>{t('Keine Messreihen gemeldet.', 'No metrics reported.')}</p>
            : matches.length > 0 && !urgent.length && !gaps && !error && <p>{terms ? t('Keine Auffälligkeiten in den Treffern.', 'No issues in the results.') : t('Keine Auffälligkeiten in den gemeldeten Messreihen.', 'No issues in the reported metrics.')}</p>}
          {!hiddenAlarms && <Link className="inline-block text-vmm-accent text-sm" to="/operations/alarms" state={terms ? { operationsFilter: query } : null}>{t('Zur Alarmliste', 'View alarms')}</Link>}
        </section>
        {data.sources.length > 0 && <details className="text-sm space-y-2">
          <summary className="cursor-pointer rounded">{t('Datenquellen', 'Data sources')} · {data.sources.length}</summary>
          <ul className="space-y-1 text-vmm-text-dim">
            {data.sources.map(source => <li key={source.scope}>{label(source.scope)} · {source.available
              ? t('Verfügbar', 'Available')
              : sourceReasons.get(source.reason ?? '') ?? t('Keine Daten verfügbar', 'No data available')}</li>)}
          </ul>
        </details>}
        {Array.from(scopes, scope => <section key={scope}>
          <h2 className="font-semibold mb-2">{label(scope)}</h2>
          <div className="rounded-2xl bg-vmm-surface divide-y divide-vmm-border">
            {matches.filter(row => row.scope === scope).map(row => <Reading key={row.id} row={row} snapshot={data} outdated={error} />)}
          </div>
        </section>)}
      </>}
  </div>
}
