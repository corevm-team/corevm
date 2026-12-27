"""One private source-side CONFIRM exchange. No CLOSE, restart or target verification."""
import base64
import json
import re

import coresan as san
import coresan_slots as slots


_LIMIT = 8192
# mkdir is the one-shot gate. Never remove it, including after malformed replies.
_ACTIVE = ('for f in pair.exit pair.abort release; do '
           'test ! -e "$f" && test ! -L "$f" || exit 1; done')
_EXCHANGE = (
    'umask 077; set -o pipefail; '
    'test -f ready.json && test ! -L ready.json && '
    'test ! -e confirmed.json && test ! -L confirmed.json || exit 1; '
    + _ACTIVE + '; mkdir confirm.go || exit 1; '
    'for i in {1..200}; do ' + _ACTIVE + '; '
    'if test -e confirmed.json || test -L confirmed.json; then '
    'test -f confirmed.json && test ! -L confirmed.json && '
    f'test "$(wc -c <confirmed.json)" -le {_LIMIT} || exit 1; '
    f'head -c {_LIMIT+1} confirmed.json | base64 -w0 || exit 1; '
    + _ACTIVE + '; exit 0; fi; sleep .1; done; exit 1'
)


def confirm_once(guest, *, target, checkpoint, disks, inventory=None):
    """Call only after both OPENs, prior receipts and live quorum are checked.

    Returns two /confirm replies in VM order. Keep the source open through
    independent target /verify and source OPEN rechecks, then use expected_pair.
    On failure the caller must abort_source, never retry the gate.
    """
    slots._guest(guest, 0)
    try:
        if inventory is not None:
            inventory.check_disks(disks)
        source = san.identifier(guest.node)
        san.identifier(target)
        san.identifier(checkpoint)
        if source == target or not isinstance(disks, (list, tuple)) or len(disks) != 2:
            raise ValueError
        for i, path in enumerate(('probe.raw', 'second.raw')):
            disk = disks[i]
            if (not isinstance(disk, slots.LabDisk) or type(disk.slot) is not int or disk.slot != 2*i
                    or disk.rel_path != path or (inventory is None and disk.volume != disks[0].volume)
                    or type(disk.file_id) is not int or disk.file_id <= 0
                    or disk.file_id != san.file_id(san.identifier(disk.volume), path)
                    or not isinstance(disk.data, bytes) or not re.fullmatch(rb'[a-fA-F0-9]{48}', disk.data)
                    or any(type(n) is not int or not 0 < n < 2**63 for n in (disk.version, disk.writer_epoch))):
                raise ValueError
            san.identifier(disk.flush_id)
        if any(getattr(disks[0], k) == getattr(disks[1], k) for k in ('file_id', 'data', 'flush_id')):
            raise ValueError
    except (ValueError, RuntimeError, TypeError):
        raise RuntimeError('Invalid CoreSAN CONFIRM expectations') from None

    encoded = guest.run(_EXCHANGE, 26)
    try:
        if not isinstance(encoded, str) or len(encoded) > 4*((_LIMIT+2)//3):
            raise ValueError
        raw = base64.b64decode(encoded, validate=True)
        if len(raw) > _LIMIT or base64.b64encode(raw).decode() != encoded:
            raise ValueError
        replies = json.loads(raw.decode('utf-8'), object_pairs_hook=san.unique)
        if not isinstance(replies, list) or len(replies) != 2:
            raise ValueError
        for disk, receipt in zip(disks, replies):
            request = dict(source_node=source, target_node=target, checkpoint_id=checkpoint,
                           volume_id=disk.volume, rel_path=disk.rel_path, file_id=disk.file_id)
            proof = dict(version=disk.version, writer_epoch=disk.writer_epoch, flush_id=disk.flush_id)
            san.validate_receipt(receipt, request, proof, disk.data)
        if replies[0]['receipt_id'] == replies[1]['receipt_id']:
            raise ValueError
        return replies
    except (KeyError, TypeError, ValueError, RuntimeError, RecursionError):
        raise RuntimeError('Invalid CoreSAN CONFIRM response pair') from None
