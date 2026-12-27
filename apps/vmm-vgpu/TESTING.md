# Worker lokal prüfen

Alle Befehle laufen aus dem CoreVM-Stammverzeichnis auf Linux x86-64.
Benötigt werden Bash, eine aktuelle Rust-Toolchain mit Cargo, ein C-Linker,
GNU strip und sha256sum sowie Python 3. Falls dist/env existiert, lädt
test-debian.sh die lokale Umgebung. Die Datei ist optional.

Cargo.lock ist lokal und wird vom Repository ignoriert. Für einen leeren
Cargo-Cache zuerst in einer Umgebung mit freigegebenem Paketbezug die
Abhängigkeiten vorbereiten.

```bash
cargo fetch --manifest-path apps/vmm-vgpu/Cargo.toml
```

Alternativ einen bereits vorbereiteten Cargo-Cache verwenden. Bei fehlender
Cargo.lock erzeugt das Skript die Datei offline aus dem lokalen Index. Für
identische Paketversionen dieselbe Cargo.lock und denselben Cache übernehmen.
Der eigentliche Build läuft offline mit --locked und einem Cargo-Job.

```bash
bash apps/vmm-vgpu/test-debian.sh --build-only
lab=dist/qemu-lab/GPU/worker
export TMPDIR="$PWD/$lab"
"$lab/vgpu-tests" --test-threads=1 --skip lavapipe_sessions
"$lab/vgpu-tests" --exact worker::tests::budgets::concurrent_socket_load \
    worker::tests::budgets::measured_service_shares_caps_and_idle_time \
    --test-threads=1 --nocapture
```

Die Bauoption startet keinen Gast. Der Lasttest verwendet zwei lokale
Unix-Sockets und simulierte Ausführungszeiten. Die Zeilen mit socket zeigen
die gemeinsame Lastphase ab dem späteren ersten bis zum früheren letzten
Dispatch, jeweils ohne den letzten Dispatch. utilization_bp misst die Summe
der angesetzten Servicezeiten geteilt durch die verstrichene Zeit.
first_share_bp ist der Anteil des ersten Clients an dieser Summe. 10 000
Basispunkte entsprechen 100 Prozent. Betriebssystem, Logging und
Antwortverarbeitung beeinflussen die Messung. Die Zeilen mit synthetic
verwenden eine deterministische Uhr. Keine dieser Messungen belegt eine
physische GPU-Quote.

Für einen freigegebenen Gastlauf gelten die Voraussetzungen aus
[tests/qemu/single.md](../../tests/qemu/single.md), einschließlich lokalem
Debian-Image, QEMU, qemu-img und Live-Monitor. Der Aufruf ohne Bauoption
verwendet den Thread GPU und die zentrale Laborsperre. Nur bei freiem Labor
und ohne weiteren eigenen Gast ausführen. Ein Debian-12-kompatibles
x86-64-Testprogramm mit glibc, libm und libgcc_s im Gast verwenden.
Der CVB1-Elterntest startet über `current_exe()` sein eigenes Programm.
Daher das Programm direkt ausführen. Ein explizit gestarteter dynamischer
Loader würde sich selbst als Kind starten. Bei inkompatibler glibc das
Testprogramm in einer zu Debian 12 passenden Buildumgebung erzeugen.

Die Gastliste ist auf 60 geprüfte CPU-Fälle aus af6b751 begrenzt.
`lavapipe_sessions` bleibt ausgeschlossen. Nur der CVB1-Elterntest startet
`external_cpu_worker` mit privatem Socket. Die beiden Adaptertests arbeiten
mit Testdaten. Die Liste lässt sich ohne Gast oder Testausführung prüfen.
Der Gast verlangt anschließend 60 bestandene Tests ohne Fehler oder
ignorierte Fälle. Neue Fälle vor Aufnahme auf Hardwarezugriffe prüfen.

```bash
bash apps/vmm-vgpu/guest-test.sh --list dist/qemu-lab/GPU/worker/vgpu-tests
```

Der folgende Befehl baut und startet die Gastprüfung.

```bash
bash apps/vmm-vgpu/test-debian.sh
```

## Startabbruch vor dem ersten vollständigen CVG1-Auftrag

Der gezielte Test verwendet Unix-Socketpaare, einen aktiven Peer, den echten CVB1-Steuerkanal und simulierte Bildverarbeitung. Nach lokaler Vorbereitung mit vorhandenen Abhängigkeiten aus dem Repository ausführen.

