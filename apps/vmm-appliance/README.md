# CoreVM Appliance – Erststart im isolierten Labornetz

Die drei Gäste verwenden zwei Installerrollen. Der Controller startet zusätzlich einen eigenen Server. Seine beiden Webdienste haben getrennte Benutzerkonten.

| Gast | Rolle | Statische Adresse | Webzugang im Labor |
| --- | --- | --- | --- |
| node1 | Server | 10.77.0.11/24 | `http://10.77.0.11:8443` |
| node2 | Server | 10.77.0.12/24 | `http://10.77.0.12:8443` |
| controller | Cluster | 10.77.0.13/24 | `http://10.77.0.13:9443` und lokaler Server auf Port 8443 |

## Bootdateien vor dem isolierten Bookworm-Build prüfen

Beim Wechsel in eine isolierte Quellkopie den absoluten Pfad zum entpackten Abhängigkeitsbaum des Hauptcheckouts mitgeben. `COREVM_DEPS` bezeichnet das Verzeichnis **oberhalb von `usr`**. Die Dateisuche verwendet ohne Vorgabe das `dist/deps` der jeweiligen Kopie. Ein ergänzter `PATH` allein stellt die Bootdateien dort nicht bereit.

```bash
# Im Hauptcheckout
export COREVM_DEPS="$PWD/dist/deps"
# Aus der vorgesehenen isolierten Kopie
cd "$BUILD_COPY"
tools/build-iso.sh --check-boot-files
```

`BUILD_COPY` steht für den Pfad zur isolierten Kopie. Die Prüfung benötigt keine Root-Rechte, verändert keine Dateien und startet keinen Build. Sie nennt alle ausgewählten Quellen. Bei einem regulären Aufruf dieselbe Variable an den Builder weitergeben, auch bei einem Benutzerwechsel. Für diesen Projektstand `--no-bump` verwenden.

- `$COREVM_DEPS/usr/lib/ISOLINUX` enthält `isolinux.bin` und `isohdpfx.bin`.
- `$COREVM_DEPS/usr/lib/syslinux/modules/bios` enthält `ldlinux.c32`, `menu.c32`, `libcom32.c32` und `libutil.c32`.

Der Builder bevorzugt diese Dateien und berücksichtigt anschließend die Systemverzeichnisse für isolinux und syslinux-common. Fehlende, nicht lesbare oder leere Dateien werden zusammen gemeldet. Den Pfad korrigieren und die Prüfung wiederholen. Dafür ist kein Cache-Reset nötig. Vor dem Kopieren prüft der Builder dieselben Quellpfade erneut.

## Cargo-Jobs im Bookworm-Builder

`COREVM_ISO_JOBS` begrenzt die parallelen Cargo-Jobs beim Rust-Bau im Chroot. Ohne gesetzte Variable verwendet der Builder wie bisher **3**. Zulässig ist genau eine Ziffer von **1 bis 8**. Die Prüfung erfolgt vor allen Schreibzugriffen, auch bei `--check-boot-files`. Ein leerer Wert, Leerzeichen, Vorzeichen und führende Nullen führen zum Abbruch. Die Einstellung ändert weder den UI-Bau noch die Anzahl der SquashFS-Prozessoren.

Für den nächsten lastreduzierten Lauf in der isolierten Buildkopie mit den üblichen Build-Rechten und dem bisherigen Abhängigkeitspfad ausführen. Die Variable muss im aufrufenden Builder ankommen. Dieser übergibt den geprüften Wert direkt an die innere Bash.

```bash
COREVM_ISO_JOBS=1 tools/build-iso.sh --no-bump
```

## Cargo.lock in der isolierten Buildkopie

Git führt die Workspace-Datei `Cargo.lock` in diesem Projektstand nicht mit. Der Builder prüft sie vor der automatischen Versionsänderung. Die folgenden Cargo-Schritte laufen im Bookworm-Chroot im eingebundenen Workspace der Buildkopie.

| Ausgangslage | Verhalten |
| --- | --- |
| Frische Kopie ohne `Cargo.lock` | `cargo generate-lockfile` löst die Abhängigkeiten erstmals auf, auch bei `--no-bump`. Die erzeugte Datei für spätere Wiederholungen mit der Buildkopie aufbewahren. |
| Vorhandene Sperrdatei und `--no-bump` | Der Builder verwendet die Datei unverändert. Ein Widerspruch zu den Manifesten führt zum Abbruch. Die zur Revision passende Sperrdatei und die Manifeste prüfen. |
| Vorhandene Sperrdatei und automatischer Versionssprung | Nach `bump-version.sh` gleicht `cargo update --workspace` die lokalen Paketversionen ab. Weiterhin passende externe Abhängigkeiten bleiben auf den gesperrten Versionen. |

Der Rust-Bau verwendet immer `cargo build --locked` mit der geprüften Jobzahl für `-j`. Eine symbolisch verlinkte Sperrdatei wird abgewiesen. Für einen reproduzierbaren Folgebau die gesicherte Sperrdatei als reguläre Datei in die passende isolierte Quellkopie übernehmen und `--no-bump` verwenden. Eine neue Erstauflösung kann je nach Paketindex andere Versionen auswählen. `--resume-iso` überspringt die Rust-Phase vollständig.

## Bedienung auf der Konsole

Bei mehreren Netzwerkkarten die Management-NIC anhand der MAC wählen. Sie muss eindeutig sein. Der Controller verwendet bei statischer Konfiguration genau die gewählte IPv4-Adresse mit dem angegebenen Präfix. Der lokale Server lauscht auf allen IPv4-Adressen. Die Firewall gibt die Dienstports unabhängig von der Eingangskarte frei. Weitere angeschlossene Netze daher ebenfalls absichern.

F2 erlaubt eigene TCP-Ports. Server und Controller benötigen verschiedene Ports. 22, 7443, 7444 und 9000 sind belegt. In der DCUI ändert F3 auf dem Controller nur dessen Controller-Port, auf Serverknoten den Server-Port. Bei einem Fehler Dienstkonfiguration, `ss -lnt` und `nft list ruleset` vergleichen. Änderungen an Ports oder Management-IP auch in gespeicherten URLs berücksichtigen.

