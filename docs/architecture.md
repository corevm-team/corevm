# CoreVM architecture and acceptance criteria

This guide describes the boundaries that matter during maintenance, recovery and release testing. Start with the [cluster user guide](apps/vmm-cluster/user-guide.md) for operator actions and the [test viewer](../tools/test-live/README.md) to observe the lab.

## Runtime boundaries

| Component | Owns | Evidence required at the boundary |
|---|---|---|
| `apps/vmm-ui` | Operator workflows, inventory and task views | Read permissions and actual API state. A submitted operation still needs a terminal task result. |
| `apps/vmm-cluster` | SQLite inventory, placement, tasks, policy and orchestration | The assigned host, VM reservation and durable operation state must agree. |
| `apps/vmm-server` | Host-local VM registrations, agent endpoints, runtime handles | Match VM, task and node before accepting an acknowledgement. |
| `libs/vmm-core` | Shared configuration and protocol definitions | Check both endpoints when a field or operation changes. |
| `libs/libcorevm` | Guest CPU, RAM, emulated devices and KVM execution | An executable checkpoint needs a common pause boundary across CPU, DMA, timers and I/O. |
| `apps/vmm-san` | Volume and file identity, chunk replicas, local leases and peer repair | Verify data, writer authority and generation separately. |
| `apps/vmm-appliance` | Debian installer and local console | Boot the installed disk with the installer media and provisioning data removed. |

The browser uses the cluster API in managed deployments. The controller calls the agent on each host. The VM disk path runs from the AHCI backend to a local file or the CoreSAN Unix socket. CoreSAN exchanges data directly with its peers. Guest disk traffic does not pass through the browser or the controller.

Both HTTP servers use [the shared static router](../apps/portal_static.rs). Direct requests to portal routes receive the application shell with HTTP 200. Missing API paths, assets and icons retain their error status. When adding a top-level browser route, check the router's namespace list and include a direct navigation test in the Debian guest.

### PCI configuration and device locks

On Linux the [PCI bus](../libs/libcorevm/src/devices/bus/access.rs) shares configuration between port I/O and ECAM in one VM. Each vCPU has its own CF8 address latch. Read or change BARs, MSI and PCIEXBAR under the shared configuration lock. The fast aperture check for RAM accesses is only a hint. Recheck a possible ECAM hit under that lock.

The [MMIO dispatcher](../libs/libcorevm/src/ffi.rs) also serializes VirtIO Net and Input queue access by the bootstrap vCPU. It may take the AHCI lock and then the PCI configuration lock. PCI is the last lock in this order. Release all three before deferred disk I/O or callbacks. Complete disk requests under the AHCI lock and deliver queued notifications after leaving the critical section.

Each deferred AHCI batch captures the generation of every port. Resetting the controller, resetting a port or stopping its command engine invalidates outstanding completions for the affected ports. A late read cannot DMA into a reused slot or signal completion of the new command. A write already submitted to storage can still reach it. Verify the storage generation independently before a handover.

The [PCI SMP test](../tests/qemu/pci_smp.md) runs one diskless KVM guest. CPU 0 reads the emulated Q35 host bridge through CFC while CPU 1 reads it through ECAM. The observer counts overlapping dispatch intervals before the configuration lock. The guest checks the returned ID on both paths.

### VirtIO queue ownership

VirtIO Net and Input each expose one shared PCI notification address. The guest writes a 16-bit queue index to select the operation. For Net, queue 1 starts transmission. The bootstrap vCPU retries buffered receive packets on queue 0 when the guest supplies fresh buffers, even if the backend has no new traffic. For Input, queue 0 delivers events and queue 1 consumes guest status messages. Keyboard LED state belongs to the virtual keyboard and clears on device reset.

The [queue tests](../libs/libcorevm/src/vm/virtio_notify_tests.rs) populate both rings at once and check which used index changes. A guest test must also verify interrupt delivery and retry after buffer exhaustion.

## Monitoring boundary

[Operations](apps/vmm-cluster/operations.md) reads identity-checked heartbeat replies after each polling round. The controller stores the most recent 720 raw samples per series and maintains separate UTC hourly aggregates for up to 30 days. It writes accepted samples and aggregates in one transaction. The overview reads the visible rows under a database lock, then releases the lock before calculating data ages and building the JSON response. An alarm transition commits together with its local event and completed evaluation task. Monitoring has no actuator, notification dispatch, placement decision or storage authority.

## Who may change a VM?

The [controller database](../apps/vmm-cluster/src/db/mod.rs) enables WAL, foreign keys and at least `synchronous=FULL` before schema initialization or recovery. Set the synchronization level on every new connection. SQLite persists WAL mode across restarts but the synchronization level is connection-specific. This protects local journal commits. A durable local record alone cannot prove exclusive access to a CoreSAN volume.

[VmOperation](../apps/vmm-cluster/src/operations.rs) reserves one VM per controller process before the caller reads placement. The guard spans the network request. No SQLite mutex is held during the await. Dropping the guard releases the local reservation. Active or unresolved migration and HA records continue to block operations after restart. A second controller would require distributed coordination and enforced writer fencing.

Heartbeat reports update only VMs assigned to the reporting host. Reconciliation checks ownership under the same reservation. A database lookup failure cannot justify stopping an unknown VM. An unresolved handover requires inspection of both agents, the task history and the actual storage writer. Do not clear the row or boot a second copy to make the dashboard green.

### Recovery after a lost HA task

