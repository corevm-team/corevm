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

Der native CPU-Helfer akzeptiert für dieselbe Initrd genau zwei feste Paare.

| Binärdatei | SHA256 |
| --- | --- |
| `dist/qa-0043/hv-verified` | `c737641af6968680a941e0c81b9c6616776008ecf054d6db0acf2aa7ea89a877` |
| `dist/qa-0052/hv-verified` (GSI16) | `5df65617c5431c92253617558e4eb91eaf28ae08d3dfb114719d37fb43def394` |

qa-0052 ist nur für QZTcii10-phase zugelassen.
Das Modul hat SHA256 `d6f7832f08b81372a089538a59718a2476222beac51ed6486454aef7e973ca00`,
die Initrd `1971bc67b81d6d49fde51d7a415f41613d0d5aca45f8736c5867bee8bd90173b`.
Bei einer separaten COM1-Auswertung ebenfalls
`--driver-diagnostic QZTcii10-phase` angeben. Der Aufruf für fXwOR6Ga-phase
bleibt an qa-0026 gebunden.

## Abnahme auf GSI 16 mit isoliertem CPU-Transport

Allgemein hat den nativen Debian/KVM-Einzelgast `cpu-c309px7_` mit
`QZTcii10-phase` und dem isolierten Testbinary aus qa-0052 erfolgreich
beendet. Der Lauf auf Basis von `099e06f` nutzte zusätzlich die
GSI16-Zuordnung in `cvg1_native.py`. Ein unveränderter Checkout dieses
Commits allein enthält diese Zuordnung noch nicht.

| Nachweis | Ergebnis |
| --- | --- |
| `dist/coordination/cvg1-gsi16-0053.log` | CPU-Challenge, zwei exakte Frames und EOF bestätigt |
| `dist/qemu-lab/QEMU/cpu-c309px7_/com1.raw` | Debian 6.1.0-50-amd64, Frames 0 und 1 mit jeweils 16 384 Byte, PASS |
| `dist/qemu-lab/QEMU/cpu-c309px7_/pci.log` | PCI_FIRST_STATUS_CHANGED, letzter Status 0f, controlq aktiv, PCI_AHCI_OVERLAP_NONE |

Der Test `runtime::cvg1_boot::cpu::kvm_cvg1_linux_cpu_transport` lief ohne
Renderer und ohne Host-GPU-Zugriff. Die getrennte Debian/KVM-Prüfung in
`dist/coordination/vgpu-0047.log` bestand mit 60 von 60 Worker-Tests
einschließlich der CVB1-Prozessgrenze. Ein gemeinsamer GPU-Lauf, eine
Produktivfreigabe oder die genaue Ursache von EBUSY auf qa-0043 lassen
sich daraus nicht ableiten. Die alte IRQ-Gegenprobe entfällt.

### Reproduktion nach gesonderter Freigabe

Benötigt werden der Helfer mit dem festen Pin für qa-0052, der oben
angegebene Hypervisor-Build und die exakten QZTcii10-Dateien. Der
native Helfer erwartet Kernel und CPIO unter
`dist/qemu-lab/QEMU/cvg1-diagnostic-QZTcii10-phase/`. Der Kernel hat
SHA256 `d8808aa4ca188560da1e6d749dcb930c87a5fd8b11ebff1f3fa6d728af35203d`.
Falls die Bootdateien fehlen, nach der obigen Offline-Reproduktion
`cvg1_initramfs.py` mit denselben drei Argumenten ausführen.
Die Firmware-Prüfsummen unten beschreiben die lokalen Referenzdateien.
Der CLI-Helfer prüft die Binärdatei, die Bootdateien und ihre Marker.
Die folgenden Dateiprüfungen sind separat und starten keinen Gast.

```bash
sha256sum -c - <<'SUMS'
5df65617c5431c92253617558e4eb91eaf28ae08d3dfb114719d37fb43def394  dist/qa-0052/hv-verified
d8808aa4ca188560da1e6d749dcb930c87a5fd8b11ebff1f3fa6d728af35203d  dist/qemu-lab/QEMU/cvg1-diagnostic-QZTcii10-phase/cvg1-bzImage
1971bc67b81d6d49fde51d7a415f41613d0d5aca45f8736c5867bee8bd90173b  dist/qemu-lab/QEMU/cvg1-diagnostic-QZTcii10-phase/cvg1-initramfs.cpio
ae6f6aa973aaccc143f57aa960fb035fd9de4daee4ad0cd713322f8c259e7650  apps/vmmanager/assets/bios/bios.bin
a7ea86bb06a58ff969fd0942e73b8eae00cb58e4c90bccbd900f6a3a01f54fbb  apps/vmmanager/assets/bios/vgabios.bin
9ee0ec17fb867e9363014df8cd38234a019b74c2bd7123e737e1ea4465578a67  /usr/share/qemu/linuxboot_dma.bin
SUMS
```

