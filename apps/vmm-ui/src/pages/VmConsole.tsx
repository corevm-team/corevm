import { useEffect, useState, useRef } from 'react'
import { useParams, useNavigate } from 'react-router-dom'
import { ArrowLeft, Maximize2, Minimize2 } from 'lucide-react'
import Button from '../components/Button'
import ConsoleCanvas from '../components/ConsoleCanvas'

export default function VmConsole() {
  const { id } = useParams<{ id: string }>()
  const navigate = useNavigate()
  const [fullscreen, setFullscreen] = useState(false)
  const containerRef = useRef<HTMLDivElement>(null)

  const toggleRef = useRef<HTMLButtonElement>(null)
  const pending = useRef(false)
  const [notice, setNotice] = useState('')

  useEffect(() => {
    const container = containerRef.current
    if (!container) return
    let owned = false
    function sync() {
      const wasOurs = owned
      owned = document.fullscreenElement === container
      setFullscreen(owned)
      setNotice('')
      if (wasOurs && !document.fullscreenElement) toggleRef.current?.focus()
    }
    sync()
    document.addEventListener('fullscreenchange', sync)
    return () => document.removeEventListener('fullscreenchange', sync)
  }, [])

  async function toggleFullscreen() {
    const container = containerRef.current
    if (!container || pending.current) return
    const active = document.fullscreenElement
    if (active && active !== container) {
      setNotice('Exit the other fullscreen view first.')
      return
    }
    if (active ? !document.exitFullscreen : !container.requestFullscreen || document.fullscreenEnabled === false) {
      setNotice(active ? 'Use the browser’s fullscreen controls to exit.' : 'Fullscreen is unavailable in this browser. You can continue in this window.')
      return
    }
    pending.current = true
    setNotice('')
    try {
      if (active) await document.exitFullscreen()
      else await container.requestFullscreen()
    } catch {
      setNotice(active ? 'Could not exit fullscreen. Use the browser’s fullscreen controls.'
        : 'Fullscreen request denied. Check browser permissions or continue in this window.')
    } finally {
      pending.current = false
      setFullscreen(document.fullscreenElement === container)
    }
  }

  if (!id) return null

  return (
    <div ref={containerRef} className="flex flex-col h-full -m-3 sm:-m-4 lg:-m-6 bg-black">
      {/* Toolbar */}
      <div className="flex items-center justify-between px-4 py-2 bg-vmm-sidebar border-b border-vmm-border flex-shrink-0">
        <div className="flex items-center gap-3">
          <Button variant="ghost" size="sm" icon={<ArrowLeft size={14} />} onClick={() => navigate(`/vms/${id}`)}>
            Back
          </Button>
        </div>
        <button type="button" ref={toggleRef} className="rounded-lg p-2 text-vmm-text-dim hover:bg-vmm-surface-hover focus-visible:outline-2"
          aria-label={fullscreen ? 'Exit fullscreen' : 'Enter fullscreen'} onClick={toggleFullscreen}>
          {fullscreen ? <Minimize2 size={14} /> : <Maximize2 size={14} />}
        </button>
      </div>
      {notice && <p role="alert" className="px-4 py-2 text-sm text-vmm-warning wrap-anywhere">{notice}</p>}

      {/* Console fills remaining space */}
      <div className="flex-1 min-h-0 flex items-center justify-center overflow-hidden p-2">
        <ConsoleCanvas vmId={id} />
      </div>
    </div>
  )
}
