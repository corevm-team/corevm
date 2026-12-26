import { useLayoutEffect, useRef } from 'react'
import { Trash2 } from 'lucide-react'
import Button from './Button'

interface Props {
  vmId: string
  name: string
  busy: boolean
  error: string | null
  onCancel: () => void
  onDelete: () => void
}

export default function DeleteVmDialog({ vmId, name, busy, error, onCancel, onDelete }: Props) {
  const ref = useRef<HTMLDialogElement>(null)
  useLayoutEffect(() => {
    const dialog = ref.current!
    dialog.showModal()
    return () => dialog.close()
  }, [])

  return <dialog ref={ref} aria-labelledby="delete-title" aria-describedby="delete-description delete-identity"
    onCancel={event => { event.preventDefault(); if (!busy) onCancel() }}
    className="m-auto w-[calc(100%-2rem)] max-w-sm bg-vmm-surface border border-vmm-border rounded-xl p-5 space-y-4 wrap-anywhere backdrop:bg-black/60">
    <h3 id="delete-title" className="text-lg font-semibold text-vmm-text">Delete Virtual Machine</h3>
    <p id="delete-description" className="text-sm text-vmm-text-muted">
      Permanently delete <strong className="text-vmm-text">{name}</strong>? This action cannot be undone. Check disk backups before continuing.
    </p>
    <p id="delete-identity" className="text-sm text-vmm-text">
      VM ID · <bdi className="font-mono select-all wrap-anywhere">{vmId}</bdi>
    </p>
    {error && <p role="alert" className="text-sm text-vmm-danger">{error}</p>}
    <div className="flex flex-wrap justify-end gap-2">
      <Button variant="outline" size="sm" onClick={onCancel} disabled={busy}>Cancel</Button>
      <Button variant="danger" size="sm" icon={<Trash2 size={14} />} onClick={onDelete} disabled={busy}>
        {busy ? 'Deleting…' : 'Delete VM'}
      </Button>
    </div>
  </dialog>
}
