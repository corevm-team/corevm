import { useEffect, useState } from 'react'
import { Outlet, useLocation, useNavigate } from 'react-router-dom'
import api from '../api/client'
import type { NetworkStats } from '../api/types'

export default function Networks() {
  const [stats, setStats] = useState<NetworkStats | null>(null)
  const location = useLocation()
  const navigate = useNavigate()

  useEffect(() => {
    const load = () =>
      api
        .get<NetworkStats>('/api/network/stats')
        .then(({ data }) => setStats(data))
        .catch(() => {})
    load()
    const interval = setInterval(load, 5000)
    return () => clearInterval(interval)
  }, [])

  // Redirect /networks to /networks/overview
  useEffect(() => {
    if (location.pathname === '/networks') navigate('/networks/overview', { replace: true })
  }, [location.pathname, navigate])

  return (
    <div className="space-y-6">
      {/* Content from sub-route */}
      <Outlet context={{ stats }} />
    </div>
  )
}
