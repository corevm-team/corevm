"""Check an offline Rust fixture log, without starting a worker or guest."""
from pathlib import Path
import sys


def check(log):
    # The fixture has two active VMs and one reconnect on the same worker.
    name = "worker::tests::budgets::live_broker_updates_are_generation_bound"
    section = log.split("test " + name + " ... ", 1)[1].split("\ntest ", 1)[0]
    records = []
    for line in section.splitlines():
        if line.startswith(("vgpu_booking ", "vgpu_release ")):
            kind, *fields = line.split()
            records.append((kind, dict(field.split("=", 1) for field in fields)))

    snapshots = [r for kind, r in records if kind == "vgpu_booking"]
    assert snapshots and snapshots[0]["event"] == "start"
    assert [int(r["seq"]) for r in snapshots] == list(range(1, len(snapshots) + 1))

    def identity(r):
        return r.get("vm"), r.get("vm_generation"), r.get("generation")

    old = ("1", "41", "1")
    new = ("1", "41", "2")
    # Drop exactly the old release. A newer observation cannot certify it.
    lost, = [item for item in records if item[0] == "vgpu_release" and identity(item[1]) == old]
    before, = [r for r in snapshots if identity(r) == old and r["event"] == "finish"]
    after, = [r for r in snapshots if identity(r) == new and r["event"] == "open"]
    assert records.index(("vgpu_booking", before)) < records.index(lost) < records.index(("vgpu_booking", after))
    for r in (before, after):
        assert (r["booked_percent"], r["booked_bytes"]) == ("100", str(6 << 30))
    records.remove(lost)
    # Replay the older snapshot after reconnect. Only a strictly newer
    # observation may replace the state for this authenticated stream.
    records.insert(records.index(("vgpu_booking", after)) + 1, ("vgpu_booking", before))
    rejected = []
    pending = set()
    latest = 0
    for kind, r in records:
        if kind == "vgpu_release":
            pending.remove(identity(r))
        else:
            if int(r["seq"]) <= latest:
                rejected.append(r)
                continue
            latest = int(r["seq"])
            if r["event"] == "open":
                pending.add(identity(r))
            if r == after:
                assert old in pending and new in pending
                assert int(before["seq"]) < latest
    assert rejected == [before]
    assert pending == {old}
    print(f"PASS finish={before['seq']} reopen={after['seq']} unresolved={old}")


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run without -O")
    check(Path(sys.argv[1]).read_text())