```bash
cargo test --manifest-path apps/vmm-vgpu/Cargo.toml --offline --locked -j 1 \
    worker::tests::prestart::never_opened_client_returns_policy_only_after_final_eof \
    -- --exact --nocapture --test-threads=1
```

Der Broker hält die Steuerverbindung offen und schließt bei Startabbruch alle eigenen Kopien des unbenutzten Datensockets ohne Übertragung. Bei konfiguriertem Reconnect die verbleibenden Verbindungen am selben privaten Listener annehmen und jeweils ohne Daten schließen. Nach dem letzten leeren EOF kann ein aktiver Peer die frei gewordene Kapazität über CVB1 anfordern. Die Eingangsreihenfolge von Daten- und Steuerkanal ist unabhängig. Nur OK bestätigt die konkrete neue Zuteilung. Bei einem bereits entfernten Listener bleibt der Wiederverbindungsfehler erhalten.

Vor dem ersten vollständigen Auftrag existiert keine aktive Sitzung. Daher gibt es für den leeren Slot keinen vgpu_release. Ein offener Socket, bloßer Zeitablauf, ein abgebrochener Teilauftrag oder ein fehlender Bericht sind kein Freigabebeleg. Nach einer abgeschlossenen Verifikationsanfrage gilt bereits der normale Sitzungsabschluss. Über Prozessgrenzen hinweg muss der Controller unbestätigte Reservierungen bis zur Klärung weiter berücksichtigen.

## Kartenauswahl offline prüfen

Für eine an eine PCI-Funktion gebundene Zuteilung übergibt der Broker
`pci:0000:01:00.0` als erstes Argument nach `--worker` bzw. als erstes
Argument der Einzelanfrage. Das Beispiel verwendet die Adresse aus
`gpuSwitchChecks`. Auch die kanonische BDF ohne Präfix ist zulässig.
Der Broker muss bei fehlender ID abbrechen und darf keinen Modellnamen
einsetzen. Eindeutige Vulkan-Namen bleiben für ältere Laboraufrufe möglich.

Die BDF gilt auf einem Host bei unveränderter PCI-Belegung. Für jede
diskrete oder integrierte Vulkan-GPU müssen Vulkan 1.1 und
`VK_EXT_pci_bus_info` die Adresse liefern. Fehlt der Treffer, ist er
mehrdeutig oder bleibt ein Kandidat unbestimmt, scheitert die Auswahl.
Die Prüfung und die Geräteeröffnung verwenden dasselbe Adapterobjekt.

Mit vorbereitetem Cache und aktualisierter lokaler Cargo.lock (bei einer
älteren Lockdatei zunächst `cargo tree --manifest-path apps/vmm-vgpu/Cargo.toml --offline --depth 1`)
prüft dieser Filter ausschließlich Testdaten ohne Vulkan-Initialisierung.

```bash
cargo test --manifest-path apps/vmm-vgpu/Cargo.toml --offline --locked -j 1 \
    adapter::tests:: worker::tests::settlement:: worker::release::stream_tests:: \
    -- --test-threads=1
```

## Verlorene Freigabe und Reconnect offline prüfen

Nach dem Testbuild im Repository-Stamm beide Ausgabekanäle gemeinsam
aufzeichnen. Der Prüfer entfernt aus der Aufzeichnung genau eine Freigabe
und spielt die zugehörige ältere Momentaufnahme verspätet ein.

```bash
lab=dist/qemu-lab/GPU/worker
"$lab/vgpu-tests" live_broker_updates_are_generation_bound --test-threads=1 \
    --nocapture > "$lab/booking.log" 2>&1 &&
python3 -B apps/vmm-vgpu/check-booking.py "$lab/booking.log" --sessions
```

Bei `--control` zählt `vgpu_booking` mit `seq` ab 1 je Worker-Prozess.
Der Broker bindet den Stream vorab an Host, Karte, Inventar- und
Prozessgeneration. Er übernimmt pro Stream nur lückenlos aufeinanderfolgende vollständige
Stände. Gleiche Summen sind möglich. Eine Lücke oder ein neuerer Stand
bestätigt keine fehlende Freigabe. Bei einem Neustart beginnt eine neue
Prozessgeneration mit eigenem Zähler. Die Ereignisse `open` und `finish`
benennen VM, Startgeneration und Verbindung. Ausschließlich ein passender
vollständiger `vgpu_release` bestätigt den Sitzungsabschluss.