Der interaktive Installer benötigt mindestens 80 Spalten und 24 Zeilen. Die Spracheinstellung wählt das Gebietsschema des installierten Systems. Die Oberfläche bleibt englisch.

- Mit **Tab** und **Umschalt+Tab** zwischen Feldern wechseln. Pfeiltasten ändern die Auswahl. **Esc** führt zum vorherigen Schritt und behält die Eingaben. **F5** aktualisiert auf der Datenträgerseite die Liste.
- **F10** öffnet vor dem Installationsstart den Abbruchdialog. **Nein** ist vorausgewählt. Bei bestätigtem Abbruch verwirft der Installer die Eingaben. Bereits angewandte Netzwerkeinstellungen im Live-System können bis zum Neustart bestehen bleiben.
- Nach den Linux-Konten erscheint die Übersicht. **F2** öffnet bei Bedarf die Experteneinstellungen für Ports, CLI und Zertifikate. Die Übersicht zeigt die übernommenen Werte. Lange Übersichten mit **↓** bis zum Ende lesen.
- Zielpfad, Größe, Modell, Seriennummer und Partitionsplan prüfen. **Enter** öffnet die letzte Bestätigung. Erst **ERASE** in Großbuchstaben und ein weiteres **Enter** starten die Installation. **Esc** verlässt die Bestätigung. Nach dem Start die Installation nicht unterbrechen. Der separate Automatikmodus verwendet die explizite Freigabe aus der JSON-Datei.
- Bei der Eingabe von **ERASE** prüft der Installer die angezeigte Auswahl erneut. Wenn sich die Geräteidentität geändert hat oder die Erkennung fehlschlägt, wird die Bestätigung verworfen. Mit **F5** die Datenträger neu einlesen und das vorgesehene Ziel erneut wählen. Kurz vor dem ersten GPT-Schreibzugriff prüft der Installer den vollständigen Geräteeintrag ein weiteres Mal. Während der Installation keine Geräte wechseln.
- In der installierten DCUI öffnet **r** die Auswahl zum Zurücksetzen. Das Behalten der Images ist vorausgewählt. **Enter** zeigt die Folgen, **Rücktaste** ändert die Auswahl und **Esc** bricht ab. Vor dem Zurücksetzen VMs geordnet beenden und Daten sichern.

## Management-Netz in F1 ändern und wiederherstellen

1. An der lokalen DCUI **F1** öffnen. NIC, DHCP oder statische Adresse, Gateway, DNS und Hostname prüfen. **Enter** im Hostnamenfeld beginnt einen 60-Sekunden-Versuch. Der Neustart von systemd-networkd kann laufende Verbindungen kurz unterbrechen.
2. Die DCUI zeigt NIC, MAC, Zielwerte, erkannte IP und Restzeit. **K** wird erst bei aktivem Link und zugewiesener IPv4 freigegeben. Bei statischer IP muss der Präfix passen, bei DHCP muss eine dynamische Adresse vorliegen. Zusätzlich von einer anderen Maschine die Erreichbarkeit prüfen. Die lokale IP-Prüfung kann Routing, DNS und den Dienstzugang von außen nicht bestätigen.
3. **K** behält die Einstellungen und schreibt den Hostnamen. **Enter** allein bestätigt nichts. Nach einer Änderung der Controller-IP den Controller über **F5** neu starten und die Rückadressen prüfen. Der laufende Controller kann bis dahin an der alten IP gebunden bleiben.
4. **Esc**, Fristablauf oder ein Anwendungsfehler stellen die bisherigen Dateien wieder her und starten networkd erneut. Danach die Adresse kontrollieren. **Enter** öffnet den Entwurf zur Korrektur. **Esc** schließt die Meldung. Bei unterbrochener DCUI wird die Wiederherstellung beim nächsten DCUI-Start erneut versucht.

Die private Sicherung `/etc/vmm/f1-rollback.json` enthält die ursprüngliche Managementdatei, die verwaltete Resolverdatei sowie Hostname und Hosts-Datei. Ein Resolver-Symlink bleibt unangetastet. F1 unterstützt beide systemd-resolved-Ziele unter `/run/systemd/resolve/`. Bei einem anderen Link und eingetragenen DNS-Servern bricht F1 vor dem Schreiben ab. Bei Altinstallationen übernimmt F1 die Nameserver aus der regulären Resolverdatei, wenn die Managementdatei keine enthält. Suchdomänen und Optionen bleiben erhalten. Bei nicht mehr vorhandener Management-MAC die Ersatzkarte ausdrücklich mit **↓** auswählen. Nach einem Rollback auf eine ausgebaute Karte sind die alten Dateien wiederhergestellt, der Anschluss muss weiterhin über F1 korrigiert werden. Beim Bestätigen statischer DNS-Server vergleicht F1 deren Einträge mit der Resolverdatei oder der DNS-Liste des ausgewählten Links. Bei **ROLLBACK FAILED** die Sicherung erhalten, in **F10** Dateien und `journalctl -b -u systemd-networkd` prüfen, Dateisystem- oder Dienstfehler beheben und **F1** erneut öffnen. Die DCUI überschreibt eine ausstehende Sicherung nicht.

### Einzelgastprüfung für die Integration

Mit dem aktuellen Testbuild und dem Einzelgast-Helfer im Checkout ausführen. Für einen Build auf einem neueren Linux-System die dazugehörigen Laufzeitbibliotheken wie in `tests/qemu/single.md` mitgeben. Bei einem direkt unter Bookworm gebauten Binary können die Bibliotheksargumente entfallen. Das Skript ist ausschließlich für das temporäre NoCloud-Overlay bestimmt. Der Helfer übernimmt Sperre, Monitor und Aufräumen. Im Gast wird eine Dummy-NIC ohne Verbindung zum Host eingerichtet.

```bash
lib=/usr/lib/x86_64-linux-gnu
python3 -B tests/qemu/single.py --thread Appliance --accel tcg --timeout 180 \
  apps/vmm-appliance/tests/f1-guest.sh dist/qemu-lab/Appliance/vmm-appliance \
  "$lib"/{libgcc_s.so.1,libm.so.6,libc.so.6,ld-linux-x86-64.so.2}
```

