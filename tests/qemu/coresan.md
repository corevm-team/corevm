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

### Verify the current receipt with the Linux agent

For a coordinated two-node run, the optional agent check exercises the [target reader](../../apps/vmm-server/src/agent/coresan_open.rs) after the CoreSAN service restarts. Build the Linux test executable from the same checkout as the service. Run the following in Bash from the repository root with the same lab reservation and image as above.

```bash
set -euo pipefail
cargo build --offline -p vmm-san -j 1
agent=$(cargo test --offline -p vmm-server --bin vmm-server --no-run -j 1 --message-format=json |
  python3 -c 'import json, sys
paths = {m["executable"] for m in map(json.loads, sys.stdin)
         if m.get("executable") and m["target"]["name"] == "vmm-server" and m["profile"]["test"]}
if len(paths) != 1:
    sys.exit("Expected one Linux agent test executable")
print(paths.pop())')
"$agent" --exact agent::open_guest::guest_coresan_verify --ignored --list |
  grep -Fx 'agent::open_guest::guest_coresan_verify: test'
mkdir -p dist/qemu-lab/QEMU
run="dist/qemu-lab/QEMU/agent-$(date -u +%Y%m%dT%H%M%SZ).jsonl"
python3 -B tests/qemu/lab.py --accel kvm --coresan "${CARGO_TARGET_DIR:-target}/debug/vmm-san" \
  --restart-target --coresan-agent "$agent" --metrics "$run"
python3 -B tests/qemu/iso_metrics.py --require-accel kvm --require-scenario restart_target_agent "$run"
```

Only the isolated target guest binds the test service to both loopback and its private link. The agent always contacts loopback. The lab checks both executable hashes, rejects the superseded receipt and a foreign volume, and verifies the current receipt again before opening the target disk. Require the single `AGENT_VERIFY_OK slots=1` marker in the agent phase, independent target readback, both service stops and successful cleanup. This scenario covers one replicated image. It cannot prove exclusive ownership or safe activation of a VM.

### Verify two disks across a target service restart

For a two-disk run, use the build steps above through the creation of the output directory. Reserve the lab for one exclusive run and use a new metrics file. Both Debian guests use disposable overlays and a private link. Both services must be reachable over loopback inside their own guest.

```bash
for role in source target; do
  name="agent::open_guest::guest_coresan_pair_$role"
  "$agent" --exact "$name" --ignored --list | grep -Fx "$name: test"
done
run="dist/qemu-lab/QEMU/pair-$(date -u +%Y%m%dT%H%M%SZ).jsonl"
agent_sha=$(sha256sum "$agent" | cut -d' ' -f1)
san_sha=$(sha256sum "${CARGO_TARGET_DIR:-target}/debug/vmm-san" | cut -d' ' -f1)
python3 -B tests/qemu/lab.py --accel kvm --coresan "${CARGO_TARGET_DIR:-target}/debug/vmm-san" \
  --restart-target --coresan-agent "$agent" --coresan-pair --metrics "$run"
python3 -B tests/qemu/iso_metrics.py --require-accel kvm --require-scenario restart_target_local_identity \
  --require-pair-sha256 "$agent_sha" "$san_sha" "$run"
```

Keep both expected hashes with the build records for later verification. Derive them directly from the binaries before launching the guests. Copying the hashes from the run log would discard this independent check. The verifier expects the agent test binary first and the CoreSAN service second.

One source agent writes distinct data across a 4 KiB boundary on `Disk(0)` and `Disk(2)` in the same volume. The lab checks both OPEN sessions and collects two baseline receipts for one preflight checkpoint. It signals the writer through `drain.go` to flush both disks again. The writer and the lab independently read the updated OPENs. Both sessions must stay the same and all four FLUSH IDs must be distinct, even for unchanged data.

