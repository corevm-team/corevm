"""Check an offline Rust fixture log, without starting a worker or guest."""
from pathlib import Path
import sys


def check_sessions(section):
    # Independent oracle for this fixture. Do not infer the expected values
    # from vgpu_update, broker replies or release records.
    gib = 1 << 30
    rows = []
    commits = 0
    history = {}
    for line in section.splitlines(keepends=True):
        if line.startswith("vgpu_session "):
            assert line.endswith("\n") and len(line) <= 513
            rows.append(line)
            assert len(rows) <= 2
            continue
        if not line.startswith("vgpu_booking "):
            assert not rows
            continue
        assert line.endswith("\n") and len(line) <= 513
        seq = commits + 1
        gen = 0 if seq == 1 else 1 if seq < 7 else 2
        expected = [
            (1, 41, gen, 20 if seq < 4 else 10,
             4*gib if seq < 4 else 3*gib if seq < 8 else 32800),
            (2, 42, int(seq >= 3), 60 if seq < 5 else 90, 2*gib if seq < 5 else 3*gib),
        ]
        assert rows == [
            f"vgpu_session seq={seq} index={i} count=2 vm={vm} vm_generation={epoch} "
            f"generation={generation} percent={percent} limit_bytes={limit}\n"
            for i, (vm, epoch, generation, percent, limit) in enumerate(expected, 1)
        ]
        percent = sum(r[3] for r in expected)
        size = sum(r[4] for r in expected)
        assert line.startswith(f"vgpu_booking booked_percent={percent} booked_bytes={size} seq={seq} event=")
        # Only commit a complete group. No group resolves a release.
        for vm, epoch, generation, percent, limit in expected:
            if generation:
                history[vm, epoch, generation] = (percent, limit)
        commits = seq
        rows.clear()
    assert not rows and commits == 10
    assert history == {(1, 41, 1): (10, 3*gib), (1, 41, 2): (10, 32800),
                       (2, 42, 1): (90, 3*gib)}


def check(log, sessions=False):
    # The fixture has two active VMs and one reconnect on the same worker.
    name = "worker::tests::budgets::live_broker_updates_are_generation_bound"
    section = log.split("test " + name + " ... ", 1)[1].split("\ntest ", 1)[0]
    if sessions:
        check_sessions(section)
        lines = section.splitlines(keepends=True)
        i = next(i for i, s in enumerate(lines) if s.startswith("vgpu_session seq=7 "))
        for broken in (lines[:i]+lines[i+1:], lines[:i]+[lines[i]]+lines[i:],
                       lines[:i]+[lines[i+1],lines[i]]+lines[i+2:],
                       lines[:i+2], lines[:i+2]+[lines[i+2][:-1]]):
            try:
                check_sessions("".join(broken))
            except AssertionError:
                continue
            raise AssertionError("accepted incomplete or conflicting session group")
        print("PASS 10 session groups, 3 connection budgets, 5 malformed streams rejected")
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
    if len(sys.argv) not in (2, 3) or (len(sys.argv) == 3 and sys.argv[2] != "--sessions"):
        raise SystemExit("usage: check-booking.py LOG [--sessions]")
    check(Path(sys.argv[1]).read_text(), sessions=len(sys.argv) == 3)