Der folgende Befehl dokumentiert den bestandenen Lauf. Für einen späteren
Lauf muss Allgemein das KVM-Fenster ausdrücklich freigeben, alle obigen
Prüfungen müssen bestehen und der vorherige eigene Gast muss beendet sein.
Der Helfer nutzt die Laborsperre, die Einzelreservierung für Allgemein
und VMPreview. Bei belegter Sperre abbrechen. Keine automatische Wiederholung.

```bash
python3 -B tests/qemu/cvg1_native.py --authorized-kvm --cpu-transport \
  --driver-diagnostic QZTcii10-phase --binary dist/qa-0052/hv-verified
```

`Native.test_gsi16_cpu_success_publishes_to_private_monitor` prüft
den Erfolgsweg offline mit einem synthetischen Prozess und echter,
temporärer VMPreview. Die Statuskarte muss `passed` und den CPU-Transport
mit beiden PCI-Diagnosen anzeigen. Der Test erteilt keine Startfreigabe.

## Separater IRQ-Logabgleich auf qa-0043

`QZTcii10-irq` verwendet das gleiche Gastmodul wie QZTcii10-phase und
ausschließlich qa-0043. Zusätzliche Quellen sind cvg1-irq.sh, cvg1-irq.awk
und test_cvg1_irq.py. Reproduktion mit dem obigen QZTcii10-Befehl und
`--driver-diagnostic QZTcii10-irq`. Die neue Initrd hat SHA256
`0db85bed7a163368cdbcca4a586df2ff7015bb2f03921752eee45261350f5288`.

Nur bei EBUSY_PHASE_ENABLE prüft der Gast denselben einmalig gelesenen
Kernel-Logauszug auf eine eindeutige fehlgeschlagene GSI-Registrierung
für virtio-pci an 0000:00:06.0, Pin A, vor der einzigen Probe-Fehlermeldung
dieser Funktion. IRQ_GSI_FAILED bestätigt diese Fehlermeldung. Die konkrete
Leitung und ein möglicher zweiter Beleger sind daraus nicht ablesbar.
IRQ_UNCONFIRMED lässt die Ursache offen. Keine Ausgabe des Kernelprotokolls.

## Abnahme mit separatem CPU-Testworker

Allgemein hat mit dem Rust-Stand `c8cbcac` und dem Helfer mit SHA256
`3759566679496deeaf3a870ec1c1be6e1b80022a5f8a319b7e066ebd548c20c5`
den nativen Debian/KVM-Gast `cpu-nx3u_rtw` erfolgreich beendet.
`dist/coordination/cvg1-worker-0101.log` dokumentiert Exit 0 und die
Freigabe. Die Monitor-Karte meldete `passed`. Die PCI-Aufnahme bestätigt
`PCI_FIRST_STATUS_CHANGED` und `PCI_AHCI_OVERLAP_NONE`. Der Gast lieferte
zwei exakte Frames und PASS. Mit der vorherigen Challenge ergeben sich
drei Zustellungen über den separaten CPU-Prozess. Diese Abnahme umfasst
keinen Hardware-Renderer und keine GPU-Freigabe.

Der Aufruf verwendet die oben beschriebene Initrd `QZTcii10-phase` mit
demselben Kernel und denselben Firmwaredateien. Er benötigt den Helfer
mit der Option `--cpu-worker` und die folgenden beiden festen Eingaben.

| Datei | SHA256 |
| --- | --- |
| `dist/qa-0100/hv-verified` | `33ed8eda2cbc27e3c726add0678fe884a316b622ced683e0e367643841618a7d` |
| `dist/qa-0100/worker-verified` | `df246f533e881d4132a4df9f683311c4ba991c00b718c4416476b53c063deed8` |

Der folgende Aufruf wurde von Allgemein mit Einzelreservierung,
Laborsperre und Live-Monitor ausgeführt. Die Abnahme ist abgeschlossen.

```bash
python3 -B tests/qemu/cvg1_native.py --authorized-kvm \
  --cpu-worker dist/qa-0100/worker-verified --binary dist/qa-0100/hv-verified
```

Der Modus schließt `--cpu-transport` und `--gpu-worker` aus. Die geprüften
Dateideskriptoren bleiben bis zum Ende der Supervision offen. Das
Hypervisor-Testprogramm erhält den Worker über
`COREVM_CVG1_CPU_WORKER=/proc/self/fd/<Nummer>`, 35 Prozent und
2 147 483 648 Byte. Renderer, Adapter, Pool und vorgegebene Sitzungsdaten
werden aus der CVG1-Umgebung entfernt. Der Rust-Test
`runtime::cvg1_boot::kvm_cvg1_linux_cpu_worker` startet ausschließlich
`--ignored --exact worker::tests::native::external_cpu_worker` mit der
eigens erzeugten Sitzung.