Der Ablauf prüft am Pseudoterminal den Wechsel von 10.77.0.11 auf .21, die Rückkehr per Esc, die Übernahme per K sowie DNS und den lokalen Kurznamen. F6 prüft zusätzlich eine mehrteilige Zeitzone, die NTP-Eingabe und auf NoCloud den Fehlerfall eines fehlenden Chrony-Dienstes. Erwartet werden beide Meldungen `F1 rollback verified` und `F1 confirmation verified` sowie Exit 0.

## Installieren und von Disk starten

1. Pro Gast eine eigene leere VirtIO-Disk mit 16 GiB und eigener Seriennummer sowie eine NIC mit eindeutiger, stabiler MAC verwenden. Alle drei Adressen liegen im gleichen Subnetz. Dafür sind Gateway und DNS optional.
2. Interaktiv auf tty1 installieren oder dem Installer über `-fw_cfg name=opt/corevm/install,file=/privater/pfad/node1.json` eine nur für den Betreiber lesbare Datei geben. Im Automatikmodus müssen Zielpfad und Seriennummer übereinstimmen. Das folgende Beispiel vor Verwendung mit einem eigenen zufälligen Linux-Passwort befüllen.

   ```json
   {
     "role": "Server",
     "hostname": "node1",
     "disk_serial": "corevm-test1",
     "confirm_erase": "/dev/vda",
     "root_password": "",
     "address": "10.77.0.11/24"
   }
   ```

3. Bei erfolgreicher Automatik schaltet der Gast ab. ISO und Installationsauftrag entfernen, private JSON löschen. Beim interaktiven Abschluss von der Zielplatte neu starten. Firmwaretyp und NIC-MAC beibehalten. Eine angefangene Installation nie automatisch überschreiben.
4. Bei manueller Inbetriebnahme erst die Server, dann den Controller prüfen. Das Starten eines Prozesses allein belegt keine Erreichbarkeit. Die DCUI auf tty1 zeigt die Management-IP. Auf den Servern muss `GET /api/system/info` vor der Registrierung den passenden Hostnamen und `mode=standalone` liefern. Der Controller übernimmt seine Management-IPv4 beim Start in `/run/vmm-cluster/controller.toml`. Permanente Änderungen gehören nach `/etc/vmm/vmm-cluster.toml`. Die Laufzeitdatei enthält vertrauliche Daten.

## Standorte, DNS und Uhrzeit

Für einen Standort mit eigener DNS-Zone die Werte im Installationsauftrag anpassen. Dieses Beispiel zeigt die zusätzlichen und geänderten Felder des obigen JSON-Auftrags.

```json
{
  "hostname": "node1.berlin.example",
  "address": "10.77.0.11/24",
  "gateway": "10.77.0.1",
  "dns": ["10.77.0.2", "10.77.0.3"],
  "timezone": "Europe/Berlin",
  "ntp_server": "time.berlin.example"
}
```

- Kurzname oder FQDN mit insgesamt bis zu 63 ASCII-Zeichen verwenden. Bei einem FQDN erhält der lokale Hosts-Eintrag den Kurznamen als Alias. Für Zugriffe aus anderen Standorten muss der FQDN im dort verwendeten DNS auf die erreichbare Management-IP zeigen. Nach einer Änderung in F1 den Rechnernamen beim nächsten Boot mit `hostname` und `getent hosts node1` prüfen. Zertifikate und registrierte URLs separat aktualisieren.
- Bei statischer IP muss das Gateway im eigenen Subnetz liegen. Bei DHCP die Felder `address`, `gateway` und `dns` weglassen. Der Bookworm-Builder aktiviert systemd-resolved für DNS aus networkd und deaktiviert öffentliche Fallback-Server. Nach dem Start die Quellen mit `resolvectl status` und die tatsächliche Namensauflösung mit `getent ahostsv4 time.berlin.example` prüfen. Ältere Installationen mit regulärer Resolverdatei verwenden bei statischer Konfiguration weiterhin `/etc/resolv.conf`.
- Die Automatik verwendet ohne Zeitangaben UTC und keine NTP-Quelle. `timezone` ist ein IANA-Zonenname. `ntp_server` aktiviert Chrony mit genau einer Quelle. Ohne DNS eine erreichbare IP angeben. Zwischen Standorten UDP 123 zur Zeitquelle und DNS zur eingetragenen Gegenstelle sicherstellen. F6 lädt die gespeicherten Werte. `date`, `chronyc sources -v` und `chronyc tracking` nach dem ersten Start prüfen. Die lokale Zeitzone allein synchronisiert keine Uhren. Ein manueller Zeitsprung kann laufende Anwendungen beeinflussen.

## Erstzugang und Registrierung

- Frische Dienst-Datenbanken legen jeweils `admin` mit Anfangspasswort `admin` an. Beim manuellen Einrichten sofort pro Dienst ein eigenes Passwort setzen, auch am lokalen Server des Controllers. Die Serverpasswörter vor der Registrierung ändern. Danach sind normale Server-APIs im verwalteten Modus eingeschränkt. Das automatisierte Wegwerflabor erwartet die unveränderten Startdaten und gehört ausschließlich in ein isoliertes Netz.
- Das im Installer gesetzte Root-Passwort gilt für Linux. Root-SSH ist deaktiviert. Für SSH bei der interaktiven Installation ein separates Benutzerkonto anlegen. Die virtuelle Konsole nur berechtigten Betreibern zugänglich machen.
- Im Controller anmelden, Cluster anlegen und die beiden Server einzeln mit vollständiger URL inklusive Schema und Port sowie den jeweiligen Server-Admin-Daten hinzufügen. Die Registrierung erfolgt über den Controller (`POST /api/hosts`). Der Agent ist Teil von `vmm-server`. Kein zusätzlicher Agent-Dienst und kein separater Agent-Port sind nötig.
- Beide Hosts müssen im Controller eigene IDs und nach dem Heartbeat den Status `online` haben. Die Systeminfo jedes Hosts muss danach `mode=managed` und `cluster_url=http://10.77.0.13:9443` anzeigen. Eine erfolgreiche Anmeldung allein reicht nicht aus.

## CoreSAN auf den installierten Knoten

