import { useLayoutEffect, useId, useRef, type ReactNode } from 'react'
import { X } from 'lucide-react'

interface Props {
  open: boolean
  onClose: () => void
  title: string
  children: ReactNode
  width?: string
}

export default function Dialog({ open, onClose, title, children, width = 'max-w-lg' }: Props) {
  const ref = useRef<HTMLDialogElement>(null)
  const label = useId()
  useLayoutEffect(() => {
    const dialog = ref.current
    if (!dialog || !open) return
    dialog.showModal()
    return () => dialog.close()
  }, [open])
  if (!open) return null
  return (
    <dialog ref={ref} aria-labelledby={label} onCancel={event => { event.preventDefault(); onClose() }}
      onClick={event => { if (event.target === event.currentTarget) onClose() }}
      className={`m-auto max-h-[92dvh] overflow-y-auto bg-vmm-surface text-vmm-text border border-vmm-border rounded-xl shadow-2xl backdrop:bg-black/60 ${width} w-[94vw]`}>
      <div className="wrap-anywhere">
        <div className="flex items-center justify-between px-6 py-4 border-b border-vmm-border">
          <h2 id={label} className="text-base font-semibold text-vmm-text">{title}</h2>
          <button aria-label="Close dialog" onClick={onClose} className="p-1 text-vmm-text-muted hover:text-vmm-text transition-colors cursor-pointer">
            <X size={18} />
          </button>
        </div>
        <div className="px-6 py-5">{children}</div>
      </div>
    </dialog>
  )
}
