"""Private QEMU stream link between the guest hub and the Unix API probe hub."""
import select
import socket
import threading
from contextlib import contextmanager

HOST = socket.inet_aton('10.77.0.2')


def allowed(frame, from_probe, guests):
    # SLIRP must never see a guest-to-guest SYN or inject a reply to it.
    if frame[12:14] == b'\x08\x00' and len(frame) >= 34 and frame[23] == 6:
        src, dst = frame[26:30], frame[30:34]
    elif frame[12:22] in (b'\x08\x06\x00\x01\x08\x00\x06\x04\x00\x01',
                          b'\x08\x06\x00\x01\x08\x00\x06\x04\x00\x02'):
        src, dst = frame[28:32], frame[38:42]
    else:
        return False
    host, guest = (src, dst) if from_probe else (dst, src)
    return host == HOST and guest in guests


def packets(buffer, data):
    # QEMU stream uses a big-endian frame size. Reads may split or batch frames.
    buffer.extend(data)
    while len(buffer) >= 4:
        size = int.from_bytes(buffer[:4], 'big')
        if not 14 <= size <= 65536:
            raise ValueError('Invalid QEMU Ethernet frame length')
        if len(buffer) < size + 4:
            break
        yield bytes(buffer[:size + 4])
        del buffer[:size + 4]


def relay(lan, probe, guests, done):
    buffers = {lan: bytearray(), probe: bytearray()}
    while not done.is_set():
        for channel in select.select(list(buffers), [], [], .2)[0]:
            data = channel.recv(65536)
            if not data:
                raise ConnectionError('QEMU probe link closed')
            for packet in packets(buffers[channel], data):
                if allowed(packet[4:], channel is probe, guests):
                    (lan if channel is probe else probe).sendall(packet)


@contextmanager
def connect(root, ips):
    guests = {socket.inet_aton(ip) for ip in ips}
    done = threading.Event()
    errors = []

    def worker():
        try:
            relay(lan, probe, guests, done)
        except (OSError, ValueError) as error:
            errors.append(error)

    def check():
        if errors:
            raise RuntimeError('Isolated API probe link failed') from errors[0]

    with socket.socket(socket.AF_UNIX) as lan, socket.socket(socket.AF_UNIX) as probe:
        for channel, name in [(lan, 'guest-link'), (probe, 'probe-link')]:
            channel.settimeout(2)
            channel.connect(str(root / name))
        thread = threading.Thread(target=worker, name='api-probe')
        thread.start()
        try:
            yield check
            check()
        finally:
            done.set()
            thread.join()
