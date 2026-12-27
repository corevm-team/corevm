import { BrowserRouter, Routes, Route, Navigate, Link } from 'react-router-dom'
import { lazy, useEffect, useRef, useState, type ComponentType } from 'react'
import { useAuthStore } from './stores/authStore'
import { useUiStore } from './stores/uiStore'
import { useClusterStore } from './stores/clusterStore'
import Layout from './components/Layout'
import Login from './pages/Login'
import Dashboard from './pages/Dashboard'
import Machines from './pages/Machines'
import MachinesList from './pages/MachinesList'
import Storage from './pages/Storage'
import Networks from './pages/Networks'
import Settings from './pages/Settings'
import ManagedModePage from './pages/ManagedModePage'
// Cluster-mode pages
import ClusterDashboard from './pages/ClusterDashboard'

function PageUnavailable() {
  const reload = useRef<HTMLButtonElement>(null)
  useEffect(() => {
    if (document.activeElement === document.body) reload.current?.focus()
  }, [])
  return <section className="space-y-3 wrap-anywhere">
    <h1 className="text-xl font-semibold">Page unavailable</h1>
    <p role="alert" id="page-load-error">The portal may have been updated or the connection interrupted.
      Check your connection and reload this page to get the current version.</p>
    <button ref={reload} aria-describedby="page-load-error" className="text-vmm-accent underline"
      onClick={() => window.location.reload()}>Reload this page</button>
  </section>
}

// Only handle a failed module import here. Page rendering and API errors have separate handling.
function page(load: () => Promise<{ default: ComponentType }>) {
  return lazy(() => load().catch(() => ({ default: PageUnavailable })))
}

const ResourceGroups = page(() => import('./pages/ResourceGroups'))
const VmDetail = page(() => import('./pages/VmDetail'))
const VmCreate = page(() => import('./pages/VmCreate'))
const VmConsole = page(() => import('./pages/VmConsole'))
const StorageOverview = page(() => import('./pages/StorageOverview'))
const StorageLocal = page(() => import('./pages/StorageLocal'))
const StorageShared = page(() => import('./pages/StorageShared'))
const StorageDisks = page(() => import('./pages/StorageDisks'))
const StorageQos = page(() => import('./pages/StorageQos'))
const StorageCoresan = page(() => import('./pages/StorageCoresan'))
const StorageObjectStorage = page(() => import('./pages/StorageObjectStorage'))
const StorageBlockStorage = page(() => import('./pages/StorageBlockStorage'))
const VolumeChunkMap = page(() => import('./components/coresan/VolumeChunkMap'))
const NetworkOverview = page(() => import('./pages/NetworkOverview'))
const NetworkNat = page(() => import('./pages/NetworkNat'))
const NetworkHostOnly = page(() => import('./pages/NetworkHostOnly'))
const NetworkAdapters = page(() => import('./pages/NetworkAdapters'))
const NetworkVlans = page(() => import('./pages/NetworkVlans'))
const SettingsUi = page(() => import('./pages/SettingsUi'))
const SettingsUsers = page(() => import('./pages/SettingsUsers'))
const SettingsGroups = page(() => import('./pages/SettingsGroups'))
const SettingsTime = page(() => import('./pages/SettingsTime'))
const SettingsServer = page(() => import('./pages/SettingsServer'))
const TerminalPage = page(() => import('./pages/TerminalPage'))
const ClusterSetup = page(() => import('./pages/ClusterSetup'))
const ClusterDetail = page(() => import('./pages/ClusterDetail'))
const HostsList = page(() => import('./pages/HostsList'))
const HostDetail = page(() => import('./pages/HostDetail'))
const AddHost = page(() => import('./pages/AddHost'))
const ClusterSettings = page(() => import('./pages/ClusterSettings'))
const DatastoresList = page(() => import('./pages/DatastoresList'))
const TasksList = page(() => import('./pages/TasksList'))
const OperationsOverview = page(() => import('./pages/OperationsOverview'))
const EventsList = page(() => import('./pages/EventsList'))
const DrsPage = page(() => import('./pages/DrsPage'))
const AlarmsList = page(() => import('./pages/AlarmsList'))
const NotificationsPage = page(() => import('./pages/NotificationsPage'))
const SdnNetworks = page(() => import('./pages/SdnNetworks'))
const ViSwitches = page(() => import('./pages/ViSwitches'))
const ViSwitchDetail = page(() => import('./pages/ViSwitchDetail'))
const NetworkTopology = page(() => import('./pages/NetworkTopology'))
const StorageWizard = page(() => import('./pages/StorageWizard'))
const SdnNetworkDetail = page(() => import('./pages/SdnNetworkDetail'))
const LogsPage = page(() => import('./pages/LogsPage'))

function ProtectedRoute({ children }: { children: React.ReactNode }) {
  const { isAuthenticated, user } = useAuthStore()
  if (!isAuthenticated) return <Navigate to="/login" replace />
  if (!user) return <p role="status">Loading account…</p>
  return <>{children}</>
}

function ClusterLinkUnavailable() {
  return <div className="space-y-3">
    <h1 className="text-2xl">Cluster link</h1>
    <p role="status">Open this link on the cluster controller. Standalone servers do not provide cluster host or task records.</p>
    <Link to="/" className="text-vmm-accent">Return to local overview</Link>
  </div>
}

