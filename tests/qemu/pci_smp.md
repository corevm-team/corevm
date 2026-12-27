# PCI-SMP mit einem nativen Debian/KVM-Gast

Der separate Test startet genau einen Gast mit zwei vCPUs ohne Disk, Netzwerk
oder Worker. CPU 0 liest über CFC, CPU 1 über ECAM. Die Überlappung zählt
gleichzeitig laufende Dispatch-Vorgänge vor der PCI-Serialisierung.

## Offline prüfen

```bash
python3 -B tests/qemu/pci_smp.py --check-inputs
python3 -B -m unittest discover -s tests/qemu -p 'test_pci_smp*.py'
```

Der Helfer bindet die Pfade und SHA-256-Werte in `INPUTS` für
`dist/qa-0132-smp/hv-verified` (5863fc2 plus native-smp.patch),
`dist/qemu-lab/Hypervisor/smp/smp.cpio`, `dist/qemu-lab/QEMU/cvg1-bzImage`,
linuxboot_dma.bin und beide BIOS-Dateien. Der Testname ist fest auf
`runtime::loop_core::pci_smp::kvm_linux_pci_smp` begrenzt.

## Initramfs separat reproduzieren

Der Builder benötigt Python 3, GCC für x86-64, Binutils und die statische
glibc mit Entwicklungsheadern. Er kompiliert ausschließlich
`libs/libcorevm/src/runtime/loop_core/pci_smp/guest.c` aus dem Checkout.
Zum Erzeugen genügt ein frisches Ausgabeverzeichnis. Für den optionalen
Bytevergleich mit `cmp` wird das geprüfte Archiv benötigt.

```bash
work=$(mktemp -d ./pci-smp-check.XXXXXXXX)
python3 -B tests/qemu/pci_smp_initramfs.py --output "$work/smp.cpio"
cmp "$work/smp.cpio" dist/qemu-lab/Hypervisor/smp/smp.cpio
```

Der Builder lehnt vorhandene Ausgabepfade ab. Er erzeugt den Konsolenknoten
ausschließlich als CPIO-Metadaten. Die temporären Compilerdateien werden
entfernt. Das Archiv bleibt zum Vergleich im Ausgabeverzeichnis. Es gibt
keine automatische Installation oder Änderung der SHA-256-Vorgaben.

Der Bytevergleich gelang mit gcc-15 15.2.0-16ubuntu1, binutils 2.46-3ubuntu2.2
und libc6-dev:amd64 2.43-2ubuntu2.9. Andere Toolchains können ein abweichendes
statisches Programm liefern. SHA-256 des geprüften Archivs mit 959920 Byte
ist `eb13cbc38d9329d59729ac9c7080ef5184bbaf78c5f871ed861827d30cd20253`.

## Einmaliger Lauf durch Allgemein

```bash
python3 -B tests/qemu/pci_smp.py --authorized-kvm
```

Die Einzelreservierung von Allgemein und der Live-Monitor umfassen den
gesamten Gastlauf. Rust begrenzt den Gast auf 90 Sekunden, der Helfer den
Kindprozess auf 110 Sekunden. Erfolg verlangt Exit 0, genau einen bestandenen
Rust-Test, die zwei geordneten COM1-Nachweise für online=0-1 und 4096
korrekte Lesezugriffe je CPU auf 29c08086 sowie eine eindeutige Bestätigung
mit positiver Überlappung auf stderr.

## Lokale Nachprüfung

Das ausgegebene private Laufverzeichnis enthält `pci-smp-com1.raw`,
`stdout.log` und `stderr.log`. Bei mehr als 2 MiB pro Ausgabestrom bleibt
nur das Ende als `.tail` erhalten. Solche Ausschnitte sind von der Abnahme
ausgeschlossen. Die Dateien lokal belassen. Nur die Belegprüfung mit dem
konkreten Laufverzeichnis wiederholen, ohne einen Gast zu starten.

```bash
PYTHONPATH=tests/qemu python3 -B -c 'from pathlib import Path; import pci_smp, sys; print(pci_smp.replay(Path(sys.argv[1])))' "$LAB"
```

Die Zahl ist die gemessene Überlappung. Exitstatus, Prozessende und
Monitorabschluss sind separat am ursprünglichen Lauf zu prüfen.

## Ergebnis des ersten Gastlaufs

Am 27. Dezember 2026 meldete der Debian-Kernel beide vCPUs online. Der
einzelne KVM-Gast bestätigte auf beiden Wegen je 4096 Lesezugriffe auf
die virtuelle Q35-Hostbridge. Der Hypervisor zählte zwei zeitliche
Überlappungen. Der Kindprozess endete mit Status 0 und der Live-Monitor
meldete Erfolg. Die Zahl der Überlappungen hängt vom Scheduling ab.
Der Lauf prüft weder Schreibzugriffe noch Netzwerk- oder Diskdurchsatz.
