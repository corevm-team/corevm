"""Read-only reproduction of a pinned CPU diagnostic. Never launch a guest."""
import argparse
from pathlib import Path
import subprocess

import cvg1_initramfs as images
import cvg1_native as native


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--rootfs', type=Path, required=True)
    parser.add_argument('--guest', type=Path, required=True)
    parser.add_argument('--driver-diagnostic', choices=images.DRIVERS, required=True)
    args = parser.parse_args()
    artifacts = images.assemble(args.guest, diagnostic=args.driver_diagnostic, rootfs=args.rootfs)
    for key, data in zip(('KERNEL', 'INITRD'), artifacts, strict=True):
        native.check_boot_artifact(key, data, args.driver_diagnostic)
    print('KERNEL', images.sha(artifacts[0]))
    print('INITRD', images.sha(artifacts[1]))


if __name__ == '__main__':
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError) as exc:
        raise SystemExit(str(exc)) from None
