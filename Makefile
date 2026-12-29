SHELL := /bin/sh

CARGO ?= cargo
PREFIX ?= $(HOME)/.local
BINDIR ?= $(PREFIX)/bin
DATADIR ?= $(PREFIX)/share
APP_ID := io.github.gpkvt.cosmic-fritz-tv
BIN_NAME := cosmic-fritz-tv
DESKTOP_FILE := resources/$(APP_ID).desktop
ICON_FILE := resources/icons/hicolor/scalable/apps/$(APP_ID).svg

.PHONY: all help build release prepare-release bump-version run check test fmt fmt-check clippy clean install uninstall deps

all: install

help:
	@printf '%s\n' \
		'COSMIC FRITZ! TV development targets:' \
		'make / make install  Pull, build, install and restart application' \
		'make build           Build debug application' \
		'make run             Build and launch application' \
		'make check           Check all workspace crates' \
		'make test            Run all workspace tests' \
		'make fmt             Format Rust sources' \
		'make fmt-check       Verify Rust formatting' \
		'make clippy          Run Clippy on the workspace' \
		'make release         Build optimized application only' \
		'make bump-version    Increment workspace version (patch by default)' \
		'make prepare-release Bump version and build optimized application' \
		' make install        Pull, build, install and restart application' \
		'make uninstall       Remove installed application files' \
		'make deps            Install native build dependencies with APT' \
		'make clean           Remove Cargo build artifacts'

build:
	$(CARGO) build --workspace

release:
	$(CARGO) build --release -p fritz-tv-app

VERSION_PART ?= patch

bump-version:
	python3 scripts/bump-version.py $(VERSION_PART)

prepare-release:
	$(MAKE) bump-version VERSION_PART=$(VERSION_PART)
	$(MAKE) release

run:
	$(CARGO) run -p fritz-tv-app

check:
	$(CARGO) check --workspace

test:
	$(CARGO) test --workspace

fmt:
	$(CARGO) fmt --all

fmt-check:
	$(CARGO) fmt --all -- --check

clippy:
	$(CARGO) clippy --workspace --all-targets -- -D warnings

clean:
	$(CARGO) clean

deps:
	sudo apt-get update
	sudo apt-get install -y cargo rustc build-essential cmake pkg-config libexpat1-dev libfontconfig-dev libfreetype-dev libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libvulkan-dev libsqlite3-dev libdbus-1-dev libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly gstreamer1.0-libav gstreamer1.0-pulseaudio

install:
	@clear
	git pull --ff-only
	$(MAKE) release
	install -Dm755 target/release/$(BIN_NAME) "$(BINDIR)/$(BIN_NAME)"
	install -Dm644 $(DESKTOP_FILE) "$(DATADIR)/applications/$(APP_ID).desktop"
	install -Dm644 $(ICON_FILE) "$(DATADIR)/icons/hicolor/scalable/apps/$(APP_ID).svg"
	@pkill -x "$(BIN_NAME)" 2>/dev/null || true
	@nohup "$(BINDIR)/$(BIN_NAME)" >/dev/null 2>&1 </dev/null &

uninstall:
	rm -f "$(BINDIR)/$(BIN_NAME)"
	rm -f "$(DATADIR)/applications/$(APP_ID).desktop"
	rm -f "$(DATADIR)/icons/hicolor/scalable/apps/$(APP_ID).svg"
