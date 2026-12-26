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

## Who may change a VM?

[VmOperation](../apps/vmm-cluster/src/operations.rs) reserves one VM per controller process before the caller reads placement. The guard spans the network request. No SQLite mutex is held during the await. Dropping the guard releases the local reservation. Active or unresolved migration and HA records continue to block operations after restart. A second controller would require distributed coordination and enforced writer fencing.

Heartbeat reports update only VMs assigned to the reporting host. Reconciliation checks ownership under the same reservation. A database lookup failure cannot justify stopping an unknown VM. An unresolved handover requires inspection of both agents, the task history and the actual storage writer. Do not clear the row or boot a second copy to make the dashboard green.

## Moving a VM

The [migration service](../apps/vmm-cluster/src/services/migration.rs) implements **cold** migration. Manual requests, maintenance and DRS share admission checks. Every image must be accessible at both endpoints. A shared mount unrelated to the VM proves nothing. Expect downtime. Inspect the returned task ID via `GET /api/tasks/{id}`, including when the task has left the recent list.

Before retrying a failed move, determine which agent can still start the VM. For `needs_review`, preserve both copies and identify the authoritative disk writer and registered owner first. A lost response after a start request can mean a running guest. The legacy direct disk upload has incompatible sender and receiver semantics and is disabled.

## Storage and failure semantics

A successful CoreSAN WRITE can refer to buffered data. An explicit FLUSH must receive a valid success reply. A failed flush must remain observable at AHCI completion. A local flush acknowledgement cannot prove that another node has a durable generation. Repaired chunks must be checked against authoritative metadata before promotion. Zero-fill is appropriate only for unwritten extents. Corruption and unavailable written data must remain distinguishable from holes.

Loss of heartbeats identifies a suspected failure. Restart HA boots a guest from disk and loses volatile state. A partition can leave the old writer operational. Do not rely on heartbeat loss for exclusion. The admin policy endpoint `GET /api/vms/{id}/ha` reports blockers. A request to change policy uses PUT and a mode of `off`, `restart` or `ram_mirror`. Rejection must preserve the previous setting.

**RAM takeover remains unavailable** until the following are enforced together.

1. Every writable device maps to a verified CoreSAN volume and file. Check every slot and the current VM configuration.
2. Quorum and source fencing establish a single, time-limited writer epoch at the destination.
3. All disk generations are durable on the destination and match one checkpoint manifest.
4. The destination validates the complete RAM sequence, CPU model and registers, devices, clocks and queued I/O while paused.
5. Ownership commits once. A missing acknowledgement requires reconciliation before either host resumes.

A RAM-only restore or a successful QEMU transfer does not meet these criteria. Never silently replace a requested memory takeover with a reboot.

## Release evidence

| Check | What to verify |
|---|---|
| Unit and integration tests | `cargo test -j 3 -p libcorevm -p vmm-server -p vmm-cluster -p vmm-san -p vmm-appliance`. Record ignored hardware tests separately. |
| Portal | In `apps/vmm-ui` run `npm ci`, `npm run build` and `npm run test:portal`. Exercise desktop, narrow viewports, keyboard, errors, empty states, optional guidance and the direct path. Fixtures test UI behavior only. |
| Appliance | Use `tools/build-iso.sh --no-bump` in an isolated build tree. Require both the BIOS and UEFI paths and a boot from the installed disk. A GRUB menu alone is insufficient. |
| Cluster | Use `tests/qemu/lab.py --accel kvm --iso <image>` with the Debian probe image. Require both nodes registered, network connectivity and correct inventory after restart. |
| Migration | Record source and target identity, guest boot ID, an in-memory marker, disk consistency, downtime and the state of both writers. Repeat with Debian and licensed Windows 11 media on native CoreVM. |
| Fault injection | Exercise lost acknowledgements, stale heartbeats, process restart, storage errors, a network partition and recovery. Confirm only one running writer. |

Keep a record of the exact source revision and local changes in the tested ISO. A passing result from an earlier build cannot qualify a later one.
