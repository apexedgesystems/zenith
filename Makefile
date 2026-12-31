# ==============================================================================
# Zenith - Build System
#
# Build/run/test/coverage/lint targets run inside Docker (no local Rust/Node
# required; lint is clippy, the TypeScript type check and ESLint, fmt-check
# is cargo fmt, all in the dev container). format and format-check run
# pre-commit on the host (one-time setup: `make hooks`).
#
# Usage:
#   make build          Build production Docker image
#   make run            Run with docker compose
#   make dev            Development mode (rebuild + run)
#   make test           Run all tests
#   make coverage       Run all tests instrumented; reports under coverage/
#   make coverage-check The same, failing a half under its line floor (as CI does)
#   make format         Auto-fix formatting via pre-commit
#   make format-check   Run every pre-commit hook; fails when one changes a file
#   make fmt-check      Check Rust formatting with cargo fmt (as CI does)
#   make lint           Run clippy strict, the type check and ESLint
#   make smoke-boot     Boot the built image and check what it serves
#   make secret-scan    Scan the tree (and SECRET_SCAN_RANGE) for secrets
#   make verify         Run the pull request checks on this checkout
#   make hooks          Install git pre-commit hook
#   make clean          Remove build output (not images, not data)
#   make clean-data     Remove this checkout's containers and its data volume
#   make help           Show all targets
# ==============================================================================

.PHONY: build build-clean run run-clean dev stop dev-image test test-backend \
	test-frontend coverage coverage-backend coverage-frontend coverage-check \
	coverage-check-backend coverage-check-frontend coverage-summary \
	coverage-clean version-check smoke-boot secret-scan bench clean clean-data \
	format format-check fmt-check lint lint-backend lint-frontend lock-check \
	image-check verify verify-lock-check hooks help

COMPOSE := docker compose

# The targets share one checkout: the dev container's build directories,
# the frontend's packages, the image a smoke boots. None is written to run
# beside another, so a -j on the command line or inherited from a parent
# make is not honoured: prerequisites run one at a time, in the order
# written.
.NOTPARALLEL:

# ------------------------------------------------------------------------------
# Production
# ------------------------------------------------------------------------------

## Build production Docker image.
##
## IMPORTANT: this builds via docker compose so the resulting image is
## tagged as `zenith-zenith` (compose's auto-name from project+service),
## which is the tag that `make run` / `docker compose up` actually pulls.
## Building with `docker build -t zenith` directly creates a separately
## tagged image that compose ignores.
build:
	$(COMPOSE) build zenith

## Build with --no-cache to force fresh frontend + backend compile.
## Use this when frontend source has changed but Docker layer cache is
## hanging on to a stale dist. Plain `make build` will silently reuse
## the cached frontend stage if Docker can't tell anything in frontend/
## changed.
build-clean:
	$(COMPOSE) build --no-cache zenith

## Run with docker compose (detached)
run: build
	$(COMPOSE) up -d zenith

## Force-rebuild from scratch and run. Slower than `make run` but
## guaranteed to ship the latest frontend.
run-clean: build-clean
	$(COMPOSE) up -d zenith

## Stop running containers
stop:
	$(COMPOSE) down

## Rebuild and run in foreground
dev: build
	$(COMPOSE) up zenith

# ------------------------------------------------------------------------------
# Testing and Quality
# ------------------------------------------------------------------------------

# Every target that runs in the dev container builds its image first. With
# nothing changed the build is a cache lookup of about a second; after an
# edit to the Dockerfile's toolchain or dev stages, or a pull that changed
# them, it is the rebuild that a plain `compose run` would never make,
# which would go on using the image built before.

## Build the dev image (the Dockerfile's dev target), or find it unchanged
dev-image:
	@$(COMPOSE) build --quiet dev

# The frontend targets install their packages through
# tools/frontend-install.sh: npm ci, skipped when the last successful
# install was made from the same manifests on the same Node. The script
# holds a lock while it decides and installs, so two targets started from
# two terminals make one install, not two into the same directory.

## Run backend + frontend tests
test: test-backend test-frontend

## Run backend unit tests, the library's and the server binary's
test-backend: dev-image
	$(COMPOSE) run --rm -T dev bash -c \
		'cd backend && CARGO_TARGET_DIR=target-test cargo test --lib --bins --locked'