The [restart journal](../apps/vmm-cluster/src/engine/ha/fencing/history.rs) records the operation, VM and target host when the controller commits the writer reservation. Only one restart reservation can remain open per VM. Losing the task, changing its status manually or advancing the volume epoch leaves the open reservation in force.

The controller requires a matching activation reply and a fresh authority readback. It commits the target assignment, task completion and reservation completion together. If the commit fails, the previous owner and the open reservation survive. Completed operation IDs remain reserved against reuse. Older writer records have no reliable VM association after task loss. Never infer one from the current volume owner.

## Moving a VM

The [migration service](../apps/vmm-cluster/src/services/migration.rs) implements **cold** migration. Manual requests, maintenance and DRS share admission checks. Only CoreSAN images qualify. Each slot needs the actual CoreSAN Unix socket binding and matching replica evidence. Local, mixed and foreign storage must be rejected. An unavailable proof provider blocks handover. Expect downtime. Inspect the returned task ID via `GET /api/tasks/{id}`, including when the task has left the recent list.

Each writable file may occupy only one slot. The inventory compares the CoreSAN volume UUID and the relative path, so attaching the same file under two mount names also fails. This check covers the ISO slot when it points at a writable disk. Different files on the same volume are valid and need separate OPEN and FLUSH evidence.

The [placement check](../apps/vmm-cluster/src/services/placement.rs) compares registered disk assignments with VM slots before reserving a move and again before ownership changes. HA performs the same check during selection, before start and at confirmation. An old registration of the same volume under another mount name can still identify a foreign owner. Volume UUIDs compare without regard to case. Relative file names remain case-sensitive. If a VM was deleted, its disk format still matters even when the owner field is empty. A missing inventory row provides no proof of an open disk or exclusive write access.

The [migration dialog](../apps/vmm-ui/src/components/ColdMigration.tsx) requires fresh confirmation when resources change or the destination becomes ineligible. A rejected request clears the confirmation. A timeout, lost response or contradictory task receipt leaves only the close action and a link to the original VM’s read-only diagnosis. Check the controller task before submitting another request from elsewhere.

Manual migration and DRS can both return HTTP 409 with `code: "coresan_slot_proof_required"`. The controller rejected this reservation before creating a task. Match both `vm_id` and `target_host_id` to the submitted request. If either is missing or different, or the reply also signals a start, keep the outcome unresolved. A 409 alone can also mean another operation already holds the VM.

When the matching refusal leads to an empty migration history, follow **Review attached disks** to check every disk and mounted ISO for that VM. The controller needs the source CoreSAN session and a verified target receipt for each slot. A visible volume or a successful source FLUSH alone cannot authorize a move. An empty history by itself cannot establish why a request failed.

Before retrying a failed move, determine which agent can still start the VM. For `needs_review`, preserve both copies and identify the authoritative disk writer and registered owner first. A lost response after a start request can mean a running guest. The legacy direct disk upload has incompatible sender and receiver semantics and is disabled.

### Checking a proposed destination

Use the [CPU profile panel](../apps/vmm-ui/src/components/CpuProfile.tsx) on a VM to request a read-only comparison. Controllers that support this check expose `GET /api/vms/{id}/migration/cpu-profile` with `source_host_id`, `target_host_id` and an optional expected `vm_start_id`. An older controller may lack the route. Discard a result when the VM start, placement or host registration changes. A shared CPU model name alone cannot establish compatibility.

| Report | Interpretation |
|---|---|
| `unavailable` | No verified source measurement for this start. |
| `source_only` | A source measurement exists. The destination measurement is missing. |
| `incompatible` | Both measurements exist and differ. |

These are diagnostic results. None authorizes a live move. For a cold move, treat competing DRS recommendations for one VM as alternatives. If refreshing the list fails after a decision, follow the task ID and reload the recommendations without resending the action.

A migration start must identify the exact stored intent, installed CoreSAN checkpoint and destination. Require independently verified writer authority before boot. Record the actual target start ID only after the running instance matches the reserved generation. A generic power response, a successful install or a later status read cannot prove which task started the VM.

## Storage and failure semantics

The [push worker](../apps/vmm-san/src/engine/push_replicator.rs) accepts up to 64 write notifications in its channel and keeps up to 64 distinct pending files per peer. When either queue cannot accept a new file, it wakes the existing [repair worker](../apps/vmm-san/src/engine/replication.rs). Repeated wakeups coalesce. A disk writer never waits for space in the channel.

The repair worker reads durable stale replicas in pages of 200. Its regular polling interval is five seconds. Overflow can bring the next page forward, with at least one second between finishing a page and starting another. Fenced and sanitizing nodes skip the page. A slow transfer, earlier work in the queue or an unavailable peer can delay a particular disk. Verify the destination receipt for the exact flushed generation before relying on its contents.

Local chunk repairs have a separate [ten-second loop](../apps/vmm-san/src/engine/repair.rs). Its [retry cursor](../apps/vmm-san/src/engine/verified.rs) visits up to eight online storage targets and selects at most two pending repairs per tick. It rotates across targets and fixes an upper chunk ID for each pass so new work cannot indefinitely postpone the next target or a retry of an older chunk. An obsolete entry consumes a lookup slot but cannot supply data for a newer generation. Cursor progress lives in memory. The repair intent, content generation and backend binding remain in SQLite across restarts.

