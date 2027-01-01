SHELL := /usr/bin/env bash
.PHONY: all build release-bin musl-bin musl-tarball deb-binary test lint benchmark run daemon source-dist rpm-source rpm-binary rpm-check checksums release docker-build docker-run install

CARGO ?= cargo
DIST_DIR ?= dist
export DIST_DIR
PROJECT_ROOT := $(dir $(abspath $(lastword $(MAKEFILE_LIST))))
VERSION := $(shell sed -n 's/^[[:space:]]*version[[:space:]]*=[[:space:]]*"\([^"[:space:]]*\)".*/\1/p' "$(PROJECT_ROOT)Cargo.toml" | sed -n '1p')
ifeq ($(strip $(VERSION)),)
$(error Could not determine project version from Cargo.toml)
endif
SOURCE_DATE_EPOCH ?= $(shell git -C "$(PROJECT_ROOT)" log -1 --format=%ct 2>/dev/null || printf '0')
export SOURCE_DATE_EPOCH
ARCH := $(shell uname -m)
MUSL_TARGET ?= $(ARCH)-unknown-linux-musl
RPM_RELEASE := 1.fc44
SDIST_FILE := cooler-btop-$(VERSION).tar.gz
MUSL_TARBALL := cooler-btop-$(VERSION)-$(MUSL_TARGET).tar.gz
SRPM_FILE := cooler-btop-$(VERSION)-$(RPM_RELEASE).src.rpm
RPM_FILE := cooler-btop-$(VERSION)-$(RPM_RELEASE).$(ARCH).rpm
RELEASE_FILES := $(RPM_FILE) $(SRPM_FILE) $(SDIST_FILE) SHA256SUMS

all: test

install:
	./install.sh

build:
	$(CARGO) build --locked

release-bin:
	$(CARGO) build --release --locked --bin cooler-btop

musl-bin:
	CC=$${CC:-musl-gcc} $(CARGO) build --release --locked --target "$(MUSL_TARGET)" --bin cooler-btop

musl-tarball: musl-bin
	@set -eu -o pipefail; \
	mkdir -p -- "$${DIST_DIR}"; \
	stage_dir=$$(mktemp -d); \
	archive_tar=$$(mktemp); \
	archive_gz=$$(mktemp); \
	trap 'rm -rf -- "$$stage_dir"; rm -f -- "$$archive_tar" "$$archive_gz"' EXIT HUP INT TERM; \
	root="$$stage_dir/cooler-btop-$(VERSION)-$(MUSL_TARGET)"; \
	mkdir -p -- "$$root"; \
	install -Dm 0755 "target/$(MUSL_TARGET)/release/cooler-btop" "$$root/cooler-btop"; \
	install -Dm 0644 LICENSE README.md CHANGELOG.md packaging/cooler-btop.1 "$$root/"; \
	tar --sort=name --owner=0 --group=0 --numeric-owner \
		--mtime="@$$SOURCE_DATE_EPOCH" -C "$$stage_dir" \
		-cf "$$archive_tar" "cooler-btop-$(VERSION)-$(MUSL_TARGET)"; \
	gzip -n -c "$$archive_tar" > "$$archive_gz"; \
	mv -- "$$archive_gz" "$${DIST_DIR}/$(MUSL_TARBALL)"

deb-binary: release-bin
	packaging/build-deb.sh "target/release/cooler-btop" "$${DIST_DIR}"

test:
	$(CARGO) test --locked

lint:
	$(CARGO) fmt --all -- --check
	$(CARGO) clippy --all-targets --locked -- -D warnings

benchmark:
	$(CARGO) run --release --locked --example benchmark

run:
	$(CARGO) run --release --locked --bin cooler-btop

daemon:
	$(CARGO) run --release --locked --bin cooler-btop -- --daemon --port 8080 --log-db metrics.sqlite

source-dist:
	@set -eu -o pipefail; \
	mkdir -p -- "$${DIST_DIR}"; \
	stage_dir=$$(mktemp -d); \
	archive_tar=$$(mktemp); \
	archive_gz=$$(mktemp); \
	trap 'rm -rf -- "$$stage_dir"; rm -f -- "$$archive_tar" "$$archive_gz"' EXIT HUP INT TERM; \
	root="$$stage_dir/cooler-btop-$(VERSION)"; \
	mkdir -p -- "$$root"; \
	cp -a Cargo.toml Cargo.lock LICENSE README.md CHANGELOG.md SECURITY.md CONTRIBUTING.md src web packaging tests examples "$$root/"; \
	mkdir -p "$$root/.cargo"; \
	$(CARGO) vendor --locked "$$root/vendor" | sed "s|$$root/vendor|vendor|g" > "$$root/.cargo/config.toml"; \
	tar --sort=name --owner=0 --group=0 --numeric-owner \
		--mtime="@$$SOURCE_DATE_EPOCH" -C "$$stage_dir" \
		-cf "$$archive_tar" "cooler-btop-$(VERSION)"; \
	gzip -n -c "$$archive_tar" > "$$archive_gz"; \
	mv -- "$$archive_gz" "$${DIST_DIR}/$(SDIST_FILE)"

rpm-source: source-dist
	@command -v rpmbuild >/dev/null 2>&1 || { \
		printf 'rpmbuild is not installed; source archive is available in %s.\n' "$${DIST_DIR}"; \
		exit 1; \
	}
	@set -eu; \
	dist_dir=$$(realpath -- "$${DIST_DIR}"); \
	rpmbuild -bs packaging/cooler-btop.spec \
		--define "_sourcedir $$dist_dir" \
		--define "_srcrpmdir $$dist_dir"

rpm-binary: source-dist
	@set -eu; \
	dist_dir=$$(realpath -- "$${DIST_DIR}"); \
	rpmbuild -bb packaging/cooler-btop.spec \
		--define "_sourcedir $$dist_dir" \
		--define "_rpmdir $$dist_dir" \
		--define "_rpmfilename %%{NAME}-%%{VERSION}-%%{RELEASE}.%%{ARCH}.rpm"

rpm-check:
	packaging/verify-rpm.sh "$${DIST_DIR}/$(RPM_FILE)"

checksums:
	@set -eu; \
	dist_dir=$$(realpath -- "$${DIST_DIR}"); \
	tmp_manifest=$$(mktemp "$$dist_dir/SHA256SUMS.XXXXXX"); \
	trap 'rm -f -- "$$tmp_manifest"' EXIT HUP INT TERM; \
	( cd "$$dist_dir" && sha256sum "$(RPM_FILE)" "$(SRPM_FILE)" \
		"$(SDIST_FILE)" > "$$tmp_manifest" ); \
	mv -- "$$tmp_manifest" "$$dist_dir/SHA256SUMS"; \
	trap - EXIT HUP INT TERM; \
	cd "$$dist_dir" && sha256sum --check SHA256SUMS

release:
	@set -eu; \
	final_dir=$$(realpath -m -- "$${DIST_DIR}"); \
	mkdir -p -- "$$final_dir"; \
	stage_dir=$$(mktemp -d); \
	trap 'rm -rf "$$stage_dir"' EXIT HUP INT TERM; \
	$(MAKE) --no-print-directory -j1 DIST_DIR="$$stage_dir" \
		test rpm-source rpm-binary rpm-check checksums; \
	for name in $(RELEASE_FILES); do \
		cp -- "$$stage_dir/$$name" "$$final_dir/$$name"; \
	done

docker-build:
	docker compose build

docker-run:
	docker compose up -d
