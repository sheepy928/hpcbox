CARGO ?= cargo
BUILD_DIR := $(if $(CARGO_TARGET_DIR),$(CARGO_TARGET_DIR),target)
ASSET := hpcbox-linux-$(shell uname -m)
BUNDLE := $(ASSET).tar.gz
EXAMPLES := examples/claude.toml examples/codex.toml examples/opencode.toml examples/offline.toml examples/rcb.toml examples/skipjack.toml
SOURCES := Cargo.toml Cargo.lock .cargo/config.toml $(wildcard src/*.rs src/slurm/*.rs) install.sh tests/install.sh tests/policy.rs tests/update.rs tests/agents.py tests/e2e.py tests/native.py tests/fake_slurm.py tests/live/cpu.py tests/live/gpu.py

.PHONY: build check integration agents startup bundle
build:
	$(CARGO) build --release --locked
	install -Dm755 "$(BUILD_DIR)/release/hpcbox" bin/hpcbox

check:
	$(CARGO) fmt --check
	$(CARGO) clippy --all-targets --locked -- -D warnings
	$(CARGO) test --locked
	bash tests/install.sh

integration: build
	python3 -I tests/e2e.py bin/hpcbox
	python3 -I tests/native.py bin/hpcbox

agents: build
	python3 -I tests/agents.py bin/hpcbox

startup: build
	unshare --map-current-user --net python3 -I tests/native.py bin/hpcbox --startup

# Use an explicit list so a local profile, key or run never enters a bundle.
bundle: build
	mkdir -p dist
	install -m755 bin/hpcbox "dist/$(ASSET)"
	cd dist && sha256sum "$(ASSET)" > "$(ASSET).sha256"
	tar --transform='s,^,hpcbox/,' -czf dist/$(BUNDLE) README.md POLICY.md Makefile .gitignore bin/hpcbox $(EXAMPLES) $(SOURCES)
	cd dist && sha256sum "$(BUNDLE)" > "$(BUNDLE).sha256"
