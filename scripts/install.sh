#!/usr/bin/env sh
set -eu

SOURCE_DIR=${1:-$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)}
ICON=${2:-$SOURCE_DIR/flyplayer_icon.png}
PREFIX="${PREFIX:-$HOME/.local}"
case "$PREFIX" in /*) ;; *) PREFIX="$PWD/$PREFIX" ;; esac
if [ "$(printf '%s' "$PREFIX" | tr -d '\r\n')" != "$PREFIX" ]; then
    echo 'FlyPlayer installation path contains a line break.' >&2
    exit 1
fi
case "${XDG_CONFIG_HOME:-}" in /*) ;; *) export XDG_CONFIG_HOME="$HOME/.config" ;; esac
BIN_DIR="$PREFIX/bin"
APP_DIR="$PREFIX/share/applications"
ICON_DIR="$PREFIX/share/icons/hicolor/256x256/apps"
CONFIG_DIR="$XDG_CONFIG_HOME/flyplayer"

mkdir -p "$BIN_DIR" "$APP_DIR" "$ICON_DIR" "$CONFIG_DIR"

install -m 755 "$SOURCE_DIR/flyplayer" "$BIN_DIR/flyplayer"
ln -sf flyplayer "$BIN_DIR/flyplayer-linux"
# Escape Exec quoting first, then Desktop Entry string escapes and field codes.
EXEC_PATH=$(printf '%s' "$BIN_DIR/flyplayer" | sed 's/[\\"$`]/\\&/g; s/\\/\\\\/g; s/%/%%/g')
# GIO checks the executable before expanding %% to %. Use env only for such paths.
case "$EXEC_PATH" in *%*) EXEC="/usr/bin/env \"$EXEC_PATH\"" ;; *) EXEC="\"$EXEC_PATH\"" ;; esac
DESKTOP=$(EXEC="$EXEC" awk '/^Exec=/ { $0 = "Exec=" ENVIRON["EXEC"] " %u" } 1' "$SOURCE_DIR/flyplayer.desktop")
printf '%s\n' "$DESKTOP" | install -m 644 /dev/stdin "$APP_DIR/flyplayer.desktop"
install -m 644 "$ICON" "$ICON_DIR/flyplayer.png"
xdg-mime default flyplayer.desktop x-scheme-handler/flyplayer >/dev/null 2>&1 || true
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$APP_DIR" >/dev/null 2>&1 || true
fi

if [ ! -f "$CONFIG_DIR/config.config" ] && [ -f "$SOURCE_DIR/config.config" ]; then
    install -m 644 "$SOURCE_DIR/config.config" "$CONFIG_DIR/config.config"
fi

echo "Installed FlyPlayer to $BIN_DIR/flyplayer"
echo "Desktop entry installed to $APP_DIR/flyplayer.desktop"
echo "Config path: $CONFIG_DIR/config.config"
