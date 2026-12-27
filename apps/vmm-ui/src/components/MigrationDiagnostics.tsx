import { stopRequirement } from '../api/coldSource'
import { emptyMigrationHistory } from '../api/migrationReceipt'
import { canonicalUuid, pathPart } from '../api/coreSan'
import { changedSource, missingSource, invalidSource, changedGeneration, missingGeneration, missingWriter, pendingWriter, targetStartStatus, writerScope, writerState } from '../api/writerEvidence'
import { useVmStore } from '../stores/vmStore'
import { cvgCode, cvgHelp } from '../api/haPlacement'
import { firmwareCode } from '../api/firmwareEvidence'
import { closeHistory, historyCode, readCheckpoint } from '../api/stopEvidence'
import axios from 'axios'
import { useEffect, useState } from 'react'
import { Link, useLocation, useNavigationType } from 'react-router-dom'
import api from '../api/client'
import type { Task } from '../api/types'
import { useClusterStore, type MigrationHold } from '../stores/clusterStore'
import Button from './Button'
import Card from './Card'

interface Side {
  host_id: string
  error: string | null
  fence_matches_task: boolean | null
  local_start?: string
  receipt_matches_task?: boolean | null
  observation: {
    node: string
    vm: string
    defined: boolean
    writer_handoff_pending?: boolean
    runtime: string
    fence: { state: string, task?: string }
    receipt?: { cold_v1: string, node: string, vm: string, task: string }
  } | null
}

interface Snapshot {
  migration_id: number
  migration_type: string
  vm_id: string
  status: string
  owner_host_id: string | null
  migration_blocked: boolean
  vm_operation_active: boolean
  task: { task_id: string, task_status: string, progress_pct: number, target_vm_start_id?: unknown } | null
  stop_checkpoint?: unknown
  last_confirmed_step: string | null
  pending_step: string | null
  ack_journal: { format: string, entries?: { seq: number, step: string, recorded_at: string }[] }
  recovery?: {
    target_start?: unknown
    cluster_start_blocked: boolean
    ha_blocked: boolean
    close_blocker?: string | null
    firmware_blocker?: string | null
    storage_blocker?: string | null
    storage_blocker_code?: string | null
    next_checks: { code: string, role?: string, host_id: string | null, slot?: 'iso' | { disk: number } }[]
  }
  source: Side
  target: Side
}

const confirmed: Record<string, string> = {
  reserved: 'Migration reserved',
  target_absent: 'No VM found on destination during preflight',
  target_checked: 'Destination checks passed',
  source_checked: 'Source checks passed',
  preflight_running: 'Source running at preflight',
  preflight_stopped: 'Source stopped at preflight',
  preflight_complete: 'Preflight complete',
  stop_accepted: 'Stop request accepted. Stop not confirmed.',
  source_stopped: 'Source confirmed stopped',
  source_fenced: 'Source start lock acknowledged',
  target_installed: 'Destination definition installed',
  target_assigned: 'Cluster registration moved to destination',
  start_accepted: 'Start request accepted. Running state not confirmed.',
  target_running: 'Destination confirmed running',
  target_stopped: 'Destination confirmed stopped',
  source_retired: 'Source definition retired',
}

const pending: Record<string, string> = {
  check_target: 'Check destination',
  check_source: 'Check source',
  stop: 'Stop source VM',
  fence: 'Lock source against starts',
  install: 'Install destination definition',
  start: 'Start destination VM',
  retire: 'Retire source definition',
}

// Valid journal prefixes for guests initially running or stopped (cold_v1).
const preflight = ['reserved', 'target_absent', 'check_target_intent', 'target_checked', 'check_source_intent', 'source_checked']
const transfer = ['source_stopped', 'fence_intent', 'source_fenced', 'install_intent', 'target_installed', 'target_assigned']
const retire = ['retire_intent', 'source_retired']
const paths = [
  [...preflight, 'preflight_running', 'stop_intent', 'stop_accepted', ...transfer, 'start_intent', 'start_accepted', 'target_running', ...retire],
  [...preflight, 'preflight_stopped', ...transfer, 'target_stopped', ...retire],
]

