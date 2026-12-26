#!/bin/bash
# Provision only the new appliance service in a disposable single.py guest.
set -euo pipefail
[[ "$PWD" == /lab && -b /dev/vdb && "$(cat /sys/block/vdb/ro)" == 1 ]]
[[ "$(cat /sys/block/vda/serial)" == corevm-test1 && "$(ls /sys/class/net)" == lo ]]
[[ "$(systemd-detect-virt)" =~ ^(kvm|qemu)$ ]]
[[ ! -e /etc/vmm/vmm-san.toml && ! -e /var/lib/vmm-san && ! -e /opt/vmm/vmm-san ]]
[[ ! -e /opt/vmm/vmm-appliance ]]
install -Dm755 vmm-san /opt/vmm/vmm-san
cat >/opt/vmm/vmm-appliance <<'RUN'
#!/bin/sh
exec /lab/ld-linux-x86-64.so.2 --library-path /lab /lab/vmm-appliance "$@"
RUN
chmod 755 /opt/vmm/vmm-appliance
install -Dm600 vmm-san.toml /etc/vmm/vmm-san.toml
install -Dm644 vmm-san.service /etc/systemd/system/vmm-san.service
expect_blocked() {
    if /opt/vmm/vmm-appliance --mode check-san 2>diagnosis; then exit 1; fi
    grep -F "$1" diagnosis
}
expect_blocked 'Missing CoreSAN data directory'
[[ ! -e /var/lib/vmm-san ]]
partial=$(mktemp -d)
echo previous >"$partial/vmm-san.db-wal"
sed "s@/var/lib/vmm-san@$partial@" vmm-san.toml >/etc/vmm/vmm-san.toml
expect_blocked 'CoreSAN database missing'
[[ ! -e "$partial/vmm-san.db" && "$(cat "$partial/vmm-san.db-wal")" == previous ]]
incomplete=$(mktemp -d)
python3 -IB -c 'import sqlite3,sys; sqlite3.connect(sys.argv[1]).execute("CREATE TABLE node_settings(key TEXT PRIMARY KEY, value TEXT NOT NULL)")' "$incomplete/vmm-san.db"
sed "s@/var/lib/vmm-san@$incomplete@" vmm-san.toml >/etc/vmm/vmm-san.toml
sha256sum "$incomplete/vmm-san.db" >partial.sha
expect_blocked 'CoreSAN node ID missing'
sha256sum -c partial.sha
[[ "$(ls -A "$incomplete")" == vmm-san.db ]]
[[ ! -e /etc/vmm/vmm-server.toml && ! -e /mnt/legacy ]]
printf '[storage]\ndefault_pool="/mnt/legacy/images"\n' >/etc/vmm/vmm-server.toml
cp /etc/vmm/vmm-server.toml legacy.toml
if /opt/vmm/vmm-appliance --mode check-storage 2>diagnosis; then exit 1; fi
grep -F 'No fallback' diagnosis
cmp legacy.toml /etc/vmm/vmm-server.toml
[[ ! -e /mnt/legacy ]]
install -m600 vmm-san.toml /etc/vmm/vmm-san.toml
# Only the default location can carry an installer marker. Create it
# exclusively in this fresh guest before any daemon has been started.
nil_case=$(mktemp -d /var/lib/.corevm-nil.XXXXXXXX)
(
    set -euo pipefail
    mkdir /var/lib/vmm-san
    cd /var/lib/vmm-san
    touch .corevm-first-boot
    python3 -IB - <<'PYTHON'
import sqlite3
import uuid
db = sqlite3.connect("vmm-san.db")
db.execute("CREATE TABLE node_settings(key TEXT PRIMARY KEY, value TEXT NOT NULL)")
db.execute("INSERT INTO node_settings VALUES('node_id', ?)", (str(uuid.UUID(int=0)),))
db.commit()
db.close()
PYTHON
    sha256sum vmm-san.db .corevm-first-boot >"$nil_case/before.sha"
    for mode in check-san prepare-san confirm-san; do
        if /opt/vmm/vmm-appliance --mode "$mode" >"$nil_case/result" 2>&1; then
            echo "Unexpected acceptance of nil identity in $mode" >&2
            exit 1
        fi
        grep -Fq 'Invalid CoreSAN node ID (nil)' "$nil_case/result"
        sha256sum --status -c "$nil_case/before.sha"
        [[ "$(LC_ALL=C ls -A)" == $'.corevm-first-boot\nvmm-san.db' ]]
    done
)
# Keep the entire negative fixture apart from the real service startup.
mv -T /var/lib/vmm-san "$nil_case/rejected"
echo 'CoreSAN: nil identity rejected, database and marker preserved'
mkdir /var/lib/vmm-san
mkdir -p /vmm/san /var/log/vmm
expect_blocked 'Empty CoreSAN directory'
touch /var/lib/vmm-san/.corevm-first-boot
# Simulate the daemon exiting before its first DB write.
/opt/vmm/vmm-appliance --mode prepare-san
if /opt/vmm/vmm-appliance --mode confirm-san 2>diagnosis; then exit 1; fi
grep -F 'First boot incomplete' diagnosis
[[ ! -e /var/lib/vmm-san/vmm-san.db ]]
/opt/vmm/vmm-appliance --mode check-san
test -f /var/lib/vmm-san/.corevm-first-boot
lib=/usr/lib/x86_64-linux-gnu/libfuse3.so.3
if [[ ! -e "$lib" ]]; then install -m644 libfuse3.so.3 "$lib"; fi
systemctl daemon-reload
trap 'systemctl stop vmm-san.service || true' EXIT
if ! systemctl enable --now vmm-san.service; then
    journalctl -u vmm-san.service -b --no-pager -n 16
    exit 1
fi
systemctl is-active --quiet vmm-san.service
test ! -e /var/lib/vmm-san/.corevm-first-boot
test -S /run/vmm-san/mgmt.sock
test "$(stat -c %a /run/vmm-san)" = 750
test "$(stat -c %a /etc/vmm/vmm-san.toml)" = 600
ss -xlH | grep -F /run/vmm-san/mgmt.sock
for i in {1..20}; do
    if curl --noproxy '*' -fsS --max-time 2 http://127.0.0.1:7443/api/status >status; then break; fi
    sleep 1
done
grep -q '"node_id"' status
curl --noproxy '*' -fsS --max-time 5 http://127.0.0.1:7443/api/peers >peers
ss -ltnH | grep -F ':7443 '
if ss -ltnH | grep -q ':7444 '; then echo 'Separate peer port listening'; else echo 'No separate 7444 listener'; fi
expect_blocked 'Management UDS already in use'
/opt/vmm/vmm-appliance --mode diagnose-san
id_before=$(grep -o '"node_id":"[^"]*"' status)
systemctl restart vmm-san.service
curl --noproxy '*' --retry 5 --retry-connrefused -fsS --max-time 5 http://127.0.0.1:7443/api/status | grep -Fq "$id_before"
/opt/vmm/vmm-appliance --mode diagnose-san
echo 'CoreSAN: installed unit, management UDS, status and peer API verified'
systemctl stop vmm-san.service
trap - EXIT
