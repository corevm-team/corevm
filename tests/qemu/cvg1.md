# CVG1 auf Debian 6.1.0-50-amd64

## Offline-Fixtures

Im Checkout ab dem Repository-Stamm unter Linux mit Python ab 3.11, BusyBox
mit sh und awk, cpio und zugänglichem /proc ausführen. Die Prozessprüfungen
verwenden kurzlebige Python-Fixtures und temporäre Sperrdateien. Für die
Fixtures sind weder dist noch Firmware, QEMU, Hardware oder Gastdateien nötig.

```bash
python3 -B -m unittest discover -s tests/qemu -p 'test_cvg1*.py'
```

Zum versionierten Satz in tests/qemu gehören die folgenden Dateien.

- cvg1_initramfs.py, cvg1_native.py, cvg1_reproduce.py, cvg1.md und cvg1-bookworm.sha256
- cvg1-init.sh, cvg1-driver.sh, cvg1-driver-v1.sh, cvg1-probe.sh, cvg1-pci.sh,
  cvg1-pci-v1.sh, cvg1-bar.sh, cvg1-child.sh, cvg1-reservation.sh und cvg1-iomem.sh
- cvg1-reservation-v1.awk, cvg1-reservation.awk und cvg1-iomem.awk
- test_cvg1_initramfs.py, test_cvg1_native.py, test_cvg1_pci_errno.py,
  test_cvg1_reservation.py und test_cvg1_iomem.py

Die Importkette nutzt zusätzlich single.py, lab.py, iso_metrics.py, network_check.py,
shared_storage.py und probe_link.py im selben Verzeichnis sowie
tools/qemu-debian-migration.py und tools/test-live/preview.py.

## Echte Eingaben separat prüfen

Die folgenden Schritte benötigen readelf, modinfo und sha256sum. ROOTFS und
GUEST müssen absolute Verzeichnisse sein. Die Referenz verwendet einen
vorbereiteten Bookworm-Dateibaum und den GPU-Build 6.1.0-50-amd64.fXwOR6Ga.
Die Verzeichnisse können außerhalb des Checkouts liegen. Die Prüfsummenliste
beschreibt die verwendeten elf Dateien im Rootfs. Die statische BusyBox
stammt separat aus /usr/bin. Der Prüfer liest die Gastquellenreferenz
apps/vmm-vgpu/guest/guest-test.sh aus dem Checkout. Die Datei eine Ebene
höher hat anderen Inhalt.

```bash
set -eu
: "${ROOTFS:?}" "${GUEST:?}"
manifest="$PWD/tests/qemu/cvg1-bookworm.sha256"
(cd "$ROOTFS" && sha256sum -c "$manifest")
printf '%s  %s\n' df12634c17fcdca839ae5dc47d7627b7558511f7645de7c99ccf097a0f28ed5b /usr/bin/busybox | sha256sum -c -
python3 -B tests/qemu/cvg1_reproduce.py --rootfs "$ROOTFS" --guest "$GUEST" --driver-diagnostic fXwOR6Ga-iomem
```

GUEST enthält corevm_cvg1.ko, das statische cvg1-test, guest-test.sh und
SHA256SUMS in dieser Reihenfolge der drei Nutzdateien. Die Prüfung kontrolliert
die Dateien, Gastmodulidentität, Modulabhängigkeiten, vermagic und statische
Bindung. Sie erzeugt das Archiv im Speicher und prüft Kernel, CPIO und
Diagnosemarker mit denselben Vorgaben wie der native Helfer. Fehlende
Eingaben oder Abweichungen führen zum Abbruch. Dieser Schritt schreibt
keine Artefakte. Für diese Kombination gilt der Initrd-SHA256
`c8a1fa2971758b78a25864d14d58e2533f8012aafe88f4ccc8d001c8d8babc62`.

Für die Dateiausgabe nach bestandener Prüfung dient derselbe Aufruf mit
cvg1_initramfs.py anstelle von cvg1_reproduce.py. Der Builder legt
dist/qemu-lab/QEMU/cvg1-diagnostic-fXwOR6Ga-iomem an und überschreibt
keine bestehenden Dateien. Ein Lauf erfordert zusätzlich den freigegebenen
Hypervisor-Testbuild, die Firmware unter apps/vmmanager/assets/bios,
/usr/share/qemu/linuxboot_dma.bin und die koordinierte KVM-Freigabe.
Die Reproduktion belegt ausschließlich den Zusammenbau aus den gelieferten
Eingaben. Ein Neubau von Gastmodul, Testclient oder Hypervisor aus Quellen
ist damit nicht belegt.

