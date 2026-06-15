import type { ElementType, ReactNode } from 'react'

interface Props {
  icon?: ElementType
  title: string
  description?: ReactNode
  /** Optional action (e.g. a primary Button). */
  action?: ReactNode
}

/** Consistent empty-state placeholder for lists/tables with no data. */
export default function EmptyState({ icon: Icon, title, description, action }: Props) {
  return (
    <div className="flex flex-col items-center justify-center gap-3 px-6 py-12 text-center">
      {Icon && (
        <div className="flex h-11 w-11 items-center justify-center rounded-full bg-vmm-surface-hover text-vmm-text-muted">
          <Icon size={22} />
        </div>
      )}
      <div>
        <p className="text-sm font-medium text-vmm-text">{title}</p>
        {description && <p className="mx-auto mt-1 max-w-sm text-sm text-vmm-text-muted">{description}</p>}
      </div>
      {action && <div className="mt-1">{action}</div>}
    </div>
  )
}
