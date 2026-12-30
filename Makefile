TARGET := target/release/nigiri
DEBUG_TARGET := target/debug/nigiri
INSTALL_DIR ?= $(HOME)/.local/bin
# Full-workspace test builds are the memory spike: uncapped rustc jobs each
# take 1-3GB at peak codegen. Override per run with `make test JOBS=8`.
JOBS ?= 4

PYO3_PYTHON ?= $(shell command -v /usr/local/bin/python3 || command -v python3)

export PYO3_PYTHON

.PHONY: all build run install install-debug test clean

all: build

build:
	cargo build --release --locked --package nigiri

run:
	cargo run --locked --package nigiri

# Stripped: the unstripped binary stays in target/ for readable backtraces.
install: build
	install -d $(DESTDIR)$(INSTALL_DIR)
	install -s -m 755 $(TARGET) $(DESTDIR)$(INSTALL_DIR)/nigiri

# Dev-profile dogfood install from the warm target/debug tree. Not stripped:
# debugging is the point.
install-debug:
	cargo build --locked --package nigiri
	install -d $(DESTDIR)$(INSTALL_DIR)
	install -m 755 $(DEBUG_TARGET) $(DESTDIR)$(INSTALL_DIR)/nigiri

# One-shot validation: no incremental caches, capped build jobs. Everyday
# scoped runs stay incremental and uncapped: `just test -p <crate>`.
test:
	CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=$(JOBS) cargo nextest run --workspace

clean:
	cargo clean
