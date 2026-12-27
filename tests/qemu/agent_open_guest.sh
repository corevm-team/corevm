#!/bin/bash
# Only inside single.py's disposable Debian guest. Never run on the host.
set +x
set -euo pipefail
umask 077
export LC_ALL=C

stage=guest
fail() { printf 'AGENT_OPEN_FAILED %s\n' "$stage" >&2; exit 1; }
[[ $EUID == 0 && $PWD == /lab && $(pwd -P) == /lab && $0 == run.sh ]] || fail
[[ -b /dev/vda && -b /dev/vdb && $(< /sys/block/vda/serial) == corevm-test1 ]] || fail
[[ $(< /sys/block/vda/ro) == 0 && $(< /sys/block/vdb/ro) == 1 ]] || fail
[[ $(ls /sys/class/net) == lo && ! -e /run/vmm-san && ! -L /run/vmm-san ]] || fail
[[ ! -v VMM_SAN_SOCK_DIR && ! -e open-lab && ! -L open-lab ]] || fail
for tool in curl ss ip; do command -v "$tool" >/dev/null || fail; done
port=18975
listeners=$(ss -Hltn "sport = :$port")
[[ -z $listeners ]] || fail
stage=payload
fuse=(libfuse3.so.*)
[[ ${#fuse[@]} == 1 ]] || fail
for file in vmm-san agent-open-tests ld-linux-x86-64.so.2 \
            libgcc_s.so.1 libm.so.6 libc.so.6 "${fuse[0]}"; do
    [[ -s $file && -f $file && ! -L $file ]] || fail
done
[[ -x ./vmm-san && -x ./agent-open-tests && -x ./ld-linux-x86-64.so.2 ]] || fail

root=/lab/open-lab
mkdir "$root" "$root/data" "$root/mounts" "$root/chunks" /run/vmm-san
[[ ${fuse[0]} == libfuse3.so.4 ]] || ln -s "${fuse[0]}" libfuse3.so.4
ip link set lo up
volume=$(< /proc/sys/kernel/random/uuid)
secret=$(< /proc/sys/kernel/random/uuid)$(< /proc/sys/kernel/random/uuid)
printf 'X-CoreSAN-Secret: %s\n' "$secret" >"$root/header"
cat >"$root/san.toml" <<CONFIG
[server]
bind="127.0.0.1"
port=$port
[peer]
port=18976
secret="$secret"
[data]
data_dir="$root/data"
fuse_root="$root/mounts"
[benchmark]
enabled=false
[dedup]
enabled=false
CONFIG

pid=
tester=
cleanup() {
    local rc=$?
    trap - EXIT INT TERM HUP
    for child in "$tester" "$pid"; do
        if [[ -n $child ]]; then
            kill -TERM "$child" 2>/dev/null || true
            wait "$child" 2>/dev/null || true
        fi
    done
    if (( rc )); then printf 'AGENT_OPEN_ABORTED %s\n' "$stage" >&2; fi
}
trap cleanup EXIT
trap 'exit 1' INT TERM HUP

api() {
    local path=$1 expected=${2:-200} code
    local args=()
    if [[ $# == 3 ]]; then args=(-H 'Content-Type: application/json' --data-binary "$3"); fi
    kill -0 "$pid" 2>/dev/null || fail
    code=$(curl -q --noproxy '*' -s --max-time 4 -H "@$root/header" "${args[@]}" \
        -o "$root/response" -w '%{http_code}' "http://127.0.0.1:$port/api/$path")
    [[ $code == "$expected" ]] || fail
    response=$(< "$root/response")
}

stage=service
loader=(./ld-linux-x86-64.so.2 --library-path /lab)
"${loader[@]}" ./vmm-san --config "$root/san.toml" >"$root/service.log" 2>&1 &
pid=$!
for i in {1..150}; do
    kill -0 "$pid" 2>/dev/null || fail
    listeners=$(ss -Hltnp "sport = :$port")
    [[ -z $listeners ]] || break
    sleep .1
done
[[ $listeners == *"127.0.0.1:$port "* && $listeners == *"pid=$pid,"* ]] || fail
api status
[[ $response == *'"running":true,'* && $response == *'"volumes":[],'* &&
   $response == *'"peer_count":0,'* && $response == *'"claimed_disks":0,'* &&
   $response == *'"quorum_status":"solo"'* ]] || fail
uuid='[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}'
[[ $volume =~ ^$uuid$ && $response =~ \"node_id\":\"($uuid)\" ]] || fail
node=${BASH_REMATCH[1]}

stage=volume
api volumes/sync 200 "{\"id\":\"$volume\",\"name\":\"lab-$volume\",\"ftt\":0,\"chunk_size_bytes\":4096,\"local_raid\":\"stripe\"}"
[[ $response == *'"synced":true'* && $response == *'"already_exists":false'* ]] || fail
api "volumes/$volume/backends" 201 "{\"path\":\"$root/chunks\"}"
[[ $response == *"\"path\":\"$root/chunks\""* && $response == *"\"node_id\":\"$node\""* &&
   $response == *'"status":"online"'* ]] || fail
sock=/run/vmm-san/$volume.sock
for i in {1..100}; do [[ -S $sock ]] && break; sleep .1; done
[[ -S $sock && ! -L $sock ]] || fail

stage=files
api "volumes/$volume/files"
[[ $response == '[]' ]] || fail
for disk in disk-a.raw disk-b.raw; do
    api file-meta/sync 200 "{\"volume_id\":\"$volume\",\"rel_path\":\"$disk\",\"version\":0,\"size_bytes\":0,\"chunk_count\":0,\"chunk_size_bytes\":4096}"
done
api "volumes/$volume/files"
# CoreSAN lists flat FileEntry objects ordered by rel_path.
entries='^\[\{"rel_path":"disk-a\.raw","size_bytes":0,[^{}]*\},\{"rel_path":"disk-b\.raw","size_bytes":0,[^{}]*\}\]$'
[[ $response =~ $entries ]] || fail

stage=agent
testname=agent::open_guest::guest_coresan_open
COREVM_OPEN_VOLUME="$volume" COREVM_OPEN_NODE="$node" COREVM_OPEN_SECRET="$secret" COREVM_OPEN_PORT="$port" \
    "${loader[@]}" ./agent-open-tests --ignored --exact "$testname" --test-threads=1 \
    >"$root/result" 2>&1 &
tester=$!
wait "$tester" || { tester=; fail; }
tester=
[[ $(grep -Fxc "test $testname ... ok" "$root/result") == 1 ]] || fail
[[ $(grep -c '^test result:' "$root/result") == 1 ]] || fail
grep -q '^test result: ok\. 1 passed; 0 failed; 0 ignored;' "$root/result" || fail
stage=shutdown
kill -INT "$pid"
wait "$pid" || { pid=; fail; }
pid=
printf 'AGENT_OPEN_OK files=2 tests=1 service_stopped=1\n'
