# Makefile for FlyPlayer Linux (Rust + Slint + miniaudio + ffmpeg)
CARGO ?= cargo
PREFIX ?= $(HOME)/.local
RUST_DIR = ../linux_rust
RUST_BIN = $(RUST_DIR)/target/release/flyplayer
TARGET = flyplayer
BINDIR = $(PREFIX)/bin
APPDIR = $(PREFIX)/share/applications
ICONDIR = $(PREFIX)/share/icons/hicolor/256x256/apps

all: $(TARGET)
	ln -sf $(TARGET) flyplayer-linux

$(TARGET): FORCE
	$(CARGO) build --release --manifest-path $(RUST_DIR)/Cargo.toml
	cp -f $(RUST_BIN) $(TARGET)

install: $(TARGET)
	install -d $(BINDIR) $(APPDIR) $(ICONDIR)
	install -m 755 $(TARGET) $(BINDIR)/$(TARGET)
	ln -sf $(TARGET) $(BINDIR)/flyplayer-linux
	install -m 644 flyplayer.desktop $(APPDIR)/flyplayer.desktop
	install -m 644 $(RUST_DIR)/assets/flyplayer_icon.png $(ICONDIR)/flyplayer.png
	xdg-mime default flyplayer.desktop x-scheme-handler/flyplayer >/dev/null 2>&1 || true
	command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$(APPDIR)" >/dev/null 2>&1 || true

uninstall:
	rm -f $(BINDIR)/$(TARGET) $(BINDIR)/flyplayer-linux \
		$(APPDIR)/flyplayer.desktop $(ICONDIR)/flyplayer.png

clean:
	rm -f $(TARGET) flyplayer-linux
	$(CARGO) clean --manifest-path $(RUST_DIR)/Cargo.toml

test: $(TARGET)
	$(CARGO) test --manifest-path $(RUST_DIR)/Cargo.toml
	python3 ../measure_runs.py $(CURDIR)/$(TARGET)

FORCE:

.PHONY: FORCE all clean install uninstall test
