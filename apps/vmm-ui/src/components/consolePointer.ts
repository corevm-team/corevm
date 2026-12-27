// Only a press observed on this canvas and socket can set a guest button.
export function consolePointer(canvas: HTMLCanvasElement, socket: WebSocket) {
  let last: { x: number, y: number } | undefined
  let held = 0

  function send(x: number, y: number, buttons: number) {
    if (socket.readyState !== socket.OPEN) return
    x = Math.max(0, Math.min(canvas.width, x))
    y = Math.max(0, Math.min(canvas.height, y))
    const dx = last ? x - last.x : 0
    const dy = last ? last.y - y : 0
    socket.send(JSON.stringify({ type: 'mouse_move', x, y, buttons }))
    if (dx || dy || buttons !== held) {
      socket.send(JSON.stringify({ type: 'mouse_rel', dx, dy, buttons }))
    }
    held = buttons
    last = { x, y }
  }

  function mouse(e: MouseEvent) {
    if (socket.readyState !== socket.OPEN) return
    const pressed = e.type === 'mousedown' ? [1, 4, 2][e.button] ?? 0 : 0
    if (e.type === 'mouseup' && !held) return
    const rect = canvas.getBoundingClientRect()
    if (!rect.width || !rect.height) return
    const x = Math.round(((e.clientX - rect.left) / rect.width) * canvas.width)
    const y = Math.round(((e.clientY - rect.top) / rect.height) * canvas.height)
    send(x, y, (held | pressed) & e.buttons)
  }

  function outside(e: MouseEvent) {
    if (e.target !== canvas && last && (held & e.buttons) !== held) {
      send(last.x, last.y, held & e.buttons)
    }
  }

  function release() {
    if (held && last) send(last.x, last.y, 0)
    held = 0
    last = undefined
  }

  function wheel(e: WheelEvent) {
    if (!e.deltaY || socket.readyState !== socket.OPEN) return
    e.preventDefault()
    socket.send(JSON.stringify({ type: 'mouse_wheel', delta: Math.sign(e.deltaY) }))
  }

  canvas.addEventListener('mousemove', mouse)
  canvas.addEventListener('mousedown', mouse)
  canvas.addEventListener('mouseup', mouse)
  canvas.addEventListener('wheel', wheel, { passive: false })
  window.addEventListener('mouseup', outside, true)
  window.addEventListener('blur', release)
  canvas.addEventListener('blur', release)
  return () => {
    release()
    canvas.removeEventListener('mousemove', mouse)
    canvas.removeEventListener('mousedown', mouse)
    canvas.removeEventListener('mouseup', mouse)
    canvas.removeEventListener('wheel', wheel)
    window.removeEventListener('mouseup', outside, true)
    window.removeEventListener('blur', release)
    canvas.removeEventListener('blur', release)
  }
}