function readSteps(s: Snapshot) {
  const { task, ack_journal: journal, last_confirmed_step: last, pending_step: open } = s
  if (!task || !validId(task.task_id) || !last || !Object.hasOwn(confirmed, last)) return null
  if (journal?.format === 'legacy') {
    // Only display explicit server checkpoints, never interpolate from progress.
    const marks: Record<string, number> = { reserved: 0, preflight_complete: 20, source_stopped: 45, target_assigned: 75, source_retired: 100 }
    const expectedStatus = s.status === 'completed' ? 'completed' : s.status === 'in_progress' ? 'running' : 'failed'
    if (task.task_status !== expectedStatus || open !== null || !Object.hasOwn(marks, last) || marks[last] !== task.progress_pct ||
      (s.status === 'completed') !== (last === 'source_retired')) return null
    return { last: confirmed[last], legacy: true, startAccepted: false }
  }
  const entries = journal?.entries
  if (journal?.format !== 'v1' || !Array.isArray(entries) || !entries.length ||
    !paths.some(path => entries.length <= path.length && entries.every((entry, index) =>
      entry?.seq === index + 1 && entry.step === path[index] && typeof entry.recorded_at === 'string' &&
      Number.isFinite(Date.parse(entry.recorded_at))))) return null
  const tail = entries.at(-1)!
  const intent = tail.step.endsWith('_intent')
  const receipt = intent ? entries.at(-2)! : tail
  if (last !== receipt.step || open !== (intent ? tail.step.slice(0, -7) : null) ||
    (s.status === 'completed' && last !== 'source_retired')) return null
  return {
    last: confirmed[last], time: new Date(receipt.recorded_at).toLocaleString(),
    open: open ? pending[open] : null, legacy: false,
    startAccepted: entries.some(entry => entry.step === 'start_accepted'),
  }
}

function validId(value: unknown): value is string {
  return typeof value === 'string' && !!value.trim()
}

const checkLabels: Record<string, string> = {
  wait_for_vm_operation: 'Wait for the current VM operation to finish, then refresh.',
  inspect_ha_task: 'Check the HA task for a pending or disputed restart.',
  [cvgCode]: cvgHelp,
  [pendingWriter]: 'CoreSAN writer handoff pending. Verify exclusive ownership for this checkpoint. Installation alone cannot grant write access.',
  [missingWriter]: 'Writer status missing. Ask the administrator to check agent support and obtain current evidence.',
  compare_checkpoint_slot_order: 'Compare the disk and ISO order with the stop checkpoint.',
  missing_source_fence_slots: 'The source lock has no slot evidence. A task acknowledgement alone is insufficient.',
  missing_target_install_slots: 'Installation has no slot evidence. A task acknowledgement alone is insufficient.',
  verify_source_fence_slots: 'Compare the source lock evidence with the checkpoint slot order.',
  verify_target_install_slots: 'Compare installation evidence with the checkpoint slot order.',
  verify_target_checkpoint_binding: 'Verify the destination checkpoint binding for every CoreSAN slot.',
  verify_coresan_flush_and_close: 'Verify final CoreSAN FLUSH and CLOSE for every source slot and confirm source fencing. Keep both copies stopped until exclusive ownership is verified.',
  verify_coresan_inventory: 'Confirm the registered volume UUID and name on the destination.',
  verify_coresan_uds_binding: 'Verify the CoreSAN socket binding for this slot on this host. A path alone is insufficient.',
  preserve_legacy_storage_and_review_ownership: 'Leave existing storage unchanged. Have an administrator verify ownership before any retry.',
  verify_persistent_firmware_state: 'Verify persistent firmware variables. A local UEFI NVRAM copy may be stale even after shutdown.',
  verify_storage_writer_exclusion: 'Verify that only one host can write to the VM disks.',
  verify_all_image_mounts: 'Verify CoreSAN identity and exclusive write access for every disk slot. A mount alone is insufficient.',
  [historyCode]: 'Review earlier CoreSAN CLOSE and handoff records for this VM. The hosts of the latest migration may differ.',
  inspect_task_and_journal: 'Compare the task ID with the migration journal.',
  reconcile_owner_with_journal: 'Compare the registered host with the last recorded assignment.',
  verify_install_receipt: 'Check the agent receipt for installation of the VM definition.',
  verify_retire_receipt: 'Check the agent receipt for retirement of the source definition.',
  verify_fence_receipt: 'Check the agent receipt for the source start lock.',
  [changedSource]: 'The active source instance has changed since CheckSource. The earlier check does not confirm that this instance stopped. Verify the source runtime and exclusive CoreSAN write access. Do not start either copy or repeat the migration.',
  [invalidSource]: 'The source start record is damaged, unreadable or bound to the wrong migration. Shutdown is unconfirmed. Verify the source runtime, task journal and exclusive CoreSAN write access. Do not start either copy or repeat the migration.',
  [missingSource]: 'The source instance cannot be identified reliably. The original or current source start ID is missing. Shutdown is unconfirmed. Verify the source agent and runtime. Do not start either copy or repeat the migration.',
  [changedGeneration]: 'The current destination start ID differs from the original start receipt. Check which instance is running and verify exclusive CoreSAN write access. Do not start either copy or repeat the migration.',
  [missingGeneration]: 'The current destination start ID could not be verified. Check the destination agent and obtain a fresh start ID before comparing it with the original receipt. Do not start either copy or repeat the migration.',
  verify_target_runtime: 'Confirm the destination runtime directly on the host.',
  verify_source_runtime: 'Confirm the source runtime directly on the host.',
  verify_target_preflight: 'Verify the destination preflight result.',
  verify_source_preflight: 'Verify the source preflight result.',
  restore_agent_observation: 'Check agent connectivity and identity, then refresh.',
  inspect_non_owner_start_risk: 'Investigate why a host outside the registered assignment could run this VM.',
  compare_definition_and_runtime: 'Compare the saved definition with the runtime.',
  verify_local_interlock: 'Check the local start lock on the host.',
  inspect_fence_conflict: 'Check which task holds the conflicting start lock.',
  verify_source_fence_or_retirement: 'Verify the source start lock or evidence of retirement.',
  inspect_receipt_conflict: 'Compare the agent receipt with this task and the host state.',
  locate_agent_receipt: 'Locate the missing receipt in the agent history.',
  verify_source_retirement: 'Verify that the source definition and runtime were removed.',
  verify_target_definition: 'Verify the installed VM definition on the destination.',
  investigate_dual_writer_risk: 'Possible simultaneous disk writers. Escalate immediately to the storage administrator.',
}

