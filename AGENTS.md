# CoreVM

- Pro Thread höchstens **eine gleichzeitig laufende VM**. Nur für echte Clustertests sind kurzzeitig mehrere Gäste zulässig. Reserviere für diese Tests exklusiv `dist/qemu-lab/cluster.lock` über die vorhandenen QEMU-Helfer. Koordiniere den Zeitraum mit dem Hauptthread. Starte die kleinste nötige Anzahl und beende eigene Gäste auch bei Fehlern sofort. Der Rechner dient parallel der anyOS-Entwicklung. Fremde Prozesse, Gäste und Datenträger bleiben unangetastet.
- Vor Änderungen an gemeinsamem Code die laufenden Arbeiten anderer CoreVM-Threads berücksichtigen. Bei diesem Checkout stehen die Zuständigkeiten und Übergaben in `dist/coordination/*.md`. Halte Schnittstellen und Testergebnisse dort aktuell, soweit das Verzeichnis vorhanden ist.
- Bei Architektur- oder Verhaltensänderungen die betroffenen Anleitungen und [Architekturübersicht](docs/architecture.md) mitprüfen. QEMU-Tests, simulierte Agenten und Tests der nativen VM-Laufzeit getrennt ausweisen.
- Der Testmonitor zeigt nur dafür eingerichtete Testgäste und isolierte Browser mit Testdaten. Keine produktiven Sitzungen, Geheimnisse oder privaten Desktops aufnehmen.
