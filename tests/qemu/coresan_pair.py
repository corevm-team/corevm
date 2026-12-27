"""One real CoreSAN writer process, two sparse slots and one verified destination."""
import hashlib
import secrets
import uuid

import coresan as san
import coresan_slots as slots
from coresan_confirm import confirm_once
from iso_metrics import agent_input, evidence, pair_digests, pair_receipts, phase


def digest(data):
    return hashlib.sha256(data).hexdigest()


def replicate_pair(guests, volume, hashes):
    source, target = guests
    paths = ('probe.raw', 'second.raw')
    data = [secrets.token_hex(24) for _ in paths]
    common = dict(source=source.node, target=target.node, checkpoint=str(uuid.uuid4()))
    document = san.canonical(dict(**common, volume=volume, data=data)).encode()
    with phase('pair_prepare', source.name):
        source.api('file-meta/sync', dict(volume_id=volume, rel_path=paths[1], size_bytes=0,
                                         version=0, chunk_count=0, chunk_size_bytes=san.CHUNK))
        for guest in guests:
            guest.run(f'for n in {{1..50}}; do test -S sock/{san.identifier(volume)}.sock && '
                      'exit 0; sleep .1; done; exit 1')
    source.vm.preview.step('CoreSAN · zwei Datenträger aus demselben Prozess schreiben')
    with phase('uds_source', source.name):
        observations = slots.start_source(source, hashes, document)
        agent_input(digest(document))
    try:
        disks, requests, endpoints = [], [], []
        with phase('open_proof', source.name):
            for i, path in enumerate(paths):
                fid = san.file_id(volume, path)
                endpoint = san.API + f'open-disks/{volume}/{fid}'
                proof = source.api(endpoint)
                san.require(san.canonical(proof) == san.canonical(observations[i]),
                            'CoreSAN OPEN changed before confirmation')
                disks.append(slots.LabDisk(2*i, volume, path, fid, data[i].encode(),
                                           proof['version'], proof['writer_epoch'], proof['flush_id']))
                requests.append(dict(source_node=source.node, target_node=target.node, volume_id=volume,
                                     rel_path=path, file_id=fid, checkpoint_id=common['checkpoint']))
                endpoints.append(endpoint)
        # Supersede one real receipt per slot. The final checkpoint must span both files.
        old = []
        for i, disk in enumerate(disks):
            prior = dict(requests[i], checkpoint_id=str(uuid.uuid4()))
            old.append(san.confirm_generation(guests, prior, endpoints[i], observations[i],
                                              disk.data, slot_suffix=('', '_slot2')[i]))
        source.vm.preview.step('CoreSAN · Quellagent bestätigt beide Datenträger gemeinsam')
        with phase('agent_confirm', source.name, peer=target.name):
            confirmed = confirm_once(source, target=target.node, checkpoint=common['checkpoint'], disks=disks)
            san.require({r['receipt_id'] for r in old}.isdisjoint(r['receipt_id'] for r in confirmed),
                        'Reused prior receipt')
            pair_receipts(confirmed)
        with phase('new_checkpoint', source.name, peer=target.name):
            verified = []
            for i, receipt in enumerate(confirmed):
                verified.append(target.api(san.API+'verify', receipt))
                san.require(san.canonical(source.api(endpoints[i])) == san.canonical(observations[i]),
                            'Source changed during pair confirmation')
            pins = slots.expected_pair(**common, disks=disks, confirmed=confirmed, verified=verified)
            pair_receipts(verified)
    except BaseException:
        slots.abort_source(source)
        raise
    with phase('uds_close', source.name):
        slots.finish_source(source)
        agent_input(digest(document), 'AGENT_PAIR_SOURCE_OK slots=2')

    target.vm.preview.step('CoreSAN · Zieldienst neu starten und beide Belege prüfen')
    target.restart()
    with phase('restart_quorum', target.name):
        san.quorum(guests)
    with phase('reject_superseded', target.name):
        for receipt in old:
            target.api(san.API+'verify', receipt, expected=409, reasons=(b'missing or superseded receipt',))
    with phase('restart_verify', target.name):
        current = [target.api(san.API+'verify', receipt) for receipt in confirmed]
        checked = slots.expected_pair(**common, disks=disks, confirmed=confirmed, verified=current)
        san.require(checked == pins, 'CoreSAN pair changed after target restart')
        pair_receipts(current)
        target_input = san.canonical(dict(**common, volume=volume, data=data, slots=pins)).encode()
        agent_input(digest(target_input))
        payloads = [digest(disk.data) for disk in disks]
        manifests = [receipt['manifest']['manifest_sha256'] for receipt in confirmed]
        pair_digests(payloads, manifests)
    with phase('uds_target', target.name):
        target.vm.preview.step('CoreSAN · beide Belege vor OPEN prüfen und beide Inhalte lesen')
        slots.check_target(target, hashes, target_input)
        agent_input(digest(target_input), 'AGENT_PAIR_TARGET_OK slots=2')
        pair_digests(payloads, manifests)
        evidence(digest(bytes.fromhex(''.join(payloads))), digest(bytes.fromhex(''.join(manifests))))
    print('CoreSAN pair verified on Disk(0) and Disk(2)', flush=True)