### Einzelbudgets im selben stderr-Strom

Mit `--control` schreibt der Worker unmittelbar vor jeder bisherigen
`vgpu_booking`-Zeile die Einzelbudgets aus demselben Scheduler-Stand.
Beispiel für einen Reconnect mit unveränderter Summe

```text
vgpu_session seq=7 index=1 count=2 vm=1 vm_generation=41 generation=2 percent=10 limit_bytes=3221225472
vgpu_session seq=7 index=2 count=2 vm=2 vm_generation=42 generation=1 percent=90 limit_bytes=3221225472
vgpu_booking booked_percent=100 booked_bytes=6442450944 seq=7 event=open vm=1 vm_generation=41 generation=2
```

Der vorhandene `Reader::read_next` überspringt die Zusatzzeilen. Für die
künftige Auswertung muss derselbe Leser die Zeilen vor diesem Überspringen
verarbeiten. Keinen zweiten Leser auf die Pipe setzen. Die Logausgabe kann
mehrere Lesevorgänge erfordern. stderr laufend parallel zum Steuerkanal leeren.

1. Pro Prozess bei seq 1 beginnen. Jede LF-terminierte Zeile ist höchstens
   513 Bytes inklusive LF lang. Je Gruppe maximal 32 Zeilen mit identischen
   seq und count, index von 1 bis count. Genau ein Eintrag pro reservierter
   VM in aufsteigender numerischer Reihenfolge nach VM und Startgeneration.
   Bei der letzten ungenutzten Reservierung kann `unused` mit beiden Summen
   null und ohne Einzelzeilen auftreten. Dies erfordert gesonderten Abgleich.
2. seq, vm, vm_generation und limit_bytes sind dezimale u64. generation ist
   u32 und bezeichnet die zuletzt geöffnete Verbindung, auch nach finish.
   Vor dem ersten open steht hier 0, ausschließlich als Reservierungsmarker.
   percent ist der gebuchte Anteil als u8. Ein gültiger Verbindungsschlüssel
   benötigt eine positive generation und die extern gebundene Prozessgeneration.
3. Erst bei unmittelbar folgender vollständiger Buchung mit gleicher seq
   und korrekten Summen die gesamte Gruppe übernehmen. Autorisierte Schlüssel,
   Ereignis, unabhängige Limits, Reihenfolge und überlaufsichere Summen prüfen.
   Fehlende, doppelte, vermischte oder abgeschnittene Zeilen lassen den Stand
   ungeklärt. Bei EOF bleibt der letzte vollständige Stand historisch.
4. Über alle Gruppen die Werte je Verbindung aufbewahren. Beim Reconnect das
   frühere Budget erhalten. Eine einzelne Gruppe enthält nur die jeweils letzte
   Generation. Ungeöffnete Nachfolger erben den aktuellen Planwert.
5. Die Ausgabe belegt die Anwendung im Worker. Sie kann dem Empfang von
   `OK` vorausgehen. Die ACK-Ordinalzahl zählt nur bestätigte Änderungen.
   Bei fehlender Bestätigung keine Übernahme als gesicherter Kontrollstand.
   Keine Gruppe belegt eine Freigabe oder einen erfolgreichen Prozessabschluss.

Der Schalter `--sessions` prüft die zehn Gruppen der obigen CPU-Fixture
mit zwei VMs und drei Verbindungen einschließlich fehlerhafter Varianten.
Für ältere Aufzeichnungen ohne Einzelzeilen den Schalter weglassen.

## Typisierter Controller unter Linux

Der Worker und der Controller benutzen denselben Typ
`libcorevm::gpu::booking::Booking` mit `percent: u8` und `bytes: u64`.
Je authentifiziertem Worker-Prozess mit `--control` genau einen Reader
an den ursprünglichen stderr-Strom binden. Die Startdaten enthalten
die bestätigte Host-ID, kanonische PCI-BDF, Inventar- und Prozessgeneration
(beide ungleich null) und die unabhängigen Obergrenzen des Plans.
Eine unbekannte Bindung oder Grenze verhindert den Einsatz als Nachweis.
Der Worker meldet die gebuchten Summen. Der Controller liefert die Grenzen.

