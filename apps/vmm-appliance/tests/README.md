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
grep -aFq 'Invalid CoreSAN node ID (nil)' "$out/vmm-appliance" || exit 1
python3 -B tests/qemu/single.py --thread Appliance --accel tcg --timeout 270 \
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

Der aktuelle Test benötigt im Gast Python 3 mit sqlite3. Er prüft zusätzlich eine echte SQLite-Datenbank ohne Node-ID, einen alten externen Poolverweis und einen unmarkierten leeren Datenpfad. Die Einmalmarkierung erzeugt das Skript ausschließlich im frischen Gast als Ersatz für den Installationsschritt. Das produktive ISO muss den Installerpfad separat nachweisen. Beim Upgrade mit vorhandener Datenbank ist keine Einmalmarkierung zulässig.

## Bookworm-Cache nach einem Paketwechsel

`python3 -B apps/vmm-appliance/tests/builder.py -v` prüft die Paketbefehle mit Testdoubles. Bei verfügbarem `systemctl` prüft ein zusätzlicher Test die tatsächlichen Verknüpfungen mit `--root` in einem temporären Verzeichnis. Dabei laufen keine Dienste. Die Prüfung umfasst zwei Durchläufe, eine alte Zielabhängigkeit, den Resolver-Alias, die erneute Rollenaktivierung und eine unbeteiligte Verknüpfung.

Direkt vor dem Packen vergleicht der Builder `vmm-server.service` und `vmm-san.service` in `/etc/systemd/system/` des Zielbaums byteweise mit den Vorlagen in `tools/iso/`. Die beiden Offline-Tests `Builder.test_final_server_unit_check_rejects_late_cache_changes` und `Builder.test_final_san_unit_check_rejects_late_cache_changes` ersetzen zuerst veraltete Cache-Dateien über den Installationsschritt des Builders. Danach entfernen sie einzeln die Storage-Vorprüfung, den CoreSAN-Bezug in `After=` oder `Wants=`, die Mountabhängigkeit oder die Erststartbestätigung. Auch eine fehlende Datei und ein symbolischer Link auf die Originalvorlage müssen zum Abbruch führen. Bei Abweichungen die Buildkopie zur Diagnose erhalten und die Ursache vor dem nächsten Versuch klären.

Für die Integration den regulären Builder in einer isolierten Kopie mit bereits fertiggestelltem Bookworm-Cache und `--no-bump` erneut ausführen. Kein `--reset` verwenden. Der Build muss die Wiederverwendung des Rootfs melden. Nach der Paketbereinigung müssen die Laufzeitprüfungen erfolgreich sein. Im gepackten Rootfs sind systemd-resolved und chrony aktiviert. Die vier rollenabhängigen Units aktiviert erst der Installer passend zur Rolle. Auf dem installierten Ziel die DNS-Auflösung und den CoreSAN-Listener prüfen. Ein befülltes CoreSAN-Datenverzeichnis blockiert bereits die Cache-Vorprüfung einschließlich Reset. Eine neue isolierte Kopie verwenden und den bisherigen Zustand erhalten.

## Abbruch vor dem ersten DB-Schreibvorgang

Vor dem Start die aktuelle Appliance-Binärdatei verwenden. Die Suche nach dem Diagnosewortlaut erkennt ältere Teststände. Im selben Einzelgast erzeugt das Skript vor dem ersten Dienststart exklusiv ein neues Testverzeichnis mit SQLite-Null-UUID und Erststartmarkierung. `check-san`, `prepare-san` und `confirm-san` müssen jeweils mit der spezifischen Ablehnung enden. Nach jedem Aufruf müssen Dateiliste und Prüfsummen unverändert sein. Erwartete Meldung ist `CoreSAN: nil identity rejected, database and marker preserved`. Der komplette Testbaum bleibt separat im temporären Gast-Overlay. Die positive Prüfung beginnt in einem neuen leeren Verzeichnis.