function nextChecks(s: Snapshot) {
  const r = s.recovery
  if (!r || typeof r.ha_blocked !== 'boolean' ||
    r.cluster_start_blocked !== (s.migration_blocked || s.vm_operation_active || r.ha_blocked) ||
    [r.firmware_blocker, r.storage_blocker].some(value => value != null && !validId(value)) ||
    !Array.isArray(r.next_checks) || r.next_checks.some(check => !validId(check?.code) ||
      !writerScope(check.code, check.host_id, check.slot, s.source.host_id, s.target.host_id) ||
      (check.code === invalidSource && check.role !== undefined && check.role !== 'source') ||
      (check.code === cvgCode && (check.slot !== undefined || (check.role !== undefined && check.role !== 'source') ||
        (check.host_id !== null && check.host_id !== s.source.host_id))) ||
      (check.code === firmwareCode && (check.slot !== undefined || (check.host_id !== null && check.host_id !== s.target.host_id))) ||
      (check.code === 'verify_coresan_flush_and_close' && (check.slot !== undefined || (check.host_id !== null && check.host_id !== s.source.host_id))) ||
      (check.code === 'verify_coresan_uds_binding' && (!check.host_id || (check.slot !== 'iso' &&
        (!check.slot || !Number.isSafeInteger(check.slot.disk) || check.slot.disk < 0 || Object.keys(check.slot).length !== 1)))) ||
      ![null, s.source.host_id, s.target.host_id].includes(check.host_id))) return null
  return r
}

function Checks({ recovery, bothActive, vm }: { vm?: string, bothActive: boolean, recovery: ReturnType<typeof nextChecks> }) {
  if (!recovery) return <p className="text-vmm-warning">Controller checks unavailable or inconsistent. Start permission is unknown.</p>
  const de = navigator.language.startsWith('de')
  // Only older controllers omit the field. An explicit null or unknown code
  // must not be reinterpreted from the human-readable reason.
  const missingDisk = Object.hasOwn(recovery, 'storage_blocker_code')
    ? recovery.storage_blocker_code === 'assigned_disk_missing_from_vm_slots'
    : recovery.storage_blocker === 'Disk inventory: assigned disk missing from the VM slots'
  const checks = recovery.next_checks.filter(check => !bothActive || check.code !== 'investigate_dual_writer_risk')
  return <section className="space-y-1">
    <h4 className="font-semibold">Next checks</h4>
    <p>Cluster start · {recovery.cluster_start_blocked ? 'Blocked' : 'No block reported. This is not authorization to start.'}
      {recovery.ha_blocked && ' HA is blocking this VM.'}</p>
    {recovery.close_blocker && <p role="alert" className="text-vmm-warning">CoreSAN CLOSE history · {recovery.close_blocker}</p>}
    {recovery.firmware_blocker && <p role="alert">Firmware blocker · {recovery.firmware_blocker}</p>}
    {recovery.storage_blocker && <p role="alert">Storage blocker · {recovery.storage_blocker}</p>}
    {vm && pathPart(vm) && validId(recovery.storage_blocker) && missingDisk &&
      <p lang={de ? 'de' : 'en'}>
        {de ? 'Ein zugewiesener CoreSAN-Datenträger fehlt in der VM-Konfiguration. Vergleichen Sie die vollständigen Pfade.'
          : 'An assigned CoreSAN disk is missing from the VM configuration. Compare the full paths.'}
        {' '}<Link className="text-vmm-accent underline" to={'/vms/' + encodeURIComponent(vm) + '?tab=storage'}>
          {de ? 'Datenträger schreibgeschützt prüfen' : 'Review disks in read-only view'}
        </Link>
      </p>}
    {!!checks.length && <ul className="list-disc pl-5 text-vmm-text-dim space-y-1">
      {checks.map(({ code, host_id, slot }, index) => <li key={index}
        className={code === 'investigate_dual_writer_risk' ? 'text-vmm-danger font-semibold' : undefined}>
        {code === cvgCode
          ? <strong>CVG1 source · {host_id ? <HostName id={host_id} /> : 'Host unknown'} · </strong>
          : code === firmwareCode
          ? <strong>Firmware destination · {host_id ? <HostName id={host_id} /> : 'Host unknown'} · </strong>
          : host_id && <strong><HostName id={host_id} /> · </strong>}
        {code === 'verify_coresan_uds_binding' && <strong>{slot === 'iso' ? 'ISO' : 'Disk slot ' + slot?.disk} · </strong>}
        {code === 'inspect_task_and_journal' && navigator.language.startsWith('de')
          ? <span lang="de">Vergleichen Sie die Aufgaben-ID mit dem Eintrag im Migrationsprotokoll.</span>
          : Object.hasOwn(checkLabels, code) ? checkLabels[code] : 'Ask the cluster administrator to review code ' + code}
      </li>)}
    </ul>}
  </section>
}