Cluster-Storage, Migration und HA verwenden ausschließlich CoreSAN. Der Builder verwendet dafür einen eigenen Bookworm-Cache in `dist/iso-build/rootfs-coresan`. Bestehende Installationen, frühere Caches und Datenverzeichnisse werden bei einem Neubau nicht migriert. Die beiden Installerrollen aktivieren `vmm-san.service`. Die Unit liest `/etc/vmm/vmm-san.toml` und stellt das Laufzeitverzeichnis `/run/vmm-san` bereit. Den persistenten Inhalt unter `/var/lib/vmm-san` einschließlich der Node-ID und der Peer-Datenbank bei einem Upgrade erhalten. Die Installerfunktion zum Löschen einer Disk eignet sich nicht für ein Upgrade.

1. In der lokalen Konsole Dienst und Journal mit `systemctl status vmm-san` und `journalctl -b -u vmm-san` prüfen. `ss -xl` muss den Management-Listener `/run/vmm-san/mgmt.sock` zeigen. Der Server benötigt pro Online-Volume zusätzlich `/run/vmm-san/<Volume-ID>.sock` für den direkten Diskzugriff.
2. Status und Peer-Liste über `http://127.0.0.1:7443/api/status` und `/api/peers` prüfen. Der derzeitige Dienst verwendet TCP 7443 für HTTP einschließlich Peer-Anfragen. TCP 7444 steht als Peer-Port in der Konfiguration. Der getestete Dienst lauscht darauf nicht gesondert. UDP 7445 dient der Erkennung. Die Netzwerke der beteiligten Knoten müssen die tatsächlich angekündigten Adressen gegenseitig erreichen.
3. Das ISO enthält keinen gemeinsamen Schlüssel. Vor dem Peer-Beitritt auf allen beteiligten Servern denselben privaten Wert für `peer.secret` über einen vertraulichen Weg bereitstellen, Datei nur für root lesbar halten und den Dienst kontrolliert neu starten. Vorhandene Schlüssel bei einem Upgrade erhalten. Ein leerer Wert reicht für authentisierte Replikationsnachweise nicht aus. Beim Beitritt auf die passende Authentisierung, beidseitige Online-Zuordnung und tatsächliches Quorum achten.
4. Bei einem Kartenwechsel zuerst Node-ID, Volume-IDs, Datenverzeichnis und Peer-Adressen dokumentieren. In F1 die neue Karte explizit auswählen und die IP prüfen. Hinterher die Zuordnung auf beiden Seiten, Dienstbindung und Disk-Sockets erneut kontrollieren. Bei unklarer Zuordnung keine weitere Instanz starten. Ein laufender Dienst und ein Management-Socket allein belegen weder Zugriff auf ein Volume noch Replikation oder eine freigegebene Übergabe.

## HTTP und Zertifikate

Die Standardinstallation verwendet HTTP, auch auf 8443 und 9443. Zugangsdaten nur im isolierten Labornetz verwenden. Die Zertifikatsauswahl speichert Dateien unter `/etc/vmm/tls`. Sie aktiviert keinen TLS-Listener. Selbstsignierte Zertifikate enthalten den Hostnamen und bei statischer Konfiguration die Management-IP als Subject Alternative Names. Beim Import prüft der Installer das Schlüsselpaar. Vertrauen, Gültigkeit und Namensabdeckung separat prüfen.

Der Controller stellt gegenwärtig keinen nativen HTTPS-Listener bereit. Der Server kennt `server.tls_cert` und `server.tls_key`. Vor einer Umstellung müssen TLS-Start und Zertifikatsprüfung im gemeinsamen Server- und Cluster-Code verifiziert sein. Für den Controller sind auch die an die Agenten gemeldete URL und der Rückweg zu berücksichtigen.

## Platzprüfung und Wiederanlauf

Vor der ersten Änderung der Partitionstabelle liest der Installer das komprimierte Rootfs-Archiv, prüft wichtige Dateien und sucht einen Kernel mit gleichnamiger Initrd-Version. Er kalkuliert den Platzbedarf für die festgelegten 512 MiB Boot und 8 GiB Root getrennt. Auch größere Zielplatten vergrößern diese Partitionen nicht. Bei einer zu großen Nutzlast das Image korrigieren. Nach dem Formatieren prüft der Installer den verfügbaren Platz erneut. Die Platzprüfung ersetzt keine Herkunftsprüfung des ISO.

- **No target disk writes** bedeutet, dass der Installer die Partitionierung noch nicht begonnen hat. ISO, Zielpfad, Diskseriennummer und verfügbaren Platz prüfen. Nach Korrektur neu vom Installationsmedium starten.
- **Disk may be partially overwritten** bedeutet, dass der erste Schreibvorgang begonnen haben kann. Keinen Bootversuch von der Zielplatte durchführen. Fehlermeldung und Protokoll des Live-Systems sichern, die Automatik aus der nächsten Bootkonfiguration entfernen und den Zustand der Platte vor einem neuen Löschauftrag prüfen. Das Labor benötigt für die Automatik eine neue leere Disk.

## Fehler und Wiederanlauf

| Beobachtung | Vorgehen |
| --- | --- |
| Installer bleibt interaktiv | Auf tty1 prüfen, ob QEMU das richtige fw_cfg-Objekt und das Live-System das Modul qemu_fw_cfg bereitstellen. Keine Löschbestätigung auf Verdacht. |
| Installer meldet Fehler | Meldung sichern. Seriennummer, freies Ziel und Medium prüfen. Nach begonnener Partitionierung für einen neuen automatischen Laborversuch eine neue leere Disk verwenden. Alte Disk zur Diagnose erhalten. |
| Installer erscheint nach Erfolg erneut | Bootreihenfolge, ISO, fw_cfg und BIOS/UEFI-Modus prüfen. Installation nicht erneut bestätigen. |
| Keine oder falsche IP | F1 öffnet die Netzkonfiguration. MAC und CIDR mit `ip -br -4 addr` und `networkctl status` vergleichen. Bei ersetzter NIC neu auswählen. Keine mehrfach vergebenen Adressen verwenden. |
| Controller startet wiederholt | Mit `journalctl -b -u vmm-cluster -u systemd-networkd` die Management-IP und Startfehler prüfen. Nach Korrektur startet systemd erneut. Bei einer geänderten Adresse den laufenden Controller über F5 neu starten und gespeicherte Agent-Rückadressen kontrollieren. |
| Anmeldung oder Registrierung schlägt fehl | Schema, Port, Firewall, Dienststatus über F5 und Logs über F7 prüfen. F9 betrifft den Server-CLI-Zugang. Bei verwaltetem Host erst Controller-Inventar und Systeminfo abgleichen. Keine Registrierung wiederholen, solange die Zuordnung unklar ist. |
| Registrierung nur auf einer Seite sichtbar | Die Datenbank des Controllers und die bestehende Zuordnung erhalten. Keine manuelle Löschung von cluster.json und kein erzwungener Reset. Betriebszustand klären, geordnet über den zuständigen Controller abmelden und erst nach bestätigtem Standalone-Status neu aufnehmen. |