export default function App() {
  const [detected, setDetected] = useState(false)
  const { loadFromStorage } = useAuthStore()
  const { loadFromStorage: loadUi } = useUiStore()
  const { backendMode, detectBackend } = useClusterStore()

  useEffect(() => {
    loadFromStorage()
    loadUi()
    detectBackend().then(() => setDetected(true))
  }, [loadFromStorage, loadUi, detectBackend])

  if (!detected) return <p role="status">Connecting to CoreVM…</p>

  // If this node is managed by a cluster, show full-screen notice
  if (backendMode === 'managed') {
    return (
      <BrowserRouter>
        <Routes>
          <Route path="/login" element={<Login />} />
          <Route path="*" element={<ManagedModePage />} />
        </Routes>
      </BrowserRouter>
    )
  }

  return (
    <BrowserRouter>
      <Routes>
        <Route path="/login" element={<Login />} />
        <Route path="/" element={<ProtectedRoute><Layout /></ProtectedRoute>}>
          <Route index element={backendMode === 'cluster' ? <ClusterDashboard /> : <Dashboard />} />
          <Route path="machines" element={<Machines />}>
            <Route path="overview" element={<Dashboard />} />
            <Route path="list" element={<MachinesList />} />
            <Route path="resource-groups" element={<ResourceGroups />} />
          </Route>
          <Route path="vms/create" element={<VmCreate />} />
          <Route path="vms/:id" element={<VmDetail />} />
          <Route path="vms/:id/console" element={<VmConsole />} />
          <Route path="vms/:id/settings" element={<VmCreate />} />
          <Route path="storage" element={<Storage />}>
            <Route path="overview" element={<StorageOverview />} />
            <Route path="local" element={backendMode === 'cluster' ? <Navigate replace to="/cluster/datastores" /> : <StorageLocal />} />
            <Route path="shared" element={backendMode === 'cluster' ? <Navigate replace to="/cluster/datastores" /> : <StorageShared />} />
            <Route path="disks" element={<StorageDisks />} />
            <Route path="qos" element={<StorageQos />} />
            <Route path="coresan" element={<StorageCoresan />} />
            <Route path="coresan/volume/:volumeId/chunks" element={<VolumeChunkMap />} />
            <Route path="object-storage" element={<StorageObjectStorage />} />
            <Route path="block-storage" element={<StorageBlockStorage />} />
          </Route>
          <Route path="storage/wizard" element={backendMode === 'cluster' ? <StorageWizard /> : <ClusterLinkUnavailable />} />
          {/* Standalone mode: traditional network pages */}
          {backendMode !== 'cluster' && (
            <Route path="networks" element={<Networks />}>
              <Route path="overview" element={<NetworkOverview />} />
              <Route path="nat" element={<NetworkNat />} />
              <Route path="host-only" element={<NetworkHostOnly />} />
              <Route path="adapters" element={<NetworkAdapters />} />
              <Route path="vlans" element={<NetworkVlans />} />
            </Route>
          )}
          {/* Cluster mode: SDN network management */}
          {backendMode === 'cluster' && (
            <Route path="networks/overview" element={<SdnNetworks />} />
          )}
          <Route path="terminal" element={<TerminalPage />} />
          <Route path="settings" element={<Settings />}>
            <Route path="ui" element={<SettingsUi />} />
            <Route path="users" element={<SettingsUsers />} />
            <Route path="groups" element={<SettingsGroups />} />
            <Route path="time" element={<SettingsTime />} />
            <Route path="server" element={<SettingsServer />} />
          </Route>
          {/* ── Cluster-mode routes (only functional when mode === 'cluster') ── */}
          <Route path="cluster/setup" element={<ClusterSetup />} />
          <Route path="cluster/hosts" element={backendMode === 'cluster' ? <HostsList /> : <ClusterLinkUnavailable />} />
          <Route path="cluster/hosts/add" element={<AddHost />} />
          <Route path="cluster/hosts/:id" element={backendMode === 'cluster' ? <HostDetail /> : <ClusterLinkUnavailable />} />
          <Route path="cluster/settings" element={<ClusterSettings />} />
          <Route path="cluster/detail/:id" element={<ClusterDetail />} />
          <Route path="cluster/datastores" element={backendMode === 'cluster' ? <DatastoresList /> : <ClusterLinkUnavailable />} />
          <Route path="cluster/drs" element={<DrsPage />} />
          <Route path="operations/overview" element={backendMode === 'cluster' ? <OperationsOverview /> : <ClusterLinkUnavailable />} />
          <Route path="operations/logs" element={<LogsPage />} />
          <Route path="operations/tasks" element={backendMode === 'cluster' ? <TasksList /> : <ClusterLinkUnavailable />} />
          <Route path="operations/events" element={<EventsList />} />
          <Route path="operations/alarms" element={<AlarmsList />} />
          <Route path="operations/notifications" element={<NotificationsPage />} />
          <Route path="cluster/networks" element={<SdnNetworks />} />
          <Route path="cluster/networks/:id" element={<SdnNetworkDetail />} />
          <Route path="networks/topology" element={<NetworkTopology />} />
          <Route path="networks/viswitches" element={<ViSwitches />} />
          <Route path="networks/viswitches/:id" element={<ViSwitchDetail />} />
        </Route>
      </Routes>
    </BrowserRouter>
  )
}
