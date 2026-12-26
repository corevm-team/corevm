#!/usr/bin/python3 -IB
"""Stage Debian guest firmware in the build chroot or verify it read-only."""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile

# Debian bookworm/main, binary-amd64 Packages, edk2, architecture all.
VERSION = "2022.11-6+deb12u2"
DEB_SHA256 = "e73d3d1a8799f7f6fc16b73501d913edcdd86237556fbff30693e747e6dc262e"
DEB = f"ovmf_{VERSION}_all.deb"
CODE = "OVMF_CODE_4M.fd"
VARS = "OVMF_VARS_4M.fd"
IMAGE = "OVMF.fd"
RECORD = "ovmf-bookworm.json"
COPYRIGHT = "ovmf-copyright"
SIZE = 4 * 1024 * 1024
# Independently pinned from the verified .deb. The installed JSON is only
# a receipt, never an authority for accepting replacement firmware.
PINNED = {
    CODE: (3653632, "b157d97b1f69729514feb7f201d2cbe4957f23ab77920e361fe9f822ba49ca4c"),
    VARS: (540672, "5d2ac383371b408398accee7ec27c8c09ea5b74a0de0ceea6513388b15be5d1e"),
    IMAGE: (SIZE, "4d0ed399b440c4ffabcde75580ade2fa0e285f161af7f1f79dccf3b37f14989c"),
}


class MissingPair(ValueError):
    """One or both split templates are absent."""


class FirmwareMismatch(ValueError):
    """A present image differs from the package reference."""


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def read(path, limit=SIZE):
    require(not path.is_symlink() and path.is_file() and 0 < path.stat().st_size <= limit,
            f"missing or invalid {path.name}")
    return path.read_bytes()


def digest(data):
    return hashlib.sha256(data).hexdigest()


def profile(code, variables):
    images = {CODE: code, VARS: variables, IMAGE: variables + code}
    files = {}
    for name, data in images.items():
        sha = digest(data)
        if (len(data), sha) != PINNED[name]:
            raise FirmwareMismatch(f"{name} size or digest mismatch")
        files[name] = {"bytes": len(data), "sha256": sha}
    record = {
        "source": f"https://deb.debian.org/debian/pool/main/e/edk2/{DEB}",
        "suite": "bookworm", "component": "main",
        "package": "ovmf", "version": VERSION, "architecture": "all",
        "deb_sha256": DEB_SHA256, "layout": [VARS, CODE],
        "files": files,
    }
    images[RECORD] = (json.dumps(record, sort_keys=True, indent=2) + "\n").encode()
    return images


def directory(root, create=False):
    for part in ("opt", "vmm", "bios"):
        root = root / part
        require(not root.is_symlink(), f"refusing symlink {root}")
        if create:
            root.mkdir(exist_ok=True)
    return root


def verify(root):
    bios = directory(root)
    for name in (CODE, VARS):
        path = bios / name
        if not path.is_symlink() and not path.exists():
            raise MissingPair(f"missing CODE/VARS pair ({name} absent)")
    images = profile(read(bios / CODE), read(bios / VARS))
    if read(bios / IMAGE) != images[IMAGE]:
        raise FirmwareMismatch("OVMF.fd digest mismatch, expected VARS followed by CODE")
    require(read(bios / RECORD, 4096) == images[RECORD], "package or firmware digest mismatch")
    print(images[RECORD].decode(), end="")


def stage(root, work):
    # The download directory must be fresh. Never mix distro, repository or guest files.
    packages = list(work.glob("*.deb"))
    require(packages == [work / DEB], f"expected exactly {DEB}")
    package = packages[0]
    require(digest(read(package, 16 * 1024 * 1024)) == DEB_SHA256,
            "ovmf package SHA256 mismatch")
    extracted = work / "package"
    subprocess.run(["dpkg-deb", "--extract", package, extracted], check=True)
    share = extracted / "usr/share"
    source = share / "OVMF"
    images = profile(read(source / CODE), read(source / VARS))
    images[COPYRIGHT] = read(share / "doc/ovmf/copyright")
    bios = directory(root, create=True)
    # A cached directory may only contain identical templates. Never replace
    # unknown firmware, symlinks or per-VM variable stores.
    missing = []
    for name, data in images.items():
        path = bios / name
        if path.is_symlink() or path.exists():
            require(read(path) == data, f"conflicting cached {name}, use a fresh build copy")
        else:
            missing.append(path)
    for path in missing:
        with path.open("xb") as output:
            output.write(images[path.name])
        path.chmod(0o644)
    verify(root)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path("/"), help="offline root to inspect")
    parser.add_argument("--stage", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.stage:
        require(Path(__file__) == Path("/build/tools/iso/guest-ovmf.py") and args.root == Path("/"),
                "staging is only for the builder chroot")
        with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
            subprocess.run(["apt-get", "-o", "APT::Get::AllowUnauthenticated=false",
                            "download", "ovmf=" + VERSION], cwd=tmp, check=True)
            stage(args.root, Path(tmp))
    else:
        verify(args.root)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        # F12 consumes only these exit codes, never localized stderr or JSON.
        code = 10 if isinstance(error, MissingPair) else 11 if isinstance(error, FirmwareMismatch) else 1
        print(f"Guest UEFI unavailable: {error}. Require Debian Bookworm ovmf={VERSION} "
              f"SHA256 {DEB_SHA256}. Check signed APT sources and rebuild in a fresh copy. "
              "Preserve guest VARS. Never overwrite them. GRUB EFI alone is insufficient.",
              file=sys.stderr)
        sys.exit(code)