Der Einzelgast führt `prepare-san` vorab aus und lässt `confirm-san` absichtlich ohne DB scheitern. Die Markierung muss bestehen bleiben. Anschließend startet die echte Unit, prüft den Listener und die gespeicherte Node-ID und entfernt die Markierung. Beim Neustart muss die ID erhalten bleiben. Die Rust-Tests injizieren zusätzlich ENOSPC und EROFS beim Abschluss der Markierung im temporären Zielbaum. An der Datenbank dürfen sich weder ID noch Dateiinhalt ändern.

`interrupted_first_boot_only_accepts_a_committed_wal_identity` beendet einen temporären SQLite-Schreiber ohne Schließen der Datenbank vor und nach dem Commit. Ohne bestätigte ID müssen auch wiederholte Startversuche gesperrt bleiben. Bei gültiger ID im WAL darf die Vorprüfung den Marker nach Prüfung der gespeicherten Identität abschließen. DB und WAL müssen in beiden Fällen bytegleich bleiben. Der Test simuliert den Prozessabbruch und prüft keine Hardwaregarantie bei Stromverlust.

## Veröffentlichung des ISO

Das Offline-Fixture in `builder.py` ersetzt xorriso durch eine kleine Testausgabe. Leere und abgebrochene Ausgabe, fehlgeschlagenes Hashing und ein Fehler bei der abschließenden Umbenennung dürfen keine Erfolgsmeldung erzeugen. Das vorherige Abbild und die zugehörige Prüfsumme müssen erhalten bleiben.

Im Ausgabeverzeichnis nach erfolgreichem Build `sha256sum -c <Dateiname>.iso.sha256` mit dem tatsächlichen Dateinamen ausführen. Die erste Zeile bezieht sich auf den ISO-Basisnamen. Der Kommentar enthält BUILD_TIMESTAMP in UTC aus demselben Lauf wie die eingebettete os-release. Image und Prüfsummendatei erhalten dieselbe Änderungszeit. Auch mit COREVM_ISO_TIMESTAMP=1 bleibt die Zuordnung erhalten. Die zwei Dateinamen werden nacheinander umbenannt. Nur nach abgeschlossenem Build und bestandener Prüfsummenprüfung übernehmen. Bei hartem Hostabbruch zwischen den Umbenennungen das Paar sperren und den vorherigen Prüfsummenstand im verborgenen .publish-Verzeichnis unter dist/iso-build prüfen.

## Unterbrochener Live-Bootstrap und Startreihenfolge

`python3 -B apps/vmm-appliance/tests/boot.py -v` verwendet temporäre Dateibäume, einen debootstrap-Testersatz und `systemctl --root`. Der Test führt weder einen Paketbau noch einen Dienststart aus. Er prüft die Installer-Zuordnung für zwei Server und einen Controller, die erzeugten Units und die Bedingung für die Betriebsbereitschaft mit simuliertem Socket und HTTP-Status.

Der Builder hält während debootstrap für live-root die Datei `dist/iso-build/.live-bootstrap-pending` außerhalb des Live-Dateisystems. Ein abgebrochener Lauf hinterlässt sie. Bei einer solchen Meldung zuerst prüfen, ob der Builder noch läuft. Keine Sperre oder Markierung von Hand entfernen. Die bisherige Kopie zur Diagnose erhalten und in einer frischen isolierten Kopie neu bauen. Ein explizites `--reset` verwirft auch die anderen aktuellen Build-Caches und ist nur für eine vollständig entbehrliche, nicht laufende Buildkopie geeignet. Ein bestehender Cache ohne Markierung muss die Prüfung von Kernel, passender Initrd, Paketstatus und Live-Hooks bestehen.

Der Host-Agent fragt CoreSAN auf 127.0.0.1 Port 7443 ab. Vor der Bereitschaft der SAN-Unit müssen der Management-Socket und die lokale Status-API erreichbar sein. Anschließend folgt die Identitätsbestätigung. Bei fehlerhafter Initialisierung zeigt systemd den SAN-Startfehler an. Die Verwaltung bleibt für die Fehlerdiagnose verfügbar. Die lokale Reihenfolge garantiert keinen erfolgreichen Netzwerk-Heartbeat eines fremden Hosts.

## BIOS-Bootdateien