function agentReceipt(side: Side, task?: string) {
  const receipt = side.observation?.receipt
  if (!receipt) return side.receipt_matches_task == null ? 'None reported' : 'Inconsistent'
  if (receipt.node !== side.host_id || receipt.vm !== side.observation?.vm || !validId(receipt.task) ||
    !['fence', 'install', 'retire'].includes(receipt.cold_v1) ||
    side.receipt_matches_task !== (task ? receipt.task === task : null)) return 'Inconsistent'
  const match = !task ? 'task unverified' : side.receipt_matches_task ? 'this task' : 'different task'
  return receipt.cold_v1 + ' · ' + match
}

const startLabels: Record<string, string> = {
  fenced: 'Blocked by local lock',
  active: 'Active runtime reported',
  undefined: 'No local definition',
  possible: 'Technically possible. No authorization implied.',
  unknown: 'Unknown',
}

function observation(side: Side, vm: string, task: string | undefined, recovery: ReturnType<typeof nextChecks>) {
  const o = side.observation
  if (!o || side.error !== null || o.vm !== vm || o.node !== side.host_id || typeof o.defined !== 'boolean' ||
    !['absent', 'stopped', 'running', 'paused', 'stopping', 'unknown'].includes(o.runtime)) return null
  const fence = o.fence
  if (!['unknown', 'clear', 'held'].includes(fence?.state)) return null
  const held = fence.state === 'held'
  if (held ? !validId(fence.task) : fence.task !== undefined) return null
  if (side.fence_matches_task !== (held && task ? fence.task === task : null)) return null
  let lock = fence.state === 'clear' ? 'No local lock reported' : 'Unknown'
  if (held) {
    lock = !task ? 'Held, task unverified' : side.fence_matches_task ? 'Held by this task' : 'Held by a different task'
  }
  const codes = recovery?.next_checks.filter(check => check.host_id === side.host_id).map(check => check.code) ?? []
  const writer = writerState(o.writer_handoff_pending, side.local_start, codes)
  const hold = writer === 'pending' || writer === 'inconsistent' || writer === 'unknown'
  let start = side.local_start && Object.hasOwn(startLabels, side.local_start) ? startLabels[side.local_start] : 'Unknown'
  if (hold && (side.local_start === 'blocked' || side.local_start === 'possible')) {
    start = writer === 'pending' ? 'Blocked by CoreSAN writer handoff' : 'Unverified. Do not start.'
  } else if (side.local_start === 'possible' && (writer !== 'clear' || !recovery || !o.defined ||
    o.runtime !== 'stopped' || fence.state !== 'clear')) {
    start = 'Unknown'
  }
  const receipt = agentReceipt(side, task)
  return { runtime: o.runtime, defined: o.defined, lock, start, receipt, writer, hold,
    uncertain: hold || receipt === 'Inconsistent' || side.receipt_matches_task === false || start === 'Unknown' || !task || fence.state === 'unknown' ||
    side.fence_matches_task === false || ['unknown', 'absent', 'stopping'].includes(o.runtime) }
}

function HostName({ id }: { id: string }) {
  const matches = useClusterStore(state => state.hosts).filter(host => host.id === id)
  const name = matches.length === 1 && matches[0].hostname
  return name && name !== id ? <>{name} ({id})</> : <>{id}</>
}

