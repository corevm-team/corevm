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
  clusterId?: string
  open: boolean
  onClose: () => void
  volumeId: string
  volumeName: string
  sanApi: (path: string) => string
  beforeWrite?: () => Promise<boolean>
  sanFetch?: (url: string, init?: RequestInit) => Promise<Response>
}

export default function VolumeBrowser({ clusterId, open, onClose, volumeId, volumeName, sanApi, sanFetch, beforeWrite }: Props) {
  const [writeError, setWriteError] = useState('')
  const mounted = useRef(false)
  useLayoutEffect(() => {
    mounted.current = true
    return () => { mounted.current = false }
  }, [])
  const doFetch = sanFetch || fetch
  const [currentPath, setCurrentPath] = useState('')
  const [listing, setListing] = useState<{ path: string, entries: BrowseEntry[] | null }>()
  const [revision, setRevision] = useState(0)
  const loading = listing?.path !== currentPath
  const entries = listing?.entries || []
  const [mkdirOpen, setMkdirOpen] = useState(false)
  const [newDirName, setNewDirName] = useState('')
  const [deleteEntry, setDeleteEntry] = useState<BrowseEntry | null>(null)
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
        if (!Array.isArray(data)) throw Error()
        if (!signal.aborted) setListing({ path: currentPath, entries: data })
      }).catch(() => { if (!signal.aborted) setListing({ path: currentPath, entries: null }) })
    return () => controller.abort()
  }, [open, currentPath, doFetch, sanApi, volumeId, revision])

  const contents = useRef<HTMLDivElement>(null)
  const navigate = (path: string) => {
    if (path === currentPath) return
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

  const handleMkdir = async () => {
    if (!newDirName.trim() || (beforeWrite && !await beforeWrite())) return
    const fullPath = currentPath ? `${currentPath}/${newDirName}` : newDirName
    setWriteError('')
    const response = await doFetch(sanApi(`/api/volumes/${volumeId}/mkdir`), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ path: fullPath }),
    }).catch(() => null)
    if (!response?.ok) return setWriteError('Folder creation unconfirmed. Check the directory and permissions before retrying.')
    setMkdirOpen(false)
    setNewDirName('')
    setRevision(n => n + 1)
  }

  const handleDelete = async () => {
    if (!deleteEntry || (beforeWrite && !await beforeWrite())) return
    const fullPath = currentPath ? `${currentPath}/${deleteEntry.name}` : deleteEntry.name
    setWriteError('')
    const response = await doFetch(sanApi(`/api/volumes/${volumeId}/files/${encodeURIComponent(fullPath)}`), {
      method: 'DELETE',
    }).catch(() => null)
    if (!response?.ok) return setWriteError('Deletion unconfirmed. Check the directory and permissions before retrying.')
    setDeleteEntry(null)
    setRevision(n => n + 1)
  }

  const [uploadPercent, setUploadPercent] = useState(0)
  const [uploadFileName, setUploadFileName] = useState('')
  const [uploadFileIdx, setUploadFileIdx] = useState(0)
  const [uploadFileTotal, setUploadFileTotal] = useState(0)

  const uploadFile = (url: string, file: File): Promise<boolean> => {
    return new Promise((resolve) => {
      const xhr = new XMLHttpRequest()
      xhr.open('PUT', url)
      xhr.setRequestHeader('Content-Type', 'application/octet-stream')
      const token = localStorage.getItem('vmm_token')
      if (token) xhr.setRequestHeader('Authorization', `Bearer ${token}`)
      xhr.upload.onprogress = (e) => {
        if (e.lengthComputable) setUploadPercent(Math.round((e.loaded / e.total) * 100))
      }
      xhr.onload = () => resolve(xhr.status >= 200 && xhr.status < 300)
      xhr.onerror = () => resolve(false)
      xhr.send(file)
    })
  }

  const handleUpload = async (e: React.ChangeEvent<HTMLInputElement>) => {
    const files = e.target.files
    if (!files || files.length === 0) return
    setWriteError('')
    setUploading(true)
    setUploadFileTotal(files.length)

    for (let i = 0; i < files.length; i++) {
      const file = files[i]
      const fullPath = currentPath ? `${currentPath}/${file.name}` : file.name
      setUploadFileName(file.name)
      setUploadFileIdx(i + 1)
      setUploadPercent(0)

      if (!mounted.current) break
      if (beforeWrite && !await beforeWrite()) break
      if (!mounted.current) break
      const ok = await uploadFile(
        sanApi(`/api/volumes/${volumeId}/files/${encodeURIComponent(fullPath)}`),
        file,
      )
      if (!ok) {
        setWriteError(`Upload unconfirmed for ${file.name}. Check the directory before retrying. Remaining uploads stopped.`)
        break
      }
    }

    setUploading(false)
    setUploadFileName('')
    setUploadPercent(0)
    setRevision(n => n + 1)
    e.target.value = ''
  }

  if (!open) return null

  const pathParts = currentPath.split('/').filter(Boolean)

  return (
    <Dialog open={open} onClose={uploading ? () => {} : onClose} title={`Browse: ${volumeName}`} width="max-w-4xl">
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
          <div className="flex flex-wrap items-center gap-2">
            {currentPath && (
              <Button variant="ghost" size="sm" onClick={navigateUp} disabled={uploading}>
                <ArrowLeft size={13} /> Up
              </Button>
            )}
            <Button variant="ghost" size="sm" onClick={() => { setMkdirOpen(true); setNewDirName('') }} disabled={uploading}>
              <FolderPlus size={13} /> New Folder
            </Button>
            <label className={`inline-flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium rounded-lg
              text-white transition-colors ${uploading ? 'bg-vmm-accent/50 cursor-not-allowed' : 'bg-vmm-accent hover:bg-vmm-accent-hover cursor-pointer'}`}>
              <Upload size={13} /> {uploading ? 'Uploading...' : 'Upload'}
              <input type="file" multiple className="hidden" onChange={handleUpload} disabled={uploading} />
            </label>
          </div>
        </div>

        {/* Upload Progress */}
        {uploading && (
          <div className="space-y-2 p-3 bg-vmm-surface rounded-lg border border-vmm-border">
            <div className="flex items-center justify-between text-xs">
              <span className="text-vmm-text font-medium truncate max-w-[70%]">
                {uploadFileTotal > 1 ? `(${uploadFileIdx}/${uploadFileTotal}) ` : ''}{uploadFileName}
              </span>
              <span className="text-vmm-text-muted">{uploadPercent}%</span>
            </div>
            <div className="w-full h-2 bg-vmm-bg rounded-full overflow-hidden">
              <div
                className="h-full bg-vmm-accent rounded-full transition-all duration-300"
                style={{ width: `${uploadPercent}%` }}
              />
            </div>
          </div>
        )}

        {/* File List */}
        <div ref={contents} role="group" aria-label="Folder contents" tabIndex={-1} className="border border-vmm-border rounded-lg max-h-[50vh] overflow-y-auto">
          {loading ? (
            <div className="text-center py-8 text-sm text-vmm-text-muted">Loading...</div>
          ) : listing?.entries === null ? (
            <p role="alert" className="p-3 text-sm">Cannot read this folder. Check the CoreSAN service and volume access.
              <Button size="sm" onClick={() => setRevision(n => n + 1)}>Retry</Button>
            </p>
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
                        <button onClick={() => navigateInto(entry.name)}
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
                      {!entry.is_dir && !uploading && (
                        <button aria-label={`Delete ${entry.name}`} onClick={() => setDeleteEntry(entry)}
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
          <div className="flex flex-wrap items-center gap-2 p-3 border border-vmm-accent/30 rounded-lg bg-vmm-accent/5">
            <FolderPlus size={16} className="text-vmm-accent shrink-0" />
            <TextInput value={newDirName} onChange={(e) => setNewDirName(e.target.value)}
              placeholder="Folder name" aria-label="Folder name" className="flex-1 min-w-0 !py-1.5" />
            <Button variant="primary" size="sm" onClick={handleMkdir} disabled={!newDirName.trim()}>Create</Button>
            <Button variant="ghost" size="sm" onClick={() => setMkdirOpen(false)}>Cancel</Button>
          </div>
        )}

        {/* Delete confirm */}
        {deleteEntry && (
          <div className="flex items-center justify-between p-3 border border-vmm-danger/30 rounded-lg bg-vmm-danger/5">
            <span className="text-sm text-vmm-danger">Delete "{deleteEntry.name}"?</span>
            <div className="flex gap-2">
              <Button variant="danger" size="sm" onClick={handleDelete}>Delete</Button>
              <Button variant="ghost" size="sm" onClick={() => setDeleteEntry(null)}>Cancel</Button>
            </div>
          </div>
        )}
      </div>
    </Dialog>
  )
}
