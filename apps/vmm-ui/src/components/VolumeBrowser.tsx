import { pathPart } from '../api/coreSan'
import ClusterIdentity from './coresan/ClusterIdentity'
import { useEffect, useState, useLayoutEffect, useRef } from 'react'
import { Folder, File, ArrowLeft, Trash2, Upload, FolderPlus } from 'lucide-react'
import Dialog from './Dialog'
import Button from './Button'
import TextInput from './TextInput'
import { formatBytes } from '../utils/format'

interface BrowseEntry {
  name: string
  is_dir: boolean
  size_bytes: number
  updated_at: string
}

interface Props {
  canWrite: boolean
  clusterId?: string
  open: boolean
  onClose: () => void
  volumeId: string
  volumeName: string
  sanApi: (path: string) => string
  beforeWrite?: (signal?: AbortSignal) => Promise<boolean>
  sanFetch?: (url: string, init?: RequestInit) => Promise<Response>
}

interface UploadRow {
  path: string
  state: 'Not sent' | 'Checking volume · Not sent' | 'Awaiting confirmation' | 'Confirmed' | 'Unconfirmed'
}

function invalidUploadName(name: string) {
  if (!name) return 'The file name is empty.'
  if (name.trim() !== name) return 'The name starts or ends with whitespace.'
  if (name === '.' || name === '..') return 'This name refers to a directory.'
  if (name.includes('/')) return 'The name contains a slash.'
  return 'The name contains a control character.'
}

interface DeleteTarget {
  entry: BrowseEntry
  path: string
  url: string
  check: AbortController
  trigger: HTMLButtonElement
}

export default function VolumeBrowser(props: Props) {
  if (!props.open) return null
  const scope = JSON.stringify([props.clusterId, props.volumeId, props.volumeName])
  return <VolumeSession key={scope} {...props} />
}

