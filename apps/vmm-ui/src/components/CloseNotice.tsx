import { Link } from 'react-router-dom'

// The hold is VM-wide. The unresolved CLOSE may belong to a different task.
export default function CloseNotice({ vm, task = false }: { vm: string, task?: boolean }) {
  return <div className="text-sm text-vmm-warning wrap-anywhere">
    <p>{task ? 'Migration task completed.' : 'A completed task does not clear a VM hold.'}
      {' '}VM start blocked · CoreSAN CLOSE remains unverified for {vm}. Do not repeat the migration.</p>
    <Link className="underline text-vmm-accent" to={'/vms/' + encodeURIComponent(vm) + '?tab=migration'}>
      Review migration diagnosis for {vm}
    </Link>
  </div>
}
