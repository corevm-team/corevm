import { Children, useState } from 'react'
import { Link, useLocation } from 'react-router-dom'
import { ChevronDown, ChevronRight } from 'lucide-react'

export interface TreeNodeProps {
  icon: React.ElementType
  label: string
  to?: string
  statusDot?: 'green' | 'yellow' | 'red' | 'gray'
  children?: React.ReactNode
  defaultExpanded?: boolean
  onExpand?: (open: boolean) => void
  onNavigate?: () => void
  depth?: number
  count?: number
}

const dotColors: Record<string, string> = {
  green: 'bg-emerald-400',
  yellow: 'bg-amber-400',
  red: 'bg-red-400',
  gray: 'bg-gray-500',
}

export default function TreeNode({ icon: Icon, label, to, statusDot, children, defaultExpanded = false, onExpand, onNavigate, depth = 0, count }: TreeNodeProps) {
  const [expanded, setExpanded] = useState(defaultExpanded)
  const location = useLocation()
  const active = to === location.pathname + location.search || (!to?.includes('?') && to !== '/cluster/datastores' && to === location.pathname)
  const hasChildren = Children.toArray(children).length > 0

  const content = (
    <span className="flex items-center gap-1.5 min-w-0 flex-1">
      {statusDot && <span className={`w-1.5 h-1.5 rounded-full flex-shrink-0 ${dotColors[statusDot]}`} />}
      <Icon size={14} className="flex-shrink-0 opacity-70" />
      <span className="truncate">{label}</span>
      {count !== undefined && (
        <span className="ml-auto text-[10px] text-vmm-text-muted bg-vmm-bg/50 px-1.5 py-0.5 rounded-full font-mono flex-shrink-0">
          {count}
        </span>
      )}
    </span>
  )

  const paddingLeft = depth * 14 + 8

  const toggle = () => {
    setExpanded(!expanded)
    onExpand?.(!expanded)
  }
  return (
    <div>
      <div style={{ paddingLeft }} className="flex items-center text-[13px] text-vmm-text-dim rounded-md hover:bg-vmm-surface-hover">
        {hasChildren && to && <button aria-expanded={expanded} aria-label={`Toggle ${label}`} onClick={toggle} className="p-1.5 cursor-pointer">
          {expanded ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
        </button>}
        {to ? (
          <Link aria-current={active ? 'page' : undefined} title={label} to={to} onClick={onNavigate}
            className={`flex min-w-0 flex-1 py-2 px-1 rounded ${active ? 'bg-vmm-sidebar-active text-vmm-accent' : ''}`}>
            {content}
          </Link>
        ) : (
          <button title={label} aria-expanded={hasChildren ? expanded : undefined} disabled={!hasChildren}
            onClick={toggle} className="flex items-center gap-1 min-w-0 w-full text-left py-2 px-1 enabled:cursor-pointer">
            {hasChildren && (expanded ? <ChevronDown size={14} /> : <ChevronRight size={14} />)}
            {content}
          </button>
        )}
      </div>
      {expanded && hasChildren && <div className="relative">
        <div className="absolute inset-y-0 border-l border-vmm-border pointer-events-none" style={{ left: paddingLeft + 8 }} />
        {children}
      </div>}
    </div>
  )
}