### vDRS – Vulkan-Loader verfügbar, GPU-Nutzung ungeklärt

`vmm-server active` in F12 bestätigt den laufenden Managementdienst. Der Server startet `/opt/vmm/vmm-vgpu` erst bei Bedarf für eine geteilte GPU. Auch bei fehlendem Vulkan-Treiber kann der Server aktiv und der Loader verfügbar sein.

Auf der installierten Appliance prüft dieser Befehl denselben Loader-Einstiegspunkt wie der Bookworm-Builder. Er startet keinen Worker und fragt keine Adapter ab.

```bash
python3 -IB - <<'PY'
import ctypes
ctypes.CDLL("libvulkan.so.1").vkGetInstanceProcAddr
print("Vulkan-Loader verfügbar. GPU-Nutzbarkeit ungeprüft.")
PY
```

| Beobachtung | Bedeutung und nächster Schritt |
| --- | --- |
| `OSError` oder `AttributeError` bei der Loader-Prüfung | Bibliothek, Abhängigkeit oder Einstiegspunkt fehlt oder ist nicht ladbar. Paketstand von `libvulkan1` und Herkunft des Images prüfen. |
| Loader verfügbar, aber kein passender Vulkan-Treiber (ICD) | Der Worker kann diese GPU nicht nutzen. Die freigegebene Treiberinstallation und die Zuordnung zur vorgesehenen PCI-Adresse durch den Betreiber prüfen lassen. |
| `Shared vGPU worker exited` | Der Worker wurde beendet. Die Meldung allein belegt keinen Treiberfehler. Auch Gerätezugriff, eindeutige PCI-Zuordnung und Unterstützung für Vulkan-Zeitstempel prüfen lassen. |

Erst eine erfolgreiche Verarbeitung auf der vorgesehenen geteilten Hardware bestätigt die Funktion. Ein Software-Renderer genügt dafür nicht. Keine Hostgeräte umhängen oder zurücksetzen.

### CoreSAN startet nicht

F12 zeigt das konfigurierte Datenverzeichnis und den Listener für den Management-Socket getrennt an. Bei gestopptem Dienst führt `/opt/vmm/vmm-appliance --mode check-san` die rein lesende Startprüfung aus. Ein bereits aktiver Listener verhindert einen zweiten Start.

1. Bei fehlendem Verzeichnis zuerst den vorgesehenen Mount und `[data].data_dir` prüfen. Bei einem bestehenden Knoten niemals ein leeres Ersatzverzeichnis anlegen. Der Installer verlangt ein leeres Verzeichnis im Image und legt erst auf dem neuen Ziel die einmalige Markierung `.corevm-first-boot` an. Liegt nach einem Abbruch nur diese Markierung vor, freien Platz und Schreibzugriff prüfen und den Dienst über F5 erneut starten. Sobald der Management-Socket lauscht, prüft `--mode confirm-san` die gespeicherte Node-ID und entfernt erst dann die Markierung. Ist die ID nach einem Schreibfehler bereits gespeichert, schließt `--mode prepare-san` beim nächsten Start die Markierung nach Prüfung derselben Datenbank ab. Fehlen Markierung und Datenbank, bleibt der Start gesperrt. Keinen Marker von Hand anlegen.
2. Bei fehlender Datenbank mit Restdateien oder ungültigem Header den Dienst stoppen und Datenbank, WAL und Begleitdateien gemeinsam erhalten. Bei leerem Datenverzeichnis und vorhandenen Einträgen unter `/vmm/san-disks` blockiert die Vorprüfung eine automatische Wiederherstellung aus dem neuesten Spiegel. Zuerst Mount und Herkunft der Sicherung klären. Bei gestopptem Dienst prüft die Appliance zusätzlich die UUID in `node_settings`. Bei einem nicht leeren WAL liest sie dazu eine temporäre Kopie von DB und WAL. Ausreichend temporären Speicher und Python 3 mit sqlite3 bereitstellen. Beim laufenden Dienst prüft F12 Header und Listener und vergleicht bei bereiter API die lokale Identität. Die UUID-Prüfung belegt weder vollständige Integrität noch die Zugehörigkeit des Knotens zum vorgesehenen Cluster. Vor dem Neustart den ursprünglichen Datenbestand und die Mounts verifizieren.
3. Fehlt der Listener, in F5 den Dienst und in F7 die Logs prüfen. Startfehler der Vorprüfung stehen in `journalctl -b -u vmm-san`. Fremde Dateien am Socketpfad erhalten. Nach Behebung der Ursache den Dienst starten und F12 erneut öffnen. Die Erreichbarkeit eines Volume-Sockets gesondert prüfen.

### Upgrade mit vorhandenen Speicherpfaden

Beim Upgrade die beiden Units aus `tools/iso` zusammen mit der passenden Appliance-Binärdatei bereitstellen. Die vorhandenen TOML-Dateien, Mounts und Datenbanken erhalten. Das Builder-Image enthält Vorlagen für Neuinstallationen. Diese nicht über die bisherigen Konfigurationen kopieren.

Vor dem Dienststart zeigt `/opt/vmm/vmm-appliance --mode check-storage` das blockierende Feld in `/etc/vmm/vmm-server.toml`. F12 zeigt den Hinweis auch ohne laufende Server-API. Die Prüfung umfasst `storage.default_pool`, `storage.iso_pool` und separat in `check-san` den CoreSAN-Datenpfad. Sie vergleicht konfigurierte Mounts aus fstab mit aktiven Mounts. Verweise unter `/mnt` und `/media`, symbolische Links, Fremdmounts sowie fehlende benutzerdefinierte Pools benötigen eine manuelle Prüfung. Ein alter Verweis darf keinen lokalen Ersatzpool erzeugen.