## Run frontend unit tests (Vitest)
test-frontend: dev-image
	$(COMPOSE) run --rm -T dev bash -c \
		'tools/frontend-install.sh && cd frontend && npm run test'

# Coverage: each half's suite runs once, instrumented; a failing test fails
# its target and leaves no report for that half. Reports land under
# coverage/<half>/: summary.txt (the per-file table), lcov.info and html/.
# Each run counts only its own execution: the backend first removes the
# profiles and workspace builds of earlier runs (cargo llvm-cov clean
# --workspace; the dependency builds stay), since --no-report keeps them
# and its report would merge them, and the frontend removes its old report
# before installing, so a failed install leaves none behind.
# The backend measures the library's and the server binary's tests with the
# dev image's cargo-llvm-cov, which counts each file's inline #[cfg(test)]
# code with the file: a file's row and the TOTAL both include its inline
# tests (docs/TESTING.md gives a production-only reading). The frontend
# measures every source file under src/, loaded by a test or not
# (vitest's v8 provider, configured in vite.config.ts). The container writes
# the reports as root, and llvm-cov makes its HTML directories readable by
# owner and group only, so coverage-backend opens its report to every user:
# the host and CI's upload step read it.
#
# coverage-check fails a half whose line coverage is under its floor; CI
# runs it, plain `make coverage` only reports. Each floor sits a point or
# two under the measured value (backend 83.4%, frontend 58.6%; hosted
# runs of one tree differed by a single line) and is only ever raised, at
# each release at the latest. A floor fails only a loss larger than its
# margin (some 250 of the backend's counted lines, 40 of the frontend's
# 2,506): any smaller loss passes, a skipped test and a whole small
# module that stopped running alike. `?=` takes a per-run override:
# make coverage-check COVERAGE_BACKEND_MIN_LINE=<percent>
COVERAGE_BACKEND_MIN_LINE  ?= 82
COVERAGE_FRONTEND_MIN_LINE ?= 57

# One recipe per half, used by its reporting target and its checking
# target: called with an argument it also fails under the floor. Each
# target has the recipe itself, so the check never depends on which
# other goals share the command line (make coverage verify measures
# twice, once reporting and once checked).
define COVERAGE_BACKEND
$(COMPOSE) run --rm -T dev bash -c 'set -eo pipefail; cd backend; \
	export CARGO_TARGET_DIR=target-cov; \
	rm -rf ../coverage/backend; \
	cargo llvm-cov clean --workspace; \
	cargo llvm-cov --lib --bins --locked --no-report; \
	mkdir -p ../coverage/backend; \
	cargo llvm-cov report --lcov --output-path ../coverage/backend/lcov.info; \
	cargo llvm-cov report --html --output-dir ../coverage/backend; \
	cargo llvm-cov report | tee ../coverage/backend/summary.txt; \
	chmod -R a+rX ../coverage/backend; \
	$(if $(1),cargo llvm-cov report --fail-under-lines $(COVERAGE_BACKEND_MIN_LINE) >/dev/null \
		|| { echo "coverage-check-backend: line coverage is under the floor of $(COVERAGE_BACKEND_MIN_LINE)%" >&2; exit 1; })'
endef

define COVERAGE_FRONTEND
$(COMPOSE) run --rm -T dev bash -c \
	'rm -rf coverage/frontend && tools/frontend-install.sh && cd frontend && npm run test -- --coverage \
		$(if $(1),--coverage.thresholds.lines=$(COVERAGE_FRONTEND_MIN_LINE))'
endef

## Run all tests instrumented; reports under coverage/backend and coverage/frontend
coverage: coverage-backend coverage-frontend

## Measure backend coverage: the library's and the server binary's tests
coverage-backend: dev-image
	$(call COVERAGE_BACKEND)

## Measure frontend coverage: every source file under frontend/src
coverage-frontend: dev-image
	$(call COVERAGE_FRONTEND)

## Run coverage and fail a half under its line floor (COVERAGE_BACKEND_MIN_LINE,
## COVERAGE_FRONTEND_MIN_LINE); coverage-check-backend and
## coverage-check-frontend run one half
coverage-check: coverage-check-backend coverage-check-frontend

coverage-check-backend: dev-image
	$(call COVERAGE_BACKEND,check)

coverage-check-frontend: dev-image
	$(call COVERAGE_FRONTEND,check)

