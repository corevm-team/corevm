#!/bin/bash
# Only run via tests/qemu/single.py on a fresh NoCloud overlay.
set -euo pipefail
[[ "$PWD" == /lab && -x ./vmm-appliance && -b /dev/vdb ]]
[[ "$(cat /sys/block/vdb/ro)" == 1 && "$(cat /sys/block/vda/serial)" == corevm-test1 ]]
[[ "$(systemd-detect-virt)" =~ ^(kvm|qemu)$ ]]
[[ "$(ls /sys/class/net)" == lo ]]
echo "Isolated NoCloud guest verified"
if [[ -f coresan-guest.sh ]]; then bash coresan-guest.sh; fi
cat >dcui <<'RUN'
#!/bin/bash
if [[ -x ./ld-linux-x86-64.so.2 ]]; then
    exec ./ld-linux-x86-64.so.2 --library-path . ./vmm-appliance "$@"
fi
exec ./vmm-appliance "$@"
RUN
chmod 700 dcui
./dcui --help >/dev/null
export TERM=xterm
net=/etc/systemd/network/10-management.network
journal=/etc/vmm/f1-rollback.json
[[ ! -e "$net" && ! -e "$journal" ]]
mkdir -p /etc/systemd/network /etc/vmm
ip link add f1test address 52:54:00:77:00:11 type dummy
ip link set f1test up
printf '[Match]\nMACAddress=52:54:00:77:00:11\n\n[Network]\nAddress=10.77.0.11/24\n' >"$net"
printf 'node1\n' >/etc/hostname
cp "$net" original
systemctl start systemd-resolved
systemctl restart systemd-networkd
has_ip() { ip -o -4 addr show dev f1test | grep -Fq "inet 10.77.0.$1/24 "; }
wait_for() {
    for ((i=0;i<100;i++)); do
        if "$@"; then return 0; fi
        sleep 0.2
    done
    echo "Failed waiting for $*" >&2
    ip -br -4 addr >&2
    readlink /etc/resolv.conf >&2 || true
    tr '\033' '\n' <screen | grep -E '[a-zA-Z]{3}' | tail -25 >&2 || true
    exit 1
}
wait_for has_ip 11
echo "Initial networkd address verified"
: >screen
mkfifo keys
exec 3<>keys
script -qefc 'stty rows 24 cols 80; exec ./dcui --mode dcui' screen <keys >/dev/null &
pid=$!
trap 'kill "$pid" 2>/dev/null || true; wait "$pid" || true' EXIT
wait_for grep -q Network screen
printf '\033OP' >&3
wait_for grep -q 'Network Configuration' screen
# Interface -> Mode -> Address. Replace the final "11/24" by "21/24".
printf '\t\t\177\177\177\177\17721/24\t\t10.77.0.2\t.site.example\r' >&3
wait_for test -f "$journal"
wait_for has_ip 21
printf '\033' >&3
wait_for test ! -e "$journal"
wait_for has_ip 11
cmp original "$net"
if has_ip 21; then echo "Stale trial address" >&2; exit 1; fi
grep -Fxq node1 /etc/hostname
echo 'F1 rollback verified'
# Return to the preserved draft. Enter alone must never confirm the trial.
printf '\r\r' >&3
wait_for test -f "$journal"
wait_for has_ip 21
# Ratatui emits incremental updates. The complete confirmation string need
# not be contiguous in the PTY byte stream. Check the actual commit below.
[[ "$(cat /sys/class/net/f1test/carrier)" == 1 ]]
for ((i=0;i<20;i++)); do
    sleep 0.5
    [[ -e "$journal" ]] || break
    printf 'k' >&3
done
wait_for test ! -e "$journal"
grep -Fxq 'Address=10.77.0.21/24' "$net"
wait_for has_ip 21
if has_ip 11; then echo "Stale original address" >&2; exit 1; fi
grep -Fxq 'DNS=10.77.0.2' "$net"
grep -Fxq node1.site.example /etc/hostname
getent -s files hosts node1 | grep -E 'node1[.]site[.]example[[:space:]]+node1'
if [[ ! -L /etc/resolv.conf ]]; then
    grep -Fxq 'nameserver 10.77.0.2' /etc/resolv.conf
else
    systemctl is-active --quiet systemd-resolved
    wait_for grep -Fq 'nameserver 10.77.0.2' /run/systemd/resolve/resolv.conf
    resolvectl dns f1test | grep -F 10.77.0.2
fi
echo 'F1 confirmation verified'
echo 'Site FQDN, short alias and DNS verified'

# NoCloud has tzdata but normally lacks chrony. Verify persistence even
# when F6 has to report that it could not restart the missing service.
mkdir -p /etc/chrony
test -f /usr/share/zoneinfo/America/Argentina/Buenos_Aires
ln -sfn /usr/share/zoneinfo/America/Argentina/Buenos_Aires /etc/localtime
printf 'UTC\n' >/etc/timezone
printf 'server time.site.example iburst\n' >/etc/chrony/chrony.conf
printf '\r\033[17~' >&3
wait_for grep -q 'time.site.example' screen
printf '\t\t\ts\r' >&3
wait_for grep -Fxq 'server time.site.examples iburst' /etc/chrony/chrony.conf
grep -Fxq America/Argentina/Buenos_Aires /etc/timezone
[[ "$(date +%z)" == -0300 ]]
echo 'F6 timezone and NTP input persisted'
if [[ ! -x /usr/sbin/chronyd ]]; then
    wait_for grep -q 'partially' screen
    echo 'Missing chrony service reported'
fi
