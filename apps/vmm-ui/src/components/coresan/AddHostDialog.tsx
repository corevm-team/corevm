import type { Ref } from 'react'
import { Link } from 'react-router-dom'
import { pathPart } from '../../api/coreSan'
import type { Host } from '../../api/types'
import Dialog from '../Dialog'
import FormField from '../FormField'
import Select from '../Select'
import Button from '../Button'

interface Props {
  open: boolean
  onClose: () => void
  linkRef: Ref<HTMLAnchorElement>
  onVisit: () => void
  availableHosts: Host[]
  addHostId: string
  setAddHostId: (v: string) => void
  de: boolean
}

export default function AddHostDialog({ open, onClose, linkRef, onVisit, availableHosts, addHostId, setAddHostId, de }: Props) {
  const matches = availableHosts.filter(h => h.id === addHostId)
  const host = matches.length === 1 && pathPart(addHostId) ? matches[0] : undefined
  return (
    <Dialog open={open} title={de ? 'CoreSAN-Aufnahme prüfen' : 'Check CoreSAN setup'} onClose={onClose}>
      <div lang={de ? 'de' : 'en'} className="space-y-4 text-sm text-vmm-text-dim">
        <FormField label="Host">
          <Select aria-label="Host" value={host ? addHostId : ''} onChange={e => setAddHostId(e.target.value)}
            options={availableHosts.map(h => ({ value: h.id, label: `${h.hostname} (${h.address})` }))} />
        </FormField>
        {host ? <>
          <p>{de ? 'Die Auswahl ändert weder den Host noch das Volume.' : 'This selection leaves the host and volume unchanged.'}</p>
          <ol className="list-decimal pl-5 space-y-2">
            <li>{de ? 'Lassen Sie den CoreSAN-Dienst (vmm-san) auf diesem Host prüfen und bei Bedarf starten.'
              : 'Ask an administrator to check the CoreSAN service (vmm-san) on this host and start it if needed.'}</li>
            <li>{de ? 'Warten Sie auf die nächste Hostmeldung. Prüfen Sie in der Hostansicht unter CoreSAN, ob ACTIVE und eine Knoten-ID angezeigt werden.'
              : 'Wait for the next host report. In the host view, check CoreSAN for ACTIVE and a node ID.'}</li>
            <li>{de ? 'Prüfen Sie danach unter „Disks & Nodes“ die Verbindung und die Datenträger. Ein aktiver Dienst allein bestätigt keine Replikate.'
              : 'Then review connectivity and disks under Disks & Nodes. An active service alone does not confirm replicas.'}</li>
          </ol>
          <Link ref={linkRef} onClick={event => {
            if (!event.ctrlKey && !event.metaKey && !event.shiftKey && !event.altKey && event.button === 0) onVisit()
          }} className="block text-vmm-accent underline wrap-anywhere" to={'/cluster/hosts/' + encodeURIComponent(host.id)}>
            {de ? 'Hoststatus prüfen' : 'Check host status'} · <bdi>{host.hostname}</bdi>
          </Link>
        </> : <p role="alert">{de ? 'Hostauswahl nicht eindeutig. Aktualisieren Sie CoreSAN.'
          : 'Cannot verify the selected host. Refresh CoreSAN.'}</p>}
        <Button variant="ghost" onClick={onClose}>{de ? 'Schließen' : 'Close'}</Button>
      </div>
    </Dialog>
  )
}
