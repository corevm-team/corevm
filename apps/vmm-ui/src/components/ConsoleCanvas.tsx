import { consoleFrames } from './consoleFrames'
import { consolePointer } from './consolePointer'
import { guestKeyboard } from './consoleKeyboard'
import { useLayoutEffect, useId, useRef, useState, useCallback } from 'react'

const SCANCODE_MAP: Record<string, number> = {
  Escape: 0x01,
  Digit1: 0x02, Digit2: 0x03, Digit3: 0x04, Digit4: 0x05,
  Digit5: 0x06, Digit6: 0x07, Digit7: 0x08, Digit8: 0x09,
  Digit9: 0x0A, Digit0: 0x0B,
  Minus: 0x0C, Equal: 0x0D, Backspace: 0x0E, Tab: 0x0F,
  KeyQ: 0x10, KeyW: 0x11, KeyE: 0x12, KeyR: 0x13,
  KeyT: 0x14, KeyY: 0x15, KeyU: 0x16, KeyI: 0x17,
  KeyO: 0x18, KeyP: 0x19,
  BracketLeft: 0x1A, BracketRight: 0x1B, Enter: 0x1C,
  ControlLeft: 0x1D,
  KeyA: 0x1E, KeyS: 0x1F, KeyD: 0x20, KeyF: 0x21,
  KeyG: 0x22, KeyH: 0x23, KeyJ: 0x24, KeyK: 0x25, KeyL: 0x26,
  Semicolon: 0x27, Quote: 0x28, Backquote: 0x29,
  ShiftLeft: 0x2A, Backslash: 0x2B,
  KeyZ: 0x2C, KeyX: 0x2D, KeyC: 0x2E, KeyV: 0x2F,
  KeyB: 0x30, KeyN: 0x31, KeyM: 0x32,
  Comma: 0x33, Period: 0x34, Slash: 0x35,
  ShiftRight: 0x36, NumpadMultiply: 0x37,
  AltLeft: 0x38, Space: 0x39, CapsLock: 0x3A,
  F1: 0x3B, F2: 0x3C, F3: 0x3D, F4: 0x3E,
  F5: 0x3F, F6: 0x40, F7: 0x41, F8: 0x42,
  F9: 0x43, F10: 0x44,
  NumLock: 0x45, ScrollLock: 0x46,
  Numpad7: 0x47, Numpad8: 0x48, Numpad9: 0x49, NumpadSubtract: 0x4A,
  Numpad4: 0x4B, Numpad5: 0x4C, Numpad6: 0x4D, NumpadAdd: 0x4E,
  Numpad1: 0x4F, Numpad2: 0x50, Numpad3: 0x51,
  Numpad0: 0x52, NumpadDecimal: 0x53,
  F11: 0x57, F12: 0x58,
  NumpadEnter: 0x1C, ControlRight: 0x1D, NumpadDivide: 0x35, AltRight: 0x38,
  Home: 0x47, ArrowUp: 0x48, PageUp: 0x49,
  ArrowLeft: 0x4B, ArrowRight: 0x4D,
  End: 0x4F, ArrowDown: 0x50, PageDown: 0x51,
  Insert: 0x52, Delete: 0x53,
}

interface Props {
  vmId: string
}

export default function ConsoleCanvas({ vmId }: Props) {
  return <ConsoleSession key={vmId} vmId={vmId} />
}

