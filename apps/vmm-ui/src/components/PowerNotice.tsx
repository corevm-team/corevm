import { writerWarning } from '../api/writerEvidence'
import { useEffect, useRef } from 'react'
import { Link } from 'react-router-dom'

export default function PowerNotice({ message, cluster, vmId, onLogs }: {
  message: string, cluster: boolean, vmId?: string, onLogs?: () => void
}) {
  const alert = useRef<HTMLParagraphElement>(null)
  useEffect(() => { alert.current?.focus() }, [message])
  return <p tabIndex={-1} ref={alert} role="alert" className="wrap-anywhere text-sm text-vmm-danger">
    {message}
    {cluster && message.includes('CoreSAN') && !message.includes(writerWarning) &&
      <Link className="ml-2 text-vmm-accent" to="/cluster/datastores">Open datastores</Link>}
    {vmId && !message.includes(writerWarning) && (cluster
      ? <Link className="ml-2 text-vmm-accent" to="/operations/events">Open cluster events</Link>
      : <Link className="ml-2 text-vmm-accent" to={'/vms/' + encodeURIComponent(vmId) + '?tab=logs'}
        onClick={event => {
          if (onLogs && !event.ctrlKey && !event.metaKey && !event.shiftKey && !event.altKey) {
            event.preventDefault()
            onLogs()
          }
        }}>Open VM activity</Link>)}
  </p>
}
