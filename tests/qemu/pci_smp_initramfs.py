"""Build only the diskless PCI-SMP guest initramfs from the checkout."""
import argparse
import hashlib
import os
from pathlib import Path
import subprocess
import tempfile

SOURCE = Path(__file__).resolve().parents[2] / 'libs/libcorevm/src/runtime/loop_core/pci_smp/guest.c'


def newc(init):
    """Match the four original entries with nlink=1 and no block padding."""
    archive = bytearray()

    def add(ino, name, mode, payload=b'', major=0, minor=0):
        path = name.encode('ascii') + b'\0'
        fields = (ino, mode, 0, 0, 1, 0, len(payload), 0, 0, major, minor, len(path), 0)
        archive.extend(b'070701' + b''.join(b'%08x' % value for value in fields))
        for part in (path, payload):
            archive.extend(part)
            archive.extend(bytes(-len(archive) % 4))

    add(1, 'dev', 0o40755)
    # Device metadata only. Never create special files on the host.
    add(2, 'dev/console', 0o20600, major=5, minor=1)
    add(3, 'init', 0o100755, init)
    add(4, 'TRAILER!!!', 0)
    return bytes(archive)


def build(output):
    with tempfile.TemporaryDirectory(dir=output.parent, prefix='.pci-smp-') as tmp:
        work = Path(tmp).resolve()
        subprocess.run(['gcc', '-O2', '-Wall', '-Wextra', '-Werror', '-pthread', '-static',
                        '-o', 'init', str(SOURCE)], check=True, cwd=work, env=dict(os.environ, TMPDIR=str(work)))
        archive = newc((work/'init').read_bytes())
        staged = work/'smp.cpio'
        staged.write_bytes(archive)
        # Publish only a complete file, without replacing an existing path.
        os.link(staged, output)
    return hashlib.sha256(archive).hexdigest()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--output', type=Path, required=True, help='New CPIO file in an existing directory')
    args = parser.parse_args()
    try:
        print(build(args.output), args.output)
    except FileExistsError:
        parser.error('Output already exists')