function HostObservation({ label, side, info, targetStart }: {
  label: string, side: Side, info: ReturnType<typeof observation>, targetStart?: ReturnType<typeof targetStartStatus>
}) {
  return <div className="space-y-1">
    <h4 className="font-semibold">{label} · <HostName id={side.host_id} /></h4>
    {targetStart === 'generation_unconfirmed' && <p className="text-vmm-warning">Destination start · Unconfirmed.
      The historical receipt cannot identify the current instance.</p>}
    {targetStart === 'unconfirmed' && <p className="text-vmm-warning">Destination start · Unconfirmed.
      The definition is present. An open writer handoff does not prove a start request was sent.</p>}
    {targetStart === 'definition_missing' && <p className="text-vmm-warning">Destination definition missing.
      The controller recorded installation, but the destination no longer reports the definition.</p>}
    {targetStart === 'unknown' && <p>Destination start · Status unknown</p>}
    {targetStart === 'inconsistent' && <p className="text-vmm-warning">Destination start · Conflicting evidence. Check the controller and agent observations.</p>}
    {info ? <>
      <p>Runtime · {info.runtime === 'absent' ? 'Absent. This does not confirm a stop.' : info.runtime}</p>
      <p>VM definition · {info.defined ? 'Present' : 'Missing'}</p>
      <p>Local start lock · {info.lock}</p>
      {info.hold && <p className="text-vmm-warning">CoreSAN writer handoff · {info.writer === 'pending' ? 'Pending'
        : info.writer === 'unknown' ? 'Status missing' : 'Inconsistent evidence'}. Verify exclusive write ownership for this checkpoint.</p>}
      <p>Local start · {targetStart === 'inconsistent' && side.local_start === 'possible' ? 'Unknown' : info.start}</p>
      <p>Agent receipt · {info.receipt}</p>
    </> : <p className="text-vmm-warning">{side.error === 'not_connected' ? 'Host disconnected.' : 'No reliable host observation.'}</p>}
  </div>
}

function HandoverWarning({ bothActive, missing }: { bothActive: boolean, missing: boolean }) {
  const de = navigator.language.startsWith('de')
  return <div role="alert" lang={de ? 'de' : 'en'} tabIndex={bothActive ? 0 : undefined}
    className={bothActive ? 'space-y-1 rounded border border-vmm-danger p-2 text-vmm-danger focus-visible:outline-2' : 'space-y-1 text-vmm-warning'}>
    {bothActive && <p className="font-semibold">{de
      ? 'Beide Hosts melden eine aktive VM. Informieren Sie sofort die Cluster- und Speicheradministratoren.'
      : 'Both hosts report an active VM. Alert the cluster and storage administrators immediately.'}</p>}
    {missing && <p className="font-semibold">{de
      ? 'Das Migrationsprotokoll fehlt oder ist widersprüchlich. Die Übergabe ist ungeklärt.'
      : 'Migration journal unavailable or inconsistent. Handover is unverified.'}</p>}
    <p>{de
      ? 'Keine Kopie starten, die Migration nicht wiederholen und keine Sperren aufheben.'
      : 'Do not start either copy, retry migration or clear locks.'}</p>
    <ol className="list-decimal pl-5">
      <li>{de
        ? 'Prüfen Sie mit der VM-ID aus der Aufgabe auf Quell- und Zielhost, wo die VM läuft.'
        : 'Use the VM ID from the task to check both the source and destination hosts for a running copy.'}</li>
      <li>{de
        ? 'Lassen Sie einen Administrator in CoreSAN prüfen, ob für alle Datenträger dieser VM nur ein einziger Host Schreibrechte hat.'
        : 'Ask an administrator to verify in CoreSAN that the same host has exclusive write access to every VM disk.'}</li>
    </ol>
  </div>
}

function Warning() {
  return <p role="alert" className="text-vmm-warning">Handover is unverified. Do not start either copy, retry migration or clear locks.
    Check the source and destination runtimes with an administrator. Verify storage fencing and exclusive write access before taking action.</p>
}

// A healthy HA policy cannot release a separate writer hold. Only a fresh,
// coherent migration report can retire this UI warning.
function WriterGuard({ vm, blocked, settled, history, hold }: { vm: string, hold?: MigrationHold, blocked: boolean, settled: boolean, history: boolean }) {
  useEffect(() => {
    if (history) useVmStore.getState().updateHaHolds(vm, { close: true })
  }, [vm, history])
  useEffect(() => {
    if (blocked || settled) useVmStore.getState().setWriterHold(vm, blocked)
  }, [vm, blocked, settled])
  useEffect(() => {
    if (hold && settled && !history) useClusterStore.getState().resolveMigration(vm, hold)
  }, [vm, hold, settled, history])
  return null
}