Den ursprünglichen lokalen Mount und dessen Inhalt prüfen, bevor der Dienst wieder freigegeben wird. Für gemeinsame Daten die Zuordnung zum bereits eingerichteten, auf allen beteiligten Hosts bestätigten Online-Volume in CoreSAN manuell prüfen. Erst nach geprüfter Datenübernahme und gesicherter Altdatei die betroffene Konfiguration gezielt umstellen. Die Appliance migriert keine Inhalte und verändert keine Einträge der Server- oder Controller-Datenbank. Nach der Korrektur beide Prüfungen bei gestoppten Diensten erneut ausführen und die Dienste über F5 starten.

### CoreSAN fehlt nach dem Erststart im Controller

F12 trennt die Identität des Speicherdienstes, die Zuordnung des Host-Agenten und den letzten Kontakt zum Controller. Die CoreSAN-UUID und die Host-ID haben unterschiedliche Aufgaben. Die DCUI führt keine Anmeldung oder Neuregistrierung aus.

F12 zeigt eine Momentaufnahme. Mit **Esc** schließen und mit **F12** erneut öffnen. Während des Erststarts keinen neuen Knoten einrichten.

| Anzeige | Vorgehen |
| --- | --- |
| `First boot pending` und `CoreSAN starting` | Während der Erstinitialisierung abwarten. Bei längerem Stillstand den Dienststatus in F5 und das Journal in F7 prüfen. |
| `Local status unavailable` und `node ID present` | Die Datenbank enthält eine ID. Die lokale API auf Port 7443 antwortet derzeit nicht. Erneut prüfen und bei anhaltender Störung F7 öffnen. |
| `node ID missing in DB` | In der geprüften Datenbank fehlt die gespeicherte Identität. Datenverzeichnis, Mount und Sicherung prüfen. DB, WAL und Erststartmarker erhalten. |
| `identity missing from status` | In der Antwort fehlt die ID. Den separaten Datenbankbefund beachten. Ein lauschender Management-Socket allein bestätigt keine Identität. |

1. Fehlt die Node-ID in der lokalen Datenbank, Mount, Datenverzeichnis und Sicherung prüfen. DB und WAL gemeinsam erhalten. Ein Lesefehler oder eine nicht verifizierbare ID erfordert eine gesonderte Prüfung. Keine neue Identität anlegen. Eine gespeicherte Null-UUID ist kein Erststartnachweis. Bei `Invalid CoreSAN node ID (nil)` bleiben DB, WAL und eine vorhandene Erststartmarkierung erhalten. Mount und ursprüngliche Sicherung prüfen, keine Ersatz-ID eintragen.
2. Meldet F12 einen gestoppten oder fehlgeschlagenen Dienst, in F5 den Zustand von `vmm-san` und `vmm-server` sowie mit `journalctl -b -u vmm-san -u vmm-server` die Startfehler prüfen. Ein fehlender Management-Socket allein belegt keinen Dienststopp.
3. Der Host-Agent liest `http://127.0.0.1:7443/api/status`. F12 und `/opt/vmm/vmm-appliance --mode diagnose-san` vergleichen bei aktivem Dienst und `running=true` die gemeldete Identität mit der gespeicherten UUID. Die CLI liefert nur bei Übereinstimmung Exit 0. Beide verbergen die IDs und die Rohantwort. Bei `CoreSAN starting` abwarten und erneut prüfen. Bei `ID mismatch (DB/API)` zuerst den Datenmount, `data_dir`, den Prozess auf Port 7443 und das Dienstjournal prüfen. DB und WAL gemeinsam erhalten, keine Neuregistrierung durchführen. Ändert sich der Datenbestand während der Prüfung, bei ruhendem Schreibbetrieb erneut prüfen. Auch vor der ersten Disk-Zuweisung ist eine ID zu erwarten. Bei abweichendem Dienstport kann die Meldung an den Controller ausbleiben.
4. Eine gespeicherte Zuordnung in `[vms].config_dir/cluster.json` belegt keinen erfolgreichen Heartbeat. Auf einem eigenständigen Host kann die Datei fehlen. Bei erwartetem Clusterbetrieb zuerst Host und Controller-Inventar abgleichen. Datei und Token vertraulich behandeln.
5. Im angemeldeten Controller-Terminal `host-info <host-id>` für den betroffenen Host ausführen. `Last Heartbeat` ist UTC. Der Controller fragt den Host bei regulärem Betrieb alle zehn Sekunden ab. Nach mehreren Abfragen erneut vergleichen. Bei `never` oder ausbleibender Aktualisierung die Erreichbarkeit vom Controller zum Agenten, Adresse, Port, TLS, Firewall und das Journal von `vmm-cluster` prüfen. Aktualisiert sich der Heartbeat, fehlt aber weiterhin CoreSAN, den lokalen Status aus Schritt 3 und die Zuordnung der SAN-ID im Controller prüfen.

Kein erzwungener Reset, kein Löschen von `cluster.json` und keine wiederholte Registrierung zur Diagnose.

## Nur den ISO-Schluss nach einem BIOS-Dateifehler wiederholen

Der aktuelle Builder schreibt nach erfolgreichem SquashFS und dem Erstellen der beiden Bootkonfigurationen in Schritt 6 das Manifest `dist/iso-build/iso-staging.sha256`. Es enthält Version, ursprüngliche UTC-Bauzeit, Kernel-Release, Namensmodus und SHA256-Prüfsummen für Kernel, Initrd, SquashFS und beide Bootkonfigurationen. Das Manifestformat `CoreVM-live-v2` bindet die vollständige geordnete Dateiliste und die ursprünglichen Builddaten mit einer gemeinsamen Prüfsumme. Ein älterer Manifeststand wird abgewiesen. Das Manifest bleibt bei einem Fehler der BIOS-Kopie erhalten. Die frühe Bootdateiprüfung vor Schritt 1 erzeugt kein Manifest.

1. Sicherstellen, dass der frühere Lauf beendet ist. Dieselbe isolierte Kopie mit unverändertem Builder, VERSION und Staging-Verzeichnis verwenden. Nur die fehlenden Bootdateien oder ihren Suchpfad korrigieren. Keine Teilbäume aus anderen Builds übernehmen.
2. In dieser Kopie mit den üblichen Build-Rechten und dem bisherigen Werkzeugpfad ausführen. Der erste Aufruf ist rein lesend. Der zweite startet ausschließlich die Schlussphase und erzeugt bei Erfolg das ISO.

