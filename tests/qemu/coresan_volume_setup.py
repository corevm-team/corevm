"""Opt-in lab preparation only, after Guest.start(pair=True) on both nodes."""
import re

import coresan as san
from coresan_pair import wait_pair_socket
from coresan_volumes import VolumePair


def _check_guest(guest, index):
    san.require(guest.pair and guest.running and guest.index == index
                and re.fullmatch(r'/var/tmp/coresan\.[a-zA-Z0-9]{8}', guest.root or ''),
                'Expected disposable CoreSAN pair guest')


def wait_volumes(guest, pair, *, after_restart=False):
    for pin in pair.bindings:
        if after_restart:
            guest.vm.preview.step(f'Nach Neustart · Zielsocket Disk({pin.slot}) prüfen')
        try:
            wait_pair_socket(guest, pin.volume)
        except (RuntimeError, OSError):
            if after_restart:
                guest.vm.preview.finish(False, f'Nach Neustart · Socket Disk({pin.slot}) nicht bestätigt')
            raise


def _check_setup(guests, pair):
    source, target = guests
    san.require(isinstance(pair, VolumePair) and source.node != target.node, 'Invalid pair setup')
    for i, guest in enumerate(guests):
        _check_guest(guest, i)


def provision_volumes(guests, key, pair):
    _check_setup(guests, pair)
    source = guests[0]
    first, second = pair.bindings
    for guest in guests:
        # Guest.start created chunks under its fresh mktemp directory.
        guest.run('test ! -L chunks && test -d chunks && entries=$(ls -A chunks) && test -z "$entries" && '
                  'mkdir -m 700 chunks-2')
    san.provision(guests, key, first.volume, second=second.volume)
    with san.phase('pair_prepare', source.name):
        source.api('file-meta/sync', dict(volume_id=second.volume, rel_path=second.rel_path, size_bytes=0,
                                          version=0, chunk_count=0, chunk_size_bytes=san.CHUNK))
        for guest in guests:
            wait_volumes(guest, pair)


def restart_volumes(guests, pair):
    _check_setup(guests, pair)
    target = guests[1]
    target.restart()
    with san.phase('restart_quorum', target.name):
        wait_volumes(target, pair, after_restart=True)
        target.vm.preview.step('Nach Neustart · Zielquorum prüfen')
        san.quorum(guests)
