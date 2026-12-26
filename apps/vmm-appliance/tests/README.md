# Einzelgastprüfungen der Appliance

`python3 -B apps/vmm-appliance/tests/builder.py` prüft die Builder-Einstellungen ohne Gast. Die Shellskripte in diesem Ordner dürfen nur innerhalb des temporären Debian-NoCloud-Gasts laufen. Den zentralen Helfer aus dem Checkout verwenden. Er verwaltet die Sperren, den Monitor und das Verwerfen des Gast-Overlays. Immer nur einen Auftrag unter `--thread Appliance` starten. Reservierungen des Labors beachten.

## Vorbereitung

`out` enthält den aktuellen Appliance-Testbuild, die CoreSAN-Binärdatei aus einem geprüften Bookworm-Build und die zugehörige Bibliothek. Für den Upgrade-Test wird außerdem die bisherige Unit als `previous.service` benötigt. Die Vorlage des neuen Dienstes liegt in `tools/iso`. Keine Datenbanken, Datenträger, Schlüssel oder Konfigurationsdateien aus einer bestehenden Installation in den Test übernehmen.

```bash
out=dist/qemu-lab/Appliance
lib=/usr/lib/x86_64-linux-gnu
mkdir -p "$out"
rustc --edition 2021 -C target-feature=+crt-static \
  apps/vmm-appliance/tests/support/coresan_io.rs -o "$out/coresan-io"
```

Der folgende Aufruf erwartet einen Testbuild des Hosts. Für eine andere Laufzeit die Bibliotheken gemäß `tests/qemu/single.md` anpassen. Die Bookworm-Bibliothek `libfuse3.so.3` als reguläre Datei mitgeben. Sie ist eine dynamische Abhängigkeit von vmm-san.

## Neuinstallation der Unit und DCUI

```bash
python3 -B tests/qemu/single.py --thread Appliance --accel tcg --timeout 180 \
  apps/vmm-appliance/tests/f1-guest.sh "$out/vmm-appliance" \
  apps/vmm-appliance/tests/coresan-guest.sh tools/iso/vmm-san.{service,toml} \
  "$out"/{vmm-san,libfuse3.so.3} "$lib"/{libgcc_s.so.1,libm.so.6,libc.so.6,ld-linux-x86-64.so.2}
```

Der Gast installiert die neue Unit und die leere Konfigurationsvorlage. Der Test prüft Dienstbereitschaft, Modus des Laufzeitverzeichnisses, Management-Socket, Status und Peer-Liste. Anschließend prüft ein Pseudoterminal F1 und F6. Die Zeitquelle wird nur als Konfigurationswert verwendet.

## Upgrade und Ersatz einer NIC

```bash
python3 -B tests/qemu/single.py --thread Appliance --accel tcg --timeout 240 \
  apps/vmm-appliance/tests/upgrade-guest.sh "$out/vmm-appliance" \
  "$out"/{previous.service,coresan-io} tools/iso/vmm-san.{service,toml} \
  "$out"/{vmm-san,libfuse3.so.3} "$lib"/{libgcc_s.so.1,libm.so.6,libc.so.6,ld-linux-x86-64.so.2}
```

Das Skript verwendet ausschließlich einen neuen, von CoreSAN über seine eigene Testdisk-API verwalteten Speicher im Gast. Das Volume hat FTT 0. Der kleine Rust-Client verwendet die Header aus `libs/vmm-core/src/san_disk.rs` für OPEN, WRITE, FLUSH, READ und CLOSE. Er prüft dieselbe Markierung vor und nach dem Unit-Wechsel. Die Dienstversion bleibt konstant. Beim anschließenden Ersatz der Dummy-NIC dient ein unerreichbarer Peer nur der Prüfung der gespeicherten Zuordnung. Erfolg erfordert die bisherige Node-ID, Volume-ID, unveränderte Konfiguration, identisches Datenverzeichnis, dieselben Peer-Daten und den vollständigen Dateiinhalt. Dies ist ein Test der lokalen Persistenz. Er belegt weder Quorum noch Replikation, Migration oder HA.

Der Neuinstallationstest prüft vor dem Start ein fehlendes Datenverzeichnis und ein separates Verzeichnis mit einer verwaisten WAL-Datei. Die Vorprüfung darf keine Datenbank erzeugen. Danach muss der laufende Management-Listener einen zweiten Start verhindern und die Node-ID nach einem regulären Neustart erhalten bleiben. Die Tests verwenden die mitgelieferte Appliance-Binärdatei auch für ExecStartPre.
