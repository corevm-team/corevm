"""One Debian guest, one fixed-size request over a private virtio serial port."""
import argparse
import hashlib
import socket
import subprocess
import tempfile
from contextlib import ExitStack
from pathlib import Path

from lab import qemu, shell


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--adapter', required=True)
    parser.add_argument('--renderer', type=Path, default=Path('target/debug/vmm-vgpu'))
    parser.add_argument('--image', type=Path, default=Path('dist/debian-12-nocloud-amd64.qcow2'))
    args = parser.parse_args()
    renderer = args.renderer.resolve(strict=True)
    with qemu['cluster_lock'](), tempfile.TemporaryDirectory() as tmp, ExitStack() as stack:
        disk = Path(tmp) / 'debian.qcow2'
        qemu['overlay'](args.image.resolve(strict=True), disk)
        listener = stack.enter_context(socket.socket(socket.AF_UNIX))
        listener.bind(tmp + '/renderer')
        listener.listen(1)
        listener.settimeout(15)
        vm, console = qemu['node'](stack, disk, 'kvm', 'Debian · CoreVM vGPU', [
            '-device', 'virtio-serial-pci',
            '-chardev', f'socket,id=gpu,path={tmp}/renderer',
            '-device', 'virtserialport,chardev=gpu,name=corevm.vgpu'])
        channel = stack.enter_context(listener.accept()[0])
        channel.settimeout(30)
        qemu['login'](console)
        console.sendall(b"stty -echo; PS1=''; echo SHELL-$$\r")
        qemu['expect'](console, rb'SHELL-\d+')
        vm.preview.step('Debian sendet 64 × 64 RGBA-Pixel an die Host-GPU')
        shell(console, 'modprobe virtio_console && udevadm settle && '
              'test -c /dev/virtio-ports/corevm.vgpu')
        console.sendall(b'exec 3<>/dev/virtio-ports/corevm.vgpu; '
                        b'printf CVG1 >&3; head -c 16384 /dev/urandom | tee /tmp/frame >&3; '
                        b'head -c 16384 <&3 >/tmp/result; sha256sum /tmp/result\r')
        data = bytearray()
        while len(data) < 16388:
            chunk = channel.recv(16388 - len(data))
            if not chunk:
                raise RuntimeError('Guest disconnected')
            data.extend(chunk)
        vm.preview.step('Vulkan · RGB invertieren und Alphakanal erhalten')
        result = subprocess.run([renderer, args.adapter], input=bytes(data), stdout=subprocess.PIPE,
                                check=True, timeout=30).stdout
        expected = bytes(c if i % 4 == 3 else 255 - c for i, c in enumerate(data[4:]))
        if result != expected:
            raise RuntimeError('GPU output differs from reference')
        channel.sendall(result)
        digest = hashlib.sha256(expected).hexdigest().encode()
        qemu['expect'](console, digest + rb'  /tmp/result', 15)
        vm.preview.finish(True, '4.096 Pixel geprüft · Prüfsumme in Debian bestätigt')
        print('Verified GPU readback in Debian', digest.decode())


if __name__ == '__main__':
    main()
