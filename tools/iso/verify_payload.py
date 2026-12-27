"""Compare installed CoreVM files inside a finished ISO with its build copy."""

import argparse
import gzip
import hashlib
from pathlib import Path, PurePosixPath
import subprocess
import tarfile
import tempfile
import zlib


FILES = {
    "opt/vmm/vmm-server": "target/release/vmm-server",
    "opt/vmm/vmm-san": "target/release/vmm-san",
    "etc/systemd/system/vmm-server.service": "tools/iso/vmm-server.service",
    "etc/systemd/system/vmm-san.service": "tools/iso/vmm-san.service",
}


def require_file(path):
    if path.is_symlink() or not path.is_file() or not path.stat().st_size:
        raise ValueError(f"Expected nonempty regular file: {path}")


def digest(stream):
    result = hashlib.sha256()
    for block in iter(lambda: stream.read(1024 * 1024), b""):
        result.update(block)
    return result.hexdigest()


def verify_archive(stream, expected):
    parents = {parent for name in expected for parent in PurePosixPath(name).parents}
    seen = set()
    with gzip.GzipFile(fileobj=stream, mode="rb") as raw:
        with tarfile.open(fileobj=raw, mode="r|") as archive:
            for entry in archive:
                path = PurePosixPath(entry.name)
                if path.is_absolute() or ".." in path.parts:
                    raise ValueError(f"Invalid archive path: {path}")
                if path in parents and not entry.isdir():
                    raise ValueError(f"Expected directory: {path}")
                name = str(path)
                if name not in expected:
                    continue
                if name in seen:
                    raise ValueError(f"Duplicate entry: {name}")
                if not entry.isfile() or not entry.size:
                    raise ValueError(f"Expected nonempty regular file: {name}")
                if name.startswith("opt/") and not entry.mode & 0o100:
                    raise ValueError(f"Missing owner execute bit: {name}")
                with archive.extractfile(entry) as data:
                    if digest(data) != expected[name]:
                        raise ValueError(f"SHA256 mismatch: {name}")
                seen.add(name)
        # tar can finish before gzip verifies the CRC and length trailer.
        while raw.read(1024 * 1024):
            pass
    missing = expected.keys() - seen
    if missing:
        raise ValueError("Missing: " + ", ".join(sorted(missing)))


def verify_iso(iso, build, *, with_vgpu=False):
    require_file(iso)
    expected = {}
    references = FILES.copy()
    if with_vgpu:
        references["opt/vmm/vmm-vgpu"] = "target/release/vmm-vgpu"
    for name, reference in references.items():
        path = build / reference
        require_file(path)
        with path.open("rb") as data:
            expected[name] = digest(data)

    with tempfile.TemporaryDirectory(prefix="corevm-payload-") as work:
        squash = Path(work) / "filesystem.squashfs"
        subprocess.run(["xorriso", "-no_rc", "-abort_on", "FAILURE", "-indev",
                        f"stdio:{iso.absolute()}", "-osirrox", "on", "-extract_single",
                        "/live/filesystem.squashfs", squash], check=True)
        require_file(squash)
        command = ["unsquashfs", "-processors", "1", "-strict-errors", "-cat",
                   squash, "opt/vmm/rootfs.tar.gz"]
        with subprocess.Popen(command, stdout=subprocess.PIPE) as reader:
            with reader.stdout as stream:
                verify_archive(stream, expected)
            if reader.wait():
                raise subprocess.CalledProcessError(reader.returncode, command)
    return expected


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--iso", required=True, type=Path)
    parser.add_argument("--build-copy", required=True, type=Path)
    parser.add_argument("--with-vgpu", action="store_true", help="Also require the vDRS worker")
    args = parser.parse_args()
    try:
        hashes = verify_iso(args.iso, args.build_copy, with_vgpu=args.with_vgpu)
    except (OSError, EOFError, ValueError, tarfile.TarError, zlib.error,
            subprocess.CalledProcessError) as error:
        parser.exit(1, f"Payload verification failed: {error}\n")
    for name, sha256 in hashes.items():
        print(f"{sha256}  {name}")