`python3 -B apps/vmm-appliance/tests/boot.py BiosFiles -v` prüft die Vorabprüfung und die spätere Kopie mit einer isolierten Quellkopie und separaten Paketverzeichnissen. Das Fixture ersetzt beide System-Suchwurzeln durch Testverzeichnisse. Es prüft die gemeinsame Fehlerliste, leere Dateien, Leerzeichen im Pfad, absolute und relative COREVM_DEPS-Werte, die Vorrangfolge der Paketquellen und das Verschwinden einer brauchbaren Quelle zwischen Prüfung und Kopie. Es führt keinen Build und keine privilegierten Schritte aus.

`python3 -B apps/vmm-appliance/tests/resume.py -v` prüft den Wiederanlauf in kleinen Wegwerfverzeichnissen. Das Fixture ersetzt den kompletten regulären Bau durch einen Fehlerausgang und endet vor dem EFI-Schritt. Es ruft keine ISO-Werkzeuge auf. Es prüft die fehlerhafte BIOS-Kopie mit anschließender Wiederholung, den ursprünglichen Zeitstempel, den Verbrauch des Manifests und die Ablehnung von gemischten oder fehlenden Eingaben.

## Host ohne Controller

`python3 -B apps/vmm-appliance/tests/boot.py StartOrder -v` prüft die vom Builder generierten Units seriell. Ein einzelnes temporäres Hostverzeichnis enthält eine maskierte Controller-Unit. Das Fixture aktiviert die lokalen Units mit `systemctl --root` und prüft die Aktivierungsabhängigkeiten getrennt von der Reihenfolge. Es betrachtet den Hoststart und die Einzelanforderung von Server, SAN und DCUI. Auf derselben Datenbasis prüft es die kombinierte Controllerrolle und einen absichtlich eingefügten Zyklus als Negativfall. Es werden keine Dienste gestartet. Die Prüfung umfasst die expliziten Unit-Beziehungen der Appliance. Das Laufzeitverhalten einer eingebooteten Maschine und die Quorumentscheidung bleiben gesonderte Integrationsprüfungen.

## Bookworm-Gastfirmware offline prüfen

`python3 -B apps/vmm-appliance/tests/ovmf.py -v` prüft kleine isolierte Zielbäume und ein synthetisches Paket mit dpkg-deb. Der separate Test des echten Pakets benötigt das unveränderte Archiv mit dem im Builder festgelegten Namen. Er arbeitet mit einer privaten Kopie, prüft das Standardpaar und verändert nur die temporären Vorlagen. Dabei werden auch das kombinierte Abbild und die Metadaten passend zum manipulierten CODE beziehungsweise VARS neu erstellt. Beide Fälle müssen scheitern.

```bash
COREVM_TEST_OVMF_DEB="$PWD/dist/ovmf-2249/ovmf_2022.11-6+deb12u2_all.deb" \
  python3 -B apps/vmm-appliance/tests/ovmf.py GuestFirmware.test_real_debian_package_and_rewritten_manifest -v
```

Der Testwert für COREVM_TEST_OVMF_DEB gilt nur in diesem Test. Der reguläre Builder lädt die festgelegte Version im Debian-Chroot. Das Wiederanlauf-Fixture in `tests/resume.py` ersetzt das SquashFS durch kleine Testbytes und prüft separat den Einfluss eines später geänderten Rootfs-Caches.

## Cargo-Sperrdatei ohne ISO-Bau prüfen

Im Checkout mit bereits installierter Rust-Toolchain ausführen.

```bash
source dist/env
python3 -B apps/vmm-appliance/tests/cargo_lock.py -v
```

