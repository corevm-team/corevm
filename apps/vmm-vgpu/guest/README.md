# Linux-Gasttest für CVG1 v1

Experimenteller Treiber für einen isolierten nativen CoreVM-Linux-Gast. Das Modul darf nur im dafür vorbereiteten Gast verwendet werden. Es ist kein DRM-Treiber und stellt keinen Bildschirm bereit. Die Abnahme braucht eine separate serielle Gastkonsole.

## Lokale Prüfung ohne Gast

Aus dem CoreVM-Stammverzeichnis mit Bash, GCC, Linux-UAPI-Headern, statischer libc und GNU ld ausführen.

```bash
bash apps/vmm-vgpu/guest/check.sh
```

Der Test baut ein statisches Gastprogramm und ein separates Prüfprogramm mit simulierten ioctls. Er verwendet ausschließlich Testdateien und einen künstlichen sysfs-Baum. Er prüft Layout, Antwortlänge, Fehlerantworten, Nullblock, Versionswechsel, zwei verschiedene Frames, alle RGB-Werte und Alpha. Bei ENODEV, SessionFailed oder WorkerUnavailable in der Statusabfrage nach Frame 0 prüft der Test ausdrücklich, dass kein zweiter Submit erfolgt und keine Erfolgsmeldung erscheint. Die echte Virtqueue bleibt dabei ungeprüft.

## Modul für den konkreten Gast bauen

Der Build benötigt einen vorbereiteten Linux-Buildbaum für den Zielgast mit passender Architektur, Konfiguration, Compiler, generierten Headern, Module.symvers und Kernel-Release. Für den geprüften Build gilt x86-64. Der Gast benötigt PCI, VirtIO, modernes virtio-pci, Modulunterstützung, sysfs, devtmpfs, Bash und gegebenenfalls eine vom Gast akzeptierte Modulsignatur. Keine Signaturprüfung abschalten. GUEST_RELEASE bezeichnet den Release des Gastkernels.

```bash
bash apps/vmm-vgpu/guest/build-guest.sh "$GUEST_HEADERS" "$GUEST_RELEASE"
```

Für Debian bestimmt UTS_RELEASE in include/generated/utsrelease.h den Modul-Release. Der Wert in include/config/kernel.release kann nur die Upstream-Version enthalten. Der Helfer benötigt modinfo aus kmod. Mit dem bereitgestellten Debian-12-Baum lässt sich der Build so wiederholen.

```bash
rootfs="$PWD/dist/qa-2149/dist/iso-build/rootfs-coresan"
headers="$PWD/dist/guest-headers-6.1.0-50/usr/src/linux-headers-6.1.0-50-amd64"
CC="$rootfs/usr/bin/gcc-12" nice -n 19 bash apps/vmm-vgpu/guest/build-guest.sh "$headers" 6.1.0-50-amd64
```

Der Helfer prüft den Release vor dem Build und im vermagic des fertigen Moduls, führt die lokalen Tests aus und baut nur das einzelne externe Gastmodul mit einem Job. Im ausgegebenen Unterverzeichnis von dist/qemu-lab/GPU/guest liegen corevm_cvg1.ko, cvg1-test, guest-test.sh und SHA256SUMS. Kein Installieren und kein Laden durch die Helfer.

## Native Einzelprüfung nach Freigabe

1. Allgemein stellt den isolierten Testgast mit temporärem Overlay, Monitor, Laborsperre und genau einem nativen VirtIO-GPU-Gerät bereit. Der Worker muss vor der Aushandlung gebunden sein. Keine physische GPU-Zuweisung. Ein deterministischer CVG1-Testworker reicht zur Prüfung des Transportwegs.
2. Im vorbereiteten Gast muss das Testmodul die unbeanspruchte PCI-Funktion 1af4:1050 über den VirtIO-Bus übernehmen. Der Standardtreiber virtio_gpu darf sie in diesem Testimage nicht vorher beanspruchen. Das Modul hat keinen automatischen Modulalias. Die Gastinitialisierung muss es vorab ausdrücklich laden. Keine laufenden Treiber umhängen.
3. Im Gast im Verzeichnis der übertragenen Dateien prüfen.

```bash
sha256sum -c SHA256SUMS
bash guest-test.sh
```

Erfolg erfordert Exit 0 und je eine Zeile CVG1 verified für Frame 0 und 1 mit jeweils 16 384 Byte. Das Programm öffnet für jeden Frame die Gerätedatei neu und prüft vor und nach jeder Übergabe den Status. Damit ergeben sich vier Statusabfragen und zwei Übergaben. Auf der Worker-Seite sind genau zwei zusätzliche Aufträge zu erwarten. Die frühere Host-Probe separat zählen. Ein QEMU-VirtIO-Serial-Test oder ein Standard-QEMU-Grafikgerät ersetzt die native Prüfung nicht.