## Print each half's coverage table as Markdown, for a CI job summary (host
## side: reads coverage/, writes nothing); COVERAGE_HALVES names the halves
COVERAGE_HALVES ?= backend frontend
coverage-summary:
	@echo '## Coverage'; \
	for half in $(COVERAGE_HALVES); do \
		echo; \
		case $$half in \
			backend) echo '### Backend: library and server binary tests (cargo llvm-cov)'; echo; \
				echo 'File rows and the TOTAL both include the inline tests of each file; docs/TESTING.md gives a production-only reading.' ;; \
			frontend) echo '### Frontend: every file under src/ (vitest, v8)' ;; \
		esac; \
		echo; \
		if [ -s coverage/$$half/summary.txt ]; then \
			echo '```text'; cat coverage/$$half/summary.txt; echo '```'; \
		else \
			echo "No report: coverage/$$half/summary.txt is missing (make coverage-$$half did not finish)."; \
		fi; \
	done

## Remove the coverage reports and the instrumented build (in the dev
## container, which owns them)
coverage-clean: dev-image
	$(COMPOSE) run --rm -T dev rm -rf coverage backend/target-cov

## Verify the declared version agrees in Cargo.toml and the frontend
## package (and with a tag: make version-check TAG=v0.2.0). The release
## workflow runs this before publishing. Host side: jq. TAG reaches the
## script as one argument exactly as given, spaces, quotes and dollar
## signs included (make does not expand it), so a malformed one is
## refused whole.
version-check:
	tools/version-check.sh $(if $(value TAG),'$(subst ','\'',$(value TAG))')

## Boot a built image and check what it serves (tools/smoke-boot.sh;
## builds nothing), three times: as docker run does with no mounts and no
## environment, under the compose posture with a root-owned tmpfs data
## directory and an extra group, and as the account (--user). The image's
## working directory must be its data directory; each boot must answer
## /api/health and turn healthy by the image's health check, with the
## server as an unprivileged PID 1 (no root identity, no capabilities,
## no-new-privileges). The first also checks the declared version, that
## nothing was handed over, the bundled demo targets under their ids and
## in their states after auto-connect (two listening, one down), their
## curated plots within each target's recorded ceiling of undecodable
## channels, a non-empty command catalog where one is declared, and the
## console, and is then stopped with the stop signal: it must exit 0, log
## its shutdown-complete line and a disconnect for each listening target.
## The second checks the extra group and one hand-over of the data
## directory. CI runs it on every image it builds.
## SMOKE_IMAGE defaults to this checkout's compose build (docker compose
## config --images zenith); SMOKE_PORT and SMOKE_TIMEOUT override the
## script's defaults.
SMOKE_COMPOSE_IMAGE = $(shell $(COMPOSE) config --images zenith 2>/dev/null)
smoke-boot: SMOKE_IMAGE ?= $(SMOKE_COMPOSE_IMAGE)
smoke-boot image-check: SMOKE_ARGS = --image "$(SMOKE_IMAGE)" \
	$(if $(SMOKE_PORT),--port "$(SMOKE_PORT)") \
	$(if $(SMOKE_TIMEOUT),--timeout "$(SMOKE_TIMEOUT)")
define SMOKE_BOOT
@if [ -z "$(SMOKE_IMAGE)" ]; then \
	if [ -n "$(filter file override,$(origin SMOKE_IMAGE))" ]; then \
		echo "$@: docker compose config --images zenith printed no image; set SMOKE_IMAGE" >&2; \
	else \
		echo "$@: SMOKE_IMAGE is set but empty ($(origin SMOKE_IMAGE)); name an image, or unset it for the compose build" >&2; \
	fi; \
	exit 1; \
fi
tools/smoke-boot.sh $(strip $(SMOKE_ARGS))
endef
smoke-boot:
	$(SMOKE_BOOT)

## Build the production image, then smoke-boot that build. The smoke is
## this target's recipe and the build its prerequisite, so a failed build
## runs no smoke and an image left by an earlier build is never the one
## checked. It always boots this checkout's compose build; SMOKE_IMAGE
## names another image for smoke-boot only.
image-check: override SMOKE_IMAGE = $(SMOKE_COMPOSE_IMAGE)
image-check: build
	$(SMOKE_BOOT)