The lab then signals the writer once through `confirm.go`. The process checks both OPENs again and requests both receipts from its local CoreSAN service at a new common checkpoint. It publishes `confirmed.json` atomically only after both requests succeed. A partial confirmation aborts the test. Do not retry that checkpoint. Older `restart_target_confirm` runs lack the second FLUSH.

The `agent_confirm` phase records the two ordered receipt digests. The same digests must recur in `new_checkpoint` and `restart_verify`. The four HTTP responses in `new_checkpoint` cover two target VERIFYs and two source OPEN checks. The lab then requires a confirmed CLOSE on each connection. After the target service restarts and regains quorum, both superseded receipts must yield HTTP 409. The target agent verifies the complete current set before opening either file and compares both contents. Older `restart_target_pair` logs only prove confirmation through the lab harness.

Each guest creates a private directory at `/run/vmm-san`. The target agent reads the new and previous service PIDs from the local supervisor files. Before and after VERIFY, it checks the peer credentials and retrieves both file identities and logical sizes with one local Inspect request per observation. Both observations must agree with the reserved disks before the first OPEN. The earlier `restart_target_drain` scenario only checked the supplied bindings and receipts.

Require both `AGENT_PAIR_SOURCE_OK slots=2` and `AGENT_PAIR_TARGET_LOCAL_IDENTITY_V1_OK slots=2`, the ordered per-slot digests, both service stops and successful cleanup. This scenario checks replication and the agent's read path. It leaves the source writer's authority unchanged. VM migration and RAM takeover remain blocked.

### Verify two separate CoreSAN volumes

Use the preceding build instructions for the agent test binary and CoreSAN service. Reserve the lab with the coordinator for this one cluster test. The existing lab helper acquires the exclusive lock, creates two fresh Debian overlays and connects them through a private QEMU link. The following commands run from the repository root in Bash. Keep the separately recorded UUIDs and binary hashes with the build records.

```bash
set -euo pipefail
out=$(mktemp -d dist/qemu-lab/QEMU/volumes.XXXXXXXX)
service="${CARGO_TARGET_DIR:-target}/debug/vmm-san"
python3 -c 'import uuid; print(uuid.uuid4(), uuid.uuid4())' >"$out/volumes"
read -r a b <"$out/volumes"
sha256sum "$agent" "$service" >"$out/binaries.sha256"
agent_sha=$(awk 'NR==1 {print $1}' "$out/binaries.sha256")
san_sha=$(awk 'NR==2 {print $1}' "$out/binaries.sha256")
python3 -B tests/qemu/lab.py --accel kvm --coresan "$service" --restart-target \
  --coresan-agent "$agent" --coresan-pair --coresan-volumes "$a" "$b" --metrics "$out/run.jsonl"
sha256sum -c "$out/binaries.sha256"
python3 -B tests/qemu/iso_metrics.py "$out/run.jsonl" --require-accel kvm \
  --require-scenario restart_target_volumes --require-volumes "$a" "$b" \
  --require-pair-sha256 "$agent_sha" "$san_sha"
```

Volume A holds `Disk(0)/probe.raw` and volume B holds `Disk(2)/second.raw`. Each node creates two separate chunk directories. The two files share one final checkpoint. Both target listeners must return after the service restart. The guest agent checks the local metadata for both files before and after VERIFY, reads the bytes through each volume socket, and confirms both CLOSEs before publishing its observed IDs.

Require the markers `AGENT_PAIR_SOURCE_VOLUMES_V1_OK slots=2` and `AGENT_PAIR_TARGET_VOLUMES_V1_OK slots=2`, ordered volume and file digests at both ends, two service stops and successful cleanup. Reversing the original UUIDs must fail offline verification. Previous single-volume logs remain valid only for their own scenario. The two-volume run leaves migration and HA blocked.

## AHCI reset during a CoreSAN read