## Schnittstelle

Der Treiber prüft VirtIO-ID 16, PCI 1af4:1050, Bit 23 und VIRTIO_F_VERSION_1. Bei Status 0x0b liest er mit virtio_cread_bytes 32 Byte ab DEVICE_CFG + 0x10. Im Block folgen auf ASCII CVG1 zwei u16 für 64 × 64 und sechs u32 mit 16388, 16384, 1, 24, 0xc001 und 0xc101. Alle Gerätewerte verwenden Little Endian. Nur bei exakter Übereinstimmung wird Queue 0 eingerichtet und DRIVER_OK gesetzt. Danach muss num_capsets genau 1 sein.

Unter /dev/cvg1-virtioN bietet cvg1_uapi.h zwei private Befehle mit nativen, breitenfesten ioctl-Feldern und ohne Budget- oder Adapterwahl.

| Befehl | Inhalt |
| --- | --- |
| CVG1_STATUS_V1 | 40 Byte. ABI und Zustand je u32, danach der unveränderte 32-Byte-Prüfblock. Zustände 1 bereit, 2 Worker oder Gerät nicht verfügbar, 3 ungültiger Block, 4 Sitzung dauerhaft fehlgeschlagen. |
| CVG1_SUBMIT_V1 | 16 Byte. ABI 1 und Länge 16384 je u32, dann eine auf 8 Byte ausgerichtete u64-Userspace-Adresse eines beschreibbaren RGBA8-Puffers. Nur nach Rückgabe 0 auswerten. |

Die Übergabe ist synchron und pro Gerät serialisiert. Der Treiber erzeugt den 24-Byte-Header mit Typ 0xc001 und sonst Nullen, gefolgt von CVG1 und 16 384 Pixelbytes. Die vollständige Antwort hat Typ 0xc101 und 16 408 Byte. Er prüft vor dem Kopieren erneut den Gerätevertrag. Bei 0x1200 gilt EIO, bei 0x1205 EINVAL, bei falschem Format EPROTO. Bei Zeitüberschreitung nach sechs Sekunden oder verlorenem Auftrag erfolgt keine Wiederholung. Die DMA-Puffer bleiben bis zum Abbau des Geräts geschützt. Ein Kopierfehler kann nach erfolgreicher Geräteausführung auftreten. Deshalb auch bei EFAULT nicht automatisch wiederholen.

Ein fehlender PCI-Eintrag, fehlende ausgehandelte Bits und ein nachträglich verschwundener Worker sind verschiedene Befunde. Wenn der Worker schon vor der Aushandlung fehlt, kann der Hypervisor Bit 23 ausblenden. Die Gastdiagnose zeigt dann MissingFeature. Die Ursache ist nur mit dem Host-Broker zu klären. Bei ungültiger initialer Probe bleibt der Geräteknoten aus. Die Gast-Kernelmeldung enthält den Probe-Zustand.

## Dateilebensdauer und verspätete Antworten

Ein laufender ioctl hält die Datei referenziert. Ein paralleles close bricht ihn nicht ab. Die letzte Dateifreigabe gibt ihre Gerätereferenz zurück. Der Gerätemutex serialisiert den gesamten Transfer einschließlich Kopie in den aufrufenden Prozess. Ein neuer open setzt weder den Fehlerzustand noch die fortlaufende Auftragskennung zurück. Der Treiber hinterlegt diese Kennung lokal im Virtqueue-Ring. Er prüft sie vor dem Kopieren der Antwort. Eine fremde Kennung führt zu EIO und sperrt weitere Übergaben, ein erschöpfter Zähler zu EOVERFLOW. Bei Timeout bleibt der Auftrag bis zum Gerätereset geschützt.

check.sh führt die Treiberfunktionen aus cvg1_io.h mit simulierten Kerneloperationen aus. lifetime-test.c verwendet dieselbe Dateistruktur erneut und liefert wahlweise die alte Kennung zurück. Der unveränderte Zielpuffer und die Ablehnung eines weiteren Auftrags sind Pflicht. Der Test prüft die lokale Zuordnung. Die Kennung steht nicht im CVG1-Datenstrom. Ein Gerät, das falsche Pixel unter einer gültigen aktuellen Deskriptorkette liefert, ist dadurch nicht authentifiziert. Der Gastprüfer vergleicht jeden Kanal des erwarteten Frames.

### Trennung bei offener Datei

