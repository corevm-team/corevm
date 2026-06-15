/**
 * Shared CoreSAN (vmm-san) API helpers.
 *
 * vmm-san's management API (port 7443) now ENFORCES authentication. Every call —
 * standalone (direct :7443) AND cluster (proxied via /api/san) — must carry the
 * user's JWT as `Authorization: Bearer <vmm_token>`. vmm-san validates it against
 * its `[auth].jwt_secret`. In cluster mode the proxied call also accepts the header.
 *
 * Drop-in replacement for the previously-inlined sanApi/sanFetch copies in
 * CoreSanFilePicker, StorageCoresan, PoolBrowser and VolumeChunkMap.
 */

/** Base URL for direct (standalone) calls to the local vmm-san daemon. */
export function sanBase(): string {
  return `${window.location.protocol}//${window.location.hostname}:7443`
}

/**
 * Build a CoreSAN API URL.
 * - cluster: proxied through `/api/san` (the leading `/api` of `path` is stripped).
 * - standalone: direct to the local daemon on :7443.
 */
export function sanApi(path: string, isCluster: boolean): string {
  return isCluster ? `/api/san${path.replace(/^\/api/, '')}` : `${sanBase()}${path}`
}

/**
 * Fetch a CoreSAN URL with the user's JWT attached as a Bearer token.
 * The token is always attached (both cluster and standalone modes). Any headers
 * supplied via `init` are preserved/merged.
 */
export function sanFetch(url: string, init?: RequestInit, _isCluster?: boolean): Promise<Response> {
  const token = localStorage.getItem('vmm_token')
  const headers = new Headers(init?.headers)
  if (token) headers.set('Authorization', `Bearer ${token}`)
  return fetch(url, { ...init, headers })
}
