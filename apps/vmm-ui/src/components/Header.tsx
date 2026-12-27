import useAccess from '../hooks/useAccess'
import { Link, useNavigate } from 'react-router-dom'
import { Boxes, MonitorPlay, Plus, Bell, LogOut, Menu } from 'lucide-react'
import Button from './Button'
import { useAuthStore } from '../stores/authStore'
import { useUiStore } from '../stores/uiStore'
import { useClusterStore } from '../stores/clusterStore'

export default function Header({ onMenuToggle, opener }: { onMenuToggle: () => void; opener?: React.Ref<HTMLButtonElement> }) {
  const { operator } = useAccess()
  const navigate = useNavigate()
  const { user, logout } = useAuthStore()
  const { brandName, brandSubtitle } = useUiStore()
  const { backendMode, clusterName } = useClusterStore()
  const cluster = backendMode === 'cluster'

  return (
    <header className="@container min-h-16 shrink-0 bg-vmm-surface border-b border-vmm-border flex items-center px-2 sm:px-5 gap-1 sm:gap-4">
      <button ref={opener} aria-haspopup="dialog" aria-label="Open navigation" onClick={onMenuToggle} className="lg:hidden p-2"><Menu size={20} /></button>
      <Link to="/" aria-label={brandName + ' overview'} className="flex items-center gap-2 min-w-0" title={brandSubtitle}>
        <Boxes className="text-vmm-accent shrink-0" size={25} />
        <span className="hidden @min-[22rem]:inline text-lg font-semibold tracking-tight truncate">{brandName}</span>
      </Link>
      <span className="hidden md:block text-sm border-l border-vmm-border-light pl-4 text-vmm-text-dim truncate">
        {cluster ? clusterName || 'Cluster' : 'Standalone'}
      </span>
      <div className="ml-auto flex items-center gap-1 sm:gap-3 shrink-0">
        <Button variant="ghost" size="sm" aria-label="Terminal" title="Terminal" icon={<MonitorPlay size={16} />} onClick={() => navigate('/terminal')}>
          <span className="hidden sm:inline">Terminal</span>
        </Button>
        {operator && <Button aria-label="Create VM" title="Create VM" className="rounded-full min-h-9" size="sm" icon={<Plus size={15} />} onClick={() => navigate('/vms/create')}><span className="hidden @min-[17rem]:inline">Create VM</span></Button>}
        {cluster && <Link title="Notifications" to="/operations/notifications" className="hidden sm:flex p-2"><Bell size={16} /></Link>}
        <span className="hidden sm:block truncate max-w-32 text-sm border-l pl-4 border-vmm-border-light">{user?.username}</span>
        <button onClick={logout} title="Sign out" className="p-2 cursor-pointer text-vmm-text-muted hover:text-vmm-text"><LogOut size={16} /></button>
      </div>
    </header>
  )
}
