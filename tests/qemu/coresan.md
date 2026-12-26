# CoreSAN replication in two disposable guests

This test exercises CoreSAN on two Debian nodes. It uses a private QEMU link between the two guests, a read-only tool archive and temporary overlays. No physical disk is claimed. Neither a cluster controller nor a nested workload VM participates.

Reserve the lab with the coordinator first. The helper takes the exclusive `dist/qemu-lab/cluster.lock` and publishes both guests to the [test viewer](../../tools/test-live/README.md). If another test holds the lock, defer the run. Never replace or delete the lock. Other tests may run at most one guest per thread.

Use a prepared Debian 12 NoCloud image at `dist/debian-12-nocloud-amd64.qcow2`. Build the service and run the test from the repository root on the Linux lab host. The helper requires KVM access, a C compiler with static libc, QEMU, the host loader and libfuse3. Use a new metrics file for each run.

```sh
cargo build --offline -p vmm-san -j 2
mkdir -p dist/qemu-lab/QEMU
run="dist/qemu-lab/QEMU/coresan-$(date -u +%Y%m%dT%H%M%SZ).jsonl"
python3 -B tests/qemu/lab.py --accel kvm --coresan target/debug/vmm-san --metrics "$run" &&
  python3 -B tests/qemu/iso_metrics.py "$run"
```

Record the source revision, service SHA-256, run ID and metrics path. Check the final cleanup event. The evidence covers these operations.

1. Establish two distinct CoreSAN node IDs and peer membership.
2. Open one image through the source Unix socket. Write across the boundary between two 4096-byte chunks, flush and read back.
3. Match the open session, file instance and flush ID to the source process. Confirm a replica and recheck the same manifest at the target.
4. Close the source before opening the target. Independently compare file ID, size, payload and the preceding unwritten byte.
5. Stop both daemons and remove both test guests and overlays.

## Controlled fault scenarios

Choose **one** option per separate run, always using a fresh metrics filename. Pass the corresponding scenario to the verifier, for example `python3 -B tests/qemu/iso_metrics.py --require-accel kvm --require-scenario before_put "$run"`.

| Option | Scenario | Evidence |
|---|---|---|
| `--interrupt-link` | `after_close` | The private NIC goes down after both disk sessions close. Check carrier loss, HTTP unavailability, restoration and peer state. |
| `--interrupt-before-put` | `before_put` | Disconnect before WRITE. The source must retain both pending chunks and refuse confirmation during the outage. After reconnection verify the same FLUSH, both synced chunks and an independent read on the target. |
| `--restart-target` | `restart_target` | Replace a receipt, close the source and restart the target daemon using its existing data. The process ID must change while the node ID stays the same. Only the current receipt should verify. Reject the old receipt and a different volume. |

These checks cover transport interruption and a controlled service restart. Physical power loss and a partition while a VM holds the writer lease need separate evidence.

A successful replication report keeps migration and high availability blocked. Those require runtime evidence for each VM slot, a verified target generation and exclusive writer handoff. RAM takeover also needs the complete paused VM state, quorum and fencing. See the [architecture and acceptance criteria](../../docs/architecture.md).