Der Treiber fragt die Queue ohne Interrupt-Callback ab. remove markiert die Trennung vor der Abmeldung des Geräteknotens und vor dem Warten auf den Mutex. Ein wartender ioctl beendet sich mit ENODEV. Erst unter dem Mutex setzt remove das Gerät zurück, löst verbliebene Queue-Einträge und baut die Queue ab. Eine offene Datei hält die Struktur bis zum letzten release. Bei einem beobachteten Verlust von DRIVER_OK während der Übertragung sperrt der Treiber die Sitzung auch ohne remove. Ein neuer Geräteknoten belebt alte Dateien nicht wieder.

Die letzte Prüfung nach der Benutzerkopie entscheidet über die Bestätigung. Bei Trennung während einer bereits begonnenen Kopie können sich Zielbytes ändern. Bei einem Fehler muss der Aufrufer den Puffer verwerfen. Ein erfolgreiches SUBMIT allein genügt dem Test nicht. Auch die vierte Statusabfrage auf derselben Datei muss erfolgreich sein. ABI v1 enthält keinen expliziten Generationenzähler. Ein vollständig zwischen zwei Beobachtungen liegender Wechsel ohne sichtbare Statusänderung oder Trennung ist damit nicht erkennbar.

## Diagnose vor BEGIN

Bei genau einem Testgerät liefert `/sys/module/corevm_cvg1/parameters/probe_code` die letzte Probephase als feste Dezimalzahl. Das Attribut ist schreibgeschützt. Bei fehlgeschlagener Bindung kombiniert das Diagnose-initramfs den Code mit der fehlgeschlagenen sysfs-Prüfung. Bei älteren Modulen fehlt das Attribut. Code 1 allein bestätigt weder eine aktuelle Bindung noch eine erfolgreiche Übertragung.

| Code | Bedeutung |
| --- | --- |
| 0, 1, 2 | Probe nie aufgerufen, erfolgreich abgeschlossen oder noch aktiv |
| 10, 11 | Kein PCI-Parent oder unerwartete PCI-ID |
| 12, 13 | Privates Feature 23 oder VERSION_1 fehlt |
| 14 | Status vor DRIVER_OK weicht von 0x0b ab |
| 15, 16 | Nullblock oder ungültiger CVG1-Konfigurationsblock |
| 17 | Speicheranforderung des Treibers fehlgeschlagen |
| 20 bis 26 | controlq meldet der Reihe nach EINVAL, ENOENT, ENOMEM, ENOSPC, EBUSY, ENODEV oder einen anderen Fehler |
| 30 | misc_register fehlgeschlagen |

Code 0 kann auch bedeuten, dass der Linux-VirtIO-Kern die Aushandlung vor dem Treiberaufruf abgebrochen hat. Für die Unterscheidung ist die zugehörige PCI- und VirtIO-Diagnose erforderlich.

Der Debian-Transport verwendet ein Statusbyte in COMMON_CFG bei Offset 0x14. Die Anzeige in sysfs ist auf acht Hexziffern aufgefüllt. Der bereitstehende Worker ergänzt Bit 23 zu EDID und VERSION_1. Linux akzeptiert für unseren Treiber 0x0000000100800000 aus dem Angebot 0x0000000100800002. EDID bleibt ungewählt. Das erwartete Statusbyte wechselt von 0x03 über 0x0b auf 0x0f. Ein späterer Reset oder FAILED kann den letzten Wert ändern.

Bei Fehler 30 war DRIVER_OK bereits gesetzt. Die fehlgeschlagene Registrierung setzt das Gerät zurück, entfernt die Queue und lässt die Probe scheitern. Ein fehlender Geräteknoten nach erfolgreicher Registrierung mit Code 1 ist ein anderer Befund. In der Quellfassung setzen fremde PCI-Funktionen die Codes 10 und 11 nur bei bisher fehlender Diagnose. Jede erneute Probe der passenden PCI-Funktion beginnt bei Code 2. Die Diagnose ist weiterhin nur bei genau einer passenden Funktion eindeutig.

Die neuere Quellfassung ordnet den einzelnen Diagnosewert dem VirtIO-Index der ersten passenden PCI-Funktion zu. Nach einem fehlgeschlagenen Probe bleibt die Zuordnung für den erneuten Versuch an diesem Gerät erhalten. Ein fremder Index mit gleicher PCI-ID kann weder einen laufenden Versuch noch dessen Ergebnis überschreiben. Beim Entfernen des gebundenen Zielgeräts werden Ergebnis und Zuordnung freigegeben. Die Diagnose speichert keine Gerätezeiger. Sie ist für den statischen Einzelgerätetest vorgesehen. Bei einem Indexwechsel nach erfolgloser Bindung ohne remove oder bei mehreren passenden Funktionen ist der Einzelwert kein eindeutiger Nachweis für das neue Gerät. Die unabhängige Prüfung der PCI- und VirtIO-Bindung bleibt erforderlich.
