TARGET := target/release/nigiri
INSTALL_DIR ?= $(HOME)/.local/bin
PYO3_PYTHON ?= $(shell command -v /usr/local/bin/python3 || command -v python3)

export PYO3_PYTHON

.PHONY: all build run install clean

all: build

build:
	cargo build --release --locked --package nigiri

run:
	cargo run --locked --package nigiri

install: build
	install -d $(DESTDIR)$(INSTALL_DIR)
	install -m 755 $(TARGET) $(DESTDIR)$(INSTALL_DIR)/nigiri

clean:
	cargo clean