Für Erfolg müssen die Gastantworten vollständig sein. Der Helfer verlangt
genau eine eigene stderr-Zeile
`CPU worker only: challenge, two exact guest frames, release verified`
sowie genau einen passenden `vgpu_release` mit EOF, Verbindungsgeneration 1,
drei Frames, drei Zustellungen, null Verwerfungen und null belegten oder
reservierten Pool-Bytes. Rust prüft die konkrete VM-ID und VM-Generation
gegen das Budget. Nach dem Gastlauf wurde die Python-Prüfung zusätzlich
auf positive u64-Werte für beide Felder begrenzt. Diese Änderung ist
offline getestet. Die zugehörigen Fixtures in `test_cvg1_worker.py`
prüfen außerdem Modustrennung, beide Hashbindungen, Deskriptorwechsel,
vorzeitigen Abbruch, Monitorstatus und Prozessbereinigung.

### CPU-Testworker nach den PCI- und VirtIO-Änderungen

Für die gemeinsame Prüfung von PCI-Konfiguration, BAR5 und MMIO-Synchronisierung
ist ein zweites Paar fest hinterlegt. Der Hypervisor
`dist/qa-0121-net/hv-verified` hat SHA256
`2abeab083dd09b32dd0deb84836ec24a4246bf975e534bcf4a98f7ed5e2091fb`.
Der Worker bleibt `dist/qa-0100/worker-verified` mit SHA256
`df246f533e881d4132a4df9f683311c4ba991c00b718c4416476b53c063deed8`.
Beide Paare erlauben ausschließlich `--cpu-worker` mit `QZTcii10-phase`.
Der Helfer prüft für jeden Pfad den zugehörigen Hash. Die bisherige
Abnahme von qa-0100 bleibt separat.

Allgemein hat den Lauf mit Stand `5863fc2` unter der Laborsperre mit einem
nativen KVM-Gast abgeschlossen. Der Aufruf dient der Reproduktion.

```bash
python3 -B tests/qemu/cvg1_native.py --authorized-kvm --cpu-worker dist/qa-0100/worker-verified --binary dist/qa-0121-net/hv-verified
```

Nur für qa-0121-net muss die gültige PCI-Aufnahme genau einmal
`first_status=01` für das CVG1-Gerät enthalten. Der Helfer bestätigt
VirtIO ACKNOWLEDGE mit `PCI_ACKNOWLEDGE_VERIFIED`. Unabhängig davon muss
die letzte Zeile eine gültige `serial`-Aufnahme mit `status=0f` einschließlich
DRIVER_OK und `controlq=true` sein. Beide Geräte müssen Memory Decode
aktiviert haben. BAR0 und BAR5 müssen gültig und überschneidungsfrei sein,
die Angabe `ahci_overlap=none` muss zur berechneten Lage passen. Erst dann
folgt `PCI_FINAL_SERIAL_VERIFIED`. Ältere Diagnosevarianten werten weiterhin
auch deaktivierte und kollidierende Bereiche aus.

Die strengere Endprüfung wurde offline am vorhandenen Beleg
`dist/qemu-lab/QEMU/cpu-pwdwh7bj` bestätigt. Der Monitor darf erst
nach beiden Nachweisen, Challenge, zwei exakten Gastframes, drei Zustellungen
und vollständiger Budgetfreigabe auf `passed` wechseln. Der Test verwendet
keinen GPU-Renderer. Die Offline-Fixtures prüfen beide Paare mit
`python3 -B -m unittest discover -s tests/qemu -p 'test_cvg1_worker.py'`.

## Optionaler nativer Ein-Gast-Lauf mit geteiltem vDRS-Worker

Nur Allgemein startet den freigegebenen Hardwarelauf nach Prüfung der beiden
Binärdateien. HV bezeichnet das native Testbinary mit vDRS-Unterstützung,
RENDERER den absoluten Workerpfad und ADAPTER die freigegebene PCI-Kennung.

```bash
env -u COREVM_CVG1_PERCENT -u COREVM_CVG1_LIMIT_BYTES \
  COREVM_CVG1_RENDERER="$RENDERER" COREVM_CVG1_ADAPTER="$ADAPTER" \
  COREVM_CVG1_POOL_BYTES=32800 python3 -B tests/qemu/cvg1_native.py \
  --authorized-kvm --gpu-worker --vdrs --binary "$HV"
```

Der Schalter setzt COREVM_CVG1_VDRS=1 nur im Kindprozess. Ohne Schalter
entfernt der Helfer die geerbte Variable. Die 32 800 Bytes sind die logische
Poolkapazität für einen synchronen Auftrag. Sie sagen nichts über physischen
VRAM oder garantierte Rechenzeit aus.

Im frischen privaten Laufverzeichnis bleiben worker.stderr und com1.raw.
Der Helfer gleicht die Startkennung aus dem nativen Test, den gewarteten
Worker-Exit, Adapter und Pool mit dem vollständigen Workerprotokoll ab.
Nach Challenge, zwei Gastframes, drei Zustellungen, leerem Pool und allen
vier COM1-Zeilen entsteht vdrs.json mit SHA256 des Workerlogs und drei
GPU-Zeitdifferenzen in Ausführungsreihenfolge. Der erste Wert gehört zur
Challenge. Die Ausgabe enthält keine Rohdaten. Ein einzelner Gast belegt
keine Fairness unter Konkurrenz.