function ConsoleSession({ vmId }: Props) {
  const canvasRef = useRef<HTMLCanvasElement>(null)
  const captureButton = useRef<HTMLButtonElement>(null)
  const barRef = useRef<HTMLDivElement>(null)
  const hint = useId()
  const keyboard = useRef<ReturnType<typeof guestKeyboard> | null>(null)
  const wsRef = useRef<WebSocket | null>(null)
  const [token] = useState(() => localStorage.getItem('vmm_token'))
  const [connection, setConnection] = useState<'connecting' | 'connected' | 'retrying' | 'expired' | 'changed'>('connecting')
  const connected = connection === 'connected'
  const [resolution, setResolution] = useState({ w: 0, h: 0 })
  const [captured, setCaptured] = useState(false)

  const release = useCallback(() => {
    keyboard.current?.release()
    keyboard.current = null
    setCaptured(false)
  }, [])

  function capture() {
    const socket = wsRef.current
    if (!socket || socket.readyState !== WebSocket.OPEN || keyboard.current) return
    canvasRef.current?.focus({ preventScroll: true })
    if (document.activeElement !== canvasRef.current) return
    keyboard.current = guestKeyboard(socket)
    setCaptured(true)
  }

  function returnToBar() {
    release()
    captureButton.current?.focus()
  }

  function onKey(e: React.KeyboardEvent<HTMLCanvasElement>) {
    if (!keyboard.current) return
    e.preventDefault()
    e.stopPropagation()
    if (e.type === 'keydown' && e.ctrlKey && e.altKey && e.code === 'KeyG') {
      returnToBar()
      return
    }
    const code = SCANCODE_MAP[e.code]
    if (code !== undefined) keyboard.current.key(e.code, code, e.type === 'keydown', e.repeat)
  }

  useLayoutEffect(() => {
    const canvas = canvasRef.current
    if (!vmId || !canvas) return
    if (!token) {
      setConnection('expired')
      return
    }
    let disposeSession: (() => void) | undefined

    // In dev mode Vite proxies /ws/* to the backend, so always use the current host
    const wsHost = window.location.host
    const proto = window.location.protocol === 'https:' ? 'wss' : 'ws'
    const url = `${proto}://${wsHost}/ws/console/${vmId}?token=${token}`

    let reconnectTimer: ReturnType<typeof setTimeout>
    const lifetime = new AbortController()

    // Both servers reject JWTs before the upgrade. A socket close alone has no HTTP status.
    async function retry() {
      if (lifetime.signal.aborted) return
      setConnection('retrying')
      if (localStorage.getItem('vmm_token') !== token) {
        setConnection('changed')
        return
      }
      const probe = new AbortController()
      const cancel = () => probe.abort()
      lifetime.signal.addEventListener('abort', cancel)
      const timeout = setTimeout(cancel, 5000)
      let unauthorized = false
      try {
        // Avoid the API interceptor's automatic redirect on 401.
        const response = await fetch('/api/auth/me', {
          headers: { Authorization: 'Bearer ' + token }, cache: 'no-store', redirect: 'error', signal: probe.signal,
        })
        unauthorized = response.status === 401
      } catch {
        // Offline or inconclusive. Keep the existing reconnect delay.
      } finally {
        clearTimeout(timeout)
        lifetime.signal.removeEventListener('abort', cancel)
      }
      if (lifetime.signal.aborted) return
      if (localStorage.getItem('vmm_token') !== token) setConnection('changed')
      else if (unauthorized) setConnection('expired')
      else reconnectTimer = setTimeout(connect, 2000)
    }

    const connect = () => {
      if (lifetime.signal.aborted) return
      if (localStorage.getItem('vmm_token') !== token) {
        setConnection('changed')
        return
      }
      const ws = new WebSocket(url)
      const frames = consoleFrames(canvas, setResolution)
      const detachPointer = consolePointer(canvas, ws)
      disposeSession = () => {
        detachPointer()
        frames.dispose()
      }
      ws.binaryType = 'arraybuffer'
      wsRef.current = ws

      ws.onopen = () => {
        setConnection('connected')
      }

      ws.onclose = () => {
        if (document.activeElement === canvas) barRef.current?.focus()
        release()
        disposeSession?.()
        disposeSession = undefined
        setResolution({ w: 0, h: 0 })
        wsRef.current = null
        void retry()
      }

      ws.onerror = () => {
        // Suppress error on intentional close (React StrictMode double-mount)
        if (!lifetime.signal.aborted) ws.close()
      }

      ws.onmessage = (ev) => {
        if (!(ev.data instanceof ArrayBuffer)) return
        const buf = new Uint8Array(ev.data)
        if (buf[0] === 0x03) return // keepalive

        if (buf[0] === 0x01 && buf.length > 5) {
          const w = buf[1] | (buf[2] << 8)
          const h = buf[3] | (buf[4] << 8)
          const jpegData = ev.data.slice(5)
          void frames.render(jpegData, w, h)
        }
      }
    }

    connect()
    window.addEventListener('blur', release)
    return () => {
      window.removeEventListener('blur', release)
      lifetime.abort()
      clearTimeout(reconnectTimer)
      disposeSession?.()
      keyboard.current?.release()
      keyboard.current = null
      if (wsRef.current) {
        wsRef.current.onclose = null
        wsRef.current.onopen = null
        wsRef.current.close()
        wsRef.current = null
      }
    }
  }, [vmId, token, release])

  const sendCtrlAltDel = useCallback(() => {
    if (wsRef.current?.readyState === WebSocket.OPEN) wsRef.current.send(JSON.stringify({ type: 'ctrl_alt_del' }))
  }, [])

  // Compute CSS to maintain aspect ratio and fill container
  const aspectStyle = resolution.w > 0 && resolution.h > 0
    ? { aspectRatio: `${resolution.w} / ${resolution.h}` }
    : { aspectRatio: '4 / 3' }

  return (
    <div className="relative min-w-0 w-full max-h-full bg-black rounded-lg overflow-auto">
      <div ref={barRef} tabIndex={-1} role="group" aria-label="Console keyboard" data-vm-id={vmId} className="sticky top-0 z-10 flex flex-wrap items-center gap-2 p-2 text-xs text-white bg-vmm-sidebar">
        <button ref={captureButton} type="button" disabled={!connected} aria-describedby={hint}
          className="rounded px-2 py-2 bg-vmm-accent focus-visible:outline-2 disabled:opacity-50"
          onMouseDown={e => e.preventDefault()}
          onClick={captured ? returnToBar : capture}>
          {captured ? 'Release keyboard' : 'Capture keyboard'}
        </button>
        <span id={hint} role="status" className="min-w-0 flex-1 basis-44 wrap-anywhere">
          {captured ? 'Keyboard captured. Tab goes to the guest.' : 'Capture or click the screen to send keys.'}
          {' '}<kbd>Ctrl+Alt+G</kbd> releases the keyboard.
        </span>
      </div>
      {/* Status overlay */}
      {!connected && (
        <div className="absolute inset-0 flex items-center justify-center z-10 bg-vmm-console-bg/90">
          {connection === 'expired' || connection === 'changed' ?
            <div className="p-3 text-center text-sm text-vmm-text wrap-anywhere">
              <p role="alert">{connection === 'expired' ? 'Your session is no longer valid.' : 'Your sign-in has changed.'} Console retries stopped.</p>
              <a className="inline-block p-2 text-vmm-accent underline" href="/login" onClick={() => {
                if (connection === 'expired' && localStorage.getItem('vmm_token') === token) localStorage.removeItem('vmm_token')
              }}>Sign in again</a>
            </div> :
            <p role="status" className="p-3 text-center text-sm text-vmm-text-muted">
              {connection === 'retrying' ? 'Console disconnected. Trying to reconnect…' : 'Connecting to console…'}
            </p>}
        </div>
      )}

      <div className="relative">
        {/* Canvas — scales to fill container width while maintaining aspect ratio */}
        <canvas
          ref={canvasRef}
          style={aspectStyle}
          aria-label="Guest console"
          aria-describedby={hint}
          aria-keyshortcuts="Control+Alt+G"
          className="w-full h-auto block cursor-none focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-vmm-accent"
          onKeyDown={onKey}
          onKeyUp={onKey}
          onMouseDown={capture}
          onContextMenu={(e) => e.preventDefault()}
          onBlur={release}
          tabIndex={-1}
        />

        {/* Bottom bar */}
        <div className="absolute bottom-0 left-0 right-0 flex items-center justify-between px-3 py-1.5 bg-black/70 text-[10px] text-vmm-text-muted">
          <div className="flex items-center gap-2">
            <span className={`w-1.5 h-1.5 rounded-full ${connected ? 'bg-vmm-success' : 'bg-vmm-danger'}`} />
            {connected ? `${resolution.w}x${resolution.h}` : 'Disconnected'}
          </div>
          <div className="flex items-center gap-2">
            <button disabled={!connected} onClick={sendCtrlAltDel}
              className="px-2 py-0.5 bg-vmm-surface/50 hover:bg-vmm-surface rounded text-[10px] text-vmm-text-muted hover:text-vmm-text cursor-pointer">
              Ctrl+Alt+Del
            </button>
          </div>
        </div>
      </div>
    </div>
  )
}
