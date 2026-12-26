import { useState } from 'react'
import Button from './Button'

export default function CopyLink({ label, path }: { label: string, path: string }) {
  const [status, setStatus] = useState<'copied' | 'manual'>()
  const url = new URL(path, window.location.origin).href
  async function copy() {
    try {
      await navigator.clipboard.writeText(url)
      setStatus('copied')
    } catch {
      setStatus('manual')
    }
  }

  return <div className="flex items-center flex-wrap gap-2 min-w-0 text-sm">
    <Button size="sm" variant="outline" onClick={copy}>Copy {label} link</Button>
    <span role="status">{status === 'copied' ? 'Link copied.' : status === 'manual' ? 'Select and copy the link below.' : ''}</span>
    {status === 'manual' && <input readOnly aria-label={label + ' link'} value={url}
      onFocus={event => event.target.select()} className="w-full rounded border border-vmm-border bg-vmm-bg p-2" />}
  </div>
}
