export function consoleFrames(canvas: HTMLCanvasElement, resize: (size: { w: number, h: number }) => void) {
  const ctx = canvas.getContext('2d')
  let received = 0
  let drawn = 0
  let disposed = false
  const urls = new Set<string>()

  async function render(jpeg: ArrayBuffer, w: number, h: number) {
    if (!ctx || disposed || !w || !h) return
    const sequence = ++received
    const blob = new Blob([jpeg], { type: 'image/jpeg' })
    let bitmap: ImageBitmap | undefined
    let url: string | undefined
    try {
      let image: CanvasImageSource
      try {
        bitmap = await createImageBitmap(blob)
        image = bitmap
      } catch {
        if (disposed || sequence <= drawn) return
        const fallback = new Image()
        url = URL.createObjectURL(blob)
        urls.add(url)
        fallback.src = url
        await fallback.decode()
        image = fallback
      }
      // A newer pending decode must not starve a slow display.
      if (disposed || sequence <= drawn) return
      if (canvas.width !== w || canvas.height !== h || !drawn) {
        canvas.width = w
        canvas.height = h
        resize({ w, h })
      }
      ctx.drawImage(image, 0, 0)
      drawn = sequence
    } catch {
      // Ignore a malformed frame. The next JPEG is independent.
    } finally {
      bitmap?.close()
      if (url && urls.delete(url)) URL.revokeObjectURL(url)
    }
  }

  return {
    render,
    dispose() {
      disposed = true
      for (const url of urls) URL.revokeObjectURL(url)
      urls.clear()
      ctx?.clearRect(0, 0, canvas.width, canvas.height)
    },
  }
}
