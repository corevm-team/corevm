import { CheckCircle2, AlertTriangle, Info, XCircle, X } from 'lucide-react'
import { useToastStore, type ToastKind } from '../stores/toastStore'

const toneStyles: Record<ToastKind, string> = {
  success: 'border-vmm-success/40 text-vmm-success',
  error: 'border-vmm-danger/40 text-vmm-danger',
  warning: 'border-vmm-warning/40 text-vmm-warning',
  info: 'border-vmm-accent/40 text-vmm-accent',
}

const icons: Record<ToastKind, typeof Info> = {
  success: CheckCircle2,
  error: XCircle,
  warning: AlertTriangle,
  info: Info,
}

/** Renders the global toast stack. Mount once near the app root. */
export default function Toaster() {
  const { toasts, dismiss } = useToastStore()
  if (toasts.length === 0) return null

  return (
    <div className="pointer-events-none fixed bottom-4 right-4 z-[200] flex w-full max-w-sm flex-col gap-2 px-4 sm:px-0">
      {toasts.map((t) => {
        const Icon = icons[t.kind]
        return (
          <div
            key={t.id}
            role="status"
            className={`vmm-elevate pointer-events-auto flex items-start gap-3 rounded-lg border bg-vmm-surface p-3 shadow-lg ${toneStyles[t.kind]}`}
          >
            <Icon size={18} className="mt-0.5 shrink-0" />
            <div className="min-w-0 flex-1">
              {t.title && <p className="text-sm font-semibold text-vmm-text">{t.title}</p>}
              <p className="break-words text-sm text-vmm-text-dim">{t.message}</p>
            </div>
            <button
              onClick={() => dismiss(t.id)}
              className="shrink-0 text-vmm-text-muted transition-colors hover:text-vmm-text cursor-pointer"
              aria-label="Dismiss"
            >
              <X size={15} />
            </button>
          </div>
        )
      })}
    </div>
  )
}
