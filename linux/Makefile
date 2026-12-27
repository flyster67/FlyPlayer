# Makefile for FlyPlayer Linux (Rust + Slint + miniaudio + ffmpeg)
CARGO ?= cargo
# Keep literal paths (including '$') out of make and shell expansion.
override export PREFIX := $(or $(value PREFIX),$(value HOME)/.local)
RUST_DIR = ../linux_rust
RUST_BIN = $(RUST_DIR)/target/release/flyplayer
TARGET = flyplayer

all: $(TARGET)
	ln -sf $(TARGET) flyplayer-linux

$(TARGET): FORCE
	$(CARGO) build --release --manifest-path $(RUST_DIR)/Cargo.toml
	cp -f $(RUST_BIN) $(TARGET)

install: $(TARGET)
	sh ../scripts/install.sh . "$(RUST_DIR)/assets/flyplayer_icon.png"

uninstall:
	rm -f "$$PREFIX/bin/$(TARGET)" "$$PREFIX/bin/flyplayer-linux" \
		"$$PREFIX/share/applications/flyplayer.desktop" "$$PREFIX/share/icons/hicolor/256x256/apps/flyplayer.png"

clean:
	rm -f $(TARGET) flyplayer-linux
	$(CARGO) clean --manifest-path $(RUST_DIR)/Cargo.toml

test: $(TARGET)
	$(CARGO) test --manifest-path $(RUST_DIR)/Cargo.toml
	python3 ../measure_runs.py $(CURDIR)/$(TARGET)

FORCE:

.PHONY: FORCE all clean install uninstall test
