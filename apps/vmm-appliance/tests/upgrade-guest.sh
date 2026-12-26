#!/bin/bash
# Single disposable single.py guest only. No cluster handoff or real peer.
set -euo pipefail
[[ "$PWD" == /lab && -b /dev/vdb && "$(cat /sys/block/vdb/ro)" == 1 ]]
[[ "$(cat /sys/block/vda/serial)" == corevm-test1 && "$(ls /sys/class/net)" == lo ]]
[[ "$(systemd-detect-virt)" =~ ^(kvm|qemu)$ ]]
[[ ! -e /etc/vmm/vmm-san.toml && ! -e /var/lib/vmm-san && ! -e /opt/vmm/vmm-san ]]
api=http://127.0.0.1:7443/api
request() { curl --noproxy '*' --max-time 25 -sS --fail-with-body "$@"; }
post() { request -H 'Content-Type: application/json' --data "$2" "$api/$1"; }
wait_for() {
    for ((i=0;i<60;i++)); do
        if "$@"; then return 0; fi
        sleep 0.3
    done
    echo "Timed out waiting for $*" >&2
    exit 1
}
node_id() { request "$api/status" | sed -n 's/.*"node_id":"\([^"]*\)".*/\1/p'; }
ready() { request "$api/health" >/dev/null; }
[[ ! -e /opt/vmm/vmm-appliance ]]
install -Dm755 vmm-san /opt/vmm/vmm-san
cat >/opt/vmm/vmm-appliance <<'RUN'
#!/bin/sh
exec /lab/ld-linux-x86-64.so.2 --library-path /lab /lab/vmm-appliance "$@"
RUN
chmod 755 /opt/vmm/vmm-appliance
install -Dm600 vmm-san.toml /etc/vmm/vmm-san.toml
install -Dm644 previous.service /etc/systemd/system/vmm-san.service
mkdir -p /vmm/san /var/lib/vmm-san /var/log/vmm /etc/systemd/network
lib=/usr/lib/x86_64-linux-gnu/libfuse3.so.3
if [[ ! -e "$lib" ]]; then install -m644 libfuse3.so.3 "$lib"; fi
cleanup() {
    if [[ -n "${pid:-}" ]]; then kill "$pid" 2>/dev/null || true; wait "$pid" || true; fi
    systemctl stop vmm-san.service || true
}
trap cleanup EXIT
net=/etc/systemd/network/10-management.network
journal=/etc/vmm/f1-rollback.json
ip link add oldnic address 52:54:00:77:00:11 type dummy
ip link set oldnic up
printf '[Match]\nMACAddress=52:54:00:77:00:11\n\n[Network]\nAddress=10.77.0.11/24\n' >"$net"
printf 'node1.site.example\n' >/etc/hostname
systemctl daemon-reload
systemctl restart systemd-networkd
systemctl start vmm-san
wait_for ready
node=$(node_id)
[[ -n "$node" ]]
echo "Initial CoreSAN node $node"
modprobe loop
post disks/create-file '{"name":"upgrade","size_bytes":268435456}' >disk || { cat disk; exit 1; }
post volumes '{"name":"upgrade","ftt":0,"max_size_bytes":16777216,"chunk_size_bytes":1048576}' >volume || { cat volume; exit 1; }
vol=$(sed -n 's/.*"id":"\([^"]*\)".*/\1/p' volume)
[[ -n "$vol" ]]
wait_for test -S "/run/vmm-san/$vol.sock"
dd if=/dev/zero of=initial bs=4096 count=1 status=none
request -X PUT --data-binary @initial "$api/volumes/$vol/files/upgrade.raw"
./coresan-io "$vol" write
data=/var/lib/vmm-san
identity=$(stat -c '%d:%i' "$data" "$data/vmm-san.db" "$data/file-disks/upgrade.img")
cp /etc/vmm/vmm-san.toml before.toml
systemctl stop vmm-san
install -m644 vmm-san.service /etc/systemd/system/vmm-san.service
systemctl daemon-reload
systemctl start vmm-san
wait_for ready
[[ "$(node_id)" == "$node" ]]
wait_for test -S "/run/vmm-san/$vol.sock"
./coresan-io "$vol"
# Seed only an unreachable peer mapping in the throwaway guest. Never count
# this record as a connected peer, a replication receipt or a quorum.
post peers/join '{"node_id":"offline-fixture","address":"http://192.0.2.9:7443","peer_port":7444,"hostname":"offline.example"}' >/dev/null
systemctl stop vmm-san
ip link del oldnic
ip link add newnic address 52:54:00:77:00:22 type dummy
ip link set newnic up
export TERM=xterm
mkfifo keys
exec 3<>keys
: >screen
script -qefc 'stty rows 24 cols 80; exec ./ld-linux-x86-64.so.2 --library-path . ./vmm-appliance --mode dcui' screen <keys >/dev/null &
pid=$!
wait_for grep -q Network screen
printf '\033OP' >&3
wait_for grep -q 'Missing management' screen
printf '\033[B\t\t\t\t\t\r' >&3
wait_for test -f "$journal"
has_ip() { ip -o -4 addr show dev newnic | grep -Fq 'inet 10.77.0.11/24 '; }
wait_for has_ip
for ((i=0;i<20;i++)); do
    sleep 0.5
    [[ -e "$journal" ]] || break
    printf k >&3
done
wait_for test ! -e "$journal"
grep -Fxq 'MACAddress=52:54:00:77:00:22' "$net"
systemctl start vmm-san
wait_for ready
[[ "$(node_id)" == "$node" ]]
cmp before.toml /etc/vmm/vmm-san.toml
[[ "$identity" == "$(stat -c '%d:%i' "$data" "$data/vmm-san.db" "$data/file-disks/upgrade.img")" ]]
request "$api/peers" >peers
grep -Fq '"node_id":"offline-fixture"' peers
grep -Fq '"address":"http://192.0.2.9:7443"' peers
grep -Fq '"peer_port":7444' peers
request "$api/volumes/$vol" | grep -Fq '"name":"upgrade"'
wait_for test -S "/run/vmm-san/$vol.sock"
request "$api/volumes/$vol/files/upgrade.raw" >after
tr '\000' Z <initial >expected
cmp expected after
echo 'CoreSAN upgrade verified: node ID, offline peer mapping, volume ID, data directory, marker and replacement NIC'
