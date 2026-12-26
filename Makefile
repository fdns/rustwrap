# Convenience targets for building and installing rustwrap.
# The binary target and installed command are named `rw` by default; set BIN
# to install it under another name.

CARGO ?= cargo
TARGET_DIR ?= target
PREFIX ?= $(HOME)/.local
BINDIR ?= $(PREFIX)/bin
BIN ?= rw

.PHONY: build install uninstall test check clean

build:
	$(CARGO) build --release --locked --target-dir "$(TARGET_DIR)"

install: build
	install -Dm755 "$(TARGET_DIR)/release/rw" "$(DESTDIR)$(BINDIR)/$(BIN)"

uninstall:
	rm -f -- "$(DESTDIR)$(BINDIR)/$(BIN)"

test:
	$(CARGO) test

check:
	$(CARGO) fmt --check
	$(CARGO) clippy --all-targets -- -D warnings
	$(CARGO) test

clean:
	$(CARGO) clean