Der Test übernimmt die Prüfung von `COREVM_ISO_JOBS`, die Versionsauswahl und den abschließenden Cargo-Abschnitt aus dem Builder. Er prüft die Grenzen 1 bis 8 und verwirft ungültige Werte vor der Pfadauflösung. Vor der inneren Bash entfernt das Fixture die Umgebungsvariable und prüft direkt an den Cargo-Argumenten die Übergabe von standardmäßig 3 Jobs und explizit 1 Job. Er führt eine Kopie von `bump-version.sh` nur im temporären Mini-Workspace aus. Fünf kleine Bibliotheken, die ausgeschlossene Pfadabhängigkeit `libcorevm` und zwei lokale Versionen eines externen Testpakets bilden die relevanten Abhängigkeiten ab. Alle Cargo-Aufrufe verwenden Offline-Modus, ein eigenes Cargo-Home, ein eigenes Zielverzeichnis und eine lokale Paketquelle. Geprüft werden Erstauflösung mit und ohne Versionssprung, strikte Wiederverwendung, Abbruch bei veralteter Sperrdatei, Ablehnung von Symlinks und der Erhalt der gesperrten Fremdversion beim Sprung. Kein Chroot, kein Installer und keine Projekt-Sperrdatei werden dafür benötigt.

## Gepackte Dienste im fertigen ISO offline prüfen

Nach Abschluss des Builders die unveränderte, vertrauenswürdige Buildkopie desselben Laufs aufbewahren. Im Checkout mit dem Prüfskript den Pfad zum veröffentlichten ISO einsetzen. Vorher die zugehörige SHA256-Datei im Ausgabeverzeichnis mit `sha256sum -c` prüfen.

```bash
python3 -B tools/iso/verify_payload.py --build-copy dist/qa-0626-iso --iso /pfad/zur/fertigen.iso
```

Der Helfer benötigt Python 3.10 oder neuer, xorriso und unsquashfs mit `-cat`. In `TMPDIR` muss Platz für `/live/filesystem.squashfs` sein. Nur diese Datei wird temporär kopiert. Aus dem darin enthaltenen `opt/vmm/rootfs.tar.gz` liest er die beiden Programme unter `opt/vmm` und die beiden Units unter `etc/systemd/system` im Datenstrom. Keine Mounts, keine Root-Rechte, keine Ausführung der geprüften Dateien.

Exit 0 und vier SHA256-Zeilen bestätigen die Übereinstimmung von `vmm-server` und `vmm-san` mit `target/release/` sowie ihrer Service-Dateien mit `tools/iso/` der angegebenen Kopie. Bei Fehlern die Zuordnung zum Build und die gemeldete Datei prüfen. Keine Referenzen aus dem ISO ersetzen. Der Vergleich prüft weder den Dienststart noch die Herkunft der Referenzen.

Der isolierte Regressionstest verwendet kleine echte gzip-Tar-Archive und simuliert die ISO- und SquashFS-Leser. Er benötigt kein fertiges Image.

```bash
python3 -B apps/vmm-appliance/tests/packed_payload.py -v
```

## vDRS-Worker im Bookworm-Image

Für neue Builds muss die isolierte Kopie das eigenständige Workspace-Verzeichnis `apps/vmm-vgpu` einschließlich der zum Stand gehörenden `Cargo.lock` enthalten. Die Sperrdatei des Hauptprojekts ersetzt sie nicht. Der Builder baut den Worker im selben Debian-Chroot mit der gleichen Jobgrenze und `--locked`. Bei `--no-bump` bleibt der Worker-Lock unverändert. Beim automatischen Versionssprung akzeptiert der Builder nur die neue lokale libcorevm-Version.

Der Builder installiert `/opt/vmm/vmm-vgpu` ausführbar und hält `libgcc-s1` und `libvulkan1` auch bei Cache-Wiederverwendung vor. Er prüft nach autoremove die dynamischen Bibliotheken mit ldd und das Loader-Symbol vkGetInstanceProcAddr separat. Es werden weder Treiber eingerichtet noch Adapter abgefragt. Die Prüfung belegt keine GPU-Funktion.

Für die ISO-Abnahme des neuen Stands oben `--with-vgpu` ergänzen. Erwartet werden fünf passende SHA256-Zeilen. Die vier bisherigen Dateien lassen sich für ältere Images weiterhin ohne diese Option prüfen.

```bash
python3 -B apps/vmm-appliance/tests/cargo_lock.py -v
python3 -B apps/vmm-appliance/tests/builder.py Builder.test_reused_cache_refreshes_units_and_runtime_packages Builder.test_worker_delivery_and_dependency_failures -v
python3 -B apps/vmm-appliance/tests/packed_payload.py -v
```