Both registration paths call [the same CoreSAN service](../apps/vmm-cluster/src/services/storage_wizard.rs). It snapshots the selected cluster members, requests fresh status from their registered agents outside the DB lock and rechecks membership before committing. The inventory stores the volume UUID in `coresan://<uuid>`, the expected name in `/vmm/san/<name>` and the CoreSAN node ID for each host. The legacy `mounted` field represents a matching volume observation. Heartbeats invalidate mismatches. Capacity uses the smallest reported value across members. An operator cannot change the identity by editing the datastore label.

The [volume view](../apps/vmm-ui/src/components/coresan/VolumeMachines.tsx) finds VM references by cluster and volume UUID. Earlier mount names can identify disks even when a registration is offline. If another volume has claimed that name, the view excludes the ambiguous path and marks the result incomplete. **Check VM configurations** also checks attached disks and ISO paths that the image index can miss. After a temporary failure the portal flags any retained links as out of date. Rerun the check before relying on them. Treat this list as a navigation aid. Confirm the live registration and writer state independently before moving a VM.

The [volume proxy](../apps/vmm-cluster/src/api/san/volume_route.rs) takes `cluster_id` for volume administration. With multiple clusters the caller must select one, even if only one is online. For registered disk selection send both `cluster_id` and `volume_name` on browse and allocate-disk. Allocation requires operator access and both parameters. The controller checks the UUID, name, mounted members and the selected node’s live report, then rereads the registration before dispatch. It passes the verified name as `expected_volume_name` to the disk allocator. Unregistered volumes remain accessible for administration by UUID.

The [backend list](../apps/vmm-cluster/src/api/san.rs) returns the selected cluster’s node pools as a flat array. A volume’s `backend_count` describes a single pool. Only `X-CoreVM-Inventory: complete` confirms reply coverage for all enabled hosts at the inventory recheck. An offline host, a failed request or inconsistent row identities produce `partial`. Valid rows from responding hosts remain visible. A changed route invalidates the response. Treat a missing header as unconfirmed. Coverage alone establishes neither volume ownership nor permission to remove storage.

A backend belongs to the node pool shared by all volumes. A failed replica count stops removal. Pending repairs or unsynced copies block a drain, even when other chunks are synced. An online backend with synced replicas can enter the draining state. A drain request does not confirm relocation. The final delete checks for disk claims, chunk and file replicas in any state, repair intents and deduplicated data in the same SQL statement. A conflict requires checking the node pool before retrying.

The [backend refresh worker](../apps/vmm-san/src/engine/backend_refresh.rs) probes filesystems outside the single database writer lock and rechecks the node, backend path and state before updating statistics. It preserves draining and offline states. An evacuation commits only after the [verified copy](../apps/vmm-san/src/engine/verified.rs) still matches its generation and has a synced mapping on the intended online target.

Removing a host from a volume changes replica records in the responding CoreSAN database. It does not drain an entire node pool or certify physical removal. [CoreSAN](../apps/vmm-san/src/api/volumes.rs) checks pending work and requires at least FTT + 1 distinct remaining synced nodes for each affected chunk in the same write transaction as the removal. A partial delete or failed commit rolls back. The [controller](../apps/vmm-cluster/src/api/san.rs) checks cluster membership and accepts only a matching volume ID, node ID and positive record count. A matching [HTTP 409 conflict](../libs/vmm-core/src/san_volume.rs) reports pending repairs, insufficient copies, no matching replicas or an incomplete removal. A missing, older or inconsistent acknowledgement leaves the outcome unconfirmed. Inspect the records before another request.

Disk creation checks the expected name and reserves the relative path in the same CoreSAN transaction as the quota check. An existing path returns HTTP 409 and keeps its data. A commit must precede the replication notification. A lost response or a mismatched path or size leaves the result unconfirmed (HTTP 502). Inspect the directory before retrying.

The agent rejects local, mixed, duplicate and invalid image paths before starting a managed guest. A failed CoreSAN socket open aborts startup and releases previously attached images. Standalone local images retain the normal file-backed path.

The [VM manager](../apps/vmm-server/src/vm/manager.rs) waits for the runtime thread to accept the captured registry generation before returning a running VM. If startup fails, it joins that thread before returning the error. This prevents a second attempt from racing local teardown. A successful response establishes runtime startup only. Guest readiness, a persistent boot identity and exclusive CoreSAN writer ownership each need separate evidence.

An inventory match does not establish writer authority. At the [CoreSAN service](../apps/vmm-san/src/api/receipts.rs), check the actual open connection, local file instance, session and flush generation. Recreating a file under the same name can reuse a numeric file ID. Bind each observation to a VM slot at the runtime boundary before using it for migration or failover.

A successful CoreSAN WRITE can refer to buffered data. An explicit FLUSH must receive a valid success reply. A failed flush must remain observable at AHCI completion. A local flush acknowledgement cannot prove that another node has a durable generation. Repaired chunks must be checked against authoritative metadata before promotion. Zero-fill is appropriate only for unwritten extents. Corruption and unavailable written data must remain distinguishable from holes.