The [guest test](../../libs/libcorevm/src/devices/ahci/coresan_reset.rs) writes two different sectors across a chunk boundary and flushes them. A local relay holds the first read reply from the real service until after controller reset and slot reuse. The test checks guest memory, completion state and interrupt delivery before accepting the second read and confirming CLOSE. All data lives in one disposable Debian guest. This exercises the AHCI device model inside the guest, without a nested VM or a cluster.

Run only in an available single-guest slot. Use the thread name that owns the test. The example uses Allgemein. Start at the repository root with the prepared Debian nocloud image, the Linux toolchains, cached Cargo dependencies, GCC and SQLite headers. Build from one clean revision. Keep both host programs and guest files in a fresh directory.

```bash
set -eo pipefail
d=$(mktemp -d "$PWD/dist/ahci-reset.XXXXXXXX")
lib=/usr/lib/x86_64-linux-gnu
mkdir "$d/libcorevm"
cp -r libs/libcorevm/{Cargo.toml,build.rs,src,bios} "$d/libcorevm/"
cp -r libs/stubs "$d/"
printf '\n[workspace]\n' >>"$d/libcorevm/Cargo.toml"
cargo +stable test --offline --manifest-path "$d/libcorevm/Cargo.toml" \
    --no-default-features --features linux --lib -j1 --no-run --message-format=json >"$d/test-build.jsonl"
bin=$(python3 -c 'import json,sys
paths = [m["executable"] for m in map(json.loads, sys.stdin) if m.get("executable")]
if len(paths) != 1: sys.exit("Expected one Linux test binary")
print(paths[0])' <"$d/test-build.jsonl")
strip -o "$d/hv-tests" "$bin"
cargo build --offline -p vmm-san -j1 --target-dir "$d/service"
strip -o "$d/vmm-san" "$d/service/debug/vmm-san"
cc -O2 -Wall -Wextra -Werror tests/qemu/ahci_reset_fixture.c -l:libsqlite3.so.0 -o "$d/prepare"
cp -L "$lib/libsqlite3.so.0" "$d/libsqlite3.so.0"
python3 -B tests/qemu/single.py --thread Allgemein --accel kvm --timeout 100 \
    tests/qemu/ahci_reset_guest.sh "$d"/{prepare,vmm-san,libsqlite3.so.0,hv-tests} \
    "$(readlink -f "$lib/libfuse3.so.4")" "$lib"/{libgcc_s.so.1,libm.so.6,libc.so.6,ld-linux-x86-64.so.2}
```

If the system lacks SQLite headers, add the include directory from the matching cached `libsqlite3-sys` source to the compiler command. The guest script checks that the payload is read-only and only loopback is present. Require exit status zero, one successful test and the marker `held=1 stale_dma=0 stale_irq=0 completed=1 close=1`. A stale write already sent to storage requires separate reconciliation.

## RAM frames across a CoreSAN restart

Use the single-guest procedure above with a fresh directory. Name the stripped Linux test binary `ram-tests` and supply that file in place of `hv-tests`. The two names select different tests in the same guest helper. Use the fixture compiled from the same revision.

```sh
strip -o "$d/ram-tests" "$bin"
python3 -B tests/qemu/single.py --thread Allgemein --accel kvm --timeout 100 \
    tests/qemu/ahci_reset_guest.sh "$d"/{prepare,vmm-san,libsqlite3.so.0,ram-tests} \
    "$(readlink -f "$lib/libfuse3.so.4")" "$lib"/{libgcc_s.so.1,libm.so.6,libc.so.6,ld-linux-x86-64.so.2}
```

The [test](../../libs/libcorevm/src/checkpoint/coresan_guest.rs) writes a three-page CVRAM baseline, zeros one page, changes the final byte, then sends an unchanged generation. Each unaligned frame crosses a CoreSAN chunk boundary or follows a frame that does. The writer flushes each frame and confirms CLOSE. After a clean daemon restart on the guest's disposable storage, a separate process reads the frames through a fresh socket. It compares all bytes to independently generated expectations and verifies predecessor generations, truncated input and replay rejection.