function Report({ data: s, vm, task, hold }: { data: Snapshot, hold?: MigrationHold, vm: string, task?: string }) {
  const history = closeHistory(s?.recovery)
  const open = ['pending', 'in_progress', 'needs_review'].includes(s?.status)
  if (history === null || !s || s.vm_id !== vm || s.migration_type !== 'cold' || !Number.isSafeInteger(s.migration_id) || s.migration_id < 1 ||
    !validId(s.source?.host_id) || !validId(s.target?.host_id) || s.source.host_id === s.target.host_id ||
    !['pending', 'in_progress', 'needs_review', 'completed', 'failed'].includes(s.status) ||
    typeof s.vm_operation_active !== 'boolean' || s.migration_blocked !== (open || history) ||
    (s.owner_host_id !== null && !validId(s.owner_host_id)) || (s.task && !validId(s.task.task_id))) {
    return <><p>Inconsistent migration data. Refresh the diagnosis.</p><Warning /></>
  }
  if (task && s.task?.task_id !== task) return <>
    <p>The current VM diagnosis cannot be matched to this task. Open the VM to inspect its latest migration.</p><Warning />
  </>
  // A damaged source binding invalidates even a seemingly complete journal.
  const checks = s.recovery?.next_checks
  const damaged = Array.isArray(checks) && checks.some(c => c?.code === invalidSource)
  const steps = damaged ? null : readSteps(s)
  const checkpoint = damaged ? undefined : readCheckpoint(s.stop_checkpoint, steps && !steps.legacy ? s.ack_journal.entries : undefined)
  // Only the original start acknowledgement is bound to this task. A later
  // host observation can describe a different boot, even on the same VM.
  const recordedStart = s.task?.target_vm_start_id
  const matchingStatus = (s.status === 'completed' && s.task?.task_status === 'completed') ||
    (s.status === 'in_progress' && s.task?.task_status === 'running') ||
    (['needs_review', 'failed'].includes(s.status) && s.task?.task_status === 'failed')
  const verifiedStop = checkpoint?.target_verified &&
    (!('uncertain' in checkpoint) || checkpoint.uncertain === false) &&
    (!('last_confirmed_phase' in checkpoint) || checkpoint.last_confirmed_phase === 'bind_target')
  const historicalStart = steps?.startAccepted && verifiedStop && matchingStatus &&
    canonicalUuid(recordedStart) ? recordedStart : null
  const recovery = nextChecks(s)
  const source = observation(s.source, vm, s.task?.task_id, recovery)
  const target = observation(s.target, vm, s.task?.task_id, recovery)
  const targetStart = targetStartStatus(recovery?.target_start, open, target?.defined,
    s.target.observation?.writer_handoff_pending, recovery?.next_checks.some(c =>
      c.code === changedGeneration || c.code === missingGeneration))
  const bothActive = source && target && [source, target].every(info => ['running', 'paused', 'stopping'].includes(info.runtime))
  const writerBlocked = s.recovery?.target_start != null || !!source?.hold || !!target?.hold || [s.source, s.target].some(side => side.observation?.writer_handoff_pending === true ||
    side.local_start === 'blocked') || (Array.isArray(checks) && checks.some(c => [pendingWriter, missingWriter].includes(c?.code)))
  const uncertain = writerBlocked || checkpoint === null || !recovery || recovery.cluster_start_blocked || recovery.next_checks.length > 0 ||
    s.status !== 'completed' || !steps || s.task?.task_status !== 'completed' ||
    s.owner_host_id !== s.target.host_id || s.vm_operation_active || !source || !target ||
    source.receipt === 'Inconsistent' || s.source.receipt_matches_task === false || target.uncertain ||
    source.defined || source.runtime !== 'absent' || s.source.local_start !== 'undefined' || !target.defined

  return <div className="space-y-3">
    <WriterGuard vm={vm} history={history} blocked={writerBlocked}
      hold={hold && hold.source === s.source.host_id && hold.target === s.target.host_id && steps && !steps.legacy &&
        s.source.observation?.fence?.state === 'clear' && s.target.observation?.fence?.state === 'clear' ? hold : undefined}
      settled={!uncertain && s.source.observation?.writer_handoff_pending === false &&
      s.target.observation?.writer_handoff_pending === false} />
    {bothActive || !steps ? <HandoverWarning bothActive={!!bothActive} missing={!steps} /> : uncertain && <Warning />}
    <p>Migration #{s.migration_id} · {s.status === 'needs_review' ? 'Manual review required' : s.status.replaceAll('_', ' ')}
      {!task && s.task && <> · <Link className="text-vmm-accent" to={'/operations/tasks?id=' + encodeURIComponent(s.task.task_id)}>View migration task</Link></>}
    </p>
    <dl className="grid grid-cols-1 md:grid-cols-2 gap-3">
      <div><dt className="text-vmm-text-muted">Last confirmation</dt>
        <dd>{steps?.last ?? 'Unknown'}{steps?.time && <div className="text-xs">{steps.time}</div>}</dd></div>
      <div><dt className="text-vmm-text-muted">Pending step</dt>
        <dd>{!steps || steps.legacy ? 'Unknown' : steps.open ? steps.open + ' · No acknowledgement yet' : 'No pending request recorded'}</dd></div>
    </dl>
    <section aria-label="Historical destination start" className="space-y-1">
      <h4 className="font-semibold">Destination start ID · Migration history</h4>
      {historicalStart ? <>
        <p>Confirmed by the destination agent for this migration</p>
        <code className="block wrap-anywhere">{historicalStart}</code>
        <p className="text-vmm-text-dim">Compare this ID with the original start receipt. It cannot confirm which VM instance is running now or authorize a retry.</p>
      </> : <p>Unknown. No matching start receipt can be verified. Older controllers may omit it.
        A later host status cannot establish the original start ID.</p>}
    </section>
    {checkpoint === null && <p role="alert" className="text-vmm-warning">Stop checkpoint inconsistent with the journal. Ask an administrator to compare the task and source and destination receipts.</p>}
    {checkpoint && <section aria-label="CoreSAN stop checkpoint" className="space-y-1">
      <h4 className="font-semibold">CoreSAN stop checkpoint · Step {checkpoint.stop_seq}</h4>
      <p className="font-mono text-xs wrap-anywhere">{checkpoint.checkpoint_id}</p>
      <p>Destination preparation · {checkpoint.target_prepared ? 'Confirmed' : 'Awaiting confirmation'}</p>
      <p>Source FLUSH and CLOSE · {checkpoint.source_closed ? 'Confirmed' : 'Awaiting confirmation'}</p>
      <p>Destination verification · {checkpoint.target_verified ? 'Confirmed' : 'Awaiting confirmation'}</p>
      <p className="text-vmm-text-dim">These acknowledgements alone cannot authorize a writer change or a VM start.</p>
    </section>}
    {steps?.legacy && <p>Legacy task checkpoint only. Intermediate steps and pending requests were not recorded.</p>}
    <div className="border-t border-vmm-border pt-3 space-y-1">
      <p>Registered host · {s.owner_host_id ? <HostName id={s.owner_host_id} /> : 'Unknown'}</p>
      <p>Migration lock · {s.migration_blocked ? 'Blocked' : 'Not reported'} · Controller operation · {s.vm_operation_active ? 'Active' : 'Inactive'}</p>
    </div>
    <div className="grid grid-cols-1 md:grid-cols-2 gap-3">
      <HostObservation label="Source" side={s.source} info={source} />
      <HostObservation label="Destination" side={s.target} info={target}
        targetStart={open || s.recovery?.target_start != null ? targetStart : undefined} />
    </div>
    <Checks vm={task ? undefined : vm} recovery={recovery} bothActive={!!bothActive} />
    <p className="text-vmm-text-muted">Agent receipts and host observations do not replace controller confirmations. Neither registration nor local locks prove exclusive storage access.</p>
  </div>
}

