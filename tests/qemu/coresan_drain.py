"""Offline binding of two consecutive source observations, before receipt validation."""
from dataclasses import replace

import coresan as san
from coresan_slots import LabDisk


def after_drain(*, source, pid, disks, before, after, inventory=None):
    """Return fresh LabDisk pins in VM order for expected_pair. No guest I/O."""
    try:
        if inventory is not None:
            inventory.check_disks(disks)
        san.identifier(source)
        if type(pid) is not int or not 0 < pid < 2**32:
            raise ValueError
        for pair in (disks, before, after):
            if not isinstance(pair, (list, tuple)) or len(pair) != 2:
                raise ValueError
        result, sessions, flushes = [], set(), set()
        for slot, disk, first, last in zip((0, 2), disks, before, after):
            if (not isinstance(disk, LabDisk) or type(disk.slot) is not int or disk.slot != slot
                    or (inventory is None and disk.volume != disks[0].volume) or type(disk.file_id) is not int
                    or disk.file_id != san.file_id(san.identifier(disk.volume), disk.rel_path)):
                raise ValueError
            request = dict(source_node=source, volume_id=disk.volume,
                           rel_path=disk.rel_path, file_id=disk.file_id)
            version = last['version']
            if (any(type(n) is not int or not 0 < n < 2**63
                    for n in (disk.version, disk.writer_epoch, version))
                    or version < disk.version or first['writer_epoch'] != disk.writer_epoch
                    or first['flush_id'] != disk.flush_id):
                raise ValueError
            san.validate_open(first, request, pid, disk.version)
            san.validate_open(last, request, pid, version)
            # ColdSanOpen::after_drain permits only a new FLUSH and nondecreasing version.
            expected = dict(first, version=version, flush_id=last['flush_id'])
            if san.canonical(expected) != san.canonical(last):
                raise ValueError
            sessions.add(first['session_id'])
            flushes.update((first['flush_id'], last['flush_id']))
            result.append(replace(disk, version=version, flush_id=last['flush_id']))
        if (len(sessions) != 2 or len(flushes) != 4 or disks[0].file_id == disks[1].file_id
                or disks[0].rel_path == disks[1].rel_path):
            raise ValueError
        return result
    except (ValueError, KeyError, TypeError, RuntimeError):
        raise RuntimeError('Invalid CoreSAN pair drain binding') from None
