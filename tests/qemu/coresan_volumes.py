"""Ordered lab inventory for a separate two-volume run. No guest I/O."""
from dataclasses import dataclass

import coresan as san
from coresan_slots import LabDisk, expected_pair


@dataclass(frozen=True)
class Binding:
    slot: int
    volume: str
    rel_path: str
    file_id: int
    size_bytes: int = 4141


@dataclass(frozen=True, init=False)
class VolumePair:
    """Pin the host's list once, before receiving OPEN, CONFIRM or VERIFY."""
    bindings: tuple[Binding, Binding]

    def __init__(self, volumes):
        san.require(type(volumes) is list and len(volumes) == 2, 'Expected volumes=[A,B]')
        try:
            a, b = map(san.identifier, volumes)
        except ValueError:
            raise RuntimeError('Invalid CoreSAN volume UUID') from None
        san.require(a != b, 'Repeated CoreSAN volume')
        first = Binding(0, a, 'probe.raw', san.file_id(a, 'probe.raw'))
        second = Binding(2, b, 'second.raw', san.file_id(b, 'second.raw'))
        san.require(min(first.file_id, second.file_id) > 0 and first.file_id != second.file_id,
                    'Ambiguous CoreSAN file IDs')
        object.__setattr__(self, 'bindings', (first, second))

    def check_disks(self, disks):
        """Check source inventory first, then both receipts against the same disks."""
        san.require(isinstance(disks, (list, tuple)) and len(disks) == 2, 'Missing or extra disk')
        for pin, disk in zip(self.bindings, disks):
            san.require(isinstance(disk, LabDisk) and type(disk.slot) is int and disk.slot == pin.slot
                        and disk.volume == pin.volume and disk.rel_path == pin.rel_path
                        and type(disk.file_id) is int and disk.file_id == pin.file_id
                        and isinstance(disk.data, bytes) and san.OFFSET + len(disk.data) == pin.size_bytes,
                        'Disk differs from pinned CoreSAN inventory')

    def checked_pair(self, *, source, target, checkpoint, disks, confirmed, verified):
        self.check_disks(disks)
        return expected_pair(source=source, target=target, checkpoint=checkpoint, disks=disks,
                             confirmed=confirmed, verified=verified)
