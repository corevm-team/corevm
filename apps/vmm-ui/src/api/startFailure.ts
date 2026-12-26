import { writerWarning } from './writerEvidence'
import axios from 'axios'

export class UnconfirmedStart extends Error {}

export function startFailure(error: unknown) {
  const message = axios.isAxiosError(error) ? error.response?.data?.error
    : error instanceof UnconfirmedStart ? error.message : ''
  let reason = typeof message === 'string' ? message.trim() : ''
  // The controller can pass through the agent's serialized error body.
  if (reason.startsWith('{')) {
    try {
      const details = JSON.parse(reason)
      if (typeof details?.error === 'string') reason = details.error
    } catch { /* use the original controller message */ }
  }
  if (/^(VM start rejected|VM failed to start|Failed to spawn VM thread):/i.test(reason)) {
    return 'Native start failed. This request did not start the VM. ' + reason
  }
  if (!reason || /^(Connection failed|Invalid response|Cannot reach host|VM thread exited before confirming startup)/i.test(reason)) {
    return 'Start unconfirmed. No reliable response was received. Check the VM state and host logs before another request.'
  }
  if (/writer[ _-]handoff|missing CoreSAN handoff grant/i.test(reason)) return writerWarning
  const slot = reason.match(/Disk\((\d+)\)/i)?.[1]
  const location = slot ? 'Disk slot ' + slot : /\biso\b/i.test(reason) ? 'ISO' : 'Storage'
  if (/coresan|\buds\b/i.test(reason)) {
    if (/failed to open|uds[- ]?open|native disk service|open failed/i.test(reason)) {
      return location + ' · CoreSAN OPEN failed. Check the native disk service, Unix socket and image access on the assigned host. An online volume alone does not confirm disk access. Verify VM state and exclusive write access before retrying.'
    }
    if (/offline|online|ambiguous|unavailable/i.test(reason)) {
      return location + ' · No unique online CoreSAN volume confirmed. Check the volume name and UUID in Datastores and restore connectivity on the assigned host. Verify VM state before retrying.'
    }
    return location + ' · Check all CoreSAN disk and ISO attachments. ' + reason
  }
  if (/provision|placement|assign|selected host|enough resources/i.test(reason)) {
    return 'Host assignment unconfirmed. Check VM inventory, host capacity and connectivity before retrying. ' + reason
  }
  return (reason ? reason + ' ' : '') + 'Start unconfirmed. Check VM state and host assignment before retrying.'
}