```bash
export COREVM_DEPS=/absoluter/pfad/zum/hauptcheckout/dist/deps
tools/build-iso.sh --check-boot-files
tools/build-iso.sh --resume-iso --no-bump
```

3. Vor der BIOS-Kopie muss `Verified ISO stage` die ursprüngliche Version, Bauzeit und Kernelversion ausgeben. Die vorhandene Build-Sperre und Mount-Prüfung bleiben aktiv. Es laufen weder Versionsänderung, UI-Bau, debootstrap, Rust-Bau noch mksquashfs. Nach erfolgreicher BIOS-Kopie verfällt das Manifest vor dem EFI-Schritt. Auch ein neuer regulärer Build entwertet das Manifest vor dem Nutzlastschritt, selbst bei gleicher Version. Ein abgewiesener Wiederanlauf wegen abweichender VERSION erhält das Manifest. In diesem Fall die ursprüngliche Buildkopie prüfen und VERSION nicht zur Umgehung der Prüfung ändern. Der Builder veröffentlicht die Prüfsummendatei zuerst und das Image zuletzt. Währenddessen kann eine parallele Prüfung fehlschlagen. Auch bei vorhandenen Dateien erst nach Exit 0 und erfolgreichem `sha256sum -c` im Ausgabeverzeichnis freigeben.

Fehlende oder veränderte Dateien, unerwartete Einträge, unpassende Versionen und ein inkonsistentes Manifest sperren die Wiederholung. Bei Fehlern vor Schritt 6 oder nach der BIOS-Kopie ist dieser Weg nicht vorgesehen. Keine Kombination mit `--reset` oder `--clean`. Alte Builder wie 9342500 kennen die Option nicht und können beim Aufruf einen normalen Build beginnen. Niemals bei einem alten Builder verwenden oder ein Manifest aus Restdateien nachbilden. Die Prüfsummen erkennen Verwechslungen innerhalb der vertrauenswürdigen Buildkopie und sind keine Signatur.

### Lokaler CoreSAN-Datenpfad beim Booten

Der Installer richtet Partition 5 für `/var/lib/vmm` ein. Der CoreSAN-Standardpfad `/var/lib/vmm-san` liegt daneben und kann auf dem Root-Dateisystem bleiben. `RequiresMountsFor=/var/lib/vmm-san` fordert beim Dienststart die für diesen Pfad konfigurierten Mounts an und wartet auf sie. Ein eigener Mountpunkt ist optional. Auch ein separat konfigurierter Mount mit `noauto` wird bei Anforderung des Dienstes berücksichtigt. Die Vorprüfung `prepare-san` kontrolliert zusätzlich den tatsächlichen Datenpfad vor dem Start des Daemons.

Bei einem abweichenden `data_dir` muss der Administrator die Mountabhängigkeit für den gewählten Pfad separat in einem systemd-Drop-in konfigurieren. Bei einer fehlenden Einhängung zuerst die lokale Zuordnung und das Journal prüfen. Kein leeres Ersatzverzeichnis und keine neue Erststartmarkierung anlegen. Ein reines Binärupdate über F8 aktualisiert diese Unit nicht automatisch.

### Neustart eines Hosts ohne erreichbaren Controller

Der Host startet lokal. Die DCUI bleibt unabhängig von CoreSAN und Controller erreichbar. Der Server liest die vorhandene Host-Zuordnung aus dem konfigurierten VM-Verzeichnis. Für den Start ist keine neue Anmeldung beim Controller erforderlich. Die Unit von `vmm-server` fordert den lokalen SAN-Dienst an und wartet auf seinen Startversuch. Scheitert dieser, bleibt die Management-API zur Diagnose möglich. Das S3-Gateway benötigt dagegen einen erfolgreichen SAN-Start.

Meldet F12 `vmm-server active` und einen fehlgeschlagenen SAN-Start, kann die lokale Verwaltung eigenständig weiterlaufen. Bei noch offenem Erststart in F7 das Journal von `vmm-san` auf Fehler von `confirm-san` prüfen. Der Marker allein belegt keine bestimmte Fehlerursache. Datenbank, WAL und bestehende Hostzuordnung erhalten. Die Diagnose legt keinen neuen Knoten an.

In F5 die Dienste einzeln prüfen. F12 zeigt Identität und Management-Socket. Die lokale Bereitschaftsprüfung fragt ausschließlich `127.0.0.1:7443/api/status` ohne Proxy ab. Eine laufende API belegt weder einen aktuellen Controller-Heartbeat noch die Freigabe für Schreibzugriffe. Bei gespeicherten Peers wartet CoreSAN nach der lokalen Integritätsprüfung auf bestätigtes Quorum. Bei fehlender Verbindung keine neue Identität anlegen und die gespeicherte Zuordnung erhalten. Nach Rückkehr des Controllers in dessen Terminal die Aktualisierung von `Last Heartbeat` mit `host-info <host-id>` prüfen. Speicherfreigabe und Quorum getrennt kontrollieren.

### Gast-UEFI auf neuen Bookworm-Appliances

Der UEFI-Start des Installationsmediums über GRUB sagt nichts über die Gastfirmware aus. Auf einer neu gebauten Appliance prüft `/opt/vmm/check-guest-ovmf` die Firmwarevorlagen in `/opt/vmm/bios` nur lesend. Für einen entpackten Zielbaum aus einer vertrauenswürdigen Buildkopie eignet sich `python3 -IB tools/iso/guest-ovmf.py --root /pfad/zum/rootfs-coresan`. Die Prüfung benötigt keine laufende VM. Exit 0 bestätigt die Vorlagen und gibt die Paketdaten aus. Sie prüft weder den laufenden Gast noch dessen private Variablen.

Der Builder fordert über APT das Debian-Paket `ovmf` aus Bookworm main, Quellpaket `edk2`, Version `2022.11-6+deb12u2`, Architektur `all` an. Die SHA256 des Archivs ist `e73d3d1a8799f7f6fc16b73501d913edcdd86237556fbff30693e747e6dc262e`. Das Programm prüft vor dem Entpacken den Archivdigest und verwendet ausschließlich die beiden Standarddateien aus `usr/share/OVMF` dieses Pakets.

