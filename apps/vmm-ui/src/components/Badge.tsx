import type { ReactNode } from 'react'

export type BadgeTone = 'success' | 'danger' | 'warning' | 'info' | 'neutral' | 'accent'

const toneStyles: Record<BadgeTone, string> = {
  success: 'bg-vmm-success/15 text-vmm-success border-vmm-success/30',
  danger: 'bg-vmm-danger/15 text-vmm-danger border-vmm-danger/30',
  warning: 'bg-vmm-warning/15 text-vmm-warning border-vmm-warning/30',
  info: 'bg-vmm-accent/15 text-vmm-accent border-vmm-accent/30',
  accent: 'bg-vmm-accent/15 text-vmm-accent border-vmm-accent/30',
  neutral: 'bg-vmm-surface-hover text-vmm-text-dim border-vmm-border',
}

interface Props {
  tone?: BadgeTone
  size?: 'sm' | 'md'
  /** Show a leading status dot. */
  dot?: boolean
  children: ReactNode
  className?: string
}

/**
 * Generic theme-aware status pill. Use this instead of ad-hoc colored spans
 * (e.g. bg-green-500/text-green-400) so badges respect light/dark themes.
 */
export default function Badge({ tone = 'neutral', size = 'md', dot = false, children, className = '' }: Props) {
  const cls = size === 'sm' ? 'px-1.5 py-0.5 text-[10px]' : 'px-2.5 py-1 text-xs'
  return (
    <span className={`inline-flex items-center gap-1.5 rounded border font-medium ${toneStyles[tone]} ${cls} ${className}`}>
      {dot && <span className="h-1.5 w-1.5 rounded-full bg-current" />}
      {children}
    </span>
  )
}
