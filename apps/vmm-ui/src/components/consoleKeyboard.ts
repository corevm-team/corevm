export function guestKeyboard(socket: WebSocket) {
  const down = new Map<string, number>()

  function send(code: number, pressed: boolean) {
    if (socket.readyState === socket.OPEN) socket.send(JSON.stringify({ type: 'key', code, pressed }))
  }

  return {
    key(key: string, code: number, pressed: boolean, repeat: boolean) {
      // Ignore releases and repeats inherited from the toolbar or an earlier capture.
      if ((!pressed || repeat) && !down.has(key)) return
      if (pressed) down.set(key, code)
      else down.delete(key)
      send(code, pressed)
    },
    release() {
      for (const code of [...down.values()].reverse()) send(code, false)
      down.clear()
    },
  }
}
