# CoreVM Testlabor

Das Testlabor ist eine eigene, schreibgeschützte Webseite. Es zeigt die von den Testprogrammen veröffentlichten Bildschirme, den letzten Prüfschritt und den Status. Die Kachel öffnet die große Ansicht mit Schrittverlauf. Der Tab **Agenten** bündelt sichtbare Meldungen, lässt sich nach Thread filtern und pausiert auf Wunsch nur die Anzeige.

## Start

Vom Repository-Stamm aus starten.

```sh
python3 -B tools/test-live/server.py
```

Der lokale Einstieg ist <http://127.0.0.1:8793/>. Für ein privates Netz können `--bind` und `--allow` auf die konkrete Schnittstelle und das passende Subnetz gesetzt werden. Ein zusätzlicher Loopback-Listener mit `--proxy` akzeptiert den angegebenen Hostnamen samt Port für einen privaten HTTPS-Proxy. Der Viewer hat keine eigene Anmeldung. Nur für einen vertrauenswürdigen Teilnehmerkreis verwenden. Keine Zugangsdaten, privaten Desktopfenster oder produktiven Gastkonsolen aufnehmen.

## Tests anzeigen

- Die [Debian-Probe](../qemu-debian-migration.py) und [Cluster-Tests](../../tests/qemu/lab.py) verwenden `VMPreview`. Ein lokaler QMP-Kanal pro Gast erzeugt PNG-Aufnahmen. Der HTTP-Dienst hat keinen Steuerendpunkt für Gäste.
- Die eigenständige Portalprüfung läuft gegen das kompilierte Frontend mit lokalen Testdaten. Sie prüft Hosts, VMs, Datastores und Aufgaben in zwei Fenstergrößen. Für den normalen UI-Build und den Browserlauf werden Node, die UI-Abhängigkeiten und Chrome benötigt. Bei Bedarf `CHROME` setzen.

```sh
(cd apps/vmm-ui && npm ci && npm run build)
NODE_PATH="$PWD/apps/vmm-ui/node_modules" node tools/test-live/portal.cjs
```

- Weitere Playwright-Tests können pro Testseite `const live = await require('./browser.cjs')(page, name)` verwenden. Vor dem Schließen mit `await live.finish(true, 'Bestanden')` oder einem Fehler abschließen. Nur isolierte Seiten mit Testdaten verwenden.
- Für den optionalen Agentenfeed eine lokale Liste freigegebener CoreVM-Thread-IDs als JSON-Array in `dist/test-live/threads.json` hinterlegen und mit installiertem Node-Modul `ws` den Exporter `node tools/test-live/agents.cjs` starten. Er liest die ausgewählten Threads über den lokalen Codex-Dienst und schreibt nur Status und gekürzte öffentliche Agentenmeldungen. Der Textfilter ersetzt keine Sichtprüfung vertraulicher Inhalte.

## Grenzen

Die Webansicht zeigt die letzten 100 Testeinträge innerhalb von 24 Stunden, jeweils das letzte Bild und bis zu 25 Schritte. Sie ist kein Videoarchiv. Ohne Aktualisierung seit zwölf Sekunden gilt ein laufender Test als unterbrochen. Der Agentenfeed speichert maximal 150 Meldungen. Bei ausbleibender Aktualisierung wird die Verbindung nach 30 Sekunden als unterbrochen angezeigt. Die Dateien in `dist/test-live/` liegen außerhalb der Versionsverwaltung. Die Anzeigefrist allein löscht sie nicht.

Ein Browserlauf mit Testdaten belegt keine funktionierende Backend-Integration. Die QEMU-Probe prüft die Zustandsübertragung von QEMU. Die Freigabekriterien für CoreVM stehen im [Architekturleitfaden](../../docs/architecture.md).