Require both `CoreSAN RAM write frames=4 pages=3,1,1,0 close=1` and `CoreSAN RAM read frames=4 pages=3,1,1,0 close=1`, exit zero and guest cleanup. This covers one daemon restart with synthetic memory contents. A running workload, abrupt power loss, remote durability and writer fencing require separate tests.

## AHCI FLUSH and CLOSE across a service failure

Use the single-guest procedure above with `barrier-tests` as the sole test executable name. The monitor distinguishes this test from the RAM restart and AHCI reset. Recompile the fixture for this revision.

```sh
strip -o "$d/barrier-tests" "$bin"
python3 -B tests/qemu/single.py --thread Allgemein --accel kvm --timeout 100 \
    tests/qemu/ahci_reset_guest.sh "$d"/{prepare,vmm-san,libsqlite3.so.0,barrier-tests} \
    "$(readlink -f "$lib/libfuse3.so.4")" "$lib"/{libgcc_s.so.1,libm.so.6,libc.so.6,ld-linux-x86-64.so.2}
```

The [device test](../../libs/libcorevm/src/devices/ahci/binding.rs) verifies an unaligned write, dirty-cache drain, readback after reopening and rejection of a stale plan. It exercises both ATA and ATAPI sessions. The guest stops its private daemon after FLUSH and before CLOSE. The sealed pair must report an unconfirmed close and detach both backends. A separate port must fail its next FLUSH before sealing. Require one passing `guest_coresan_ahci_binding`, the guest's `service-ended` check and a clean exit.

The guest tests the AHCI model with a live local CoreSAN data path. The confirmation and seal callbacks are test inputs. A native paused VM, a replicated grant and the cluster's ownership transaction each need their own evidence.

## Observing two open disks from the agent

The [agent test](../../apps/vmm-server/src/agent/open_guest.rs) and both disk clients share a process in a disposable Debian guest. The [guest script](agent_open_guest.sh) starts one private CoreSAN service, creates two empty files and passes the local connection parameters directly to the test process. Run the script only through the single-guest helper. It uses the guest's standard CoreSAN socket directory.

From the workspace root, use a matching Linux build of both packages and an available single-guest slot. The example uses the Allgemein slot and the prepared Debian nocloud image.

```bash
set -eo pipefail
d=$(mktemp -d "$PWD/dist/agent-open.XXXXXXXX")
lib=/usr/lib/x86_64-linux-gnu
cargo build --offline -j1 -p vmm-san --target-dir "$d/build"
cargo test --offline -j1 -p vmm-server --bin vmm-server --no-run \
    --target-dir "$d/build" --message-format=json >"$d/tests.jsonl"
bin=$(python3 -c 'import json,sys
paths = [m["executable"] for m in map(json.loads, sys.stdin)
         if m.get("executable") and m["target"]["name"] == "vmm-server"]
if len(paths) != 1: sys.exit("Expected one agent test binary")
print(paths[0])' <"$d/tests.jsonl")
strip -o "$d/agent-open-tests" "$bin"
strip -o "$d/vmm-san" "$d/build/debug/vmm-san"
python3 -B tests/qemu/single.py --thread Allgemein --accel kvm --timeout 120 \
    tests/qemu/agent_open_guest.sh "$d"/{vmm-san,agent-open-tests} \
    "$(readlink -f "$lib/libfuse3.so.4")" "$lib"/{libgcc_s.so.1,libm.so.6,libc.so.6,ld-linux-x86-64.so.2}
```

Require exit zero, the marker `AGENT_OPEN_OK files=2 tests=1 service_stopped=1` and guest cleanup. With one disk still dirty, the agent must refuse to return the pair. After both flushes it must recognize both sessions. A write crossing the chunk boundary invalidates the second observation until the next FLUSH. Closing and reopening the same file must invalidate continuity even when its file ID and the client PID are unchanged. This test exercises the local source only. Destination verification and cluster ownership require separate evidence.
