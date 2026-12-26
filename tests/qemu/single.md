# Single-guest tests

Use [single.py](single.py) to test a build inside one disposable Debian VM. Run from the repository root with QEMU, qemu-img and a verified Debian 12 amd64 nocloud image in `dist/debian-12-nocloud-amd64.qcow2`. Supply a Bash script and any individual regular files it needs. Each file appears under its basename in the guest's working directory. The script runs as root under Bash with `errexit` and `pipefail`. Keep all test input disposable and free of private data. No directories, links, duplicate names or host mounts are accepted.

For example, build the CoreVM server on an x86-64 Debian host and check its API over the guest loopback interface. The example carries the build host's loader and runtime libraries so that a newer host build can run on Debian 12. Adapt the library paths to the build host. Use your actual thread name on every invocation.

```bash
cargo build -j 2 -p vmm-server
lib=/usr/lib/x86_64-linux-gnu
python3 -B tests/qemu/single.py --thread Allgemein --accel auto \
  tests/qemu/server-smoke.sh target/debug/vmm-server \
  "$lib"/{libgcc_s.so.1,libm.so.6,libc.so.6,ld-linux-x86-64.so.2}
```

The runner boots a private qcow2 overlay with one vCPU, 768 MiB RAM, a read-only test archive and no network adapter. It reports the thread, accelerator, script name and result to the [live monitor](../../tools/test-live/README.md). Local serial output is bounded. The guest script defaults to a 120-second limit. Set `--timeout` between 1 and 600 seconds. A nonzero guest exit code fails the run. The runner stops QEMU and discards the overlay on completion, error or cancellation.

`--accel auto` uses KVM when its API is available and otherwise selects software emulation. Use `--accel kvm` for hardware-specific evidence. A QEMU boot demonstrates the behavior of the supplied guest workload. Native CoreVM execution, recovery and multi-host behavior each require separate checks.

The runner takes a shared lock on `dist/qemu-lab/cluster.lock` and an exclusive per-thread lock. A busy lock exits before any guest starts. Leave both lock files in place. Use the same checkout for all runs. Coordinate cluster tests with the lead thread and use the exclusive lab helpers for those tests. If the required hardware or test environment is unavailable, record the test command, build identity and expected outcome in the thread report for the coordinator.
