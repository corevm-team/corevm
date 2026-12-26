# CoreVM Appliance – Erststart im isolierten Labornetz

Die drei Gäste verwenden zwei Installerrollen. Der Controller startet zusätzlich einen eigenen Server. Seine beiden Webdienste haben getrennte Benutzerkonten.

| Gast | Rolle | Statische Adresse | Webzugang im Labor |
| --- | --- | --- | --- |
| node1 | Server | 10.77.0.11/24 | `http://10.77.0.11:8443` |
| node2 | Server | 10.77.0.12/24 | `http://10.77.0.12:8443` |
| controller | Cluster | 10.77.0.13/24 | `http://10.77.0.13:9443` und lokaler Server auf Port 8443 |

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

## Erstzugang und Registrierung

- Frische Dienst-Datenbanken legen jeweils `admin` mit Anfangspasswort `admin` an. Beim manuellen Einrichten sofort pro Dienst ein eigenes Passwort setzen, auch am lokalen Server des Controllers. Die Serverpasswörter vor der Registrierung ändern. Danach sind normale Server-APIs im verwalteten Modus eingeschränkt. Das automatisierte Wegwerflabor erwartet die unveränderten Startdaten und gehört ausschließlich in ein isoliertes Netz.
- Das im Installer gesetzte Root-Passwort gilt für Linux. Root-SSH ist deaktiviert. Für SSH bei der interaktiven Installation ein separates Benutzerkonto anlegen. Die virtuelle Konsole nur berechtigten Betreibern zugänglich machen.
- Im Controller anmelden, Cluster anlegen und die beiden Server einzeln mit vollständiger URL inklusive Schema und Port sowie den jeweiligen Server-Admin-Daten hinzufügen. Die Registrierung erfolgt über den Controller (`POST /api/hosts`). Der Agent ist Teil von `vmm-server`. Kein zusätzlicher Agent-Dienst und kein separater Agent-Port sind nötig.
- Beide Hosts müssen im Controller eigene IDs und nach dem Heartbeat den Status `online` haben. Die Systeminfo jedes Hosts muss danach `mode=managed` und `cluster_url=http://10.77.0.13:9443` anzeigen. Eine erfolgreiche Anmeldung allein reicht nicht aus.

## HTTP und Zertifikate

Die Standardinstallation verwendet HTTP, auch auf 8443 und 9443. Zugangsdaten nur im isolierten Labornetz verwenden. Die Zertifikatsauswahl speichert Dateien unter `/etc/vmm/tls`. Sie aktiviert keinen TLS-Listener. Selbstsignierte Zertifikate enthalten den Hostnamen und bei statischer Konfiguration die Management-IP als Subject Alternative Names. Beim Import prüft der Installer das Schlüsselpaar. Vertrauen, Gültigkeit und Namensabdeckung separat prüfen.

Der Controller stellt gegenwärtig keinen nativen HTTPS-Listener bereit. Der Server kennt `server.tls_cert` und `server.tls_key`. Vor einer Umstellung müssen TLS-Start und Zertifikatsprüfung im gemeinsamen Server- und Cluster-Code verifiziert sein. Für den Controller sind auch die an die Agenten gemeldete URL und der Rückweg zu berücksichtigen.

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
