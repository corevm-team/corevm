# CoreVM Appliance – Erststart im isolierten Labornetz

Die drei Gäste verwenden zwei Installerrollen. Der Controller startet zusätzlich einen eigenen Server. Seine beiden Webdienste haben getrennte Benutzerkonten.

| Gast | Rolle | Statische Adresse | Webzugang im Labor |
| --- | --- | --- | --- |
| node1 | Server | 10.77.0.11/24 | `http://10.77.0.11:8443` |
| node2 | Server | 10.77.0.12/24 | `http://10.77.0.12:8443` |
| controller | Cluster | 10.77.0.13/24 | `http://10.77.0.13:9443` und lokaler Server auf Port 8443 |

## Bedienung auf der Konsole

Bei mehreren Netzwerkkarten die Management-NIC anhand der MAC wählen. Sie muss eindeutig sein. Der Controller verwendet bei statischer Konfiguration genau die gewählte IPv4-Adresse mit dem angegebenen Präfix. Der lokale Server lauscht auf allen IPv4-Adressen. Die Firewall gibt die Dienstports unabhängig von der Eingangskarte frei. Weitere angeschlossene Netze daher ebenfalls absichern.

F2 erlaubt eigene TCP-Ports. Server und Controller benötigen verschiedene Ports. 22, 7443, 7444 und 9000 sind belegt. In der DCUI ändert F3 auf dem Controller nur dessen Controller-Port, auf Serverknoten den Server-Port. Bei einem Fehler Dienstkonfiguration, `ss -lnt` und `nft list ruleset` vergleichen. Änderungen an Ports oder Management-IP auch in gespeicherten URLs berücksichtigen.

Der interaktive Installer benötigt mindestens 80 Spalten und 24 Zeilen. Die Spracheinstellung wählt das Gebietsschema des installierten Systems. Die Oberfläche bleibt englisch.

- Mit **Tab** und **Umschalt+Tab** zwischen Feldern wechseln. Pfeiltasten ändern die Auswahl. **Esc** führt zum vorherigen Schritt und behält die Eingaben. **F5** aktualisiert auf der Datenträgerseite die Liste.
- **F10** öffnet vor dem Installationsstart den Abbruchdialog. **Nein** ist vorausgewählt. Bei bestätigtem Abbruch verwirft der Installer die Eingaben. Bereits angewandte Netzwerkeinstellungen im Live-System können bis zum Neustart bestehen bleiben.
- Nach den Linux-Konten erscheint die Übersicht. **F2** öffnet bei Bedarf die Experteneinstellungen für Ports, CLI und Zertifikate. Die Übersicht zeigt die übernommenen Werte. Lange Übersichten mit **↓** bis zum Ende lesen.
- Zielpfad, Größe, Modell, Seriennummer und Partitionsplan prüfen. **Enter** öffnet die letzte Bestätigung. Erst **ERASE** in Großbuchstaben und ein weiteres **Enter** starten die Installation. **Esc** verlässt die Bestätigung. Nach dem Start die Installation nicht unterbrechen. Der separate Automatikmodus verwendet die explizite Freigabe aus der JSON-Datei.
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

### CoreSAN startet nicht

F12 zeigt das konfigurierte Datenverzeichnis und den Listener für den Management-Socket getrennt an. Bei gestopptem Dienst führt `/opt/vmm/vmm-appliance --mode check-san` die rein lesende Startprüfung aus. Ein bereits aktiver Listener verhindert einen zweiten Start.

1. Bei fehlendem Verzeichnis zuerst den vorgesehenen Mount und `[data].data_dir` prüfen. Bei einem bestehenden Knoten niemals ein leeres Ersatzverzeichnis anlegen. Ein leeres Verzeichnis kann der Dienst als Erstinstallation initialisieren. Der Installer verlangt hierfür ein leeres Verzeichnis im neuen Image.
2. Bei fehlender Datenbank mit Restdateien oder ungültigem Header den Dienst stoppen und Datenbank, WAL und Begleitdateien gemeinsam erhalten. Bei leerem Datenverzeichnis und vorhandenen Einträgen unter `/vmm/san-disks` blockiert die Vorprüfung eine automatische Wiederherstellung aus dem neuesten Spiegel. Zuerst Mount und Herkunft der Sicherung klären. Die Headerprüfung kann weder die Integrität noch die Identität des Knotens belegen. Vor dem Neustart den ursprünglichen Datenbestand und die Mounts verifizieren.
3. Fehlt der Listener, in F5 den Dienst und in F7 die Logs prüfen. Startfehler der Vorprüfung stehen in `journalctl -b -u vmm-san`. Fremde Dateien am Socketpfad erhalten. Nach Behebung der Ursache den Dienst starten und F12 erneut öffnen. Die Erreichbarkeit eines Volume-Sockets gesondert prüfen.
