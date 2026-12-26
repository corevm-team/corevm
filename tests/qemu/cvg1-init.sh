#!/bin/busybox sh
# PID 1 in the diskless test guest only.
[ "$$" = 1 ] || exit 1
bb=/bin/busybox
exec </dev/console >/dev/console 2>&1
stop_guest() {
    "$bb" poweroff -f
    "$bb" halt -f
    while :; do "$bb" sleep 60; done
}
fail() {
    echo "CVG1 FAIL $1"
    stop_guest
}
[ "$("$bb" uname -r)" = 6.1.0-50-amd64 ] || fail kernel
"$bb" mount -t devtmpfs devtmpfs /dev || fail dev
"$bb" mount -t sysfs sysfs /sys || fail sys
"$bb" mount -t proc proc /proc || fail proc
cd /guest || fail guest
"$bb" sha256sum -c SHA256SUMS >/dev/null || fail checksum
for module in virtio virtio_ring virtio_pci_legacy_dev virtio_pci_modern_dev virtio_pci corevm_cvg1; do
    "$bb" insmod "./$module.ko" || fail "$module"
done
# DRIVER_CHECK
echo 'CVG1 BEGIN 6.1.0-50-amd64'
"$bb" timeout 30 /bin/bash ./guest-test.sh || fail guest-test
echo 'CVG1 PASS'
stop_guest
