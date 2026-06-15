import { Loader2 } from 'lucide-react'

interface Props {
  label?: string
  /** Vertical padding preset. */
  size?: 'sm' | 'md' | 'lg'
}

const pad: Record<NonNullable<Props['size']>, string> = {
  sm: 'py-6',
  md: 'py-12',
  lg: 'py-20',
}

/** Consistent centered loading indicator. */
export default function Loading({ label = 'Loading…', size = 'md' }: Props) {
  return (
    <div className={`flex flex-col items-center justify-center gap-3 text-vmm-text-muted ${pad[size]}`}>
      <Loader2 className="animate-spin text-vmm-accent" size={22} />
      {label && <span className="text-sm">{label}</span>}
    </div>
  )
}
