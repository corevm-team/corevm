"""Offline accounting only. No hardware, guest outcome or release assertion."""
import re

CHARGE = 32800
EVENTS = ['open', 'dispatch', 'complete', 'dispatch', 'complete', 'dispatch', 'complete', 'finish']


def require(condition):
    if not condition:
        raise ValueError('Invalid single-session CVG1 vDRS accounting')


def account(log, *, vm, vm_generation, pool_bytes, exit_code):
    """Use only the dedicated worker's complete event/delivery stream and external run pins."""
    require(type(exit_code) is int and exit_code == 0)
    require(all(type(n) is int and 0 < n < 2**64 for n in (vm, vm_generation, pool_bytes)))
    require(pool_bytes >= CHARGE and type(log) is bytes and len(log) <= 8192 and log.endswith(b'\n'))
    lines = log[:-1].decode('ascii').split('\n')
    require(len(lines) == len(EVENTS) + 1)
    ns = seq = 0
    elapsed = []
    delivered = False
    for line in lines:
        if line.startswith('vgpu_delivery '):
            delivery = re.fullmatch(
                rf'vgpu_delivery vm={vm} generation=1 delivered=3 credit_waits=(0|[1-9][0-9]{{0,19}})'
                rf' reason=eof vm_generation={vm_generation}', line)
            require(not delivered and seq == len(EVENTS) and delivery and int(delivery[1]) < 2**64)
            delivered = True
            continue
        require(seq < len(EVENTS))
        event = EVENTS[seq]
        seq += 1
        used = CHARGE if event == 'dispatch' else 0
        ready = '[01]' if event == 'complete' and seq < 7 else str(int(bool(used)))
        match = re.fullmatch(
            rf'vgpu_vdrs seq={seq} event={event} vm={vm} vm_generation={vm_generation} generation=1 '
            rf'active={int(event != "finish")} runnable={ready} gpu_ns=(0|[1-9][0-9]{{0,38}}) '
            rf'used_bytes={used} pool_used_bytes={used} pool_bytes={pool_bytes}', line)
        require(match is not None)
        current = int(match[1])
        if event == 'complete':
            require(ns <= current < 2**128)
            elapsed.append(current - ns)
            ns = current
        else:
            require(current == ns)
    require(delivered and seq == len(EVENTS) and ns > 0)
    return tuple(elapsed)


def worker_account(stderr, *, adapter, vm, vm_generation, pool_bytes, exit_code):
    """Check unfiltered stderr against the independent single-client launch record."""
    require(type(stderr) is bytes and len(stderr) <= 8448)
    require(type(adapter) is str and re.fullmatch(r'pci:[0-9a-f]{4}:[0-9a-f]{2}:[01][0-9a-f][.][0-7]', adapter))
    require(type(pool_bytes) is int and CHARGE <= pool_bytes < 2**64)
    header, _, stream = stderr.partition(b'\n')
    require(header == f'Vulkan adapter={adapter} sessions=1 pool_bytes={pool_bytes}'.encode('ascii'))
    return account(stream, vm=vm, vm_generation=vm_generation, pool_bytes=pool_bytes, exit_code=exit_code)
