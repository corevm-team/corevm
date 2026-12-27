"""One real CoreSAN writer process, two sparse slots and one verified destination."""
import hashlib
import secrets
import uuid

import coresan as san
import coresan_slots as slots
from coresan_confirm import confirm_once
from coresan_drain import after_drain
from iso_metrics import agent_input, evidence, pair_digests, pair_identities, pair_opens, pair_receipts, phase


def digest(data):
    return hashlib.sha256(data).hexdigest()


def drain_once(source, endpoints, disks, observations, inventory=None):
    # Keep both connections open. The guest posts only a completion marker.
    # Fetch the two new OPENs directly from the service before allowing CONFIRM.
    active = ('for f in pair.exit pair.abort release confirm.go; do '
              'test ! -e "$f" && test ! -L "$f" || exit 1; done')
    source.run('umask 077; test ! -e drain.done && test ! -L drain.done || exit 1; '
               + active + '; mkdir drain.go || exit 1; for i in {1..100}; do '
               + active + '; if test -f drain.done; then test ! -L drain.done && '
               'test ! -s drain.done; exit $?; fi; sleep .1; done; exit 1', 15)
    latest = [source.api(endpoint) for endpoint in endpoints]
    pins = after_drain(source=source.node, pid=observations[0]['client_pid'],
                       disks=disks, before=observations, after=latest, inventory=inventory)
    return pins, latest


def wait_pair_socket(guest, volume):
    path = f'{san.PAIR_DIR}/{san.identifier(volume)}.sock'
    guest.run(f'for n in {{1..50}}; do {san.PAIR_DIR_OK} && test ! -L {path} || exit 1; '
              f'test -S {path} && exit 0; test ! -e {path} || exit 1; sleep .1; done; exit 1')


