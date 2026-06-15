/** User Management — create, edit, delete users. */
import { useEffect, useState } from 'react'
import { Plus, Trash2, Shield, User as UserIcon, Edit } from 'lucide-react'
import api from '../api/client'
import type { User } from '../api/types'
import Card from '../components/Card'
import SectionLabel from '../components/SectionLabel'
import Button from '../components/Button'
import TextInput from '../components/TextInput'
import Select from '../components/Select'
import FormField from '../components/FormField'
import Dialog from '../components/Dialog'
import ContextMenu from '../components/ContextMenu'
import ConfirmDialog from '../components/ConfirmDialog'
import { toast } from '../stores/toastStore'
import { errorMessage } from '../utils/errors'

const roleColors: Record<string, string> = {
  admin: 'bg-vmm-danger/20 text-vmm-danger border-vmm-danger/30',
  operator: 'bg-vmm-accent/20 text-vmm-accent border-vmm-accent/30',
  viewer: 'bg-vmm-text-muted/20 text-vmm-text-muted border-vmm-text-muted/30',
}

const roleOptions = [
  { value: 'viewer', label: 'Viewer' },
  { value: 'operator', label: 'Operator' },
  { value: 'admin', label: 'Admin' },
]

export default function SettingsUsers() {
  const [users, setUsers] = useState<User[]>([])
  const [showCreate, setShowCreate] = useState(false)
  const [deleteUser, setDeleteUser] = useState<User | null>(null)
  const [form, setForm] = useState({ username: '', password: '', role: 'viewer' })
  const [pwUser, setPwUser] = useState<User | null>(null)
  const [newPw, setNewPw] = useState('')

  const refresh = () => api.get<User[]>('/api/users').then(({ data }) => setUsers(data))
  useEffect(() => { refresh() }, [])

  const handleCreate = async () => {
    if (!form.username || !form.password) return
    try {
      await api.post('/api/users', form)
      setShowCreate(false)
      setForm({ username: '', password: '', role: 'viewer' })
      refresh()
    } catch (err) {
      toast.error(errorMessage(err))
    }
  }

  const handleDelete = async () => {
    if (!deleteUser) return
    try {
      await api.delete(`/api/users/${deleteUser.id}`)
      setDeleteUser(null)
      refresh()
    } catch (err) {
      toast.error(errorMessage(err))
    }
  }

  const handleChangePassword = async () => {
    if (!pwUser || !newPw) return
    try {
      await api.put(`/api/users/${pwUser.id}/password`, { new_password: newPw })
      setPwUser(null)
      setNewPw('')
      toast.success('Password changed.')
    } catch (err) {
      toast.error(errorMessage(err))
    }
  }

  const handleChangeRole = async (user: User, newRole: string) => {
    try {
      await api.put(`/api/users/${user.id}`, { role: newRole })
      refresh()
    } catch (err) {
      toast.error(errorMessage(err))
    }
  }

  return (
    <div className="space-y-6">
      <div className="flex items-start justify-between">
        <div>
          <h1 className="text-2xl font-bold text-vmm-text">User Management</h1>
          <p className="text-sm text-vmm-text-muted mt-1">Manage user accounts and access levels</p>
        </div>
        <Button variant="primary" icon={<Plus size={14} />} onClick={() => setShowCreate(true)}>Add User</Button>
      </div>

      {/* Create form */}
      {showCreate && (
        <Card>
          <SectionLabel className="mb-4">New User</SectionLabel>
          <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-3 gap-4">
            <FormField label="Username">
              <TextInput value={form.username} onChange={(e) => setForm({ ...form, username: e.target.value })}
                placeholder="johndoe" />
            </FormField>
            <FormField label="Password">
              <TextInput type="password" value={form.password} onChange={(e) => setForm({ ...form, password: e.target.value })} />
            </FormField>
            <FormField label="Role">
              <Select options={roleOptions} value={form.role} onChange={(e) => setForm({ ...form, role: e.target.value })} />
            </FormField>
          </div>
          <div className="flex justify-end gap-3 mt-4">
            <Button variant="ghost" onClick={() => setShowCreate(false)}>Cancel</Button>
            <Button variant="primary" onClick={handleCreate}>Create User</Button>
          </div>
        </Card>
      )}

      {/* Users table */}
      <Card padding={false}>
        <table className="w-full text-sm">
          <thead>
            <tr className="border-b border-vmm-border text-[10px] text-vmm-text-muted uppercase tracking-wider">
              <th className="text-left px-5 py-3">User</th>
              <th className="text-left px-5 py-3">Role</th>
              <th className="text-left px-5 py-3">Created</th>
              <th className="text-right px-5 py-3 w-12"></th>
            </tr>
          </thead>
          <tbody>
            {users.map((u) => (
              <tr key={u.id} className="border-b border-vmm-border last:border-b-0 hover:bg-vmm-surface-hover/50">
                <td className="px-5 py-3">
                  <div className="flex items-center gap-3">
                    <div className="w-8 h-8 rounded-lg bg-vmm-bg-alt flex items-center justify-center">
                      <UserIcon size={14} className="text-vmm-text-muted" />
                    </div>
                    <span className="text-vmm-text font-medium">{u.username}</span>
                  </div>
                </td>
                <td className="px-5 py-3">
                  <span className={`px-2 py-0.5 text-[10px] font-bold tracking-wider rounded border ${roleColors[u.role] || roleColors.viewer}`}>
                    {(u.role ?? 'viewer').toUpperCase()}
                  </span>
                </td>
                <td className="px-5 py-3 text-vmm-text-muted text-xs">{u.created_at}</td>
                <td className="px-5 py-3 text-right">
                  <ContextMenu items={[
                    { label: 'Change Password', icon: <Shield size={14} />, onClick: () => { setPwUser(u); setNewPw('') } },
                    ...(u.role !== 'admin' ? [{ label: 'Promote to Admin', icon: <Shield size={14} />, onClick: () => handleChangeRole(u, 'admin') }] : []),
                    ...(u.role !== 'operator' ? [{ label: 'Set Operator', icon: <Edit size={14} />, onClick: () => handleChangeRole(u, 'operator') }] : []),
                    ...(u.role !== 'viewer' ? [{ label: 'Set Viewer', icon: <Edit size={14} />, onClick: () => handleChangeRole(u, 'viewer') }] : []),
                    { label: 'Delete User', icon: <Trash2 size={14} />, danger: true, onClick: () => setDeleteUser(u) },
                  ]} />
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </Card>

      {/* Change password dialog */}
      <Dialog open={!!pwUser} onClose={() => { setPwUser(null); setNewPw('') }} title={`Change Password — ${pwUser?.username ?? ''}`}>
        <div className="space-y-4">
          <FormField label="New Password">
            <TextInput type="password" value={newPw} onChange={(e) => setNewPw(e.target.value)}
              placeholder="New password" autoFocus />
          </FormField>
          <div className="flex justify-end gap-3">
            <Button variant="ghost" onClick={() => { setPwUser(null); setNewPw('') }}>Cancel</Button>
            <Button variant="primary" onClick={handleChangePassword} disabled={!newPw}>Change Password</Button>
          </div>
        </div>
      </Dialog>

      <ConfirmDialog open={!!deleteUser} title="Delete User" danger
        message={`Permanently delete user "${deleteUser?.username}"?`}
        confirmLabel="Delete" onConfirm={handleDelete} onCancel={() => setDeleteUser(null)} />
    </div>
  )
}
