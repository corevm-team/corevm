import { useId, useLayoutEffect, useRef } from 'react'
import Button from '../Button'

export default function PickerRetry({ folder, retry }: { folder?: boolean, retry: () => void }) {
  const hint = useId()
  const box = useRef<HTMLDivElement>(null)
  useLayoutEffect(() => { box.current?.querySelector('button')?.focus() }, [])
  return <div ref={box} className="space-y-2 p-3 text-sm">
    <p id={hint} role="alert">{folder
      ? 'Cannot read this CoreSAN folder. Check the volume and permissions.'
      : 'Cannot verify CoreSAN volumes. Check access and the connection.'}</p>
    <Button type="button" aria-describedby={hint} onClick={event => {
      // Keep Enter away from files even when the response arrives immediately.
      event.currentTarget.closest<HTMLElement>('[role="group"]')?.focus()
      retry()
    }}>
      {folder ? 'Retry folder' : 'Retry volumes'}
    </Button>
  </div>
}