The [agent’s local reader](../apps/vmm-server/src/agent/coresan_open.rs) can observe a batch of already open CoreSAN disks. A trusted local caller supplies the loopback endpoint, node ID and credential. Each observation must match the file, volume, socket and current process. The batch shares one two-second deadline. One missing FLUSH, a repeated session or a changed identity invalidates the entire result. Keep the original attachments parked while collecting and rechecking the evidence. The [single-guest test](../tests/qemu/coresan.md#observing-two-open-disks-from-the-agent) covers loss of continuity on reopen. Production admission still requires a provider that binds the observations to a specific VM and a durable transfer intent.

For a confirmation batch, the source agent validates every slot and every observed OPEN against its own PID before the first local `POST /api/replication/v1/confirm`. It checks each reply against the requested checkpoint, file, nodes, version, writer epoch and FLUSH. One two-second deadline covers the batch. The agent sends each request once. If a later request fails, earlier receipts can already exist on the peer. The caller must discard the partial result and reconcile the checkpoint before another attempt.

Before destination OPEN, the [target agent](../apps/vmm-server/src/agent/coresan_open/inspect.rs) sends the reserved volume UUIDs and relative paths to the local CoreSAN process. The caller must supply the expected service PID independently. The agent checks the owner and type of the socket directory and volume sockets and checks the UID and PID of every connected peer. A single fresh Unix connection carries one `Inspect` request for up to six slots. This read-only command uses opcode 6, zero file ID, offset and flags, and a canonical JSON body of up to 32 KiB. It neither opens a disk nor acquires a lease. Existing disk operations keep their wire format. An older daemon cannot supply this evidence.

The [service](../apps/vmm-san/src/engine/disk_server/inspect.rs) accepts this command only as the first request from a process with the same effective UID and a positive PID. It binds the first volume to the listener. The [local lookup](../apps/vmm-san/src/services/local_disk.rs) reads the registered node and all files in one SQLite snapshot, including protected files and thin disks without chunks. The agent compares the ordered results against the expected node, paths, stored file IDs and logical sizes. Missing or changed slots invalidate the entire batch. The paired lab repeats this measurement after VERIFY. Production use still needs an independent supervisor binding and exclusive writer authority through activation.

The first local request has a single two-second budget starting at socket acceptance. Reading an OPEN path or sending a partial header does not refresh it. An established disk writer may stay idle. Inspect skips busy SQLite readers and fails if the entire pool is occupied. A single prepared statement serves all paths inside the snapshot.

The [two-volume lab](../tests/qemu/coresan.md#verify-two-separate-coresan-volumes) pins a different volume UUID for each of two sparse disk slots before launching either guest. It compares the ordered identities from the source OPEN observations with the identities recorded after target readback and CLOSE. The verifier takes the original volume UUIDs separately so an internally consistent log for another inventory cannot satisfy the check. The lab proves storage replication and readback. A running VM still needs independent writer transfer and CPU, device and memory continuity.

On the destination, the trusted adapter supplies the expected source, checkpoint, slot identities and the receipts pinned at confirmation. The local reader checks the complete batch before sending the first request to `POST /api/replication/v1/verify`. After checking identity and quorum, the destination CoreSAN service rejects a missing or superseded receipt before reading the chunk map or replica files. A matching receipt still requires a full check of the local copy. The service rechecks the stored receipt, manifest and file metadata after the scan to catch concurrent changes. SEAL and VERIFY share a per-file scan limit. A second scan can return HTTP 503 while the first blocking worker is still running, even if its HTTP client disconnected. Every reply must be HTTP 200 with the same receipt, within 32 KiB per response and two seconds for the batch. A failed slot invalidates all results. This check grants no write access. The controller still needs independent evidence of source revocation and target ownership.

The [shared checkpoint verifier](../libs/vmm-core/src/cluster.rs) compares each slot’s live UDS OPEN with the source CONFIRM receipt and the result of a separate target VERIFY. One checkpoint covers all attached disks. Each disk needs its own session, FLUSH and receipt, all from one source process. After draining the VM, repeat verification with a new checkpoint and fresh FLUSH and receipt IDs on the same connections. Compare identifiers across slots and across both checkpoints. These checks establish storage evidence only. A writer transfer still requires independent authority and a confirmed source CLOSE.

The [two-disk lab](../tests/qemu/coresan.md#verify-two-disks-across-a-target-service-restart) exercises this ordering across two Debian nodes. It keeps both source files open across two checkpoints. The writer flushes each connection again after preflight. The agent and lab require fresh FLUSH IDs while the file, writer and session identities stay fixed. After the destination service restarts, the target agent checks both files against the final checkpoint before target OPEN. This exercises the disk clients directly. A live handover must also drain the running VM and bind the observations to that VM instance.

At handover, the [native CoreSAN client](../libs/libcorevm/src/san_disk.rs) consumes its connection on the first explicit CLOSE attempt. Only an empty success reply confirms that session. An incomplete frame invalidates the connection. Keep the source fenced after an uncertain CLOSE and require a separate writer and replica check before activating the target. Automatic cleanup on drop supplies no handover evidence.

Even a confirmed CLOSE releases only one session. The source can open a fresh session and write again. Before the target starts, verify that the old writer has lost access across reconnects and restarts. Bind the new writer epoch to the VM, both hosts, checkpoint and complete ordered disk set. During acceptance, attempt a fresh write from the old source on the disposable CoreSAN volume after revocation. Any accepted write or unknown outcome blocks takeover. Preserve both copies and the operation journal for review.

The [CoreSAN disk service](../apps/vmm-san/src/engine/disk_server.rs) can apply several local UDS revocations in one SQLite transaction. Supply a distinct decision for each local file. A stale session or changed generation rolls back all new records in that transaction. The service invalidates the in-memory FLUSH markers only after commit. Replaying a committed decision requires an exact match, including the original file instance and epoch. The caller must verify the complete disk inventory and obtain authority separately. A local commit grants no destination lease.

Loss of heartbeats identifies a suspected failure. Restart HA boots a guest from disk and loses volatile state. A partition can leave the old writer operational. Do not rely on heartbeat loss for exclusion. The admin policy endpoint `GET /api/vms/{id}/ha` reports blockers. A request to change policy uses PUT and a mode of `off`, `restart` or `ram_mirror`. Rejection must preserve the previous setting.

When an operator edits a stopped VM, the controller preserves the previous HA choice from legacy configuration before replacing that configuration. The policy, configuration and optional rename commit together. An unknown legacy choice blocks the edit until an administrator resolves the policy through the HA endpoint. Retaining a mirror policy does not grant permission to resume.

When the controller records an uncertain RAM activation, the policy response can include `ram_review_phase: "activation_sent"`. This means the controller reached the send phase. Delivery, acknowledgement and the runtime state of the guest remain unknown. The phase belongs to the selected review task, VM and destination. Treat a missing phase as unknown. Use the current HA policy to check the latest decision and inspect both runtimes and CoreSAN write authority before retrying.

**RAM takeover remains unavailable** until the following are enforced together.

1. Every writable device maps to a verified CoreSAN volume and file. Check every slot and the current VM configuration.
2. Quorum and source fencing establish a single, time-limited writer epoch at the destination.
3. All disk generations are durable on the destination and match one checkpoint manifest.
4. The destination validates the complete RAM sequence, CPU model and registers, devices, clocks and queued I/O while paused.
5. Ownership commits once. A missing acknowledgement requires reconciliation before either host resumes.

A RAM-only restore or a successful QEMU transfer does not meet these criteria. Never silently replace a requested memory takeover with a reboot.

### Acceptance criteria for a native RAM takeover

The destination must resume the same guest that received the checkpoint. Record the HA operation, cluster, VM, destination host, RAM receiver instance and original destination VM start ID together. The destination start ID identifies a host-side launch. The guest OS boot ID and an in-memory marker must survive the move. A start record alone says nothing about whether the VM is currently running.

| Observation | Required outcome |
|---|---|
| Before activation | The destination reports the original import and a paused VM. The complete CPU, device, memory and CoreSAN generations agree with the checkpoint. |
| After the activation reply | A fresh observation shows that same destination VM running within the original deadline. The source remains unable to write. Check guest continuity and CoreSAN data before declaring success. |
| Missing reply, changed start ID or expired deadline | Keep ownership unresolved for review. A historical acknowledgement or a fresh host heartbeat cannot settle it. |

Run these checks separately for Debian and Windows 11 on native CoreVM. Record the observed downtime and the state of each writer alongside the guest results. A component test can verify the decision made for a supplied observation. Acceptance also requires evidence from both live hosts.

The [RAM mirror](../libs/libcorevm/src/checkpoint.rs) accepts a complete baseline followed by consecutive deltas. `apply_ram_with_previous` returns the predecessor only once the entire frame has passed validation. A delta with zero changed pages still advances the generation. `accepted_ram` exposes the committed generation, changed page count and full reconstructed bytes. Bind the stream, sequence and contents to an independently authenticated manifest before acknowledging a generation. The [single-guest restart test](../tests/qemu/coresan.md#ram-frames-across-a-coresan-restart) checks recovery of these bytes from a real CoreSAN service.

For component tests, distinguish a frame accepted into local RAM from a verified register import and from a durable replica acknowledgement. Read the registers back on every parked vCPU for the same frame and target instance. Discard the local observation after a stop, replacement or change of pause. If a quorum check fails or is interrupted, invalidate pending acknowledgements for that attempt. Recheck authority before activating a newly reserved attempt.

The [HA verifier](../apps/vmm-cluster/src/engine/ha/fencing.rs) uses one absolute deadline for the entire attempt. The first writer lease or fence to expire sets that deadline. CoreSAN replica checks, quorum readback, provisioning, the activation reply and host status reads all consume the remaining time. At expiry the controller stops waiting. The target may still have acted on an earlier request. If activation was dispatched, preserve the review hold and inspect the target before taking any further action. A reply received at or after the deadline cannot validate a disk, and the same permit cannot be reused for another disk or an activation.

## Diagnosing a blocked move

Before contacting the target, the remote cold migration path reads the source status. It requires a defined, stopped VM, a clear fence and explicit evidence that no writer handoff is pending. A confirmed running source with clear writer state leaves ownership in place and the request fails without a power command. Missing or contradictory observations require review. The generic power endpoint cannot bind a stop or start to a specific VM generation. This check grants no CoreSAN transfer authority.

After a successful source check, the controller reads the destination host inventory and then the destination agent’s status for that VM. The agent must identify the expected node and VM, report an undefined VM with an absent runtime, a clear fence and an explicitly idle writer handoff. An ambiguous destination keeps the review hold in place after the operation lock is released. Check both inventories and the writer record before resolving the hold. The controller leaves the owner unchanged and sends no mutation request to either host on this path.

The HA status field `activation_review` records uncertain RAM activation independently of an orphaned restart reservation. When both warnings are present, reconcile both before another attempt.

After a lost response the portal keeps a per-VM warning across manual and DRS navigation. Reloading or signing in again clears that local state. Before another manual move or DRS approval the portal [reads the controller diagnosis](../apps/vmm-ui/src/api/migrationCheck.ts). Only the controller's specific empty-history response establishes that no cold migration is recorded. If prior history exists, missing writer observations on either side keep a retry blocked. Older agents may lack these observations.

The controller checks active operations, orphaned writer reservations and incomplete migration journals. Heartbeat updates use the same SQLite transaction as those checks. A historical completed task with a stop intent and no verified CoreSAN CLOSE remains on hold. Preserve the journal and reconcile the writer independently.

The portal shows two independent reasons to keep a VM on hold. Follow the VM link to review the current HA policy and migration journal. A completed task, an acknowledged alarm or a changed host inventory cannot establish the state of a writer.

| Observation | Operator check |
|---|---|
| CoreSAN handover unresolved | Match each source slot to its last successful FLUSH and CLOSE. Check source revocation and the destination generation independently. |
| Activation uncertain | Inspect both hosts and the authoritative writer record. Ownership can change before a start request is sent. Keep both start paths closed until reconciled. |
| Destination definition missing | Compare the last installation acknowledgement with the current destination inventory. Preserve the journal and the source. |
| Destination start unconfirmed | Check the target runtime, boot identity and agent response. An absent process cannot tell you whether the controller sent a request. |

When both holds appear, resolve each separately. If a host is unreachable, keep the evidence unknown. A local controller restart cannot settle a cross-host ownership question.

## Release evidence

| Check | What to verify |
|---|---|
| Unit and integration tests | `cargo test -j 3 -p libcorevm -p vmm-server -p vmm-cluster -p vmm-san -p vmm-appliance`. Record ignored hardware tests separately. |
| Single guest | Run a component build with [the isolated Debian runner](../tests/qemu/single.md). Record the accelerator and the guest-side assertions. |
| Portal | In `apps/vmm-ui` run `npm ci`, `npm run build` and `npm run test:portal`. Exercise desktop, narrow viewports, keyboard, errors, empty states, optional guidance and the direct path. Fixtures test UI behavior only. |
| Appliance | Use `tools/build-iso.sh --no-bump` in an isolated build tree. Require both the BIOS and UEFI paths and a boot from the installed disk. A GRUB menu alone is insufficient. |
| Cluster | Use `tests/qemu/lab.py --accel kvm --iso <image>` for a boot from installed disks. The test probes APIs through a separate Ethernet hub to keep guest traffic away from the forwarding adapter. Require both nodes registered, network connectivity and correct inventory after restart. |
| CoreSAN | Run the [two-node replication test](../tests/qemu/coresan.md). Verify the independent target read, the receipt and cleanup. Repeat with a controlled interruption of the guest link. |
| Migration | Use a replicated CoreSAN volume. Record source and target identity, guest boot ID, an in-memory marker, disk consistency, downtime and the state of both writers. Repeat with Debian and licensed Windows 11 media on native CoreVM. |
| Fault injection | Exercise lost acknowledgements, stale heartbeats, process restart, storage errors, a network partition and recovery. Confirm only one running writer. |

### Isolated appliance registration and restart

The [appliance builder](../tools/build-iso.sh) prepares a Debian root filesystem and a separate live installer. Run it in an isolated source copy. A first build resolves dependencies if the workspace lockfile is absent. Archive the resulting lockfile with the ISO, checksum and source revision. To reproduce the dependency selection, supply that lockfile and pass `--no-bump`. The [appliance guide](../apps/vmm-appliance/README.md) describes the limited BIOS staging retry and the separate guest firmware checks.

The installer marks the empty CoreSAN directory on a fresh target before enabling services. On first boot the unit waits for the data mount, checks the local management socket and status API, and runs `confirm-san` to validate the stored node identity. A failed service can leave local administration available. Check the service journal and the configured data mount before recovery. Never fabricate a marker or replace a stored identity to make registration pass.

Use one exclusive lab window. The [QEMU runner](../tests/qemu/lab.py) installs two servers and one controller sequentially on temporary disks. It then boots the three installed kernels together on a private LAN. Choose a new metrics path for each run. These commands exercise serial boot with no host network.

```sh
python3 -B tests/qemu/lab.py --accel kvm --iso "$ISO" --no-slirp --reboot-host --metrics "$METRICS"
python3 -B tests/qemu/iso_metrics.py --require-accel kvm --require-scenario iso_reboot "$METRICS"
```

Check the metrics even on failure. Separate the installer exit, serial login, local CoreSAN identity, controller registration, fresh heartbeats and final cleanup. A failed serial frame leaves the identity unknown. A successful restart requires a new boot ID and the same persistent CoreSAN identity. Add `--check-san-inventory` to both commands for an explicit comparison. Empty inventories can agree without proving disk I/O. Run the independent CoreSAN readback separately. The serial path loads the kernel directly and leaves the installed bootloader, BIOS and UEFI checks open.

Keep a record of the exact source revision and local changes in the tested ISO. A passing result from an earlier build cannot qualify a later one.

If the run stops after the CoreSAN checks, inspect `registration_progress` in the final metrics record. A successful `host_reboot` and an `unobserved` registration mean the controller has yet to confirm the restarted host. A failed `registered_after` identifies an attempted check on that host. In both cases the restart test remains incomplete. Confirm cleanup before scheduling a new run. Keep each run's metrics separate.

## Consumer GPUs and CoreVM vGPU

Server-owned workers must emit a [complete per-session budget group](../libs/libcorevm/src/gpu/booking/strict.rs) before each aggregate booking. The pool compares each initial time share and VRAM allocation against the host plan. An aggregate-only worker cannot supply release evidence. Retain the prior connection's limits across reconnects and check each final release against its own generation. A final total cannot prove the order of intermediate updates.

The [update tracker](../libs/libcorevm/src/gpu/booking/update_order.rs) accepts one pending change per controlled worker. It waits for the matching open connection. An unchanged budget consumes no ordinal or socket reply. The worker emits the target marker, all session rows and the booking under one stderr lock. The broker compares process, VM, start and connection generations and both requested limits. Only a matching group and a successful CVB1 reply advance the host ledger. Either may arrive first. Waiting for OPEN, writing the request, reading the reply and receiving the group share an absolute deadline. An explicit rejection with no observed change preserves the previous allocation. A missing group, conflicting marker or unconfirmed reply leaves the card reserved until reconciliation. No host ledger lock spans a socket operation or a wait for the pipe.

The Linux [worker supervisor](../apps/vmm-server/src/vm/gpu_worker.rs) reads the original stderr pipe of one child and waits for that child to exit. The caller supplies the host, PCI address, inventory generation, worker generation, pool ceilings and expected session keys before launch. A reconnect changes the session generation. An open, finish and matching release must arrive for every expected session. A sequence gap, truncated record, unmatched release or unsuccessful process exit leaves the plan unresolved. The last booking is historical even after a clean exit.

The optional [CVB1 control connection](../apps/vmm-server/src/vm/gpu_worker/control.rs) must belong to the same child PID and effective user. Start it with a listener in a private directory. The supervisor reads telemetry concurrently with control replies. It checks each update against the launch keys and records confirmed limits separately for each session. A rejected change retains the previous limits. Missing or malformed acknowledgements retire the connection and leave the full plan unresolved. Final reports must match the last confirmed changes.

If session data is incomplete or contradictory, the observer interrupts the control socket before draining stderr. It holds a weak shutdown handle with no read or write access. Once the control callback returns, the supervisor allows one second for its child to exit, then terminates and reaps that child if necessary. Even a clean exit after this failure leaves the card reserved.

The [host worker pool](../apps/vmm-server/src/vm/gpu_worker/pool.rs) serializes reservations and confirmed CVB1 updates in one in-memory ledger per host. A card has one worker owner. The supervisor releases the lock before starting the process or waiting for the socket. Each confirmed update replaces one VM's allocation. A missing reply, conflicting report or uncertain launch keeps the reservation. A process restart requires reconciliation with existing workers before constructing a new pool.

Before sending a budget change, the supervisor projects the new total for the card with the other VMs’ reservations included. Exceeding either host ceiling leaves the socket and acknowledgement sequence untouched. For example, with 40% and 2 GiB assigned to a second VM on a host limited to 70% and 5 GiB, the first VM can use up to 30% and 3 GiB. The two limits can be changed independently.

On recovery the supervisor compares two trusted inputs from the same inventory. One lists every outstanding worker binding and the confirmed budget of each authorized session, including its connection generation. The other supplies the original plans, ordered acknowledgements, recorded totals and uncertainty flags. A matching card total can hide a swap between two VMs, so the per-session checkpoint must be independent of the replay data. The [ledger](../libs/libcorevm/src/gpu/booking/ledger.rs) replays each plan before the pool admits a new owner. A missing or duplicate binding blocks construction. Recovered plans hold their cards and accept no control updates. The caller must establish that both inputs are complete. An unavailable record source must never become an empty list.

The CVB1 supervisor is tested with a CPU worker. Keep reservations until the controller reconciles the current generation and per-VM limits. Durable recovery of the CVB1 control stream remains a separate requirement from the host-local startup path below.

### Assign a shared GPU

Administrators read and replace one policy per PCI function through `GET` and `PUT` on `/api/system/gpus/{bdf}/allocation` or the cluster proxy `/api/hosts/{id}/gpus/{bdf}/allocation`. Use the latest returned revision and the IDs from the VM list. For example, two VMs can share the card on demand with vDRS.

```json
{"revision":7,"policy":{"mode":"vdrs","vm_ids":["vm-a","vm-b"]}}
```

In vDRS mode, list 1–32 members without individual quotas. In `fixed` mode, supply `assignments` with independent `time_percent` and `vram_bytes` fields per `vm_id`. Budget validation checks both totals. Use `{"mode":"off"}` as the policy to remove the assignment. A revision conflict or an in-use pool returns 409. Invalid budgets return 422. Read the current policy again before retrying.

The [Linux broker](../apps/vmm-server/src/vm/allocation/broker.rs) attaches a private VirtIO channel at VM startup, with one shared worker per card. The saved VM configuration stays intact. A saved policy can be pending until a member connects. Active sessions are reported separately. Stop members before replacing an active policy and remove the host-local assignment before migration. Install the worker alongside `vmm-server`. The Vulkan loader also needs a working device driver on the host.

For vDRS, runtime `time_percent` reports a relative share of recorded GPU time among connected members. The shared capacity appears on each session and must be counted only once. The worker releases the logical buffer charge after readback. Neither fixed budgets nor observed shares promise compute throughput or physical VRAM isolation. CVG1 currently demonstrates the tile operation below. Full guest desktop acceleration remains open.

### Checking GPU assignments before a move

The managed host exposes an authenticated, read-only [assignment snapshot](../apps/vmm-server/src/agent/gpu_assignment.rs) at `GET /agent/vms/{id}/gpu-assignment?cluster_id=C&host_id=H&role=source`. Use `role=target` at the destination. Verify the returned cluster, host, VM and role for each response. A source must know the VM. A destination can explicitly report `defined=false` before receiving a VM definition.

Compare the complete ordered list of PCI addresses and policy revisions on each host across observations. An unchanged maximum revision can hide a change on another card. Treat missing, inconsistent or changed evidence as inconclusive. An assignment in either fixed or vDRS mode requires separate device handling. Even two unassigned observations describe saved policies only. They cannot establish runtime quiescence, continuity of the source boot or permission to activate a CoreSAN writer.

### Renderer validation

CoreVM vGPU targets hardware with a host Vulkan driver, including consumer cards. The guest sends work to a host renderer. The host keeps its display driver. The experimental [worker](../apps/vmm-vgpu/src/main.rs) accepts one fixed-length operation over standard input. The [Debian lab](../tests/qemu/vgpu.py) bridges a private VirtIO serial port to the worker. A request contains the four ASCII bytes `CVG1` followed by a 64 × 64 RGBA8 tile in row order. The worker inverts RGB on the selected GPU, preserves alpha and returns the raw tile. The guest cannot supply executable shader code. The lab checks every channel on the host and compares the SHA-256 digest computed inside Debian.

Run from the root with the Debian nocloud image described in the QEMU lab. Use the exact Vulkan adapter name. Software adapters and ambiguous names are rejected.

```sh
CARGO_TARGET_DIR="$PWD/target" cargo build --manifest-path apps/vmm-vgpu/Cargo.toml -j 2
python3 -B tests/qemu/vgpu.py --adapter 'NVIDIA GeForce RTX 5090'
```

The example registers a weight of 20 and a logical buffer budget of 4 GiB. The [scheduler](../libs/libcorevm/src/gpu/scheduler.rs) accounts for measured GPU time and explicit buffer bytes. A runnable client can use spare cycles. The single-request lab cannot demonstrate contention or enforce a hardware partition. Driver allocations, compilation and transfers fall outside these counters. The worker requires Vulkan timestamps. The persistent worker supports independent per-session GPU time and memory settings. In weighted mode a session can use idle time. In cap mode a cooldown follows each measured dispatch. A single in-flight dispatch can exceed the requested share during a short interval. Neither mode controls other processes on the physical GPU. A general guest graphics driver, native VM display acceleration and transparent CUDA compatibility are still open.

For a host-only test of two clients, run `python3 apps/vmm-vgpu/measure.py --worker target/debug/vmm-vgpu --adapter 'NVIDIA GeForce RTX 5090'` after the build above. The clients use distinct private Unix sockets. This measures a fixed operation on synthetic input. Validate real guest isolation, memory pressure and scheduling under sustained load separately. The [native VirtIO GPU transport](../libs/libcorevm/src/devices/virtio_gpu/cvg1.rs) needs an attached backend and a compatible guest client. Its device tests and the Debian serial test cover different paths.

On the Linux backend the emulated GPU uses a dedicated IOAPIC input at GSI 16. The PCI interrupt pin, ACPI routing table and KVM interrupt injection must agree even when firmware writes a legacy line hint. The [diskless Debian KVM test](../tests/qemu/cvg1.md) verified the native driver, queue, challenge, two full frames and a clean disconnect using a CPU responder. This establishes guest transport. Testing the combined guest and physical renderer still requires a separate run.

The same native Debian guest also passed with a separate [CPU test worker](../apps/vmm-vgpu/src/worker/tests/native.rs). The broker checks the child PID and a fresh challenge before exposing the session. The guest verifies two 64 × 64 RGBA frames. The parent requires the matching VM and launch generation, three delivered requests including the challenge, a clean EOF and zero bytes left in the pool. The worker uses synthetic service times. This run measures neither physical VRAM usage nor GPU throughput.

The [budget planner](../apps/vmm-ui/src/components/VgpuPlanner.tsx) keeps the requested time percentage and VRAM bytes for each VM when switching cards. Review the selected host and PCI address even for cards with the same model name. The balance compares the draft with 100% scheduled time and the selected card's reported capacity. Resolve time and memory conflicts separately. Reporting live capacity would also require a verified mapping to the physical device, the worker generation and all outstanding reservations, including those from previous workers whose shutdown is still unconfirmed.

Administrators can plan a complete CVG1 pool on one card with `POST /api/system/gpus/check` or `POST /api/hosts/{id}/gpus/check`. For example, two sessions can split GPU time and memory in different proportions.

```json
{"mode":"corevm_vgpu","bdf":"0000:01:00.0","assignments":[
  {"vm_id":"a","time_percent":35,"vram_bytes":4294967296},
  {"vm_id":"b","time_percent":65,"vram_bytes":2147483648}
]}
```

The check returns `planning_only`, `blockers`, `total_time_percent` and `total_vram_bytes`. Submit 1–32 distinct VM labels. Each proposed session needs 1–100 percent of GPU time and at least 32,800 bytes for the current CVG1 operation. Time shares must sum to at most 100. The memory ceiling comes from inventory. Unknown capacity blocks the plan. A byte total beyond the unsigned 64-bit range saturates and reports overbooking. This calculation ignores existing reservations, driver overhead and other processes. It cannot grant an allocation, prove driver support or guarantee compute throughput. The worker must check its own available pool again at admission.

Hardware assignment has a separate diagnostic path. Administrators can inspect `GET /api/system/gpus` on a standalone server or `GET /api/hosts/{id}/gpus` on the cluster. Append `/check` and POST a request to examine exclusive assignment or a mediated hardware profile. The following example asks about a provider profile.

```json
{"mode":"shared","bdf":"0000:01:00.0","profile":"","compute_percent":20,"vram_bytes":4294967296}
```

The response lists blockers and makes no reservation. Missing provider profiles have no bearing on the CoreVM renderer. Exclusive PCI assignment requires a viable isolated IOMMU group, ownership of all functions, DMA mappings, interrupts and device reset. The current diagnostics never rebind a driver. Block migration and RAM takeover for a bound GPU until device state, in-flight work and destination capacity can be transferred consistently.