export default function MigrationDiagnostics({ vm, task, taskStatus, haTarget, haSource, currentHost, refusedTarget }: { vm: string, refusedTarget?: string, currentHost?: string | null, task?: string, taskStatus?: string, haTarget?: string | null, haSource?: string | null }) {
  const { state } = useLocation()
  const origin = useNavigationType() === 'PUSH' && !task ? state?.migrationOrigin : undefined
  const [revision, setRevision] = useState(0)
  const holds = useVmStore(state => state.haHolds.get(vm))
  return <Card className="space-y-3 text-sm wrap-anywhere">
    <div className="flex flex-wrap gap-2 items-center justify-between">
      <h3 id="migration-diagnosis" tabIndex={-1} className="font-semibold text-base">Cold migration diagnosis</h3>
      <Button size="sm" variant="outline" onClick={() => setRevision(n => n + 1)}>Refresh diagnosis</Button>
    </div>
    {origin?.vm === vm && validId(origin.task) && <Link className="block text-vmm-accent underline"
      to={'/operations/tasks?vm=' + encodeURIComponent(vm)} state={{ vmTasks: { vm, task: origin.task, migrationCreatedAt: origin.createdAt || '' } }}>
      Back to tasks for VM · {vm}
    </Link>}
    {holds?.review && <p role="alert" className="text-vmm-warning">HA activation requires review. A completed migration cannot confirm HA write ownership.
      Do not start either copy. Verify both hosts and refresh the VM’s HA policy.</p>}
    {holds?.close && <p className="text-vmm-warning">CoreSAN FLUSH and CLOSE remain unverified for this VM. Review HA and earlier migration records.</p>}
    {haSource !== undefined && <p className="text-vmm-warning">HA CVG1 source · {haSource ? <HostName id={haSource} /> : 'Host unknown'}.
      {' '}{cvgHelp} This HA check is separate from the last cold migration.</p>}
    {haTarget !== undefined && <p className="text-vmm-warning">HA firmware destination · {haTarget ? <HostName id={haTarget} /> : 'Host unknown'}.
      The latest migration may have a different destination. Verify the firmware state for the HA request separately.</p>}
    <p>{stopRequirement} A stopped state alone does not authorize a transfer. Verify every disk and attached ISO through CoreSAN.</p>
    <Diagnosis refusedTarget={!task && !revision ? refusedTarget : undefined} currentHost={currentHost} key={JSON.stringify([vm, task, taskStatus, revision])} vm={vm} task={task} taskStatus={taskStatus} />
  </Card>
}

