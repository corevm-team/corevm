import { writerWarning } from '../api/writerEvidence'
import { useEffect, useRef } from 'react'
import { Link } from 'react-router-dom'

export default function PowerNotice({ message, cluster }: { message: string, cluster: boolean }) {
  const alert = useRef<HTMLParagraphElement>(null)
  useEffect(() => { alert.current?.focus() }, [message])
  return <p tabIndex={-1} ref={alert} role="alert" className="wrap-anywhere text-sm text-vmm-danger">
    {message}
    {cluster && message.includes('CoreSAN') && !message.includes(writerWarning) &&
      <Link className="ml-2 text-vmm-accent" to="/cluster/datastores">Open datastores</Link>}
  </p>
}
