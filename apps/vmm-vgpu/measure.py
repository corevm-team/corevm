"""Exercise the production worker with two simulated guests. No VM required."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from pathlib import Path
import socket
import subprocess
import tempfile
import time

# Worker PAYLOAD for one fixed CVG1 frame, staging and timestamp storage.
REQUIRED_BYTES = 2 * (64 * 64 * 4 + 16)
MAX_BYTES = (1 << 64) - 1


def exchange(listener, vm, frames):
    with listener.accept()[0] as channel:
        channel.settimeout(30)
        start = time.monotonic_ns()
        for seq in range(frames):
            value = (vm * 61 + seq) % 256
            pixel = bytes((value, vm, 0, seq % 256))
            expected = bytes((255 - value, 255 - vm, 255, seq % 256)) * 4096
            channel.sendall(b"CVG1" + pixel * 4096)
            data = bytearray()
            while len(data) < len(expected):
                part = channel.recv(len(expected) - len(data))
                if not part:
                    raise RuntimeError(f"VM {vm} lost response {seq}")
                data.extend(part)
            if data != expected:
                raise RuntimeError(f"VM {vm} incorrect response {seq}")
        return time.monotonic_ns() - start


def parse_plan(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--adapter", required=True)
    parser.add_argument("--worker", type=Path, default=Path(__file__).parent / "target/debug/vmm-vgpu")
    parser.add_argument("--frames", type=int, default=100)
    parser.add_argument("--pool-bytes", type=int, default=8 << 30,
                        help="logical pool in bytes (default: 8 GiB)")
    parser.add_argument("--cap-percent", type=int, default=15,
                        help="VM 11 measured time cap (default: 15)")
    parser.add_argument("--cap-bytes", type=int, default=2 << 30,
                        help="VM 11 budget in bytes (default: 2 GiB)")
    parser.add_argument("--weighted-percent", type=int, default=65,
                        help="VM 23 scheduling weight (default: 65)")
    parser.add_argument("--weighted-bytes", type=int, default=6 << 30,
                        help="VM 23 budget in bytes (default: 6 GiB)")
    args = parser.parse_args(argv)
    if args.frames < 1:
        parser.error("--frames must be positive")
    clients = [(11, args.cap_percent, args.cap_bytes, "cap"),
               (23, args.weighted_percent, args.weighted_bytes, "weighted")]
    if not 1 <= args.pool_bytes <= MAX_BYTES:
        parser.error("--pool-bytes must be a positive u64")
    for _, pct, limit, mode in clients:
        if not 1 <= pct <= 100:
            parser.error(f"--{mode}-percent must be in 1..100")
        if not REQUIRED_BYTES <= limit <= MAX_BYTES:
            parser.error(f"--{mode}-bytes must be in {REQUIRED_BYTES}..{MAX_BYTES}")
    if args.cap_percent + args.weighted_percent > 100:
        parser.error("combined time shares exceed 100 percent")
    if args.cap_bytes + args.weighted_bytes > args.pool_bytes:
        parser.error("combined byte budgets exceed --pool-bytes")
    return args, clients


def main(argv=None):
    args, clients = parse_plan(argv)
    command = [str(args.worker.resolve(strict=True)), "--worker", args.adapter, str(args.pool_bytes)]
    with tempfile.TemporaryDirectory() as tmp, ExitStack() as stack:
        listeners = {}
        for vm, pct, limit, mode in clients:
            path = str(Path(tmp) / str(vm))
            sock = stack.enter_context(socket.socket(socket.AF_UNIX))
            sock.bind(path)
            sock.listen(1)
            sock.settimeout(30)
            listeners[vm] = sock
            command.append(f"{vm}:{pct}:{limit}:{mode}:{path}")
        log = stack.enter_context(tempfile.TemporaryFile(mode="w+t"))
        process = subprocess.Popen(command, stderr=log)
        try:
            with ThreadPoolExecutor(max_workers=len(clients)) as executor:
                futures = {vm: executor.submit(exchange, sock, vm, args.frames)
                           for vm, sock in listeners.items()}
                elapsed = {vm: f.result() for vm, f in futures.items()}
            if process.wait(timeout=30):
                raise RuntimeError("Renderer failed")
        except Exception:
            if process.poll() is None:
                process.kill()
                process.wait()
            log.seek(0)
            print(log.read())
            raise
        log.seek(0)
        records = [dict(item.split("=", 1) for item in line.split())
                   for line in log if line.startswith("vm=")]
        results = []
        for vm, pct, limit, mode in clients:
            rows = [r for r in records if int(r["vm"]) == vm]
            if any((r["mode"].lower(), int(r["percent"]), int(r["limit_bytes"])) !=
                   (mode, pct, limit) for r in rows):
                raise RuntimeError(f"VM {vm} worker budget mismatch")
            samples = [int(r["gpu_ns"]) for r in rows]
            if len(samples) != args.frames or min(samples) <= 0:
                raise RuntimeError(f"VM {vm} incomplete timing")
            total = sum(samples)
            if mode == "cap" and total * 100 > elapsed[vm] * pct:
                raise RuntimeError(f"VM {vm} exceeded measured cap")
            results.append(
                f"vm={vm} mode={mode} frames={len(samples)} gpu_ns={total} "
                f"wall_ns={elapsed[vm]} gpu_wall_percent={100 * total / elapsed[vm]:.3f} "
                f"percent={pct} limit_bytes={limit} pool_bytes={args.pool_bytes}")
        print(*results, sep="\n")


if __name__ == "__main__":
    main()
