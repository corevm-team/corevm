import { Suspense, useEffect, useRef, useState } from 'react'
import { Outlet, useLocation } from 'react-router-dom'
import { X } from 'lucide-react'
import Sidebar from './Sidebar'
import Header from './Header'
import StatusBar from './StatusBar'

export default function Layout() {
  const [mobileMenuOpen, setMobileMenuOpen] = useState(false)
  const { pathname } = useLocation()
  const drawer = useRef<HTMLDivElement>(null)
  const opener = useRef<HTMLButtonElement>(null)
  const closeMenu = () => setMobileMenuOpen(false)

  useEffect(() => {
    if (!mobileMenuOpen) return
    const media = window.matchMedia('(min-width: 1024px)')
    const previous = opener.current
    media.addEventListener('change', closeMenu)
    drawer.current?.querySelector('button')?.focus()
    return () => {
      media.removeEventListener('change', closeMenu)
      previous?.focus()
    }
  }, [mobileMenuOpen])

  return (
    <div className="h-dvh flex flex-col bg-vmm-bg" onKeyDown={e => { if (e.key === 'Escape') closeMenu() }}>
      <div inert={mobileMenuOpen}><Header opener={opener} onMenuToggle={() => setMobileMenuOpen(true)} /></div>
      <div className="flex flex-1 overflow-hidden relative">
        {mobileMenuOpen && <div className="fixed inset-0 z-40 bg-black/60 lg:hidden" onClick={closeMenu} />}
        <div ref={drawer} role={mobileMenuOpen ? 'dialog' : undefined} aria-modal={mobileMenuOpen || undefined}
          aria-label="Navigation" className={`shrink-0 lg:block lg:static ${mobileMenuOpen ? 'fixed inset-y-0 left-0 z-50 flex flex-col bg-vmm-sidebar' : 'hidden'}`}>
          {mobileMenuOpen && <button aria-label="Close navigation" className="self-end p-3" onClick={closeMenu}><X size={18} /></button>}
          <Sidebar onNavigate={closeMenu} />
        </div>
        <main inert={mobileMenuOpen} key={pathname} className="min-w-0 flex-1 overflow-y-auto p-3 sm:p-4 lg:p-6">
          <Suspense fallback={<p role="status" className="text-vmm-text-dim">Loading page…</p>}>
            <Outlet />
          </Suspense>
        </main>
      </div>
      <StatusBar />
    </div>
  )
}