Der Lesethread behält einen blockierenden BufReader über die gesamte
Prozessgeneration. Er übergibt die vom Controller autorisierten Sitzungen
dieses Streams. Jede Session entsteht vorab mit `Session::new(Key { process,
vm, vm_generation, generation })`. Die Tabelle auch nach einem Abschluss
für die Erkennung von Wiederholungen behalten. Keinen globalen Lock beim
blockierenden Lesen halten.

```rust
use libcorevm::gpu::booking::{Reader, Record, ReadError, release::Session};
use std::io::{BufReader, Read};

fn drain(pipe: impl Read, reader: &mut Reader, expected: &mut [Session],
         mut report: impl FnMut(Record)) -> Result<(), ReadError> {
    let mut input = BufReader::with_capacity(4096, pipe);
    loop {
        let record = reader.read_next(&mut input, expected)?;
        let ended = matches!(record, Record::Eof { .. });
        report(record);
        if ended { return Ok(()); }
    }
}
```

- `Record::Booking` meldet einen neuen vollständigen Stand. Auch
  `Event::Finish` ist nur eine Beobachtung.
- `Record::Released` bestätigt genau einmal eine passende Sitzung.
  Prozessgeneration aus der vertrauenswürdigen Pipe-Bindung, VM-ID,
  VM-Startgeneration und Verbindungsnummer müssen übereinstimmen.
  Abschlussgrund und Zähler getrennt auf Erfolg prüfen.
- `Record::Eof { last: None }` bedeutet Ende ohne gültige Buchung.
  Bei sofortigem EOF gab es auch keine Freigabe. Bei `Some(snapshot)`
  bleibt der letzte Stand historisch. Offene Sitzungen bleiben ungeklärt.
  Den Prozessstatus separat über den gestarteten Kindprozess ermitteln.

Die interne Zeilengrenze beträgt 512 Nutzbytes plus LF. Teilzeilen bei
EOF ergeben `ReadError::Io(UnexpectedEof)`. Lesefehler beenden den Reader.
Exakte Wiederholungen und fremde Diagnosetypen werden übersprungen.
Die Buchungssequenz beginnt bei 1. Lücken, Rücksprünge und Konflikte
verändern `last_booking()` nicht. Bei Fehlern keine Ressourcen aus dem
letzten Stand freigeben. Bei Neustart einen neuen Reader verwenden.
Der Controller muss weiter für das Entleeren bzw. kontrollierte Schließen
der Pipe sorgen, wenn die Beispielschleife mit einem Fehler zurückkehrt.

```bash
dist/qemu-lab/GPU/worker/vgpu-tests worker::tests::booking:: \
  worker::release::stream_tests:: typed_status_preserves_binding --test-threads=1
```

## CVB1-Budgetänderung unter Linux

Der Controller nimmt die vom Worker aufgebaute Verbindung auf dem privaten
`--control`-Listener an. Nach Prüfung des Peers legt er genau einen Client
für den authentifizierten Worker-Prozess an. Das blockierende UnixStream
bleibt exklusiv beim Client. Die stderr-Auswertung läuft unabhängig weiter.

```rust
use libcorevm::gpu::{
    booking::{release::Key, Booking},
    cvb1::{Client, Error},
};
use std::{io, os::unix::net::UnixStream, time::Duration};

fn attach_control(socket: UnixStream, process: u64) -> io::Result<Client> {
    Client::new(socket, process, Duration::from_secs(3))
}

fn change(client: &mut Client, key: Key, percent: u8, bytes: u64)
    -> Result<(Key, Booking), Error>
{
    client.update(key, Booking { percent, bytes })
}
```

Die drei Sekunden sind ein Beispiel. Der Schlüssel enthält dieselbe
Prozessgeneration wie die Pipe-Bindung. Auf dem Draht stehen `CVB1`,
VM-ID (u64), VM-Startgeneration (u64), Verbindung (u32), Zeitanteil (u32)
und Byte-Limit (u64), Little Endian, zusammen 36 Bytes. Beide Limits sind
absolut. Ein Moduswechsel ist in diesem Format nicht vorgesehen.