function Diagnosis({ vm, task, taskStatus, currentHost, refusedTarget }: { vm: string, refusedTarget?: string, currentHost?: string | null, task?: string, taskStatus?: string }) {
  const [result, setResult] = useState<{ data: Snapshot, time: string, hold?: MigrationHold } | { message: string, empty: boolean } | null>(null)
  useEffect(() => {
    const controller = new AbortController()
    // A read started before the uncertain POST cannot settle it.
    const hold = useClusterStore.getState().migrationHolds.get(vm)
    api.get<Snapshot>('/api/vms/' + encodeURIComponent(vm) + '/migration/status', { signal: controller.signal, timeout: 15000 })
      .then(async ({ data }) => {
        if (controller.signal.aborted) return
        const time = new Date().toLocaleString()
        // The task can change while the controller is reading both agents.
        // This second read checks the binding only. It never supplies a start ID.
        if (task && data?.vm_id === vm && data.task?.task_id === task && canonicalUuid(data.task.target_vm_start_id)) {
          const changed = { message: 'Task status or VM changed. Wait for the task to update, then refresh the diagnosis.', empty: false }
          if (!taskStatus || data.task.task_status !== taskStatus) return setResult(changed)
          const { data: current } = await api.get<Task>('/api/tasks/' + encodeURIComponent(task), {
            signal: controller.signal, timeout: 5000, headers: { 'Cache-Control': 'no-cache' },
          })
          if (controller.signal.aborted) return
          if (current?.id !== task || current.task_type !== 'vm.migrate' || current.target_type !== 'vm' ||
            current.target_id !== vm || current.status !== taskStatus) return setResult(changed)
        }
        setResult({ data, time, hold })
      })
      .catch(error => {
        if (controller.signal.aborted) return
        const status = axios.isAxiosError(error) ? error.response?.status : undefined
        const empty = axios.isAxiosError(error) && emptyMigrationHistory(status, error.response?.data)
        const message = status === 404 && task && axios.isAxiosError(error) && error.config?.url?.startsWith('/api/tasks/')
          ? 'Task no longer available. Return to recent tasks.'
          : empty ? 'No cold migration found for this VM.'
          : status === 409 ? 'Migration records changed or are ambiguous. Refresh the diagnosis.'
          : status === 403 ? 'Operator access is required.'
          : 'Cannot load migration diagnosis. Check the controller connection and refresh.'
        setResult({ message, empty })
      })
    return () => controller.abort()
  }, [vm, task, taskStatus])
  if (!result) return <p role="status">Reading migration records and both hosts…</p>
  if ('message' in result) return <>
    <p role="status">{result.message}</p>
    {result.empty && refusedTarget && <div className="space-y-2" lang={navigator.language.startsWith('de') ? 'de' : 'en'}>
      {navigator.language.startsWith('de')
        ? <p>Der Controller hat die Migration nach {refusedTarget} vor dem Anlegen einer Aufgabe abgelehnt. CoreSAN-Belege für die Datenträger oder die ISO fehlen.</p>
        : <p>The controller rejected migration to {refusedTarget} before creating a task. CoreSAN evidence is missing for the disks or ISO.</p>}
      <Link className="inline-block text-vmm-accent underline" to={'/vms/' + encodeURIComponent(vm) + '?tab=storage'}>
        {navigator.language.startsWith('de') ? 'Datenträger dieser VM prüfen' : 'Review attached disks'}
      </Link>
    </div>}
    {(task || !result.empty) && <Warning />}
  </>
  return <>
    <p className="text-xs text-vmm-text-muted" role="status">Snapshot retrieved {result.time}. Refresh for current observations.</p>
    <Report hold={currentHost === result.hold?.target ? result.hold : undefined} data={result.data} vm={vm} task={task} />
  </>
}
