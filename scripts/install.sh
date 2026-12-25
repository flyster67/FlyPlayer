#!/usr/bin/env sh
set -eu

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
PREFIX="${PREFIX:-$HOME/.local}"
BIN_DIR="$PREFIX/bin"
APP_DIR="$PREFIX/share/applications"
ICON_DIR="$PREFIX/share/icons/hicolor/256x256/apps"
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/flyplayer"

mkdir -p "$BIN_DIR" "$APP_DIR" "$ICON_DIR" "$CONFIG_DIR"

install -m 755 "$SCRIPT_DIR/flyplayer" "$BIN_DIR/flyplayer"
ln -sf flyplayer "$BIN_DIR/flyplayer-linux"
install -m 644 "$SCRIPT_DIR/flyplayer.desktop" "$APP_DIR/flyplayer.desktop"
install -m 644 "$SCRIPT_DIR/flyplayer_icon.png" "$ICON_DIR/flyplayer.png"
xdg-mime default flyplayer.desktop x-scheme-handler/flyplayer >/dev/null 2>&1 || true
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$APP_DIR" >/dev/null 2>&1 || true
fi

if [ ! -f "$CONFIG_DIR/config.config" ] && [ -f "$SCRIPT_DIR/config.config" ]; then
    install -m 644 "$SCRIPT_DIR/config.config" "$CONFIG_DIR/config.config"
fi

echo "Installed FlyPlayer to $BIN_DIR/flyplayer"
echo "Desktop entry installed to $APP_DIR/flyplayer.desktop"
echo "Config path: $CONFIG_DIR/config.config"
