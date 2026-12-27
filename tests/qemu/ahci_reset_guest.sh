#!/bin/bash
# Guest payload for single.py only. Run one real CoreSAN service at a time.
set -euo pipefail
test "$PWD" = /lab
test "$(cat /sys/block/vdb/ro)" = 1
test "$(ls /sys/class/net)" = lo
test ! -e /run/vmm-san/hv-test.sock
mkdir hv-data reset-sockets
mkdir -p /run/vmm-san
ip link set lo up
fuse=(libfuse3.so.*)
[[ ${#fuse[@]} = 1 && -f ${fuse[0]} ]]
[[ ${fuse[0]} = libfuse3.so.4 ]] || ln -s "${fuse[0]}" libfuse3.so.4
cat >hv.toml <<'CONFIG'
[server]
bind="127.0.0.1"
port=18975
[peer]
secret="ephemeral-test"
[data]
data_dir="/lab/hv-data"
fuse_root="/lab/hv-data/mounts"
[benchmark]
enabled=false
[dedup]
enabled=false
[logging]
level="info"
CONFIG

pid=
stop_service() {
    if [[ -n $pid ]]; then
        kill -TERM "$pid" 2>/dev/null || true
        wait "$pid" || true
        pid=
    fi
}
trap stop_service EXIT
trap 'exit 1' INT TERM
loader=(./ld-linux-x86-64.so.2 --library-path .)
export VMM_SAN_SOCK_DIR=/lab/reset-sockets
phases=(bootstrap disk)
prepare_args=()
if [[ -x ./ram-tests ]]; then
    test ! -e ./hv-tests
    phases=(bootstrap write read)
    prepare_args=(--ram)
fi
for phase in "${phases[@]}"; do
    if [[ $phase = write || $phase = read ]]; then
        export VMM_SAN_SOCK_DIR="/lab/$phase-sockets"
        mkdir "$VMM_SAN_SOCK_DIR"
        ln -s "$VMM_SAN_SOCK_DIR/hv-test.sock" /run/vmm-san/hv-test.sock
    fi
    "${loader[@]}" ./vmm-san --config hv.toml >"$phase.log" 2>&1 &
    pid=$!
    for _ in {1..150}; do
        kill -0 "$pid" || { tail -20 "$phase.log"; exit 1; }
        if [[ $phase = bootstrap ]]; then
            if [[ -f $phase.log ]] && grep -q 'Listening on' "$phase.log"; then break; fi
        elif [[ -S $VMM_SAN_SOCK_DIR/hv-test.sock ]]; then break; fi
        sleep 0.1
    done
    if [[ $phase = bootstrap ]]; then
        grep -q 'Listening on' "$phase.log" || { tail -20 "$phase.log"; exit 1; }
        stop_service
        "${loader[@]}" ./prepare "${prepare_args[@]}"
    elif [[ $phase = write || $phase = read ]]; then
        test -S "$VMM_SAN_SOCK_DIR/hv-test.sock" || { tail -20 "$phase.log"; exit 1; }
        COREVM_RAM_PHASE=$phase "${loader[@]}" ./ram-tests --exact \
            checkpoint::coresan_guest::guest_coresan_ram_restart \
            --ignored --nocapture --test-threads 1 2>&1 | tee "/lab/$phase.result"
        grep -Fq "CoreSAN RAM $phase frames=4 pages=3,1,1,0 close=1" "/lab/$phase.result"
        grep -Fq 'test result: ok. 1 passed; 0 failed; 0 ignored;' "/lab/$phase.result"
        kill -INT "$pid"
        wait "$pid"
        pid=
        unlink /run/vmm-san/hv-test.sock
        if [[ $phase = read ]]; then exit 0; fi
    fi
done
test -S "$VMM_SAN_SOCK_DIR/hv-test.sock" || { tail -20 disk.log; exit 1; }
"${loader[@]}" ./hv-tests --exact devices::ahci::coresan_reset::guest_coresan_ahci_reset \
    --ignored --nocapture --test-threads 1 2>&1 | tee /lab/result
grep -Fxq 'CoreSAN AHCI reset verified port=2 slot=0 held=1 stale_dma=0 stale_irq=0 completed=1 close=1' /lab/result ||
    grep -Fq '... CoreSAN AHCI reset verified port=2 slot=0 held=1 stale_dma=0 stale_irq=0 completed=1 close=1' /lab/result
grep -Fq 'test result: ok. 1 passed; 0 failed; 0 ignored;' /lab/result