Nur `OK\n` bestätigt das zurückgegebene Paar. Vor Übernahme den Schlüssel
mit der aktuellen Zuteilung vergleichen. `Rejected(reason)` lässt die
letzte bestätigte Buchung bestehen. Bei `Unconfirmed` kann die Änderung
angewendet worden sein. Den Kanal ausmustern, keine automatische Wiederholung
und keine Gutschrift. Bis zur Klärung beide möglichen Belegungen abdecken.
Die getrennten Methoden `begin` und `finish` erlauben zeitversetztes Lesen
innerhalb derselben Frist. `Pending` blockiert eine zweite Änderung auf
dem gesamten Kanal. Der Antwortpuffer umfasst 32 Bytes.

```bash
dist/qemu-lab/GPU/worker/vgpu-tests worker::tests::cvb1:: \
    live_broker_updates_are_generation_bound --test-threads=1 --nocapture
```

## CVB1 mit einem separaten CPU-Worker

Nach dem Testbuild im Repository-Stamm prüft dieser Elternprozess mit
dem echten Client einen eigenen Unix-Listener, das Kind und dessen stderr.
TMPDIR muss absolut und kurz genug für einen Linux-Unix-Socket sein.

```bash
lab="$PWD/dist/qemu-lab/GPU/worker"
TMPDIR="$lab" "$lab/vgpu-tests" --exact \
  worker::tests::cvb1::server_owned_socket_drives_cpu_child --test-threads=1
```

Für den eigenen Server-Test zuerst unter gleicher UID in einem privaten
Verzeichnis (0700) einen UnixListener binden. Danach das Testbinary als
Kindprozess mit der absoluten Socketadresse in COREVM_CVB1_SOCKET starten.

```bash
COREVM_CVB1_SOCKET="$socket" "$lab/vgpu-tests" --ignored --exact \
  worker::tests::cvb1::external_cpu_worker --nocapture --test-threads=1
```

Der Server nimmt die Verbindung an und nutzt Client::new mit derselben
Prozessgeneration P wie für den stderr-Reader. Beide Sitzungen haben die
Verbindungsnummer 1. VM 1@41 beginnt mit 20 Prozent Cap und 4 GiB, VM 2@42
mit 60 Prozent Gewicht und 2 GiB. Planlimit 100 Prozent und 6 GiB.
Der Test wartet mit der Steuerung, bis beide Sitzungen aktiv sind.
Ab accept darf der Server sofort senden. Zwei erfolgreiche Updates beenden
den Test nach jeweils einem weiteren Frame. Ablehnungen zählen nicht.
Die Fixture wartet maximal zehn Sekunden je Erfolg. Der Server hält den
Client bis zum Prozessende offen und liest stderr getrennt von stdout.

Beispiel für die Reihenfolge der Anträge

1. VM 1 mit 41 Prozent und 4 GiB ergibt WeightExceeded.
2. VM 1 mit 20 Prozent und 3 GiB ergibt OK.
3. VM 2 mit 80 Prozent und 2 GiB ergibt OK.

Erwartet werden sieben Buchungsmeldungen, zwei Releases mit je zwei
zugestellten Frames, EOF bei 100 Prozent und 5 GiB sowie Exit 0.
Die Reihenfolge der beiden Abschlüsse ist frei. Zuordnen über die Schlüssel.
EOF, Exit und beide Releases einzeln prüfen. Das Kind ist ausschließlich
eine CPU-Testfixture. Es startet keine VM und initialisiert kein Vulkan.

## Nur die beiden CPU-Integrationstests des Servers

Beide Umgebungsvariablen enthalten den absoluten Pfad **derselben
Rust-Testbinärdatei von vmm-vgpu**. Der Server wählt die jeweilige Fixture
selbst aus und setzt für CVB1 auch `COREVM_CVB1_SOCKET`. Keine Shell-Wrapper
oder zusätzlichen Argumente in die Variablen schreiben.

| Variable | Vom Server gestarteter Worker-Test | Auswahl |
|---|---|---|
| `COREVM_CPU_WORKER_TEST` | `worker::tests::budgets::live_broker_updates_are_generation_bound` | `--exact` |
| `COREVM_CVB1_WORKER_TEST` | `worker::tests::cvb1::external_cpu_worker` | `--ignored --exact` |

### Einmalig lokal vorbereiten

