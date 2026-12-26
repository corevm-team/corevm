export type AllocationIssue = 'exists' | 'registration' | 'unknown' | 'capacity'

export function allocationFailure(status: number | undefined, body: unknown): AllocationIssue {
  const reason = typeof body === 'string' ? body :
    body && typeof body === 'object' && 'error' in body && typeof body.error === 'string' ? body.error : ''
  if (status === 409) return reason.trim() === 'Disk already exists' ? 'exists' : 'registration'
  if (status === 400 && /not enough disk space|quota exceeded|volume size limit exceeded/i.test(reason)) return 'capacity'
  return 'unknown'
}

export function allocationConfirmed(data: unknown, id: string, diskPath: string, sizeGb: number) {
  return !!data && typeof data === 'object' && 'success' in data && data.success === true &&
    'path' in data && data.path === `/vmm/san/${id}/${diskPath}` &&
    'size_bytes' in data && data.size_bytes === sizeGb * 1024 ** 3
}

export const allocationMessages: Record<AllocationIssue, string> = {
  exists: 'Disk already exists. The existing disk was not overwritten. Choose another file name or browse the existing disks.',
  registration: 'CoreSAN registration changed or could not be confirmed. Close and reopen this dialog to check the cluster and volume.',
  capacity: 'CoreSAN capacity is insufficient. Check free space and the volume limit or reduce the disk size.',
  unknown: 'Disk creation unconfirmed. Check the disk path before trying again. No automatic retry.',
}