# gitleaks by its multi-arch index digest, bumped by hand (dependabot reads
# no Makefile). Its rules are built into the release, extended by
# .gitleaks.toml, and both scans run with no network.
GITLEAKS_IMAGE := ghcr.io/gitleaks/gitleaks:v8.30.1@sha256:c00b6bd0aeb3071cbcb79009cb16a60dd9e0a7c60e2be9ab65d25e6bc8abbb7f
GITLEAKS_FLAGS := --config /repo/.gitleaks.toml --no-banner --redact --verbose --ignore-gitleaks-allow

## Scan for secrets with gitleaks (rules and exceptions in .gitleaks.toml):
## the tree as git sees it, tracked files plus untracked ones no ignore rule
## covers, and with SECRET_SCAN_RANGE=<base>..<head> every commit in that
## range, diffs read as text. Before any scan it refuses a .gitleaksignore
## anywhere in the working tree and, with a range, anything but a full
## checkout and a range git cannot resolve on the host. CI scans each pull
## request's commits. Findings print with the secret redacted.
secret-scan: SHELL := /bin/bash
secret-scan: .SHELLFLAGS := -euo pipefail -c
secret-scan:
	@found=$$(find . -path ./.git -prune -o -name .gitleaksignore -print -quit 2>/dev/null || true); \
	if [ -n "$$found" ] || [ -e .gitleaksignore ]; then \
		echo "secret-scan: $${found:-./.gitleaksignore} would drop findings unreviewed;" \
			"exceptions belong in .gitleaks.toml" >&2; \
		exit 1; \
	fi
ifneq ($(SECRET_SCAN_RANGE),)
	@test -d .git || { echo "secret-scan: the range scan reads the repository inside" \
		"a container and needs a full checkout; .git here is not a directory" >&2; exit 1; }
	@n=$$(git rev-list --count $(SECRET_SCAN_RANGE)); echo "secret-scan: $$n commits in $(SECRET_SCAN_RANGE)"
endif
	git ls-files -z --cached --others --exclude-standard \
		| { grep -zv -E '(^|/)\.gitleaksignore$$' || true; } \
		| tar --create --file=- --null --no-recursion --ignore-failed-read --files-from=- \
		| docker run --rm -i --network none --entrypoint sh $(GITLEAKS_IMAGE) -c \
			'mkdir /repo && tar -xf - -C /repo && cd /repo && gitleaks dir . $(GITLEAKS_FLAGS)'
ifneq ($(SECRET_SCAN_RANGE),)
	docker run --rm --network none -v "$(CURDIR):/repo:ro" $(GITLEAKS_IMAGE) git /repo \
		--log-opts="--text $(SECRET_SCAN_RANGE)" $(GITLEAKS_FLAGS)
endif

## Run criterion benchmarks
bench: dev-image
	$(COMPOSE) run --rm -T dev bash -c \
		'cd backend && CARGO_TARGET_DIR=target-bench cargo bench --locked --bench protocol --bench storage --bench decoder'

# ------------------------------------------------------------------------------
# Formatting and Linting (pre-commit driven)
# ------------------------------------------------------------------------------
#
# We use pre-commit (https://pre-commit.com) as the canonical formatter and
# linter driver. The .pre-commit-config.yaml at the repo root defines the
# full hook list:
#
#   - General hygiene (trailing whitespace, line endings, JSON/YAML/TOML check)
#   - Prettier for TS/TSX/CSS/MD/JSON/YAML
#   - Markdownlint
#   - Hadolint (the Dockerfile), shellcheck (the entrypoint and the
#     tools scripts) and actionlint (the workflows), each from a pinned
#     image, so they need docker
#   - cargo fmt for Rust
#   - ASCII-only enforcement
#   - TODO/FIXME/HACK forbidden enforcement
#
# Install with `make hooks` once per clone. `make format` and
# `make format-check` run the same hooks over every file: a hook that
# fixes a file changes it in place and fails that run, and format-check
# also prints the diff (what CI runs, on a checkout it discards).

## Auto-fix formatting issues across the whole repo
format:
	pre-commit run --all-files

## Run every pre-commit hook; fail, showing the diff, when any changes a file (CI mode)
format-check:
	pre-commit run --all-files --show-diff-on-failure

## Check Rust formatting with cargo fmt in the dev container (the check CI
## runs; format-check runs it on the host among the other hooks)
fmt-check: dev-image
	$(COMPOSE) run --rm -T dev bash -c 'cd backend && cargo fmt -- --check'