Aus dem Repository-Stamm in derselben Bash-Sitzung ausführen. Linux mit
Standardfeatures des Servers verwenden. Beide Fixtures und Server-Tests
sind in af6b751 enthalten. Die Option `--build-only` des Gasthelfers erzeugt
nur das Worker-Testprogramm. Für den Server sind zusätzlich dessen
Workspace-Abhängigkeiten und native Buildwerkzeuge für das gebündelte SQLite
und AWS-LC erforderlich (C-Compiler, Make und CMake bereithalten). Die beiden Builds unten laufen nacheinander mit je einem Job. Der Standalone-Worker und der
Server im Root-Workspace haben getrennte Cargo-Lockdateien. Bei leerem
Cache vorab für beide Manifeste `cargo fetch --manifest-path <Manifest>`
mit freigegebenem Paketbezug ausführen. Bei vorbereitetem Cache löst Cargo
fehlende Lockdateien offline auf. Für identische Versionen die geprüften
Lockdateien und den passenden Cache übernehmen.

```bash
set -eo pipefail
if [[ -f dist/env ]]; then source dist/env; fi

test_binary() {
    local manifest=$1 package=$2
    cargo test --manifest-path "$manifest" -p "$package" --bin "$package" \
        --offline -j 1 --no-run --message-format=json |
    python3 -c '
import json, pathlib, sys
paths = [a["executable"] for a in map(json.loads, sys.stdin)
         if a.get("reason") == "compiler-artifact" and a.get("executable")
         and a["target"]["name"] == sys.argv[1] and a["profile"]["test"]]
if len(paths) != 1:
    raise SystemExit(f"Expected one test binary for {sys.argv[1]}, got {paths}")
print(pathlib.Path(paths[0]).resolve(strict=True))
' "$package"
}

worker=$(test_binary apps/vmm-vgpu/Cargo.toml vmm-vgpu)
server=$(test_binary Cargo.toml vmm-server)
export COREVM_CPU_WORKER_TEST="$worker"
export COREVM_CVB1_WORKER_TEST="$worker"
```

Die JSON-Auswahl berücksichtigt ein externes `CARGO_TARGET_DIR` und
vermeidet veraltete Binärdateien mit anderen Hashes. Bei schon geprüften
Testbinärdateien genügt es, `worker` und `server` auf deren absolute Pfade
zu setzen und beide Variablen wie oben zu exportieren.

### Namen ohne Teststart prüfen

```bash
"$COREVM_CPU_WORKER_TEST" --list --exact \
    worker::tests::budgets::live_broker_updates_are_generation_bound
"$COREVM_CVB1_WORKER_TEST" --list --ignored --exact \
    worker::tests::cvb1::external_cpu_worker
"$server" --list --ignored --exact \
    vm::gpu_worker::tests::cpu_worker_reconnects_with_independent_budgets \
    vm::gpu_worker::tests::controlled_child_confirms_independent_limits_and_refuses_overbooking
```

Erwartet werden jeweils genau ein Worker-Test und zusammen genau zwei
Server-Tests. Bei abweichender Anzahl die Binärdateien prüfen. Ein leerer
Filter kann ebenfalls mit Exitstatus 0 enden.

### Genau diese zwei Server-Tests ausführen

Ein kurzes absolutes `TMPDIR` verwenden, damit die automatisch erzeugten
privaten Unix-Socket-Pfade in die Linux-Grenze von 107 Bytes passen.
Der Server erzeugt und entfernt sein eigenes Unterverzeichnis.

```bash
"$server" --ignored --exact --test-threads=1 --nocapture \
    vm::gpu_worker::tests::cpu_worker_reconnects_with_independent_budgets \
    vm::gpu_worker::tests::controlled_child_confirms_independent_limits_and_refuses_overbooking
```

Erwartet werden `2 passed; 0 failed`. Der erste Test prüft die Original-Pipe
mit Reconnect, sieben Frames und drei separaten Freigaben. Der zweite
prüft den servereigenen CVB1-Socket, abgelehnte Überbuchungen, zwei gültige
Änderungen und zwei Freigaben. Beide verwenden den CPU-Testpfad ohne
Vulkan-Initialisierung, Renderer, Hostadapter oder Gast. Sie liefern keinen
Nachweis für native PCI-Bindung, Hardwarequoten oder GPU-Leistung.

Für die Prüfung der Auftragsreihenfolge im gleichen Server-Testbinary
zusätzlich die folgenden CPU-Tests ausführen. Die Tests starten nur eigene
Testprozesse mit privaten Unix-Sockets.

