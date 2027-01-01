# Sicherheit

## Wogegen EinsOS schützen soll

| Gefahr | Schutz | Stand |
|---|---|---|
| Handy gestohlen, Daten auslesen | Verschlüsselung, Sperrbildschirm | aus AOSP; auf echter Hardware zusätzlich Sicherheitschip nötig |
| Mitlesen auf dem Sperrbildschirm | Inhalte verborgen | Standardwert gesetzt |
| Bösartige App | App-Sandbox, SELinux, Berechtigungen | aus AOSP |
| Manipuliertes System | Verified Boot mit eigenen Schlüsseln | offen |
| Gefälschtes Update | Signierte Updates, Schlüssel offline | offen |
| Bekannte Sicherheitslücken | Schnelle Updates | offen |

**Nicht abgedeckt:** Lücken in Modem- und Hersteller-Firmware, Angreifer mit unbekannten Lücken
(Zero-Days) und Nutzer, die ihre PIN selbst verraten.

## Regeln

1. SELinux bleibt immer auf „enforcing“.
2. Keine privaten Schlüssel in Git.
3. Nur `user`-Builds weitergeben. `userdebug` erlaubt Root über ADB und ist nur zum Entwickeln da.
4. Nie mit den AOSP-Testschlüsseln veröffentlichen: Sie sind öffentlich, jeder könnte damit Updates signieren.
5. Jede Änderung an AOSP klein halten, sonst werden Sicherheitsupdates mühsam.

## Fahrplan

1. Erster vollständiger Build, Start in Cuttlefish, Standardwerte prüfen
2. Eigene Schlüssel, signierter `user`-Build, Verified Boot
3. Update-Server und geübter Ablauf für monatliche Sicherheitsupdates
4. Echtes Gerät wählen: Der Bootloader muss sich mit eigenen Schlüsseln wieder sperren lassen,
   und Gerätedateien sowie Firmware-Updates müssen verfügbar sein
5. Weitere Härtung, z. B. Speicherschutz (MTE) und Netzwerk-Berechtigung pro App
6. Externe Prüfung vor jeder Veröffentlichung
