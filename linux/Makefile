# Makefile for FlyPlayer Linux (Rust + Slint + libmpv)
CARGO ?= cargo
RUST_DIR = ../linux_rust
RUST_BIN = $(RUST_DIR)/target/release/flyplayer
TARGET = flyplayer

all: $(TARGET)
	ln -sf $(TARGET) flyplayer-linux

$(TARGET):
	$(CARGO) build --release --manifest-path $(RUST_DIR)/Cargo.toml
	cp -f $(RUST_BIN) $(TARGET)

install: $(TARGET)
	install -d /usr/local/bin
	install -m 755 $(TARGET) /usr/local/bin/$(TARGET)
	ln -sf $(TARGET) /usr/local/bin/flyplayer-linux

clean:
	rm -f $(TARGET) flyplayer-linux
	$(CARGO) clean --manifest-path $(RUST_DIR)/Cargo.toml

test: $(TARGET)
	$(CARGO) test --manifest-path $(RUST_DIR)/Cargo.toml
	python3 ../measure_runs.py $(CURDIR)/$(TARGET)

.PHONY: all clean install test