```bash
"$server" --test-threads=1 \
  invalid_group_before_control_connect \
  invalid_group_interrupts_pending_update \
  acknowledged_update_without_worker_group \
  unresponsive_worker_after_invalid_group
```

Alle vier Fälle müssen bestehen. Bei einer fehlenden oder widersprüchlichen
Sitzungsgruppe darf der Host die Karte auch nach Exit 0 nicht freigeben.
Ein unverändertes Budget wird vor dem Versand erkannt. Der Test
`host_limits_stop_both_overbookings_before_the_worker_socket` prüft diesen
Fall zusammen mit den getrennten Grenzen für Zeitanteil und VRAM.

## Nativer CVG1-Transport mit separatem CPU-Testprozess

Der ignorierte Test `worker::tests::native::external_cpu_worker` ist nur
im Rust-Testprogramm vorhanden. Er verwendet den Worker mit einer Sitzung,
ohne Renderer, Adapter, CVB1-Steuerkanal oder Reconnect. Der synthetische
Zeitwert beträgt 1 ms pro Anfrage. Es gibt keinen produktiven CPU-Fallback.

Lokal prüft der folgende Elterntest über einen privaten Unix-Socket die
Peer-PID, die zufällige FFI-Challenge, beide Linux-Gastmuster und die
Abschlusstelemetrie. Das Testprogramm direkt starten, damit sich der
Elterntest über `current_exe()` selbst als Kind starten kann.

```bash
worker="$PWD/dist/qemu-lab/GPU/worker/vgpu-tests"
TMPDIR="$PWD/dist/qemu-lab/GPU" "$worker" --exact \
  worker::tests::prestart::native_cpu_child_with_real_challenge \
  --test-threads=1 --nocapture
```

Für den nativen Laborverbraucher vor dem Start einen UnixListener im
eigenen privaten Verzeichnis (0700, gleiche UID) binden. Den absoluten
Socketpfad an das von `gpu::ffi::broker::prefixes` erzeugte Präfix der
einzigen Zuteilung anhängen. Der Pool entspricht dem Byte-Limit der Sitzung.
Beispiel mit bereits gebundenem `socket` und Testprogramm `worker`

```bash
COREVM_CVG1_SESSION="7@51:35:2147483648:cap:$socket" \
  "$worker" --ignored --exact worker::tests::native::external_cpu_worker \
  --test-threads=1 --nocapture
```

Der Hypervisor startet das Programm direkt als Kind mit
`Command::env("COREVM_CVG1_SESSION", format!("{}{}", prefix[0], socket.display()))`.
Den akzeptierten Stream mit der PID dieses Kindes an `target.verify`
übergeben. stderr getrennt in eine neue Datei leiten oder laufend lesen.
Die erste Anfrage ist die Challenge. Danach müssen die Muster 0 und 1 aus
`guest/cvg1-test.c::fill` in dieser Reihenfolge eintreffen. Je Anfrage
`CVG1` plus 16 384 Bytes RGBA, je Antwort 16 384 Bytes mit invertiertem
RGB und unverändertem Alpha. Nach dem Gastlauf alle Brokerkopien schließen.
Der Elternprozess begrenzt die Wartezeit und beendet und erntet das Kind
auch bei Fehlern.

Erfolg erfordert Exit 0 und genau einen passenden `vgpu_release` auf stderr.
VM, Startgeneration, Prozent und Byte-Limit müssen mit dem Präfix übereinstimmen.
Erwartet werden generation=1, frames=3, delivered=3, discarded=0, reason=eof
und beide Poolzähler auf null. Die native Abnahme erfordert zusätzlich den
seriellen Gastnachweis. Ein reiner Sockettest deckt die PCI-Bindung nicht ab.

## Zwei Clientbudgets mit measure.py vergleichen

Die Offline-Tests ersetzen Worker, Socket und Zeitmessung durch synthetische
Daten. Sie benötigen weder Build noch Adapter.

```bash
python3 -B apps/vmm-vgpu/test_measure.py -v
```

Der folgende Messlauf ist Allgemein nach Hardwarefreigabe vorbehalten.
`ADAPTER` bezeichnet die freigegebene Karte und `WORKER` das geprüfte Programm.
Der Aufruf zeigt die unveränderten Standardwerte. Alle Byteangaben sind ganzzahlig.

