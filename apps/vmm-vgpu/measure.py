"""Exercise the production worker with two simulated guests. No VM required."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from pathlib import Path
import socket
import subprocess
import tempfile
import time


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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--adapter", required=True)
    parser.add_argument("--worker", type=Path, default=Path(__file__).parent / "target/debug/vmm-vgpu")
    parser.add_argument("--frames", type=int, default=100)
    args = parser.parse_args()
    if args.frames < 1:
        parser.error("--frames must be positive")
    clients = [(11, 15, 2 << 30, "cap"), (23, 65, 6 << 30, "weighted")]
    command = [str(args.worker.resolve(strict=True)), "--worker", args.adapter, str(8 << 30)]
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
        for vm, pct, _, mode in clients:
            samples = [int(r["gpu_ns"]) for r in records if int(r["vm"]) == vm]
            if len(samples) != args.frames or min(samples) <= 0:
                raise RuntimeError(f"VM {vm} incomplete timing")
            total = sum(samples)
            if mode == "cap" and total * 100 > elapsed[vm] * pct:
                raise RuntimeError(f"VM {vm} exceeded measured cap")
            print(f"vm={vm} mode={mode} frames={len(samples)} gpu_ns={total} "
                  f"wall_ns={elapsed[vm]} gpu_wall_percent={100 * total / elapsed[vm]:.3f}")


if __name__ == "__main__":
    main()
