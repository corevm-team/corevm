import { useEffect, useRef, type ReactNode } from 'react'

export function StepHeading({ steps, index, children, focusId }: { steps: string[]; index: number; children: ReactNode; focusId?: string }) {
  const title = useRef<HTMLHeadingElement>(null)
  useEffect(() => {
    const target = (focusId && document.getElementById(focusId)) || title.current
    target?.focus({ preventScroll: true })
    target?.scrollIntoView({ block: 'nearest' })
  }, [index, focusId])
  return <section className="space-y-2">
    <div className="flex items-center gap-1" aria-hidden="true">
      {steps.map((step, i) => <span key={step} className={`h-1 rounded-full flex-1 ${i <= index ? 'bg-vmm-accent' : 'bg-vmm-border'}`} />)}
    </div>
    <h2 tabIndex={-1} ref={title} className="text-base font-semibold focus:outline-none">
      <span className="text-vmm-text-muted font-normal text-sm mr-3">Step {index + 1} of {steps.length}</span>{steps[index]}
    </h2>
    <div className="text-sm text-vmm-text-dim">{children}</div>
  </section>
}

export function Review({ rows }: { rows: [string, ReactNode][] }) {
  return <dl className="divide-y divide-vmm-border border border-vmm-border bg-vmm-surface rounded-lg px-4 text-sm">
    {rows.map(([name, value]) => <div key={name} className="grid gap-1 sm:grid-cols-[9rem_1fr] py-3">
      <dt className="text-vmm-text-muted">{name}</dt><dd className="min-w-0 wrap-anywhere">{value}</dd>
    </div>)}
  </dl>
}