| Vorlage | Bytes | SHA256 |
| --- | ---: | --- |
| OVMF_CODE_4M.fd | 3653632 | `b157d97b1f69729514feb7f201d2cbe4957f23ab77920e361fe9f822ba49ca4c` |
| OVMF_VARS_4M.fd | 540672 | `5d2ac383371b408398accee7ec27c8c09ea5b74a0de0ceea6513388b15be5d1e` |
| OVMF.fd | 4194304 | `4d0ed399b440c4ffabcde75580ade2fa0e285f161af7f1f79dccf3b37f14989c` |

Das vollständige Abbild besteht aus VARS gefolgt von CODE. Die Datei `ovmf-bookworm.json` dokumentiert die Zuordnung. Der Prüfer hat eigene Referenzwerte. Auch eine neu berechnete Metadatei kann geänderte Firmware nicht freigeben. Neue Serverkonfigurationen verwenden `bios_search_paths = ["/opt/vmm/bios"]` unter `[vms]`.

Bei fehlenden VARS, abweichendem Digest oder ungeklärter Herkunft den Gaststart zurückstellen. Die signierten Bookworm-Paketquellen und die Paketversion im isolierten Builder prüfen. In einer frischen Buildkopie das vollständige Profil herstellen und erneut prüfen. Keine Dateien aus dem Git-Firmwareverzeichnis beimischen. Vorhandene Gastvariablen und alte Images erhalten. Bei einem Paketwechsel zuerst den neuen Paketdigest aus dem signierten Debian-Index und die drei daraus abgeleiteten Vorlagenwerte gemeinsam prüfen und aktualisieren.

`--resume-iso` übernimmt den bereits gepackten Stand im geprüften SquashFS. Eine Änderung der Vorlagen im Rootfs-Cache aktualisiert dieses Image nicht. Bei geändertem SquashFS bricht die Wiederaufnahme ab. Für neue Firmware ist ein neuer regulärer Build erforderlich.

#### Diagnose im installierten System

F12 zeigt den Zustand der Gast-UEFI-Vorlagen unter den CoreSAN-Hinweisen. Bei Bedarf mit PgDn blättern. Die CLI `/opt/vmm/check-guest-ovmf` liefert bei einem Fehler die betroffene Datei und die erwartete Paketquelle.

| F12 | CLI-Exit | Bedeutung und nächster Schritt |
| --- | ---: | --- |
| Debian CODE/VARS templates verified | 0 | Das Vorlagenpaar, das kombinierte Abbild und der Paketnachweis stimmen überein. |
| missing CODE/VARS pair | 10 | Mindestens eine Vorlage fehlt. Die Appliance mit dem geprüften Debian-Paket in einer frischen Buildkopie neu bauen. |
| firmware size or checksum mismatch | 11 | Größe oder Prüfsumme einer gelesenen Vorlage weicht ab. Das Profil sperren und den Neubau aus der geprüften Quelle veranlassen. |
| verification unavailable | sonstiger Fehler | Prüfer, Zugriffsrechte, Dateityp, Kombinationsabbild und Paketnachweis prüfen. Keine Freigabe ohne erfolgreiche Prüfung. |

Fehlt auf einem Altstand der Prüfer selbst, kann die aktuelle F12-Diagnose fehlende Vorlagen erkennen. Vorhandene Dateien gelten ohne Prüfung als ungeprüft. Ein Neubau bezeichnet hier die Erzeugung eines geprüften Images in einer separaten Buildkopie. Keine laufende Appliance neu installieren und niemals private VM-VARS durch Vorlagen ersetzen.

#### Grenzen eines Updates über F8

Der aktuelle F8-Updater in `apps/vmm-appliance/src/dcui/update.rs` entpackt ein angegebenes tar.gz-Archiv mit Ziel `/`. **F8 garantiert keinen Erhalt privater UEFI-Variablen.** Nur Pfade, die das Archiv und die anschließenden Dienstaktionen unberührt lassen, bleiben erhalten. F8 prüft die Firmware nicht und führt keine Migration der VM-VARS durch.

- Unter `/opt/vmm/bios/` liegen die gemeinsamen Vorlagen. Der Prüfer liegt unter `/opt/vmm/check-guest-ovmf`. Bei einem Altstand fehlen diese Dateien gegebenenfalls. F8 ergänzt sie nur bei entsprechenden Archiveinträgen. Auch der neue Suchpfad in `/etc/vmm/vmm-server.toml` wird durch eine reine Binäraktualisierung nicht eingerichtet.
- Der bisherige lokale UEFI-Startpfad in `apps/vmm-server/src/vm/manager.rs` verwendet im temporären Verzeichnis des Serverprozesses eine VM-spezifische Datei `<VM-UUID>_ovmf.fd`, üblicherweise unter `/tmp`. `load_ovmf` in `libs/libcorevm/src/setup.rs` verwendet eine vorhandene Kopie und legt sie nur bei Fehlen aus der Vorlage an. Diese kombinierte Datei initialisiert den Gastspeicher. Sie belegt keine dauerhafte Sicherung der letzten VARS-Generation. Temporäre Dateien können beim Neustart oder durch Bereinigung verloren gehen.
- F8 versucht nur, die ausgewählte Dienstdatei unter `/usr/bin` und `/usr/local/bin` nach `/opt/vmm-backup/` zu kopieren. Das umfasst weder die regulären Appliance-Binärdateien unter `/opt/vmm` noch die VM-spezifischen Dateien. Bei einem Entpackfehler versucht F8 den Dienst erneut zu starten. Eine automatische Rücksicherung erfolgt dabei trotz der Dialogmeldung nicht.

Vor einem Wechsel den Inhalt und die Herkunft des Updatearchivs sowie die gesicherte, zur VM gehörende Firmwaregeneration prüfen. Wenn die Zuordnung unklar ist oder keine verifizierte Sicherung vorliegt, das Update zurückstellen. Niemals eine vorhandene VM-Datei zum Erzwingen eines Vorlagenwechsels entfernen. Eine erfolgreiche Vorlagenprüfung ersetzt keinen Nachweis über die Wiederherstellbarkeit der VM.
