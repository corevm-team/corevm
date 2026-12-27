"""Additional offline check for future dual-volume evidence only."""
import re


def verify_volume_digests(rows, *, volumes, files):
    """External pins in VM order: SHA256 of canonical UUID / decimal ID (ASCII).

    Call alongside the full run verifier. Never take the pins from the run.
    """
    for pins in (volumes, files):
        if (not isinstance(pins, (tuple, list)) or len(pins) != 2
                or any(type(v) is not str or not re.fullmatch('[a-f0-9]{64}', v) for v in pins)):
            raise ValueError('Invalid CoreSAN identity pins')
    if len(set((*volumes, *files))) != 4:
        raise ValueError('Ambiguous CoreSAN identity pins')

    required = [('open_proof', 'node1'), ('uds_target', 'node2')]
    seen = []
    for row in rows:
        role = row.get('phase'), row.get('node')
        if role not in required:
            if 'volume_digests' in row or 'file_id_digests' in row:
                raise ValueError('Misplaced CoreSAN identities')
            continue
        if (row.get('event') != 'phase' or row.get('status') != 'passed'
                or row.get('slots') != [0, 2] or any(type(i) is not int for i in row['slots'])
                or row.get('volume_digests') != list(volumes)
                or row.get('file_id_digests') != list(files)):
            raise ValueError('Wrong CoreSAN slot identities')
        seen.append(role)
    if seen != required:
        raise ValueError('Expected exactly one source then one target identity set')