## Install the git pre-commit hook so commits run formatters automatically
hooks:
	pre-commit install
	@echo "pre-commit hooks installed. Commits will now run formatters."

## Lint code (lint-backend, then lint-frontend; runs in Docker)
##
## Not part of pre-commit by default because clippy can take 30s+ on a
## cold cache. Run this manually before pushing or in CI. With make -k a
## failing half does not stop the other.
lint: lint-backend lint-frontend

## Lint the backend: Rust clippy over every target, warnings refused
lint-backend: dev-image
	$(COMPOSE) run --rm -T dev bash -c \
		'cd backend && cargo clippy --all-targets --locked -- -D warnings'

# ESLint may report this many warnings, the count the tree has today:
# one more fails. It caps the total and does not know one warning from
# another, so a new warning that replaces a fixed one passes. Lower it
# as warnings are fixed, never raise it.
ESLINT_MAX_WARNINGS := 25

## Lint the frontend: the TypeScript type check (tsc -b, src/ with its
## tests), then ESLint
lint-frontend: dev-image
	$(COMPOSE) run --rm -T dev bash -c \
		'tools/frontend-install.sh && cd frontend && npx tsc -b && npx eslint . --max-warnings $(ESLINT_MAX_WARNINGS)'

## Fail when a build, test or install rewrote a lockfile: every target
## above reads the committed ones (--locked, npm ci). Host side: git. It
## compares the working files with the last commit (HEAD), staged or
## not, so commit an intended lockfile change before running it.
define LOCK_CHECK
	@git diff --exit-code HEAD -- Cargo.lock frontend/package-lock.json >/dev/null || { \
		echo "lock-check: a lockfile differs from the last commit's:" >&2; \
		git diff --stat HEAD -- Cargo.lock frontend/package-lock.json >&2; exit 1; }
	@echo "lock-check: Cargo.lock and frontend/package-lock.json are as committed"
endef

lock-check:
	$(LOCK_CHECK)

# verify's own last step: the same comparison under a name no other goal
# shares, so that make lock-check verify compares once at its place on
# the command line and again after everything verify ran.
verify-lock-check:
	$(LOCK_CHECK)

## Run the pull request checks on this checkout, one at a time in this
## order: the hooks, the secret scan, both test suites with their coverage
## floors, lint, the Rust format check, the production image build and the
## smoke boot of that build, then the lockfiles, last so that it sees what
## every earlier part left. Host side: pre-commit, cargo with rustfmt
## (the cargo fmt hook), docker, git, curl, jq and GNU tar. With make -k
## a failing part does not stop the parts that do not depend on it: the
## smoke is skipped when the build failed, and the coverage checks, lint
## and the Rust format check when the dev image did not build. It
## differs from the hosted checks in three ways (docs/TESTING.md): the
## hooks run on the host and may fix files in place, the secret scan
## reads the tree and adds the branch's commits only when
## SECRET_SCAN_RANGE names them, and it measures this checkout, not the
## merge with main.
verify: format-check secret-scan coverage-check lint fmt-check image-check verify-lock-check

# ------------------------------------------------------------------------------
# Cleanup
# ------------------------------------------------------------------------------

## Remove build output: the cargo target directories, the frontend's
## packages and bundle, and the coverage reports (in the dev container,
## which owns them). Images, containers and data stay.
clean: dev-image
	$(COMPOSE) run --rm -T dev rm -rf target backend/target backend/target-test \
		backend/target-cov backend/target-bench coverage \
		frontend/node_modules frontend/dist frontend/tsconfig.tsbuildinfo

## Remove this checkout's containers and its DATA VOLUME: the telemetry
## database of `make run` is deleted and cannot be recovered
clean-data:
	$(COMPOSE) down -v

# ------------------------------------------------------------------------------
# Help
# ------------------------------------------------------------------------------

## Show available targets
help:
	@echo "Zenith - Real-time Operations Interface"
	@echo ""
	@echo "Usage: make <target>"
	@echo ""
	@echo "Targets:"
	@grep -E '^## ' Makefile | sed 's/^## /  /'
	@echo ""
	@echo "Builds, tests and lint run inside Docker; no local Rust or Node required."
	@echo "format, format-check and hooks run pre-commit on the host, and"
	@echo "coverage-summary reads coverage/ there; smoke-boot needs docker, curl"
	@echo "and jq there, secret-scan docker, git and GNU tar (docs/TESTING.md)."