def replicate_pair(guests, volume, hashes, *, inventory=None):
    source, target = guests
    paths = ('probe.raw', 'second.raw')
    data = [secrets.token_hex(24) for _ in paths]
    common = dict(source=source.node, target=target.node, checkpoint=str(uuid.uuid4()))
    preflight = str(uuid.uuid4())
    san.require(preflight != common['checkpoint'], 'Repeated checkpoint')
    if inventory:
        from coresan_volume_setup import restart_volumes, wait_volumes
        volumes = [pin.volume for pin in inventory.bindings]
        san.require(volume == volumes[0], 'Primary volume mismatch')
        layout = dict(volumes=volumes)
    else:
        volumes = [volume, volume]
        layout = dict(volume=volume)
        with phase('pair_prepare', source.name):
            source.api('file-meta/sync', dict(volume_id=volume, rel_path=paths[1], size_bytes=0,
                                             version=0, chunk_count=0, chunk_size_bytes=san.CHUNK))
            for guest in guests:
                wait_pair_socket(guest, volume)
    options = dict(inventory=inventory) if inventory else {}
    validate = inventory.checked_pair if inventory else slots.expected_pair
    document = san.canonical(dict(**common, **layout, data=data)).encode()
    source.vm.preview.step('CoreSAN · zwei Datenträger aus demselben Prozess schreiben')
    with phase('uds_source', source.name):
        observations = slots.start_source(source, hashes, document, **options)
        agent_input(digest(document))
    try:
        disks, requests, endpoints = [], [], []
        with phase('open_proof', source.name):
            for i, (path, uid) in enumerate(zip(paths, volumes)):
                fid = san.file_id(uid, path)
                endpoint = san.API + f'open-disks/{uid}/{fid}'
                proof = source.api(endpoint)
                san.require(san.canonical(proof) == san.canonical(observations[i]),
                            'CoreSAN OPEN changed before confirmation')
                disks.append(slots.LabDisk(2*i, uid, path, fid, data[i].encode(),
                                           proof['version'], proof['writer_epoch'], proof['flush_id']))
                requests.append(dict(source_node=source.node, target_node=target.node, volume_id=uid,
                                     rel_path=path, file_id=fid, checkpoint_id=common['checkpoint']))
                endpoints.append(endpoint)
            if inventory:
                inventory.check_disks(disks)
                pair_identities([o['volume_id'] for o in observations], [int(o['file_id']) for o in observations])
            pair_opens(observations, preflight)
        # Both the preflight and the final checkpoint span the complete inventory.
        old = []
        for i, disk in enumerate(disks):
            prior = dict(requests[i], checkpoint_id=preflight)
            old.append(san.confirm_generation(guests, prior, endpoints[i], observations[i],
                                              disk.data, slot_suffix=('', '_slot2')[i]))
        san.require(old[0]['receipt_id'] != old[1]['receipt_id'], 'Repeated preflight receipt')
        source.vm.preview.step('CoreSAN · beide offenen Datenträger erneut synchronisieren')
        with phase('source_drain', source.name):
            disks, observations = drain_once(source, endpoints, disks, observations, **options)
            pair_opens(observations, common['checkpoint'])
        source.vm.preview.step('CoreSAN · Quellagent bestätigt beide Datenträger gemeinsam')
        with phase('agent_confirm', source.name, peer=target.name):
            confirmed = confirm_once(source, target=target.node, checkpoint=common['checkpoint'], disks=disks, **options)
            san.require({r['receipt_id'] for r in old}.isdisjoint(r['receipt_id'] for r in confirmed),
                        'Reused prior receipt')
            pair_receipts(confirmed)
        with phase('new_checkpoint', source.name, peer=target.name):
            verified = []
            for i, receipt in enumerate(confirmed):
                verified.append(target.api(san.API+'verify', receipt))
                san.require(san.canonical(source.api(endpoints[i])) == san.canonical(observations[i]),
                            'Source changed during pair confirmation')
            pins = validate(**common, disks=disks, confirmed=confirmed, verified=verified)
            pair_receipts(verified)
    except BaseException:
        slots.abort_source(source)
        raise
    with phase('uds_close', source.name):
        slots.finish_source(source, **options)
        marker = 'AGENT_PAIR_SOURCE_VOLUMES_V1_OK slots=2' if inventory else 'AGENT_PAIR_SOURCE_OK slots=2'
        agent_input(digest(document), marker)

    target.vm.preview.step('CoreSAN · Zieldienst neu starten und beide Belege prüfen')
    if inventory:
        restart_volumes(guests, inventory)
    else:
        target.restart()
        with phase('restart_quorum', target.name):
            wait_pair_socket(target, volume)
            san.quorum(guests)
    with phase('reject_superseded', target.name):
        for receipt in old:
            target.api(san.API+'verify', receipt, expected=409, reasons=(b'missing or superseded receipt',))
    with phase('restart_verify', target.name):
        current = [target.api(san.API+'verify', receipt) for receipt in confirmed]
        checked = validate(**common, disks=disks, confirmed=confirmed, verified=current)
        san.require(checked == pins, 'CoreSAN pair changed after target restart')
        pair_receipts(current)
        target_input = san.canonical(dict(**common, **layout, data=data, slots=pins)).encode()
        agent_input(digest(target_input))
        payloads = [digest(disk.data) for disk in disks]
        manifests = [receipt['manifest']['manifest_sha256'] for receipt in confirmed]
        pair_digests(payloads, manifests)
    with phase('uds_target', target.name):
        target.vm.preview.step('CoreSAN · lokale Zielidentitäten und Belege vor OPEN prüfen')
        if inventory:
            wait_volumes(target, inventory)
        else:
            wait_pair_socket(target, volume)
        marker = slots.check_target(target, hashes, target_input, **options)
        if inventory:
            pair_identities(*slots.opened_identities(target, inventory))
        agent_input(digest(target_input), marker)
        pair_digests(payloads, manifests)
        evidence(digest(bytes.fromhex(''.join(payloads))), digest(bytes.fromhex(''.join(manifests))))
    print('CoreSAN pair verified on Disk(0) and Disk(2)', flush=True)
