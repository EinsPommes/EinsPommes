# EinsOS (Arbeitstitel)

Ein eigenes, auf Sicherheit ausgerichtetes Android auf Basis von AOSP, ohne GrapheneOS-Code.

**Stand:** Grundgerüst. Noch nicht vollständig gebaut oder gestartet und nicht für den Alltag gedacht.

## Warum zuerst ein virtuelles Handy

Seit Android 16 veröffentlicht Google keine Gerätedateien für Pixel-Handys mehr. Das Referenzgerät
von AOSP ist jetzt **Cuttlefish**, ein virtuelles Handy auf dem PC. Damit lässt sich das System
entwickeln, ohne dass ein Gerät kaputtgehen kann.

## Voraussetzungen

- Linux-PC (x86_64) mit 64 GB RAM, 400 GB freiem Platz und KVM
- [`repo` und Build-Pakete](https://source.android.com/docs/setup/start/requirements)
- [Cuttlefish-Pakete](https://source.android.com/docs/devices/cuttlefish/get-started) zum Starten

## Benutzen

```bash
./einsos.sh check   # reicht der PC?
./einsos.sh sync    # AOSP herunterladen (sehr groß)
./einsos.sh build   # bauen (Stunden)
./einsos.sh run     # virtuelles Handy starten, dann https://localhost:8443
./einsos.sh stop
```

`build` ersetzt `vendor/einsos` im AOSP-Ordner jedes Mal. Änderungen also nur hier im Repository machen.

## Aufbau

| Pfad | Inhalt |
|---|---|
| `vendor/einsos/common.mk` | Was auf jedem Gerät gilt |
| `vendor/einsos/products/` | Ein Produkt pro Gerät |
| `vendor/einsos/rro/` | Sichere Standardwerte |
| `docs/sicherheit.md` | Bedrohungsmodell und Fahrplan |
