import type { ReactNode } from 'react'

interface Props {
  title: ReactNode
  subtitle?: ReactNode
  /** Right-aligned action area (buttons, filters). */
  actions?: ReactNode
}

/** Standard page header: h1 + optional subtitle on the left, actions on the right. */
export default function PageHeader({ title, subtitle, actions }: Props) {
  return (
    <div className="flex flex-wrap items-start justify-between gap-3">
      <div className="min-w-0">
        <h1 className="text-xl font-bold text-vmm-text sm:text-2xl">{title}</h1>
        {subtitle && <p className="mt-1 text-sm text-vmm-text-muted">{subtitle}</p>}
      </div>
      {actions && <div className="flex flex-wrap items-center gap-2">{actions}</div>}
    </div>
  )
}
