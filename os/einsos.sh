#!/usr/bin/env bash
# EinsOS holen, bauen und im Emulator starten.
#   AOSP_DIR     Ordner für den AOSP-Quellcode (Standard: ~/aosp)
#   AOSP_BRANCH  AOSP-Branch (Standard: android-latest-release)
set -eo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
AOSP_DIR="${AOSP_DIR:-$HOME/aosp}"
AOSP_BRANCH="${AOSP_BRANCH:-android-latest-release}"
TARGET="einsos_cf_x86_64-aosp_current-userdebug"

die() { echo "Fehler: $*" >&2; exit 1; }

cmd_check() {
    local ok=1 ram disk dir="$AOSP_DIR"
    while [ ! -d "$dir" ]; do dir="$(dirname "$dir")"; done
    ram=$(awk '/MemTotal/ {print int($2/1024/1024)}' /proc/meminfo)
    disk=$(df -Pk "$dir" | awk 'NR==2 {print int($4/1024/1024)}')

    [ "$(uname -m)" = x86_64 ] || { echo "✗ x86_64-Linux nötig, hier: $(uname -m)"; ok=0; }
    if [ "$ram" -ge 60 ]; then echo "✓ RAM: ${ram} GB"; else echo "✗ RAM: ${ram} GB (Google verlangt 64 GB)"; ok=0; fi
    if [ "$disk" -ge 400 ]; then echo "✓ Frei: ${disk} GB"; else echo "✗ Frei: ${disk} GB (400 GB nötig)"; ok=0; fi
    if [ -w /dev/kvm ]; then echo "✓ KVM nutzbar"; else echo "✗ /dev/kvm nicht nutzbar (nötig zum Starten, nicht zum Bauen)"; ok=0; fi
    for tool in repo git curl python3; do
        if command -v "$tool" >/dev/null; then echo "✓ $tool"; else echo "✗ $tool fehlt"; ok=0; fi
    done
    [ "$ok" = 1 ]
}

cmd_sync() {
    command -v repo >/dev/null || die "'repo' fehlt, siehe README"
    mkdir -p "$AOSP_DIR"
    cd "$AOSP_DIR"
    repo init --partial-clone --no-use-superproject \
        -u https://android.googlesource.com/platform/manifest -b "$AOSP_BRANCH"
    repo sync -c -j8
}

# Lädt die Build-Umgebung des AOSP-Baums.
enter() {
    cd "$AOSP_DIR" 2>/dev/null && [ -f build/envsetup.sh ] || die "Kein AOSP in $AOSP_DIR, zuerst: $0 sync"
    # Kopie statt Symlink, damit die Dateisuche des Build-Systems sie sicher findet.
    rm -rf vendor/einsos
    mkdir -p vendor
    cp -r "$HERE/vendor/einsos" vendor/einsos
    # AOSPs Skripte sind nicht für "set -e" geschrieben, deshalb hier aus und Ergebnis selbst prüfen.
    set +e
    # shellcheck disable=SC1091
    source build/envsetup.sh
    lunch "$TARGET" || die "lunch $TARGET fehlgeschlagen"
    set -e
}

case "${1:-}" in
    check) cmd_check ;;
    sync)  cmd_sync ;;
    build) enter; m ;;
    run)   enter; launch_cvd --daemon; echo "Bildschirm: https://localhost:8443" ;;
    stop)  enter; stop_cvd ;;
    *)     echo "Aufruf: $0 {check|sync|build|run|stop}" >&2; exit 2 ;;
esac