```bash
python3 apps/vmm-vgpu/measure.py --worker "$WORKER" --adapter "$ADAPTER" \
  --frames 100 --pool-bytes 8589934592 \
  --cap-percent 15 --cap-bytes 2147483648 \
  --weighted-percent 65 --weighted-bytes 6442450944
```

Für einen vergleichbaren Lauf jeweils nur ein Argument ändern. Beispielsweise
zuerst nur `--cap-percent 25` setzen und danach bei 25 Prozent nur
`--cap-bytes 16777216`. VM 11 nutzt eine Zeitobergrenze, VM 23 ein relatives
Gewicht. Die Anteile müssen positiv sein und dürfen zusammen höchstens
100 Prozent ergeben. Jedes Budget muss mindestens 32800 Bytes für das feste
CVG1-Nutzdatenformat enthalten. Beide Budgets zusammen dürfen den logischen
Pool höchstens ausschöpfen. Die Ausgabe enthält die geprüften Clientwerte und
die konfigurierte Poolgröße.

`gpu_ns` summiert die Zeitstempel des Compute-Passes. `wall_ns` misst je
Client vom ersten Versand nach Verbindungsannahme bis zur letzten geprüften
Antwort, einschließlich Wartezeiten und Datentransfer. Die Messfenster
können sich unterscheiden. `gpu_wall_percent` ist der jeweilige Quotient in
Prozent. Nur bei VM 11 wird dessen Obergrenze geprüft. Die Werte lassen
keinen Schluss auf garantierte Rechenleistung oder das Verhältnis der
Durchsätze zu. Die feste Framegröße belastet ein größeres Speicherbudget
nicht stärker. Die Messung belegt weder physische VRAM-Isolation noch die
verfügbare Speichermenge der Karte.

## Dynamisches vDRS

`vmm-vgpu --worker ADAPTER POOL_BYTES --vdrs [--reconnect N] VM@STARTGEN:/absoluter/socket ...`
erwartet 1 bis 32 eindeutige positive VM-IDs, positive Startgenerationen und
private Broker wie im statischen Modus. Keine Einzelbudgets oder CVB1-Steuerung.
Der gesamte Pool muss mindestens einen CVG1-Auftrag aufnehmen (32 800 Bytes).
Die CPU-Warteschlangen verbrauchen kein logisches GPU-Budget. Vor dem Anlegen
der Vulkan-Puffer bucht der Worker den Bedarf des ausgewählten Auftrags.
Nach synchronem Readback verwirft er die Puffer und gibt die Bytes zurück.
Bei unklarem Rendererfehler wird der Pool stillgelegt. Die derzeit serielle
CVG1-Operation benötigt auch bei größerem Pool nur einen solchen Puffersatz.
Treiberaufwand und physische Speicherbelegung sind damit nicht gemessen.

Unter Last entscheidet die geringste bisher verrechnete GPU-Zeit unter den
bereiten Sitzungen. Bei Leerlauf nutzt die verbleibende Nachfrage alle
Dispatches. Wiedereintritt gibt kein Leerlaufguthaben. Die gemessene Zeit
bezieht sich auf den Compute-Pass und garantiert keine Rechenleistung.

Auf stderr erscheint je Übergang eine Zeile der Form

```text
vgpu_vdrs seq=2 event=dispatch vm=7 vm_generation=42 generation=1 active=1 runnable=1 gpu_ns=0 used_bytes=32800 pool_used_bytes=32800 pool_bytes=32800
```

`seq` zählt ab 1 je Worker. `open` entsteht erst beim ersten gültigen Frame.
`active` zählt offene Scheduler-Sitzungen, `runnable` die Sitzungen mit Arbeit
einschließlich der aktuellen bei `dispatch`. `complete` folgt der Rückgabe.
`gpu_ns` summiert je Verbindung, `used_bytes` gilt für diese Verbindung.
`finish` meldet die Abmeldung vor dem endgültigen Schreibabschluss.
`vgpu_delivery` separat je VM, Start- und Verbindungsgeneration auswerten.
Ein leerer Pool, EOF oder eine Statuszeile allein bestätigt keine Zustellung
und autorisiert keine externe Freigabe. stderr fortlaufend entleeren.

Offline mit vorhandenen Abhängigkeiten jeweils den Filter `vdrs` verwenden.
Die Scheduler-Tests liegen in libcorevm, die CPU-Sockettests in vmm-vgpu.
Sie benötigen weder Renderer noch Gast.