function VolumeSession({ canWrite, clusterId, open, onClose, volumeId, volumeName, sanApi, sanFetch, beforeWrite }: Props) {
  const [writeError, setWriteError] = useState('')
  const active = useRef<DeleteTarget | null>(null)
  const folderRequest = useRef<AbortController | null>(null)
  const batch = useRef<AbortController | null>(null)
  const transfer = useRef<XMLHttpRequest | null>(null)
  const uploadStatus = useRef<HTMLParagraphElement>(null)
  const stopButton = useRef<HTMLDivElement>(null)
  const mounted = useRef(false)
  useLayoutEffect(() => {
    mounted.current = true
    return () => {
      mounted.current = false
      active.current?.check.abort()
      folderRequest.current?.abort()
      batch.current?.abort()
      batch.current = null
      transfer.current?.abort()
      transfer.current = null
    }
  }, [])
  const doFetch = sanFetch || fetch
  const [currentPath, setCurrentPath] = useState('')
  const [listing, setListing] = useState<{ path: string, revision: number, entries: BrowseEntry[] | null }>()
  const [revision, setRevision] = useState(0)
  const loading = listing?.path !== currentPath
  const entries = listing?.entries || []
  const [mkdirOpen, setMkdirOpen] = useState(false)
  const [newDirName, setNewDirName] = useState('')
  const [creating, setCreating] = useState(false)
  const [pendingFolder, setPendingFolder] = useState<{ name: string, revision: number }>()
  const needsRefresh = !!pendingFolder && (!listing?.entries || listing.revision <= pendingFolder.revision)
  const existing = entries.find(entry => entry.name === newDirName)
  const canCreate = pathPart(newDirName) && !existing && !needsRefresh && !loading && !!listing?.entries
  const newFolder = useRef<HTMLDivElement>(null)
  const folderForm = useRef<HTMLFormElement>(null)
  useLayoutEffect(() => {
    if (mkdirOpen) folderForm.current?.querySelector('input')?.focus()
  }, [mkdirOpen])

  function discardFolder() {
    folderRequest.current?.abort()
    folderRequest.current = null
    setCreating(false)
    setPendingFolder(undefined)
    setMkdirOpen(false)
    setNewDirName('')
  }
  const [target, setTarget] = useState<DeleteTarget>()
  const [phase, setPhase] = useState<'ready' | 'checking' | 'sending'>('ready')
  const confirmation = useRef<HTMLDivElement>(null)
  useLayoutEffect(() => {
    if (target) confirmation.current?.focus()
  }, [target])

  function discardDelete() {
    active.current?.check.abort()
    active.current = null
    setTarget(undefined)
    setPhase('ready')
  }
  const [uploading, setUploading] = useState(false)

  useEffect(() => {
    if (!open) return
    const controller = new AbortController()
    const { signal } = controller
    const suffix = currentPath ? '/' + encodeURIComponent(currentPath) : ''
    doFetch(sanApi('/api/volumes/' + volumeId + '/browse' + suffix), { signal })
      .then(async response => {
        if (!response.ok) throw Error()
        const data = await response.json()
        if (!Array.isArray(data) || data.some(entry => !pathPart(entry?.name) || typeof entry.is_dir !== 'boolean') ||
          new Set(data.map(entry => entry.name)).size !== data.length) throw Error()
        if (signal.aborted) return
        discardDelete()
        setListing({ path: currentPath, revision, entries: data })
      }).catch(() => {
        if (signal.aborted) return
        discardDelete()
        setListing({ path: currentPath, revision, entries: null })
      })
    return () => controller.abort()
  }, [open, currentPath, doFetch, sanApi, volumeId, revision])

  const contents = useRef<HTMLDivElement>(null)
  const [returnFolder, setReturnFolder] = useState<string>()
  const previousFolder = useRef<HTMLButtonElement>(null)
  const de = !canWrite && navigator.language.startsWith('de')
  useLayoutEffect(() => {
    const group = contents.current
    if (canWrite || !group || document.activeElement !== group) return
    // A long breadcrumb can move the group after navigation. Never follow a
    // late response if the reader has already moved to another control.
    if (!listing) group.scrollTop = 0
    const target = listing?.entries === null ? group.querySelector('button') : previousFolder.current
    if (target) target.focus()
    else group.scrollIntoView({ block: 'nearest' })
  }, [canWrite, listing, currentPath])

  const navigate = (path: string) => {
    if (path === currentPath) return
    discardDelete()
    discardFolder()
    batch.current?.abort()
    const prefix = path ? path + '/' : ''
    setReturnFolder(!canWrite && currentPath && currentPath.startsWith(prefix)
      ? currentPath.slice(prefix.length).split('/')[0] : undefined)
    contents.current?.focus()
    setListing(undefined)
    setCurrentPath(path)
  }

  const navigateUp = () => {
    const parts = currentPath.split('/').filter(Boolean)
    parts.pop()
    navigate(parts.join('/'))
  }

  const navigateInto = (name: string) => {
    navigate(currentPath ? `${currentPath}/${name}` : name)
  }

  async function handleMkdir() {
    if (!mkdirOpen || !canCreate || folderRequest.current) return
    const path = currentPath ? `${currentPath}/${newDirName}` : newDirName
    const request = new AbortController()
    folderRequest.current = request
    setPendingFolder(undefined)
    setCreating(true)
    setWriteError('')
    const verified = !beforeWrite || await beforeWrite(request.signal).catch(() => false)
    if (request.signal.aborted) return
    const response = verified ? await doFetch(sanApi(`/api/volumes/${volumeId}/mkdir`), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ path }),
    }).catch(() => null) : null
    if (request.signal.aborted) return
    folderRequest.current = null
    setCreating(false)
    if (!response?.ok) {
      if (verified) {
        setPendingFolder({ name: newDirName, revision })
        folderForm.current?.querySelector('input')?.focus()
      } else setWriteError('No folder created. Check volume access before trying again.')
      return
    }
    discardFolder()
    contents.current?.focus()
    setRevision(n => n + 1)
  }

  function confirmDelete(entry: BrowseEntry, trigger: HTMLButtonElement) {
    if (active.current || entry.is_dir || loading || !entries.includes(entry)) return
    const path = currentPath ? `${currentPath}/${entry.name}` : entry.name
    const url = sanApi(`/api/volumes/${encodeURIComponent(volumeId)}/files/${encodeURIComponent(path)}`)
    setWriteError('')
    setTarget({ entry, path, url, trigger, check: new AbortController() })
  }

  async function handleDelete() {
    if (!target || active.current || loading || !entries.includes(target.entry)) return
    // Take the lock before awaiting the live volume check. A new confirmation,
    // even for the same path, must never inherit an earlier check.
    active.current = target
    setPhase('checking')
    const valid = () => mounted.current && active.current === target
    const verified = !beforeWrite || await beforeWrite(target.check.signal).catch(() => false)
    if (!valid()) return
    if (verified) setPhase('sending')
    const response = verified ? await doFetch(target.url, { method: 'DELETE' }).catch(() => null) : null
    if (!valid()) return
    discardDelete()
    contents.current?.focus()
    if (!verified) return setWriteError('The volume could not be verified. No deletion was sent.')
    if (!response?.ok) setWriteError(`Deletion unconfirmed for ${target.path}. Check the folder before trying again.`)
    setListing(undefined)
    setRevision(n => n + 1)
  }

  const [uploadPercent, setUploadPercent] = useState(0)
  const [uploads, setUploads] = useState<UploadRow[]>([])
  const [nameError, setNameError] = useState('')

  useLayoutEffect(() => {
    if (uploading) uploadStatus.current?.focus()
  }, [uploading])

  function stopUpload() {
    const request = batch.current
    if (!request) return
    // Detach first. abort() may dispatch callbacks synchronously, and a late
    // response must never update a stopped batch or the next selection.
    batch.current = null
    request.abort()
    const xhr = transfer.current
    transfer.current = null
    xhr?.abort()
    setUploads(rows => rows.map(row => {
      if (row.state === 'Checking volume · Not sent') return { ...row, state: 'Not sent' }
      if (row.state === 'Awaiting confirmation') return { ...row, state: 'Unconfirmed' }
      return row
    }))
    setUploading(false)
    uploadStatus.current?.focus()
  }

  function uploadFile(url: string, file: File, sent: () => void): Promise<boolean> {
    return new Promise(resolve => {
      const xhr = new XMLHttpRequest()
      xhr.open('PUT', url)
      xhr.setRequestHeader('Content-Type', 'application/octet-stream')
      const token = localStorage.getItem('vmm_token')
      if (token) xhr.setRequestHeader('Authorization', `Bearer ${token}`)
      xhr.upload.onprogress = e => {
        if (transfer.current === xhr && e.lengthComputable) setUploadPercent(Math.round((e.loaded / e.total) * 100))
      }
      xhr.onload = () => resolve(xhr.status >= 200 && xhr.status < 300)
      xhr.onerror = xhr.onabort = xhr.ontimeout = () => resolve(false)
      xhr.send(file)
      transfer.current = xhr
      sent()
    })
  }

  const handleUpload = async (e: React.ChangeEvent<HTMLInputElement>) => {
    const files = Array.from(e.target.files || [])
    if (!files.length || batch.current || target || mkdirOpen) return
    e.target.value = ''
    const request = new AbortController()
    batch.current = request
    const rows: UploadRow[] = files.map(file => ({
      path: currentPath ? `${currentPath}/${file.name}` : file.name, state: 'Not sent',
    }))
    function update(index: number, state: UploadRow['state']) {
      rows[index] = { ...rows[index], state }
      setUploads([...rows])
    }
    setUploads([...rows])
    setNameError('')
    setWriteError('')
    setUploading(true)
    setUploadPercent(0)
    for (const [index, file] of files.entries()) {
      if (request.signal.aborted) break
      if (!pathPart(file.name)) {
        setNameError(`File ${index + 1} · ${JSON.stringify(file.name)}. ${invalidUploadName(file.name)} This file and all following files were not sent. Rename it locally before selecting it again.`)
        break
      }
      update(index, 'Checking volume · Not sent')
      const verified = !beforeWrite || await beforeWrite(request.signal).catch(() => false)
      if (batch.current !== request) return
      if (!verified || request.signal.aborted) {
        update(index, 'Not sent')
        break
      }
      setUploadPercent(0)
      // Navigation stops the queue. An already sent file still needs its own receipt.
      const ok = await uploadFile(
        sanApi(`/api/volumes/${volumeId}/files/${encodeURIComponent(rows[index].path)}`), file,
        () => update(index, 'Awaiting confirmation'),
      ).catch(() => false)
      if (batch.current !== request) return
      transfer.current = null
      update(index, ok ? 'Confirmed' : rows[index].state === 'Awaiting confirmation' ? 'Unconfirmed' : 'Not sent')
      if (!ok) break
    }
    if (batch.current !== request) return
    batch.current = null
    setUploading(false)
    if (!request.signal.aborted) setRevision(n => n + 1)
  }

  const pathParts = currentPath.split('/').filter(Boolean)

  return (
    <Dialog open={open} onClose={() => {
      if (uploading) {
        stopButton.current?.querySelector('button')?.focus()
        return
      }
      discardDelete()
      discardFolder()
      onClose()
    }} title={`Browse: ${volumeName}`} width="max-w-4xl">
      <div className="space-y-3">
        <ClusterIdentity id={clusterId} />
        {/* Breadcrumb + Actions */}
        <div className="flex flex-wrap gap-2 items-center justify-between">
          <div className="flex flex-wrap min-w-0 items-center gap-1 text-sm">
            <button onClick={() => navigate('')}
              className="text-vmm-accent hover:underline cursor-pointer font-medium">/</button>
            {pathParts.map((part, i) => (
              <span key={i} className="flex min-w-0 items-center gap-1">
                <span className="text-vmm-text-muted">/</span>
                <button onClick={() => navigate(pathParts.slice(0, i + 1).join('/'))}
                  className="min-w-0 text-left wrap-anywhere text-vmm-accent hover:underline cursor-pointer">{part}</button>
              </span>
            ))}
          </div>
          <div ref={newFolder} className="flex flex-wrap items-center gap-2">
            {currentPath && (
              <Button variant="ghost" size="sm" onClick={navigateUp}>
                <ArrowLeft size={13} /> Up
              </Button>
            )}
            {canWrite && <>
              <Button data-new-folder variant="ghost" size="sm" onClick={() => { setWriteError(''); setMkdirOpen(true) }} aria-disabled={uploading || !!target || mkdirOpen} disabled={uploading || !!target}>
                <FolderPlus size={13} /> New Folder
              </Button>
              <label className={`inline-flex focus-within:ring-2 items-center gap-1.5 px-3 py-1.5 text-xs font-medium rounded-lg
                text-white transition-colors ${uploading ? 'bg-vmm-accent/50 cursor-not-allowed' : 'bg-vmm-accent hover:bg-vmm-accent-hover cursor-pointer'}`}>
                <Upload size={13} /> {uploading ? 'Uploading...' : 'Upload'}
                <input type="file" multiple className="sr-only" onChange={handleUpload} disabled={uploading || !!target || mkdirOpen} />
              </label>
            </>}
          </div>
        </div>

        {uploads.length > 0 && (
          <section aria-label="Upload results" className="space-y-2 p-3 rounded-lg border border-vmm-border text-sm wrap-anywhere">
            <h3 className="font-semibold">Upload to {volumeName}</h3>
            <p ref={uploadStatus} tabIndex={-1} role="status">{uploading
              ? uploads.some(row => row.state === 'Awaiting confirmation')
                ? 'Stop to end the local transfer and cancel the queue. The server may already have received data.'
                : 'Checking the volume before sending. Stop to cancel the check and remaining files.'
              : uploads.every(row => row.state === 'Confirmed') ? 'All files confirmed.'
              : uploads.some(row => row.state === 'Unconfirmed')
                ? 'Upload stopped. The server may have received data. Check unconfirmed files at their original paths. Nothing is retried automatically.'
                : 'Queue stopped. Files marked Not sent were never submitted. Nothing is retried automatically.'}</p>
            {nameError && <p role="alert" className="whitespace-pre-wrap text-vmm-warning">{nameError}</p>}
            {uploading && <div ref={stopButton}>
              <Button type="button" variant="outline" onClick={stopUpload}>Stop upload</Button>
              <p>Changing folders stops the queue after any file already sent. Stop the upload to close this dialog now.</p>
            </div>}
            <ul tabIndex={0} className="max-h-[28vh] overflow-y-auto divide-y divide-vmm-border">
              {uploads.map((row, i) => <li key={i} className="py-1">
                <span>/{row.path}</span>
                <strong className="block">{row.state}</strong>
                {row.state === 'Awaiting confirmation' &&
                  <progress aria-label={`Bytes sent for ${row.path}`} value={uploadPercent} max={100} className="w-full" />}
              </li>)}
            </ul>
          </section>
        )}

        {/* File List */}
        <div ref={contents} role="group" aria-label="Folder contents" tabIndex={-1} className="border border-vmm-border rounded-lg max-h-[50vh] overflow-y-auto">
          {loading ? (
            <div className="text-center py-8 text-sm text-vmm-text-muted">Loading...</div>
          ) : listing?.entries === null ? (
            <div className="p-3 space-y-2 text-sm wrap-anywhere" lang={de ? 'de' : 'en'}>
              <p id="folder-read-error" role="alert">{de
                ? 'Ordner nicht lesbar. Prüfen Sie den Zugriff auf das Volume und den CoreSAN-Dienst.'
                : 'Cannot read this folder. Check the CoreSAN service and volume access.'}</p>
              <Button size="sm" aria-describedby="folder-read-error" onClick={() => {
                contents.current?.focus()
                setListing(undefined)
                setRevision(n => n + 1)
              }}>{de ? 'Ordner erneut laden' : canWrite ? 'Retry' : 'Retry folder'}</Button>
            </div>
          ) : entries.length === 0 ? (
            <div className="text-center py-8 text-sm text-vmm-text-muted">
              {currentPath ? 'Empty directory' : 'No files in this volume'}
            </div>
          ) : (
            <table className="coresan-files w-full text-sm table-fixed">
              <thead>
                <tr className="border-b border-vmm-border bg-vmm-bg/50">
                  <th className="text-left py-2 px-3 text-xs text-vmm-text-muted font-medium">Name</th>
                  <th className="text-right py-2 px-3 text-xs text-vmm-text-muted font-medium w-24">Size</th>
                  <th className="text-right py-2 px-3 text-xs text-vmm-text-muted font-medium w-40">Modified</th>
                  <th className="w-10"></th>
                </tr>
              </thead>
              <tbody>
                {entries.map(entry => (
                  <tr key={entry.name} className="border-b border-vmm-border/50 hover:bg-vmm-surface-hover transition-colors max-sm:py-2">
                    <td className="py-2 px-3">
                      {entry.is_dir ? (
                        <button ref={entry.name === returnFolder ? previousFolder : undefined} onClick={() => navigateInto(entry.name)}
                          className="flex w-full items-center gap-2 text-left text-vmm-accent hover:underline cursor-pointer">
                          <Folder size={14} className="shrink-0" /><span className="min-w-0 wrap-anywhere">{entry.name}</span>
                        </button>
                      ) : (
                        <span className="flex items-center gap-2 text-vmm-text">
                          <File size={14} className="text-vmm-text-muted shrink-0" /><span className="min-w-0 wrap-anywhere">{entry.name}</span>
                        </span>
                      )}
                    </td>
                    <td className="text-right py-2 px-3 text-vmm-text-muted text-xs max-sm:text-left max-sm:py-1"><span className="file-label">Size · </span>
                      {entry.is_dir ? '—' : formatBytes(entry.size_bytes)}
                    </td>
                    <td className="text-right py-2 px-3 text-vmm-text-muted text-xs max-sm:text-left max-sm:py-1"><span className="file-label">Modified · </span>
                      {entry.updated_at ? new Date(entry.updated_at).toLocaleString() : '—'}
                    </td>
                    <td className="py-2 px-1 max-sm:text-right max-sm:py-0">
                      {canWrite && !entry.is_dir && !uploading && !mkdirOpen && (
                        <button aria-label={`Delete ${entry.name}`} aria-disabled={phase !== 'ready'} onClick={event => confirmDelete(entry, event.currentTarget)}
                          className="p-1 rounded hover:bg-vmm-danger/10 text-vmm-text-muted hover:text-vmm-danger transition-colors cursor-pointer">
                          <Trash2 size={12} />
                        </button>
                      )}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          )}
        </div>

        {writeError && <p role="alert">{writeError}</p>}
        {/* Mkdir inline dialog */}
        {mkdirOpen && (
          <form ref={folderForm} className="flex flex-wrap items-center gap-2 p-3 border border-vmm-accent/30 rounded-lg bg-vmm-accent/5"
            onSubmit={event => { event.preventDefault(); void handleMkdir() }}>
            <p className="w-full text-sm wrap-anywhere">New folder in {volumeName}/{currentPath}. Changing folders discards this draft.</p>
            <TextInput value={newDirName} onChange={(e) => setNewDirName(e.target.value)} readOnly={creating}
              placeholder="Folder name" aria-label="Folder name" className="min-w-0 !py-1.5" />
            {newDirName && !pathPart(newDirName) && <p role="alert">Enter a single folder name without slashes or surrounding spaces.</p>}
            {pendingFolder && needsRefresh && <>
              <p role="alert">Creation of /{currentPath ? currentPath + '/' : ''}{pendingFolder.name} is unconfirmed.
                Refresh the folder to check its contents without sending another creation request.</p>
              <Button type="button" size="sm" variant="outline" aria-disabled={loading} onClick={() => {
                if (loading) return
                setListing(undefined)
                setRevision(n => n + 1)
                folderForm.current?.querySelector('input')?.focus()
              }}>Refresh folder</Button>
            </>}
            {!needsRefresh && existing && <p role="status">{existing.is_dir ? 'Folder already listed' : 'File already listed'} · {existing.name}. Choose a different name or cancel.</p>}
            {!needsRefresh && pendingFolder?.name === newDirName && !existing &&
              <p role="status">This name was absent from the refreshed listing. Choose Create to try again.</p>}
            <Button type="submit" variant="primary" size="sm" disabled={!canCreate} aria-disabled={creating}>
              {creating ? 'Creating…' : 'Create'}
            </Button>
            <Button type="button" variant="ghost" size="sm" onClick={() => {
              discardFolder()
              setWriteError('')
              newFolder.current?.querySelector<HTMLButtonElement>('[data-new-folder]')?.focus()
            }}>Cancel</Button>
          </form>
        )}

        {/* Delete confirm */}
        {target && entries.includes(target.entry) && (
          <div ref={confirmation} role="group" aria-label="Confirm file deletion" tabIndex={-1}
            className="space-y-2 p-3 border border-vmm-danger/30 rounded-lg bg-vmm-danger/5 text-sm wrap-anywhere">
            <p className="font-semibold">Permanently delete this file?</p>
            <p>{clusterId ? `Cluster · ${clusterId}` : 'Standalone host'}</p>
            <p>Volume · {volumeName} · {volumeId}</p>
            <p className="font-mono">/{target.path}</p>
            <p role="status">{phase === 'checking' ? 'Checking the original volume…'
              : phase === 'sending' ? 'Deletion request sent. Waiting for confirmation…' : ''}</p>
            <div className="flex flex-wrap gap-2">
              <Button type="button" variant="ghost" size="sm" disabled={phase === 'sending'} onClick={() => {
                discardDelete()
                target.trigger.focus()
              }}>Cancel</Button>
              <Button type="button" variant="danger" size="sm" aria-disabled={phase !== 'ready'} onClick={handleDelete}>Delete</Button>
            </div>
          </div>
        )}
      </div>
    </Dialog>
  )
}