## Erste PCI-Probe im isolierten CPU-Gast

Die Variante `fXwOR6Ga-phase` ergänzt cvg1-phase.sh, cvg1-phase.awk und
test_cvg1_phase.py. Die Befehle zur Offline-Reproduktion oben gelten mit
diesem Variantennamen und dem CPIO-SHA256
`a319b635e89f773c6b72381b7b08d59075e060d7ae78096da2ba8143116b14f3`.
Das Tracefs-Skript ist ausschließlich für PID 1 der Test-Initrd vorgesehen.
Die Offline-Tests verwenden synthetische Zeilen. Sie aktivieren kein Tracing.

Der Gast begrenzt die Aufzeichnung auf das erste Laden von virtio_pci.
Er fordert genau einen möglichen VirtIO-PCI-Kandidaten 0000:00:06.0
mit ID 1af4:1050. Nur ein vollständiger Aufruf der Loader-PID mit
passendem EBUSY für diesen Slot erlaubt eine Zuordnung. Eintritt und
Rückgabe müssen in der erwarteten Reihenfolge vorliegen. Die BAR-Maske
muss bei jeder ausgewerteten Anforderung genau 1 sein.

| Suffix nach errno_EBUSY | Direkt beobachtete Rückgabe |
| --- | --- |
| PHASE_ENABLE | pci_enable_device liefert -16 |
| PHASE_BAR0 | pci_request_selected_regions liefert -16 für Maske 1 |
| PHASE_AFTER_BAR | BAR-Anforderung erfolgreich, vp_modern_probe liefert -16 |
| PHASE_REGISTER | Moderne Probe erfolgreich, register_virtio_device liefert -16 |
| PHASE_UNKNOWN | Keine eindeutige Messkette |

Das konkrete Debian-System muss das Vormerken der Probe im noch ungeladenen
Modul unterstützen. Fehlende Messabdeckung, abweichende PID, Überlauf
und unerwartete Aufrufe liefern keine Phasenzuordnung. Ein fehlendes Kind
allein belegt keinen Fehler in register_virtio_device. Keine Wiederholung
der Belegungsprüfung, keine Treiberneubindung und keine Ausgabe der Tracezeilen.

## PID-1-Variante QZTcii10-phase

Diese separate CPU-Diagnose verwendet zusätzlich `cvg1-probe-pid1.sh`.
Sie übernimmt die erste PCI-Phasenmessung. Das Gastmodul löscht beim
Abbau einer Bindung seinen letzten Diagnosewert. Daher bedeutet 0 hier
`probe_no_result`. Ein fehlendes Attribut ergibt `probe_unavailable`,
unbekannte oder mehrzeilige Antworten ergeben `probe_unknown`.
Die übrigen festen Codes 1, 2, 10–17, 20–26 und 30 bleiben erhalten.
Code 1 allein reicht für keinen Transportnachweis.

```bash
python3 -B tests/qemu/cvg1_reproduce.py \
  --rootfs dist/qa-2149/dist/iso-build/rootfs-coresan \
  --guest dist/qa-0045/dist/qemu-lab/GPU/guest/6.1.0-50-amd64.QZTcii10 \
  --driver-diagnostic QZTcii10-phase
```

Der native CPU-Helfer akzeptiert dafür ausschließlich qa-0043/hv-verified
mit SHA256 `c737641af6968680a941e0c81b9c6616776008ecf054d6db0acf2aa7ea89a877`.
Das Modul hat SHA256 `d6f7832f08b81372a089538a59718a2476222beac51ed6486454aef7e973ca00`,
die Initrd `1971bc67b81d6d49fde51d7a415f41613d0d5aca45f8736c5867bee8bd90173b`.
Bei einer separaten COM1-Auswertung ebenfalls
`--driver-diagnostic QZTcii10-phase` angeben. Der Aufruf für fXwOR6Ga-phase
bleibt an qa-0026 gebunden.
