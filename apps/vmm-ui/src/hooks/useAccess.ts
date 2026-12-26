import { useAuthStore } from '../stores/authStore'

/** UI affordances only. The API remains authoritative for each operation. */
export default function useAccess() {
  const role = useAuthStore(state => state.user?.role)
  return { admin: role === 'admin', operator: role === 'admin' || role === 'operator' }
}
