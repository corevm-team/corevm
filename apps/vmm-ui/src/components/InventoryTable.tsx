import { useState, type ReactNode } from 'react'
import { Search } from 'lucide-react'

type Column<T> = [string, (item: T) => ReactNode]

interface Props<T> {
  label: string
  items: T[]
  columns: (Column<T> | false)[]
  status?: (item: T) => string
  search: (item: T) => string
  filters?: ReactNode
  empty?: string
}

export function StateLabel({ value }: { value: string }) {
  const tone = ['online', 'mounted', 'running', 'completed'].includes(value) ? 'text-vmm-success'
    : ['failed', 'offline', 'error'].includes(value) ? 'text-vmm-danger'
    : ['maintenance', 'starting', 'paused', 'stopping', 'pending', 'orphaned', 'needs_review'].includes(value) ? 'text-vmm-warning'
    : 'text-vmm-text-dim'
  return <span className={`inline-flex items-center gap-2 capitalize ${tone}`}>
    <span className="size-1.5 rounded-full bg-current" />{value.replaceAll('_', ' ')}
  </span>
}

export default function InventoryTable<T extends { id: string | number }>({ label, items, columns, status, search, filters, empty }: Props<T>) {
  const [query, setQuery] = useState('')
  const [state, setState] = useState('')
  const visible = columns.filter((column): column is Column<T> => !!column)
  const term = query.trim().toLowerCase()
  const rows = items.filter(item => (!state || state === status?.(item)) && search(item).toLowerCase().includes(term))
  const states = new Set(status ? items.map(status) : [])
  if (state) states.add(state)

  return (
    <section className="inventory">
      <div className="flex flex-wrap items-center gap-2 p-3">
        <label className="relative flex-1 min-w-[min(100%,9rem)] max-w-sm">
          <Search size={15} className="absolute top-2.5 left-3 text-vmm-text-muted" />
          <input type="search" aria-label={`Search ${label}`} placeholder={`Search ${label}…`}
            value={query} onChange={e => setQuery(e.target.value)} />
        </label>
        {status && <select aria-label={`Filter ${label} by status`} value={state} onChange={e => setState(e.target.value)}>
          <option value="">All statuses</option>
          {[...states].sort().map(s => <option key={s} value={s}>{s.replaceAll('_', ' ')}</option>)}
        </select>}
        {filters}
        <span className="ml-auto px-1 text-xs text-vmm-text-muted" role="status">{rows.length} of {items.length}</span>
      </div>
      {rows.length ? <table aria-label={label}>
        <thead><tr>{visible.map(([name]) => <th key={name} scope="col">{name}</th>)}</tr></thead>
        <tbody>{rows.map(item => <tr key={item.id}>
          {visible.map(([name, render]) => <td key={name} data-label={name}>{render(item)}</td>)}
        </tr>)}</tbody>
      </table> : <p className="border-t border-vmm-border p-8 text-center text-sm text-vmm-text-muted">
        {term || state ? 'No matches. Try another search or status.' : empty || `No ${label} to display.`}
      </p>}
    </section>
  )
}
