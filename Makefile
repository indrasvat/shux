# Makefile for shux
# Modern, batteries-included terminal multiplexer

# ══════════════════════════════════════════════════════════════════════════════
# Variables
# ══════════════════════════════════════════════════════════════════════════════

# CI exports this for every job; without it `make check` is more permissive than
# CI and a warning-level defect passes locally then fails on push. `?=` so an
# explicit value still wins.
export RUSTFLAGS ?= -Dwarnings

BINARY_NAME := shux
VERSION := $(shell awk -F '"' '/^\[workspace.package\]/ {workspace=1} workspace && /^version = / {print $$2; exit}' Cargo.toml)
COMMIT := $(shell git rev-parse --short HEAD 2>/dev/null || echo "unknown")
RUST_VERSION = $(RUSTUP_TOOLCHAIN)
LIBGHOSTTY_SPIKE_ZIG_VERSION ?= 0.15.2
LIBGHOSTTY_SPIKE_ZIG_ARCH := $(shell uname -m | sed 's/^arm64$$/aarch64/')
LIBGHOSTTY_SPIKE_ZIG_OS := $(shell uname -s | tr '[:upper:]' '[:lower:]' | sed 's/^darwin$$/macos/')
LIBGHOSTTY_SPIKE_ZIG_PKG := zig-$(LIBGHOSTTY_SPIKE_ZIG_ARCH)-$(LIBGHOSTTY_SPIKE_ZIG_OS)-$(LIBGHOSTTY_SPIKE_ZIG_VERSION)
LIBGHOSTTY_SPIKE_ZIG_DIR := .local/tools/zig-$(LIBGHOSTTY_SPIKE_ZIG_VERSION)
LIBGHOSTTY_SPIKE_ZIG_URL := https://ziglang.org/download/$(LIBGHOSTTY_SPIKE_ZIG_VERSION)/$(LIBGHOSTTY_SPIKE_ZIG_PKG).tar.xz
LIBGHOSTTY_SPIKE_BREW_ZIG015_BIN ?= /opt/homebrew/opt/zig@0.15/bin

# Directories
COVERAGE_DIR := coverage

# Tools
#
# Every test target runs through nextest, so local runs and CI are the same
# command at the same concurrency — the divergence issue #130 is about. nextest
# runs each test in its own process, which is what makes the workspace safe to
# run in parallel at all: process-global state (env vars, cwd, signal
# disposition) stops being shared between tests. What stays genuinely shared —
# the machine's process table, the kernel PTY pool — is bounded by the test
# groups in .config/nextest.toml.
#
# `nextest-ready` installs the pre-built binary in seconds if it is missing, so
# a fresh clone or a cold container gets the fast path rather than the fallback.
# Test concurrency. The suite spends most of its time WAITING — on a daemon
# handshake, on a PTY, on a pane going quiet — not computing, so one thread per
# core (nextest's default) leaves most of the machine idle. Measured on a
# 4-core box: 69.5s at one-per-core, 22.0s at four-per-core, same 1,933 passes.
# The tests that genuinely cannot take that are held back by the groups in
# .config/nextest.toml, not by lowering this.
#
# Override with `make test NEXTEST_JOBS=8` on a machine that is busy with
# something else.
# `scripts/cpu-budget.sh`, NOT `getconf _NPROCESSORS_ONLN`. getconf counts the
# CPUs the MACHINE has; inside a container with a CPU quota that over-reports,
# and multiplying an over-report by four is how you get hundreds of test
# processes onto two usable CPUs — the exact starvation the scheduling here
# exists to prevent. The helper takes the smallest of affinity, cgroup v2
# `cpu.max` and cgroup v1 `cpu.cfs_quota_us`.
NEXTEST_CPUS := $(shell bash scripts/cpu-budget.sh 2>/dev/null || echo 4)
NEXTEST_JOBS ?= $(shell echo $$(( $(NEXTEST_CPUS) * 4 )))
ifneq ($(SHUX_LOADED_NEXTEST_JOBS),)
override NEXTEST_JOBS := $(SHUX_LOADED_NEXTEST_JOBS)
endif
LOADED_RUN = "$(abspath $(CHECK_BIN)/python3)" scripts/loaded-run.py
# `--status-level fail`: print failures and the summary, not 2131 PASS lines.
# The pass list was 90% of pre-push output and buried the one line that matters.
# Override with `make test NEXTEST_STATUS=pass` when you want the roll call.
NEXTEST_STATUS ?= fail
NEXTEST_RUN = "$(abspath $(CHECK_BIN)/cargo-nextest)" nextest run -j $(NEXTEST_JOBS) --status-level $(NEXTEST_STATUS)
include scripts/check-tool-versions.mk

override RUSTUP_TOOLCHAIN := $(shell awk -F '"' '/^channel = / {print $$2}' rust-toolchain.toml)
export RUSTUP_TOOLCHAIN
CHECK_BIN := .local/check-tools/$(NEXTEST_VERSION)-$(DENY_VERSION)-$(AST_GREP_VERSION)-$(SHELLCHECK_VERSION)-$(LLVM_COV_VERSION)-$(LEFTHOOK_VERSION)-$(UV_VERSION)-$(PYTHON_VERSION)
CARGO_HOME_BIN := $(or $(CARGO_HOME),$(HOME)/.cargo)/bin
RUSTUP_BIN := $(shell bin="$(CARGO_HOME_BIN)"; \
	if [ -x "$$bin/rustup" ]; then printf '%s\n' "$$bin"; \
	elif rustup=$$(command -v rustup); then dirname "$$rustup"; fi)
ifeq ($(RUSTUP_BIN),)
$(error rustup is required to select the release in rust-toolchain.toml. Install it from https://rustup.rs/)
endif
# Cargo prefers its home bin if absent from PATH. List it after the pinned tools.
override PATH := $(abspath $(CHECK_BIN)):$(RUSTUP_BIN):$(CARGO_HOME_BIN):$(PATH)
export PATH
export CARGO := $(RUSTUP_BIN)/cargo
export UV_PYTHON := $(PYTHON_VERSION)
export UV_PYTHON_INSTALL_DIR := $(abspath $(CHECK_BIN)/python)

.PHONY: rust-ready
rust-ready:
	@"$(RUSTUP_BIN)/rustup" toolchain install "$(RUSTUP_TOOLCHAIN)" --no-update --no-self-update \
		$$(awk -F ' = ' '/^(components|targets) = / { \
			gsub(/[][ "]/, "", $$2); \
			printf "%s %s ", ($$1 == "components" ? "--component" : "--target"), $$2 \
		}' rust-toolchain.toml) >&2

$(CHECK_BIN)/cargo-nextest $(CHECK_BIN)/cargo-deny $(CHECK_BIN)/ast-grep $(CHECK_BIN)/shellcheck $(CHECK_BIN)/cargo-llvm-cov $(CHECK_BIN)/lefthook $(CHECK_BIN)/uv:
	@bash scripts/install-check-tool.sh "$(@F)" "$@"

# The Linux archive can change at the same ast-grep version.
$(CHECK_BIN)/ast-grep: scripts/install-check-tool.sh scripts/check-tool-sha256.txt

.PHONY: python-ready
python-ready: $(CHECK_BIN)/python3

$(CHECK_BIN)/python3: $(CHECK_BIN)/uv
	@"$(CHECK_BIN)/uv" python install --no-bin "$(PYTHON_VERSION)" >&2
	@python=$$("$(CHECK_BIN)/uv" --managed-python python find "$(PYTHON_VERSION)") && \
		ln -sfn "$$python" "$@"

# Colors for output
COLOR_RESET := \033[0m
COLOR_BOLD := \033[1m
COLOR_GREEN := \033[32m
COLOR_YELLOW := \033[33m
COLOR_BLUE := \033[34m
COLOR_MAGENTA := \033[35m
COLOR_RED := \033[31m

# ══════════════════════════════════════════════════════════════════════════════
# Default target
# ══════════════════════════════════════════════════════════════════════════════

.DEFAULT_GOAL := help

# ══════════════════════════════════════════════════════════════════════════════
# Help
# ══════════════════════════════════════════════════════════════════════════════

.PHONY: help
help: ## Show this help message
	@echo ""
	@echo "$(COLOR_BOLD)shux - Modern terminal multiplexer$(COLOR_RESET)"
	@echo ""
	@echo "$(COLOR_BOLD)Usage:$(COLOR_RESET)"
	@echo "  make $(COLOR_GREEN)<target>$(COLOR_RESET)"
	@echo ""
	@echo "$(COLOR_BOLD)Build:$(COLOR_RESET)"
	@awk 'BEGIN {FS = ":.*##"} /^(build|release|install)[a-zA-Z_-]*:.*?##/ { printf "  $(COLOR_GREEN)%-20s$(COLOR_RESET) %s\n", $$1, $$2 }' $(MAKEFILE_LIST)
	@echo ""
	@echo "$(COLOR_BOLD)Test:$(COLOR_RESET)"
	@awk 'BEGIN {FS = ":.*##"} /^(test|bench|refresh|promote|record)[a-zA-Z_-]*:.*?##/ { printf "  $(COLOR_GREEN)%-20s$(COLOR_RESET) %s\n", $$1, $$2 }' $(MAKEFILE_LIST)
	@echo ""
	@echo "$(COLOR_BOLD)Code Quality:$(COLOR_RESET)"
	@awk 'BEGIN {FS = ":.*##"} /^(clippy|lint|fmt|check|ci|deny|fuzz|shellcheck)[a-zA-Z_-]*:.*?##/ { printf "  $(COLOR_GREEN)%-20s$(COLOR_RESET) %s\n", $$1, $$2 }' $(MAKEFILE_LIST)
	@echo ""
	@echo "$(COLOR_BOLD)Tooling:$(COLOR_RESET)"
	@awk 'BEGIN {FS = ":.*##"} /^(setup|hooks|doc|clean|version|info|reap|prune|disk)[a-zA-Z_-]*:.*?##/ { printf "  $(COLOR_GREEN)%-20s$(COLOR_RESET) %s\n", $$1, $$2 }' $(MAKEFILE_LIST)
	@echo ""
	@echo "$(COLOR_BOLD)Spikes:$(COLOR_RESET)"
	@awk 'BEGIN {FS = ":.*##"} /^spike[a-zA-Z0-9_-]*:.*?##/ { printf "  $(COLOR_GREEN)%-20s$(COLOR_RESET) %s\n", $$1, $$2 }' $(MAKEFILE_LIST)
	@echo ""

# ══════════════════════════════════════════════════════════════════════════════
# Build
# ══════════════════════════════════════════════════════════════════════════════

.PHONY: build
build: rust-ready ## Build all crates (debug)
	@echo "$(COLOR_BLUE)▶ Building $(BINARY_NAME) (debug)...$(COLOR_RESET)"
	@"$(CARGO)" build --workspace
	@echo "$(COLOR_GREEN)✓ Built target/debug/$(BINARY_NAME)$(COLOR_RESET)"

FRAME_INTEGRITY_BIN ?= $(CURDIR)/target/debug/shux
FRAME_INTEGRITY_OUT ?= .shux/out/frame-integrity
FRAME_INTEGRITY_ARGS ?=

.PHONY: test-frame-integrity
test-frame-integrity: python-ready ## Replay PTY output from the attach client and tmux
	uv run --script scripts/test-frame-integrity.py
	$(LOADED_RUN) --pre-push -- uv run --script scripts/frame-integrity.py --shux "$(FRAME_INTEGRITY_BIN)" --out "$(FRAME_INTEGRITY_OUT)" $(FRAME_INTEGRITY_ARGS)
ifeq ($(origin FRAME_INTEGRITY_BIN),file)
test-frame-integrity: build
endif

.PHONY: release
release: rust-ready ## Build optimized binary
	@echo "$(COLOR_BLUE)▶ Building $(BINARY_NAME) (release)...$(COLOR_RESET)"
	@"$(CARGO)" build --release
	@echo "$(COLOR_GREEN)✓ Built target/release/$(BINARY_NAME)$(COLOR_RESET)"

.PHONY: install
install: release ## Install to ~/.local/bin
	@echo "$(COLOR_BLUE)▶ Installing $(BINARY_NAME)...$(COLOR_RESET)"
	@install -d ~/.local/bin
	@install -m 755 target/release/$(BINARY_NAME) ~/.local/bin/$(BINARY_NAME)
	@echo "$(COLOR_GREEN)✓ Installed to ~/.local/bin/$(BINARY_NAME)$(COLOR_RESET)"

.PHONY: nextest-ready
nextest-ready: rust-ready $(CHECK_BIN)/cargo-nextest python-ready

.PHONY: setup-nextest
setup-nextest: nextest-ready ## Install pinned cargo-nextest

.PHONY: setup-bench
setup-bench: ## Install hyperfine, the benchmark harness `make bench-test-suite` uses
	@bash scripts/ensure-hyperfine.sh

.PHONY: setup-deny
setup-deny: deny-ready ## Install pinned cargo-deny

.PHONY: check-target-hygiene
check-target-hygiene: python-ready ## Fail fast on build dirs that grow without bound (stale .o in deps); prove the bounded runner
	@bash scripts/check-target-hygiene-selftest.sh
	@bash scripts/run-bounded-selftest.sh
	@bash scripts/check-target-hygiene.sh

CI_CHECK_TARGETS := tools-pin-check fmt-check clippy check-test-sleeps check-test-timing check-test-ignores check-action-pins shellcheck check-prune check-attention-gate check-installer

.PHONY: check-ci-parity
check-ci-parity: nextest-ready ## Compare local checks with CI's Check job and run cargo-output parsers with CI colours
	@bash scripts/check-ci-parity.sh $(CI_CHECK_TARGETS)

.PHONY: check-ci-job
check-ci-job: check-ci-parity $(CI_CHECK_TARGETS) ## Run the same checks as CI's Check job

.PHONY: check-darwin
check-darwin: rust-ready ## Clippy the workspace for macOS — catches cfg-gated code a Linux build never sees
	@# Needs the -Dwarnings above: dead cfg-gated items are warnings, so without
	@# it this printed the defect and reported success.
	@# Native only: ring's build script compiles C for the target, and a Linux
	@# host has no macOS toolchain for it. CI runs this on its macOS runner.
	@if [ "$(UNAME_S)" != Darwin ]; then \
	  echo "$(COLOR_RED)✗ check-darwin needs a macOS host (ring builds C for the target); CI runs it on macos-latest$(COLOR_RESET)" >&2; \
	  exit 1; \
	fi
	@echo "$(COLOR_BLUE)▶ Clippy on macOS...$(COLOR_RESET)"
	@CLIPPY_CONF_DIR="$(CURDIR)" "$(CARGO)" clippy --workspace --all-targets --color never -- -D warnings
	@echo "$(COLOR_GREEN)✓ macOS clippy passed$(COLOR_RESET)"

# `check` and `ci` run the macOS clippy where it can run, and say so elsewhere.
UNAME_S ?= $(shell uname -s)
ifeq ($(UNAME_S),Darwin)
MACOS_CLIPPY := check-darwin
else
MACOS_CLIPPY := check-darwin-skipped
endif

.PHONY: check-darwin-skipped
check-darwin-skipped:
	@echo "$(COLOR_YELLOW)⚠ macOS clippy: skipped on $(UNAME_S), not passed; CI's macOS job runs it$(COLOR_RESET)"

.PHONY: check-linux
check-linux: ## Clippy the workspace for Linux — catches cfg-gated code a macOS build never sees
	@echo "$(COLOR_BLUE)▶ Cross-checking x86_64-unknown-linux-gnu...$(COLOR_RESET)"
	@rustup target list --installed | grep -qx x86_64-unknown-linux-gnu \
	  || rustup target add x86_64-unknown-linux-gnu
	@CLIPPY_CONF_DIR="$(CURDIR)" "$(CARGO)" clippy --workspace --all-targets --target x86_64-unknown-linux-gnu --color never -- -D warnings
	@echo "$(COLOR_GREEN)✓ Linux clippy passed$(COLOR_RESET)"

.PHONY: check-test-groups
check-test-groups: nextest-ready ## Assert every nextest test-group still matches the tests it bounds
	@bash scripts/check-test-groups.sh

.PHONY: check-test-opt-out
check-test-opt-out: ## Assert no integration test declares test = false (so make test and CI run them all)
	@bash scripts/check-test-opt-out.sh

.PHONY: check-test-inventory
check-test-inventory: check-claude-rules check-test-retirement ## Verify contributor rules and nextest inventory (BASE_REF)

.PHONY: check-test-retirement
check-test-retirement: nextest-ready ## Assert tests still compile since BASE_REF, unless named in a TEST-MOVE:/TEST-RETIRE: trailer
	@bash scripts/check-test-inventory-selftest.sh
	@bash scripts/check-test-inventory.sh

.PHONY: test-inventory-baseline
test-inventory-baseline: nextest-ready
	@bash scripts/check-test-inventory.sh --write-baseline

RULE_CHECK = "$(abspath $(CHECK_BIN)/uv)" run --script scripts/check-claude-rules.py
RULE_CLIPPY = check-cli-print check-production-panic check-unwrap-reason check-unsafe-reason
RULE_SOURCE = check-library-anyhow check-pane-lock check-literal-timeouts check-guard-shell check-shellcheck-reason check-skill-size
RULE_GIT = check-topic-branch check-commit-form check-frozen-docs check-committed-pngs check-skill-update check-pr-form
RULE_WARNINGS = check-comment-density check-cargo-color check-test-on-base

.PHONY: check-claude-rules
check-claude-rules: python-ready $(RULE_CLIPPY) $(RULE_SOURCE) $(RULE_GIT) $(RULE_WARNINGS) check-test-shortcuts check-colour-probes test-agent-review-guard test-claude-rules ## Enforce CLAUDE.md source, Git and PR rules

.PHONY: test-claude-rules
test-claude-rules: python-ready ## Verify which PR descriptions the form check accepts
	@"$(abspath $(CHECK_BIN)/uv)" run --script scripts/test-claude-rules.py

.PHONY: $(RULE_CLIPPY)
$(RULE_CLIPPY): check-rule-clippy
	@$(RULE_CHECK) $(@:check-%=%) .shux/out/rule-clippy.json

.PHONY: check-rule-clippy
check-rule-clippy: python-ready
	@"$(abspath $(CHECK_BIN)/uv)" run --script scripts/check-rule-clippy.py .shux/out/rule-clippy.json

.PHONY: $(RULE_SOURCE) $(RULE_GIT) $(RULE_WARNINGS)
$(RULE_SOURCE) $(RULE_GIT) $(RULE_WARNINGS): python-ready
	@$(RULE_CHECK) $(@:check-%=%) $(if $(and $(filter check-commit-form,$@),$(MSG)),"$(MSG)")

.PHONY: check-colour-probes
check-colour-probes: nextest-ready ## Exercise the probe-enforcing daemon capture helper
	@.shux/scripts/no_leak_guard.sh $(NEXTEST_RUN) -p shux --test pane_capture_e2e

.PHONY: bench-test-suite
bench-test-suite: nextest-ready setup-bench ## hyperfine A/B: legacy serial runner vs the parallel one
	@bash .shux/scripts/bench_test_suite.sh

.PHONY: bench-edit-loop
bench-edit-loop: nextest-ready ## Time the real loop: change code, run tests, repeat
	@bash .shux/scripts/bench_edit_loop.sh

.PHONY: test-fallback
test-fallback: rust-ready ## Legacy serial runner (no nextest). Kept for hosts where nextest cannot run.
	@echo "$(COLOR_YELLOW)▶ Legacy serial runner — this is the slow path, and it is NOT what CI runs.$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh bash scripts/run-cargo-test.sh --workspace

.PHONY: install-tools
install-tools: nextest-ready deny-ready $(CHECK_BIN)/cargo-llvm-cov $(CHECK_BIN)/lefthook ## Install dev dependencies (nextest, llvm-cov, deny, hyperfine, lefthook)
	@echo "$(COLOR_BLUE)▶ Installing dev tools...$(COLOR_RESET)"
	@bash scripts/ensure-hyperfine.sh
	"$(CARGO)" install cargo-mutants --locked
	@echo "$(COLOR_GREEN)✓ Dev tools installed$(COLOR_RESET)"

# ══════════════════════════════════════════════════════════════════════════════
# Test
# ══════════════════════════════════════════════════════════════════════════════

.PHONY: test
test: nextest-ready ## Run the whole workspace suite (same command CI runs)
	@echo "$(COLOR_BLUE)▶ Running tests...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh $(NEXTEST_RUN) --workspace
	@echo "$(COLOR_GREEN)✓ Tests passed$(COLOR_RESET)"

.PHONY: test-stress
test-stress: python-ready ## Repeat tests to expose timing dependence (STRESS_COUNT, STRESS_FILTER, STRESS_LOAD)
	@NEXTEST_JOBS=$(NEXTEST_JOBS) $(LOADED_RUN) --allow-nested --load STRESS_LOAD -- bash -ec '\
		"$(MAKE_COMMAND)" --no-print-directory nextest-ready; exec .shux/scripts/no_leak_guard.sh bash scripts/test-stress.sh'

.PHONY: test-verbose
test-verbose: nextest-ready ## Run tests with output visible
	@echo "$(COLOR_BLUE)▶ Running tests (verbose)...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh $(NEXTEST_RUN) --workspace --no-capture

.PHONY: test-focus
test-focus: nextest-ready ## Run one crate's tests matching a filter: PKG=<crate> FILTER=<nextest filter>
	@test -n "$(PKG)" || { echo "test-focus: PKG=<crate> is required" >&2; exit 2; }
	@.shux/scripts/no_leak_guard.sh $(NEXTEST_RUN) -p $(PKG) $(FILTER)

.PHONY: mutants
mutants: nextest-ready ## Mutants of one file the suite lets survive: PKG=<crate> FILE=<path>
	@test -n "$(PKG)" && test -n "$(FILE)" || { echo "mutants: PKG=<crate> FILE=<path> are required" >&2; exit 2; }
	@command -v cargo-mutants >/dev/null || { echo "mutants: cargo-mutants is not installed (make install-tools)" >&2; exit 2; }
	@.shux/scripts/no_leak_guard.sh "$(CARGO)" mutants --colors always --test-tool nextest -p $(PKG) -f $(FILE) --output .shux/out/mutants

.PHONY: test-lib
test-lib: nextest-ready ## Run library tests only
	@echo "$(COLOR_BLUE)▶ Running library tests...$(COLOR_RESET)"
	@$(NEXTEST_RUN) --workspace --lib
	@echo "$(COLOR_GREEN)✓ Library tests passed$(COLOR_RESET)"

.PHONY: test-vt
test-vt: nextest-ready ## Run focused virtual terminal tests; optionally pass FILTER=<test-name>
	@echo "$(COLOR_BLUE)▶ Running virtual terminal tests...$(COLOR_RESET)"
	@$(NEXTEST_RUN) -p shux-vt --lib $(FILTER)
	@echo "$(COLOR_GREEN)✓ Virtual terminal tests passed$(COLOR_RESET)"

.PHONY: test-window-snapshot
test-window-snapshot: nextest-ready ## Run the window-snapshot oversize cross-path integration test; optionally pass FILTER=<test-name>
	@echo "$(COLOR_BLUE)▶ Running window snapshot oversize integration tests...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh $(NEXTEST_RUN) -p shux --test window_snapshot_oversize $(FILTER)
	@echo "$(COLOR_GREEN)✓ Window snapshot oversize tests passed$(COLOR_RESET)"

.PHONY: test-window-snapshot-images
test-window-snapshot-images: nextest-ready ## Inline images survive multi-pane composition and stay in their pane; optionally pass FILTER=<test-name>
	@echo "$(COLOR_BLUE)▶ Running multi-pane inline image tests...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh $(NEXTEST_RUN) -p shux --test window_snapshot_images --test window_snapshot_image_rpc $(FILTER)
	@echo "$(COLOR_GREEN)✓ Multi-pane inline image tests passed$(COLOR_RESET)"

.PHONY: test-pane-io
test-pane-io: nextest-ready ## Run the real-daemon pane capture tests; optionally pass FILTER=<test-name>
	@echo "$(COLOR_BLUE)▶ Running pane I/O integration tests...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh $(NEXTEST_RUN) -p shux --test pane_capture_e2e $(FILTER)
	@echo "$(COLOR_GREEN)✓ Pane I/O integration tests passed$(COLOR_RESET)"

.PHONY: test-daemon-lifecycle
test-daemon-lifecycle: nextest-ready ## Run daemon start/stop/teardown integration tests; optionally pass FILTER=<test-name>
	@echo "$(COLOR_BLUE)▶ Running daemon lifecycle integration tests...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh $(NEXTEST_RUN) -p shux --test daemon_lifecycle_integration $(FILTER)
	@echo "$(COLOR_GREEN)✓ Daemon lifecycle integration tests passed$(COLOR_RESET)"

.PHONY: test-pane-command
test-pane-command: nextest-ready ## Run pane command / exited-pane e2e tests; optionally pass FILTER=<test-name>
	@echo "$(COLOR_BLUE)▶ Running pane command e2e tests...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh $(NEXTEST_RUN) -p shux --test pane_command_e2e $(FILTER)
	@echo "$(COLOR_GREEN)✓ Pane command e2e tests passed$(COLOR_RESET)"

.PHONY: test-pane-wait-exit
test-pane-wait-exit: nextest-ready ## Run `pane wait-exit` / `--wait` e2e tests; optionally pass FILTER=<test-name>
	@echo "$(COLOR_BLUE)▶ Running pane wait-exit e2e tests...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh $(NEXTEST_RUN) -p shux --test pane_wait_exit_e2e $(FILTER)
	@echo "$(COLOR_GREEN)✓ Pane wait-exit e2e tests passed$(COLOR_RESET)"

.PHONY: test-window-snapshot-border-style
test-window-snapshot-border-style: nextest-ready ## Run the `window snapshot` border-style cross-path test; optionally pass FILTER=<test-name>
	@echo "$(COLOR_BLUE)▶ Running window snapshot border-style tests...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh $(NEXTEST_RUN) -p shux --test window_snapshot_border_style $(FILTER)
	@echo "$(COLOR_GREEN)✓ Window snapshot border-style tests passed$(COLOR_RESET)"

.PHONY: test-pane-list-columns
test-pane-list-columns: nextest-ready ## Run `pane list` column/cross-path tests; optionally pass FILTER=<test-name>
	@echo "$(COLOR_BLUE)▶ Running pane list column tests...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh $(NEXTEST_RUN) -p shux --test pane_list_columns $(FILTER)
	@echo "$(COLOR_GREEN)✓ Pane list column tests passed$(COLOR_RESET)"

.PHONY: test-exit-capture-evidence
test-exit-capture-evidence: build ## Issue #162 exit-then-capture A/B; pass BASE_BIN=<macOS-arm binary> to also record the pre-fix arm
	@echo "$(COLOR_BLUE)▶ issue-162 exit-then-capture (fixed binary)...$(COLOR_RESET)"
	@SHUX_BIN=$(CURDIR)/target/debug/shux LABEL=after .shux/scripts/issue_162_evidence.sh
	@if [ -n "$(BASE_BIN)" ]; then \
	  echo "$(COLOR_BLUE)▶ issue-162 exit-then-capture (pre-fix binary)...$(COLOR_RESET)"; \
	  SHUX_BIN=$(BASE_BIN) LABEL=before EXPECT_DEFECT=1 .shux/scripts/issue_162_evidence.sh; \
	fi
	@echo "$(COLOR_GREEN)✓ issue-162 evidence recorded under .shux/out/issue-162/$(COLOR_RESET)"

.PHONY: test-id-refs-evidence
test-id-refs-evidence: build ## Issue #120 A/B round trip against the real binary; pass BASE_BIN=<path> to also record the pre-fix arm
	@echo "$(COLOR_BLUE)▶ issue-120 round trip (fixed binary)...$(COLOR_RESET)"
	@SHUX_BIN=$(CURDIR)/target/debug/shux LABEL=after .shux/scripts/issue_120_evidence.sh
	@if [ -n "$(BASE_BIN)" ]; then \
	  echo "$(COLOR_BLUE)▶ issue-120 round trip (pre-fix binary)...$(COLOR_RESET)"; \
	  SHUX_BIN=$(BASE_BIN) LABEL=before EXPECT_DEFECT=1 .shux/scripts/issue_120_evidence.sh; \
	fi
	@echo "$(COLOR_GREEN)✓ issue-120 evidence recorded under .shux/out/issue-120/$(COLOR_RESET)"

.PHONY: test-id-refs
test-id-refs: nextest-ready ## Run entity-id reference (short-id / prefix) tests end to end; optionally pass FILTER=<test-name>
	@echo "$(COLOR_BLUE)▶ Running entity-id reference tests...$(COLOR_RESET)"
	@$(NEXTEST_RUN) -p shux-core --lib idref $(FILTER)
	@.shux/scripts/no_leak_guard.sh $(NEXTEST_RUN) -p shux --test id_prefix_resolution $(FILTER)
	@echo "$(COLOR_GREEN)✓ Entity-id reference tests passed$(COLOR_RESET)"

.PHONY: test-rpc
test-rpc: nextest-ready ## Run shux-rpc crate tests (codec/router/server/attach); optionally pass FILTER=<test-name>
	@echo "$(COLOR_BLUE)▶ Running shux-rpc tests...$(COLOR_RESET)"
	@$(NEXTEST_RUN) -p shux-rpc $(FILTER)
	@echo "$(COLOR_GREEN)✓ shux-rpc tests passed$(COLOR_RESET)"

.PHONY: test-cli-unit
test-cli-unit: nextest-ready ## Run shux CLI unit tests (bin target; mock-stream, no daemons); optionally pass FILTER=<test-name>
	@echo "$(COLOR_BLUE)▶ Running shux CLI unit tests...$(COLOR_RESET)"
	@$(NEXTEST_RUN) -p shux --bin shux $(FILTER)
	@echo "$(COLOR_GREEN)✓ shux CLI unit tests passed$(COLOR_RESET)"

.PHONY: test-mutation-suite
test-mutation-suite: ## One suite for the mutation batteries, in libtest format. CRATE=<pkg> TARGET=<--lib|--bin shux> FILTER=<path::to::tests>
	@# Deliberately `cargo test`, not nextest: the batteries parse libtest's
	@# indented `failures:` block, which nextest does not emit. `--color never`
	@# is pinned HERE so no caller can forget it — CI exports
	@# CARGO_TERM_COLOR=always and cargo only colours through a TTY, so the
	@# coloured path is the one local runs never see (`make check-ci-parity`).
	@"$(CARGO)" test --color never -p $(CRATE) $(TARGET) -- $(FILTER)

.PHONY: test-plugin-dx
test-plugin-dx: nextest-ready ## Run focused plugin DX CLI/integration tests; optionally pass FILTER=<test-name>
	@echo "$(COLOR_BLUE)▶ Running plugin DX tests...$(COLOR_RESET)"
	@$(NEXTEST_RUN) -p shux --bin shux $(FILTER)
	@.shux/scripts/no_leak_guard.sh $(NEXTEST_RUN) -p shux --test cli_integration $(FILTER)
	@echo "$(COLOR_GREEN)✓ Plugin DX tests passed$(COLOR_RESET)"

.PHONY: test-sightline
test-sightline: release ## Run focused Sightline plugin/package checks
	@echo "$(COLOR_BLUE)▶ Running Sightline checks...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh bash .shux/scripts/sightline_check.sh
	@echo "$(COLOR_GREEN)✓ Sightline checks passed$(COLOR_RESET)"

.PHONY: test-vt-corpus-unit
test-vt-corpus-unit: nextest-ready ## Run VT corpus replay unit/integration tests
	@echo "$(COLOR_BLUE)▶ Running VT corpus replay tests...$(COLOR_RESET)"
	@$(NEXTEST_RUN) -p shux-vt --test vt_corpus_replay
	@echo "$(COLOR_GREEN)✓ VT corpus replay tests passed$(COLOR_RESET)"

.PHONY: test-vt-cow-aliasing
test-vt-cow-aliasing: nextest-ready ## Run copy-on-write / sync-freeze aliasing tests; optionally pass FILTER=<test-name>
	@echo "$(COLOR_BLUE)▶ Running VT copy-on-write aliasing tests...$(COLOR_RESET)"
	@$(NEXTEST_RUN) -p shux-vt --test cow_aliasing_adversarial $(FILTER)
	@echo "$(COLOR_GREEN)✓ VT copy-on-write aliasing tests passed$(COLOR_RESET)"

.PHONY: test-vt-wide-invariants
test-vt-wide-invariants: nextest-ready ## Run wide-cell invariant property tests
	@echo "$(COLOR_BLUE)▶ Running VT wide-cell invariant tests...$(COLOR_RESET)"
	@$(NEXTEST_RUN) -p shux-vt --test wide_invariants
	@echo "$(COLOR_GREEN)✓ VT wide-cell invariant tests passed$(COLOR_RESET)"

.PHONY: test-vt-corpus
test-vt-corpus: test-vt-corpus-unit ## Replay committed VT corpus fixtures and verify text/PNG goldens
	@echo "$(COLOR_BLUE)▶ Running VT corpus regression harness...$(COLOR_RESET)"
	@.shux/scripts/vt_corpus_check.sh
	@echo "$(COLOR_GREEN)✓ VT corpus regression harness passed$(COLOR_RESET)"

.PHONY: refresh-vt-corpus-evidence
refresh-vt-corpus-evidence: test-vt-corpus-unit ## Re-run the VT corpus harness into the committed .shux/qa evidence (deliberate update)
	@echo "$(COLOR_BLUE)▶ Refreshing committed VT corpus evidence...$(COLOR_RESET)"
	@VT_CORPUS_QA="$(CURDIR)/.shux/qa/073-shux-vt-corpus-regression-harness" .shux/scripts/vt_corpus_check.sh
	@echo "$(COLOR_GREEN)✓ VT corpus evidence refreshed; review the diff before committing$(COLOR_RESET)"

.PHONY: check-vt-corpus-scratch
check-vt-corpus-scratch: ## Prove the VT corpus harness writes scratch to .shux/out, never the tracked tree
	@bash scripts/check-vt-corpus-scratch-selftest.sh

.PHONY: test-vt-resize-reflow
test-vt-resize-reflow: release ## Drive shux pane resize reflow automation and exact PNG return check
	@echo "$(COLOR_BLUE)▶ Running VT resize reflow automation...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh .shux/scripts/resize_reflow_check.sh
	@echo "$(COLOR_GREEN)✓ VT resize reflow automation passed$(COLOR_RESET)"

.PHONY: test-vt-wide-visual
test-vt-wide-visual: release ## Drive shux wide-cell invariant visual/pixel automation
	@echo "$(COLOR_BLUE)▶ Running VT wide-cell visual automation...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh .shux/scripts/wide_invariants_check.sh
	@echo "$(COLOR_GREEN)✓ VT wide-cell visual automation passed$(COLOR_RESET)"

.PHONY: test-vt-grapheme
test-vt-grapheme: release ## Drive shux grapheme storage visual/pixel automation
	@echo "$(COLOR_BLUE)▶ Running VT grapheme storage automation...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh .shux/scripts/grapheme_check.sh
	@echo "$(COLOR_GREEN)✓ VT grapheme storage automation passed$(COLOR_RESET)"

# Not in `make check`: it needs Chrome and a cached Playwright (`uv --offline`,
# no network). WebKit runs when Playwright has it installed, and says when not.
.PHONY: test-share-browser
test-share-browser: python-ready ## The share gateway (#297) in headless Chrome behind a local TLS proxy
	@echo "$(COLOR_BLUE)▶ Building the shux binary and the share rig...$(COLOR_RESET)"
	@"$(CARGO)" build -p shux --bin shux --example share_rig
	@.shux/scripts/no_leak_guard.sh "$(abspath $(CHECK_BIN)/uv)" run --offline --script scripts/share-browser-check.py \
		target/debug/shux target/debug/examples/share_rig .shux/out/share-gateway-297

# Opt-in, never in `make check` or CI: it opens a real public quick tunnel, so
# it needs network, cloudflared on PATH, Chrome and a cached Playwright. It
# shares one demo session for about a minute and stops it. SHOWCASE=1 also
# keeps a guest frame of lazygit for the landing page.
.PHONY: test-share-tunnel
test-share-tunnel: python-ready ## `shux share` over a REAL Cloudflare quick tunnel to headless Chrome (#297; network)
	@echo "$(COLOR_BLUE)▶ Building the shux binary...$(COLOR_RESET)"
	@"$(CARGO)" build -p shux --bin shux
	@.shux/scripts/no_leak_guard.sh "$(abspath $(CHECK_BIN)/uv)" run --offline --script scripts/share-tunnel-check.py \
		target/debug/shux .shux/out/share-tunnel-297 $(if $(SHOWCASE),--showcase,)

# Deliberately NOT in `make check` or `make ci`: this needs an X server and a GUI
# terminal, and it costs minutes. Image work and emit-path changes invoke it.
# docs/agents/visual-testing.md says what it can and cannot see.
.PHONY: test-gui-terminal-selftest
test-gui-terminal-selftest: release ## Prove the GUI-terminal rig can FAIL (kitty + Xvfb; ~1 min)
	@echo "$(COLOR_BLUE)▶ Proving the GUI-terminal rig can fail...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh bash scripts/check-gui-terminal-selftest.sh
	@echo "$(COLOR_GREEN)✓ GUI-terminal rig self-test passed$(COLOR_RESET)"

SKEW_PEER_DIR := target/skew-peer

.PHONY: build-skew-peer
build-skew-peer: ## Build this tree as an older release (0.0.1, its own SHA): the other half of test-skew
	@echo "$(COLOR_BLUE)▶ Building the skew peer (0.0.1, sha skewpeer)...$(COLOR_RESET)"
	@SHUX_VERSION_OVERRIDE=0.0.1 SHUX_GIT_SHA_OVERRIDE=skewpeer CARGO_TARGET_DIR=$(SKEW_PEER_DIR) \
		"$(CARGO)" build --release -p shux --bin shux
	@echo "$(COLOR_GREEN)✓ Built $(SKEW_PEER_DIR)/release/shux$(COLOR_RESET)"

.PHONY: test-skew
test-skew: release build-skew-peer ## Real builds against each other, both ways (PREV="<shipped shux>..." adds releases)
	@echo "$(COLOR_BLUE)▶ Running the build-skew suite...$(COLOR_RESET)"
	@NEW=target/release/$(BINARY_NAME) PEER=$(SKEW_PEER_DIR)/release/shux PREV="$(PREV)" \
		.shux/scripts/no_leak_guard.sh bash .shux/scripts/build_skew_check.sh
	@echo "$(COLOR_GREEN)✓ Build-skew suite passed$(COLOR_RESET)"

.PHONY: test-gui-terminal
test-gui-terminal: test-gui-terminal-selftest ## Photograph shux in a real GUI terminal (kitty + Xvfb)
	@echo "$(COLOR_BLUE)▶ Running the GUI-terminal rig...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh bash .shux/scripts/gui_terminal_check.sh --scenario plain
	@echo "$(COLOR_BLUE)▶ ...and the emit path, which nothing shux renders can see...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh bash .shux/scripts/gui_terminal_check.sh --scenario image-pane
	@echo "$(COLOR_BLUE)▶ ...and two clients at different sizes on one split session...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh bash .shux/scripts/gui_terminal_two_clients.sh
	@echo "$(COLOR_BLUE)▶ ...and pictures cropped and restored by a horizontal scroll...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh bash .shux/scripts/gui_terminal_image_crop.sh
	@echo "$(COLOR_GREEN)✓ GUI-terminal rig passed$(COLOR_RESET)"

.PHONY: test-vt-dec-special-graphics
test-vt-dec-special-graphics: release ## Drive DEC special graphics visual/pixel automation
	@echo "$(COLOR_BLUE)▶ Running VT DEC special graphics automation...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh .shux/scripts/dec_special_graphics_check.sh
	@echo "$(COLOR_GREEN)✓ VT DEC special graphics automation passed$(COLOR_RESET)"

.PHONY: test-vt-tab-stops
test-vt-tab-stops: release ## Drive mutable tab-stop visual/pixel automation
	@echo "$(COLOR_BLUE)▶ Running VT tab-stop automation...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh .shux/scripts/tab_stops_check.sh
	@echo "$(COLOR_GREEN)✓ VT tab-stop automation passed$(COLOR_RESET)"

.PHONY: test-vt-origin-mode
test-vt-origin-mode: release ## Drive origin-mode scroll-region visual/pixel automation
	@echo "$(COLOR_BLUE)▶ Running VT origin-mode automation...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh .shux/scripts/origin_mode_check.sh
	@echo "$(COLOR_GREEN)✓ VT origin-mode automation passed$(COLOR_RESET)"

.PHONY: test-vt-dirty-regions
test-vt-dirty-regions: release ## Drive dirty-region tracking evidence, performance, and pixel automation
	@echo "$(COLOR_BLUE)▶ Running VT dirty-region automation...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh .shux/scripts/dirty_region_check.sh
	@echo "$(COLOR_GREEN)✓ VT dirty-region automation passed$(COLOR_RESET)"

.PHONY: reap
reap: ## Stop shux daemons from this checkout left behind by an interrupted run
	@.shux/scripts/reap_daemons.sh

.PHONY: prune
prune: python-ready ## Report regenerable disk use (idle worktrees' builds, caches, stale scratch, dead runtime dirs); APPLY=1 removes it
	@bash scripts/prune.sh $(if $(filter 1,$(APPLY)),--apply)

.PHONY: disk-check
disk-check: ## Warn, never fail, when free disk is below SHUX_DISK_MIN_GIB (default 40); HOOK=session|stop for Claude Code hooks
	@bash scripts/disk-check.sh $(if $(HOOK),--hook $(HOOK))

.PHONY: check-prune check-prune-env
# PRUNE_BASH=/bin/bash runs both under macOS's Bash 3.2, as CI's macOS job does.
PRUNE_BASH ?= bash
check-prune: ## Prove make prune keeps dirty/unpushed/in-use trees and removes the safe set; prove disk-check warns (PRUNE_BASH)
	@$(PRUNE_BASH) scripts/disk-check-selftest.sh
	@$(MAKE) --no-print-directory check-prune-env

check-prune-env: python-ready ## Run the prune self-test with a local decoy for inherited Git push configuration
	@bash scripts/check-prune-git-env.sh $(PRUNE_BASH)

.PHONY: test-conductor
test-conductor: build ## Conductor reads program status where a pane reports it, and scrapes only where it does not
	@.shux/scripts/no_leak_guard.sh bash .shux/scripts/conductor_status_check.sh

.PHONY: test-shux-leak-guard
test-shux-leak-guard: release ## Verify shux automation leak guard catches and kills orphan daemons
	@echo "$(COLOR_BLUE)▶ Running shux leak-guard self-test...$(COLOR_RESET)"
	@.shux/scripts/proc_scope_selftest.sh
	@.shux/scripts/leak_guard_selftest.sh
	@echo "$(COLOR_GREEN)✓ Shux leak-guard self-test passed$(COLOR_RESET)"

.PHONY: test-agent-review-guard
test-agent-review-guard: python-ready ## Verify external reviewer guard kills timed-out process trees
	@echo "$(COLOR_BLUE)▶ Running agent review guard self-test...$(COLOR_RESET)"
	@.shux/scripts/agent_review_guard_selftest.sh
	@echo "$(COLOR_GREEN)✓ Agent review guard self-test passed$(COLOR_RESET)"

.PHONY: test-vt-grapheme-performance
test-vt-grapheme-performance: ## Measure grapheme storage performance on ASCII VT path
	@echo "$(COLOR_BLUE)▶ Measuring VT grapheme storage performance...$(COLOR_RESET)"
	@.shux/scripts/grapheme_perf_check.sh
	@echo "$(COLOR_GREEN)✓ VT grapheme storage performance passed$(COLOR_RESET)"

.PHONY: promote-vt-corpus-baselines
promote-vt-corpus-baselines: ## Promote current VT corpus output into committed goldens for review
	@echo "$(COLOR_BLUE)▶ Promoting VT corpus baselines...$(COLOR_RESET)"
	@.shux/scripts/vt_corpus_promote.sh
	@echo "$(COLOR_GREEN)✓ VT corpus baselines promoted$(COLOR_RESET)"

.PHONY: record-vt-corpus
record-vt-corpus: release ## Record installed rich TUIs into .shux/out/073-vt-corpus/recordings
	@echo "$(COLOR_BLUE)▶ Recording VT corpus rich-TUI streams...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh .shux/scripts/vt_corpus_record.sh
	@echo "$(COLOR_GREEN)✓ VT corpus rich-TUI recording pass completed$(COLOR_RESET)"

.PHONY: test-ui
test-ui: nextest-ready ## Run focused UI/rendering tests; optionally pass FILTER=<test-name>
	@echo "$(COLOR_BLUE)▶ Running UI/rendering tests...$(COLOR_RESET)"
	@$(NEXTEST_RUN) -p shux-ui --lib $(FILTER)
	@echo "$(COLOR_GREEN)✓ UI/rendering tests passed$(COLOR_RESET)"

.PHONY: test-attach-color
test-attach-color: release ## Verify attach preserves pane colors even when daemon inherits NO_COLOR
	@echo "$(COLOR_BLUE)▶ Running attach color regression check...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh .shux/scripts/issue_69_attach_color_check.sh
	@echo "$(COLOR_GREEN)✓ Attach color regression check passed$(COLOR_RESET)"

.PHONY: test-lossless-record
test-lossless-record: release ## Verify lossless pane recording with real PTY/TUI tools
	@echo "$(COLOR_BLUE)▶ Running lossless pane record regression check...$(COLOR_RESET)"
	@.shux/scripts/no_leak_guard.sh .shux/scripts/issue_70_lossless_record_check.sh
	@echo "$(COLOR_GREEN)✓ Lossless pane record regression check passed$(COLOR_RESET)"

.PHONY: test-copy-mode
test-copy-mode: nextest-ready ## Run focused copy-mode and copy-overlay tests
	@echo "$(COLOR_BLUE)▶ Running copy-mode tests...$(COLOR_RESET)"
	@$(NEXTEST_RUN) -p shux-ui --lib copy_mode
	@$(NEXTEST_RUN) -p shux-ui --lib compositor::tests::test_compositor_does_not_churn_cursor_when_idle
	@$(NEXTEST_RUN) -p shux-ui --lib compositor::tests::test_compositor_moves_cursor_without_hide_show_when_only_cursor_changes
	@$(NEXTEST_RUN) -p shux --bin shux attach::tests::
	@echo "$(COLOR_GREEN)✓ Copy-mode tests passed$(COLOR_RESET)"

.PHONY: test-doc
test-doc: rust-ready ## Run doc tests
	@echo "$(COLOR_BLUE)▶ Running doc tests...$(COLOR_RESET)"
	@"$(CARGO)" test --workspace --doc
	@echo "$(COLOR_GREEN)✓ Doc tests passed$(COLOR_RESET)"

.PHONY: test-coverage
test-coverage: nextest-ready $(CHECK_BIN)/cargo-llvm-cov ## Run tests with coverage report
	@echo "$(COLOR_BLUE)▶ Running tests with coverage...$(COLOR_RESET)"
	@mkdir -p $(COVERAGE_DIR)
	@.shux/scripts/no_leak_guard.sh "$(CARGO)" llvm-cov nextest --workspace --failure-mode all --lcov --output-path $(COVERAGE_DIR)/lcov.info
	@echo "$(COLOR_GREEN)✓ Coverage report: $(COVERAGE_DIR)/lcov.info$(COLOR_RESET)"

.PHONY: bench
bench: ## Show which benchmarks actually exist (there are no cargo #[bench] targets)
	@echo "$(COLOR_YELLOW)No [[bench]] targets, no benches/ directory, no criterion dependency.$(COLOR_RESET)"
	@echo ""
	@echo "This target used to run 'cargo bench --workspace', which compiled the"
	@echo "entire workspace in the bench profile and then ran zero benchmarks."
	@echo ""
	@echo "The real ones:"
	@echo "  make bench-test-suite   hyperfine A/B of the test suite (issue #130)"
	@echo "  make bench-lens-gate    lens capture/compare/render throughput"
	@echo "  make bench-latency      key-to-screen times while other panes print, beside tmux"
	@echo "  make bench-baseline     M0 binary-size + suite baseline"

.PHONY: bench-latency
bench-latency: release python-ready ## Key-to-screen times while other panes print, beside tmux (quiet machine, ~6 min; BASE=<another shux binary>, LATENCY_ARGS='flood --keys 50')
	$(LOADED_RUN) -- .shux/scripts/no_leak_guard.sh uv run --script scripts/bench-latency.py \
		$(if $(BASE),--build "base=$(BASE)") --build "shux=$(CURDIR)/target/release/$(BINARY_NAME)" $(LATENCY_ARGS)

.PHONY: bench-baseline
bench-baseline: ## Record M0 performance baseline
	@./scripts/bench-baseline.sh

.PHONY: dogfood-human-copy
dogfood-human-copy: build ## Run copy-mode human dogfood regression
	@.shux/scripts/no_leak_guard.sh bash .shux/scripts/human_copy_mode_check.sh

.PHONY: spike-libghostty-build
spike-libghostty-build: ## Build the isolated libghostty-vt spike using Homebrew zig@0.15
	@echo "$(COLOR_BLUE)▶ Building libghostty-vt spike...$(COLOR_RESET)"
	@test -x "$(LIBGHOSTTY_SPIKE_BREW_ZIG015_BIN)/zig" || { echo "$(COLOR_RED)zig@0.15 not found. Run: brew install zig@0.15$(COLOR_RESET)"; exit 1; }
	@PATH="$(LIBGHOSTTY_SPIKE_BREW_ZIG015_BIN):$$PATH" CARGO_NET_GIT_FETCH_WITH_CLI=true cargo build --manifest-path spikes/libghostty-vt-eval/Cargo.toml
	@echo "$(COLOR_GREEN)✓ libghostty-vt spike built$(COLOR_RESET)"

.PHONY: spike-libghostty-test
spike-libghostty-test: ## Run the isolated libghostty-vt spike tests using Homebrew zig@0.15
	@echo "$(COLOR_BLUE)▶ Running libghostty-vt spike tests...$(COLOR_RESET)"
	@test -x "$(LIBGHOSTTY_SPIKE_BREW_ZIG015_BIN)/zig" || { echo "$(COLOR_RED)zig@0.15 not found. Run: brew install zig@0.15$(COLOR_RESET)"; exit 1; }
	@PATH="$(LIBGHOSTTY_SPIKE_BREW_ZIG015_BIN):$$PATH" CARGO_NET_GIT_FETCH_WITH_CLI=true cargo test --manifest-path spikes/libghostty-vt-eval/Cargo.toml -- --test-threads=1
	@echo "$(COLOR_GREEN)✓ libghostty-vt spike tests passed$(COLOR_RESET)"

.PHONY: spike-libghostty-compare
spike-libghostty-compare: ## Generate shux-vt vs libghostty-vt visual A/B comparisons
	@echo "$(COLOR_BLUE)▶ Generating libghostty-vt replacement comparisons...$(COLOR_RESET)"
	@test -x "$(LIBGHOSTTY_SPIKE_BREW_ZIG015_BIN)/zig" || { echo "$(COLOR_RED)zig@0.15 not found. Run: brew install zig@0.15$(COLOR_RESET)"; exit 1; }
	@PATH="$(LIBGHOSTTY_SPIKE_BREW_ZIG015_BIN):$$PATH" CARGO_NET_GIT_FETCH_WITH_CLI=true cargo run --manifest-path spikes/libghostty-vt-eval/Cargo.toml --bin compare --
	@echo "$(COLOR_GREEN)✓ libghostty-vt replacement comparisons generated$(COLOR_RESET)"

.PHONY: spike-libghostty-record-tuis
spike-libghostty-record-tuis: release ## Record installed rich TUIs as raw PTY fixtures for the libghostty-vt spike
	@echo "$(COLOR_BLUE)▶ Recording rich TUI PTY fixtures...$(COLOR_RESET)"
	@bash spikes/libghostty-vt-eval/scripts/record-rich-tuis.sh
	@echo "$(COLOR_GREEN)✓ rich TUI PTY fixtures recorded$(COLOR_RESET)"

.PHONY: spike-libghostty-compare-tuis
spike-libghostty-compare-tuis: ## Replay recorded rich TUI fixtures through shux-vt and libghostty-vt
	@echo "$(COLOR_BLUE)▶ Comparing recorded rich TUI PTY fixtures...$(COLOR_RESET)"
	@test -x "$(LIBGHOSTTY_SPIKE_BREW_ZIG015_BIN)/zig" || { echo "$(COLOR_RED)zig@0.15 not found. Run: brew install zig@0.15$(COLOR_RESET)"; exit 1; }
	@recordings=".shux/out/libghostty-vt-replacement/recordings/recordings.txt"; \
	if [ ! -s "$$recordings" ]; then echo "$(COLOR_RED)missing $$recordings; run make spike-libghostty-record-tuis$(COLOR_RESET)"; exit 1; fi; \
	args=""; \
	while IFS= read -r rec; do args="$$args --recording $$rec"; done < "$$recordings"; \
	PATH="$(LIBGHOSTTY_SPIKE_BREW_ZIG015_BIN):$$PATH" CARGO_NET_GIT_FETCH_WITH_CLI=true cargo run --manifest-path spikes/libghostty-vt-eval/Cargo.toml --bin compare -- $$args
	@echo "$(COLOR_GREEN)✓ recorded rich TUI comparisons generated$(COLOR_RESET)"

.PHONY: spike-libghostty-fmt
spike-libghostty-fmt: ## Format the isolated libghostty-vt spike crate
	@echo "$(COLOR_BLUE)▶ Formatting libghostty-vt spike...$(COLOR_RESET)"
	@"$(CARGO)" fmt --manifest-path spikes/libghostty-vt-eval/Cargo.toml
	@echo "$(COLOR_GREEN)✓ libghostty-vt spike formatted$(COLOR_RESET)"

.PHONY: spike-libghostty-build-zig015
spike-libghostty-build-zig015: ## Build the spike using Homebrew zig@0.15
	@echo "$(COLOR_BLUE)▶ Building libghostty-vt spike with Homebrew Zig $(LIBGHOSTTY_SPIKE_ZIG_VERSION)...$(COLOR_RESET)"
	@test -x "$(LIBGHOSTTY_SPIKE_BREW_ZIG015_BIN)/zig" || { echo "$(COLOR_RED)zig@0.15 not found. Run: brew install zig@0.15$(COLOR_RESET)"; exit 1; }
	@PATH="$(LIBGHOSTTY_SPIKE_BREW_ZIG015_BIN):$$PATH" CARGO_NET_GIT_FETCH_WITH_CLI=true cargo build --manifest-path spikes/libghostty-vt-eval/Cargo.toml
	@echo "$(COLOR_GREEN)✓ libghostty-vt spike built with Homebrew Zig $(LIBGHOSTTY_SPIKE_ZIG_VERSION)$(COLOR_RESET)"

.PHONY: spike-libghostty-test-zig015
spike-libghostty-test-zig015: ## Run spike tests using Homebrew zig@0.15
	@echo "$(COLOR_BLUE)▶ Running libghostty-vt spike tests with Homebrew Zig $(LIBGHOSTTY_SPIKE_ZIG_VERSION)...$(COLOR_RESET)"
	@test -x "$(LIBGHOSTTY_SPIKE_BREW_ZIG015_BIN)/zig" || { echo "$(COLOR_RED)zig@0.15 not found. Run: brew install zig@0.15$(COLOR_RESET)"; exit 1; }
	@PATH="$(LIBGHOSTTY_SPIKE_BREW_ZIG015_BIN):$$PATH" CARGO_NET_GIT_FETCH_WITH_CLI=true cargo test --manifest-path spikes/libghostty-vt-eval/Cargo.toml -- --test-threads=1
	@echo "$(COLOR_GREEN)✓ libghostty-vt spike tests passed with Homebrew Zig $(LIBGHOSTTY_SPIKE_ZIG_VERSION)$(COLOR_RESET)"

.PHONY: spike-libghostty-build-zig015-macos-target
spike-libghostty-build-zig015-macos-target: spike-libghostty-zig ## Build the spike with Zig 0.15.x and an explicit macOS Zig target
	@echo "$(COLOR_BLUE)▶ Building libghostty-vt spike with explicit Zig macOS target...$(COLOR_RESET)"
	@chmod +x spikes/libghostty-vt-eval/scripts/zig-macos-target-wrapper.sh
	@mkdir -p .local/tools/libghostty-zig-wrapper
	@ln -sf "$(CURDIR)/spikes/libghostty-vt-eval/scripts/zig-macos-target-wrapper.sh" .local/tools/libghostty-zig-wrapper/zig
	@PATH="$(CURDIR)/.local/tools/libghostty-zig-wrapper:$$PATH" SHUX_LIBGHOSTTY_REAL_ZIG="$(CURDIR)/$(LIBGHOSTTY_SPIKE_ZIG_DIR)/zig" CARGO_NET_GIT_FETCH_WITH_CLI=true cargo build --manifest-path spikes/libghostty-vt-eval/Cargo.toml
	@echo "$(COLOR_GREEN)✓ libghostty-vt spike built with explicit Zig macOS target$(COLOR_RESET)"

.PHONY: spike-libghostty-zig
spike-libghostty-zig: ## Install spike-local Zig 0.15.2 under .local/tools
	@if [ ! -x "$(LIBGHOSTTY_SPIKE_ZIG_DIR)/zig" ]; then \
		echo "$(COLOR_BLUE)▶ Installing Zig $(LIBGHOSTTY_SPIKE_ZIG_VERSION) for libghostty spike...$(COLOR_RESET)"; \
		mkdir -p .local/tools; \
		curl -fsSL "$(LIBGHOSTTY_SPIKE_ZIG_URL)" -o ".local/tools/$(LIBGHOSTTY_SPIKE_ZIG_PKG).tar.xz"; \
		tar -xJf ".local/tools/$(LIBGHOSTTY_SPIKE_ZIG_PKG).tar.xz" -C .local/tools; \
		rm -rf "$(LIBGHOSTTY_SPIKE_ZIG_DIR)"; \
		mv ".local/tools/$(LIBGHOSTTY_SPIKE_ZIG_PKG)" "$(LIBGHOSTTY_SPIKE_ZIG_DIR)"; \
		rm ".local/tools/$(LIBGHOSTTY_SPIKE_ZIG_PKG).tar.xz"; \
	fi

# ══════════════════════════════════════════════════════════════════════════════
# Lens (separate red-suite lane — PRD §12/§13/§16)
# ══════════════════════════════════════════════════════════════════════════════

# The lens integration suites run in `make test` like every other suite; the targets below
# run one lane on its own, serially under the leak guard. Every suite
# is the SAME nextest invocation — the only variance is the test set, whether a real daemon is
# spawned (→ leak guard + serial `-j 1`), and a couple of extra flags — so that invocation lives
# in ONE place. Adding a suite is a two-line target; the recipe never repeats.
#
#   $(call lens_run,BANNER,--test A [--test B…],[EXTRA FLAGS],[COLOUR])   daemon-backed (guarded)
#   $(call lens_run_pure,BANNER,--test A,[EXTRA FLAGS])                   pure (no daemon)
#
# BANNER must not contain a comma (GNU Make splits $(call) args on commas).
NEXTEST := "$(abspath $(CHECK_BIN)/cargo-nextest)" nextest run -p shux --no-fail-fast
define lens_run
@echo "$(if $(4),$(4),$(COLOR_BLUE))▶ $(1)...$(COLOR_RESET)"
@.shux/scripts/no_leak_guard.sh $(NEXTEST) -j 1 $(3) $(2)
endef
define lens_run_pure
@echo "$(COLOR_BLUE)▶ $(1)...$(COLOR_RESET)"
@$(NEXTEST) $(3) $(2)
endef

LENS_TESTS := --test lens_fixtures_smoke --test lens_glance --test lens_revision \
	--test lens_settle --test lens_diff --test lens_run --test lens_loop

.PHONY: test-lens
test-lens: nextest-ready ## Run the lens synthetic red suite (§12) serially under the leak guard
	$(call lens_run,Running lens red suite (§12),$(LENS_TESTS))

.PHONY: test-lens-settle-hardening
test-lens-settle-hardening: nextest-ready ## Run the task-083 pane.wait_settled hold-ms/stable-frames suite serially under the leak guard
	$(call lens_run,Running lens settle-hardening suite (task 083),--test lens_settle_hardening)

# --no-capture so the loud skip notice (§13) is visible when nidhi/vivecaka are absent (nextest
# otherwise captures the stderr of passing/skipping tests).
.PHONY: test-lens-t
test-lens-t: nextest-ready ## Run the lens T-tier real-TUI suite (§13; loud-skips absent binaries)
	$(call lens_run,Running lens T-tier suite (§13),--test lens_ttier,--no-capture)

.PHONY: test-lens-diff-concurrency
test-lens-diff-concurrency: nextest-ready ## Run the P4 diff concurrent-reader integration test (§7.4 council D2)
	$(call lens_run,Running lens P4 diff concurrency test (§7.4),--test diff_concurrent_readers)

.PHONY: test-lens-scratch-reap
test-lens-scratch-reap: nextest-ready ## Run the P5 scratch reap signal-order test (LENS-R-042, codex B3)
	$(call lens_run,Running lens P5 scratch reap-order test (§8),--test scratch_reap_order)

.PHONY: test-lens-gate
test-lens-gate: nextest-ready ## Run the lens-gate GREEN dogfood suite (task 078; capture on real shux TUIs + cross-path PNG) serially under the leak guard
	$(call lens_run,Running lens-gate dogfood suite (task 078),--test lens_gate_capture)

.PHONY: check-attention-gate
check-attention-gate: ## attention-gate.sh never runs a binary it finds in its /tmp root, and refuses a symlinked one
	@bash scripts/attention-gate-selftest.sh

.PHONY: test-attention-gate
test-attention-gate: build check-attention-gate ## The attention screen's lens-gate goldens at 80/120/200 and four theme states, over two fixture daemons (UPDATE=1 blesses)
	@UPDATE=$(UPDATE) scripts/attention-gate.sh target/debug/shux

.PHONY: test-lens-gate-comparator
test-lens-gate-comparator: nextest-ready ## Run the task-079 comparator suite (parity corpus + divergence fixtures + OSC-4 daemon isolation) serially under the leak guard
	$(call lens_run,Running lens-gate comparator suite (task 079),--test lens_gate_parity --test lens_gate_divergence --test diff_palette_isolation)

.PHONY: test-lens-gate-compare
test-lens-gate-compare: nextest-ready ## Run the task-080 golden-compare suite (3 tiers + fingerprint + mask invariance + divergence pixel proofs; PURE, CI-run)
	$(call lens_run_pure,Running lens-gate golden-compare suite (task 080),--test lens_gate_compare)

.PHONY: test-lens-gate-glance-cells
test-lens-gate-glance-cells: nextest-ready ## Run the task-080 daemon-backed `pane.glance --cells` emission suite serially under the leak guard
	$(call lens_run,Running lens-gate glance --cells emission suite (task 080),--test lens_gate_glance_cells)

.PHONY: bench-lens-gate
# opt-level 2 explicitly: `[profile.test]` is 0 so ordinary tests compile fast,
# but this target measures throughput and its numbers are compared against the
# task-080 baseline. An unoptimised build would make them incomparable.
bench-lens-gate: nextest-ready ## Record task-080 capture/compare/render throughput at 10/100/1000 frames (no daemon; prints numbers)
	@CARGO_PROFILE_TEST_OPT_LEVEL=2 SHUX_LENS_BENCH_FULL=1 $(MAKE) --no-print-directory lens-gate-bench-run

.PHONY: lens-gate-bench-run
lens-gate-bench-run:
	$(call lens_run_pure,Recording lens-gate throughput (task 080 §6),--test lens_gate_bench,--no-capture --ignore-default-filter)

.PHONY: test-lens-soak
test-lens-soak: nextest-ready ## Run s2: the lens settle 100 times on one daemon (out of make test; nextest default-filter)
	@$(LOADED_RUN) -- .shux/scripts/no_leak_guard.sh $(NEXTEST) -j 1 --test lens_settle \
		--ignore-default-filter -E 'test(=s2_settle_flake_gate_100x)'

.PHONY: test-lens-gate-run
test-lens-gate-run: nextest-ready ## Run the task-081 scenario-runner suite (drives real fixture TUIs via `shux lens gate`) serially under the leak guard
	$(call lens_run,Running lens-gate scenario-runner suite (task 081),--test lens_gate_run)

.PHONY: test-lens-gate-verdict
test-lens-gate-verdict: nextest-ready ## Run the task-082 verdict/report/xfail/bless/init suite (drives `shux lens gate` end-to-end) serially under the leak guard
	$(call lens_run,Running lens-gate verdict suite (task 082),--test lens_gate_verdict)

.PHONY: test-lens-gate-settle
test-lens-gate-settle: nextest-ready ## Run the task-083 settle-hardening + cast gate suite (drives `shux lens gate` end-to-end) serially under the leak guard
	$(call lens_run,Running lens-gate settle+cast suite (task 083),--test lens_gate_settle)

.PHONY: test-gauntlet-seed
test-gauntlet-seed: ## Seed one task-084 gauntlet cell: make test-gauntlet-seed AGENT=codex CR=cr-b
	@.shux/scripts/laghudarshi_gate_gauntlet.sh seed "$(AGENT)" "$(CR)"

.PHONY: test-gauntlet-run
test-gauntlet-run: ## Drive one cold agent through a seeded cell: make test-gauntlet-run AGENT=codex CR=cr-b
	@.shux/scripts/laghudarshi_gate_agent.sh "$(AGENT)" "$(CR)" $(if $(TIMEOUT),$(TIMEOUT),1800)

.PHONY: test-gauntlet-verify
test-gauntlet-verify: ## Verify one cell from supervisor-observed state: make test-gauntlet-verify AGENT=codex CR=cr-b
	@.shux/scripts/laghudarshi_gate_gauntlet.sh verify "$(AGENT)" "$(CR)"

.PHONY: test-gauntlet-all
test-gauntlet-all: ## Run the whole task-084 gauntlet SERIALLY (6 cells; long). Override with CELLS="codex:cr-b …"
	@.shux/scripts/laghudarshi_gate_all.sh $(if $(CELLS),$(CELLS),codex:cr-b codex:cr-a claude:cr-b claude:cr-a agy:cr-b agy:cr-a)

.PHONY: check-lens-frozen
.PHONY: check-fuzz-lock
check-fuzz-lock: rust-ready ## fuzz/Cargo.lock records the workspace crates at the workspace version
	@bash scripts/sync-fuzz-lock.sh --check

.PHONY: sync-fuzz-lock
sync-fuzz-lock: ## Bring fuzz/Cargo.lock in step with the workspace (after adding a crate or dependency)
	@bash scripts/sync-fuzz-lock.sh

check-lens-frozen: ## Enforce the lens frozen-path test-integrity trailer (§16.2)
	@bash scripts/check-lens-frozen.sh "$(MSG)"

# ══════════════════════════════════════════════════════════════════════════════
# Code Quality
# ══════════════════════════════════════════════════════════════════════════════

.PHONY: clippy
clippy: rust-ready ## Run clippy linter
	@echo "$(COLOR_BLUE)▶ Running clippy...$(COLOR_RESET)"
	@# CLIPPY_CONF_DIR: clippy reads the NEAREST clippy.toml and does not merge,
	@# so a crate-local one would silently drop the root's sleep ban.
	@CLIPPY_CONF_DIR="$(CURDIR)" "$(CARGO)" clippy --workspace --all-targets -- -D warnings
	@echo "$(COLOR_GREEN)✓ Clippy passed$(COLOR_RESET)"

.PHONY: clippy-beta
clippy-beta: ## Run clippy on the beta toolchain, as CI's advisory job does (needs: rustup toolchain install beta -c clippy)
	@echo "$(COLOR_BLUE)▶ Running clippy (+beta)...$(COLOR_RESET)"
	@CLIPPY_CONF_DIR="$(CURDIR)" "$(CARGO)" +beta clippy --workspace --all-targets -- -D warnings
	@echo "$(COLOR_GREEN)✓ Clippy (beta) passed$(COLOR_RESET)"

.PHONY: fmt-check
fmt-check: rust-ready ## Check formatting (no changes)
	@echo "$(COLOR_BLUE)▶ Checking formatting...$(COLOR_RESET)"
	@"$(CARGO)" fmt --all -- --check
	@echo "$(COLOR_GREEN)✓ Formatting OK$(COLOR_RESET)"

.PHONY: lint
lint: clippy fmt-check ## Run clippy + rustfmt check

.PHONY: fmt
fmt: rust-ready ## Format all code
	@echo "$(COLOR_BLUE)▶ Formatting code...$(COLOR_RESET)"
	@"$(CARGO)" fmt --all
	@echo "$(COLOR_GREEN)✓ Formatting complete$(COLOR_RESET)"

.PHONY: check-after-hygiene
check-after-hygiene: check-ci-job $(MACOS_CLIPPY) test check-build-rerun check-test-groups check-test-opt-out check-test-inventory test-shux-leak-guard test-agent-review-guard check-tui-qa check-gate-docs check-skill-docs check-lens-frozen check-no-bin-mods check-vt-corpus-scratch check-fuzz-lock check-loaded-runs test-frame-integrity

.PHONY: pre-push
pre-push: python-ready ## Hold the machine test lock across the full pre-push suite
	@$(RULE_CHECK) push-refs
	@env -u GIT_DIR -u GIT_WORK_TREE -u GIT_INDEX_FILE -u GIT_PREFIX -u GIT_COMMON_DIR \
		RULES_PRE_PUSH=1 NEXTEST_JOBS=$(NEXTEST_JOBS) $(LOADED_RUN) --pre-push -- $(MAKE) --no-print-directory \
		check-test-inventory check-loaded-runs check-ci-job check-vt-qa test test-doc deny SHORTCUT_HEAD=HEAD

.PHONY: check
check: hooks-check check-target-hygiene ## Run lint + test + process/QA guards locally
	@# A sub-make, not more prerequisites: under -j siblings start together, and
	@# nothing may build before the hygiene guard has passed.
	@$(MAKE) --no-print-directory check-after-hygiene
	@echo ""
	@echo "$(COLOR_GREEN)$(COLOR_BOLD)✓ All checks passed!$(COLOR_RESET)"
	@echo ""

.PHONY: ci
ci: check-ci-job $(MACOS_CLIPPY) test check-test-groups check-test-inventory test-doc test-shux-leak-guard test-agent-review-guard check-tui-qa check-gate-docs check-skill-docs check-no-bin-mods check-vt-corpus-scratch check-fuzz-lock test-frame-integrity ## Run the CI pipeline locally (lint + full test + doc tests + process/QA guards)
	@echo ""
	@echo "$(COLOR_GREEN)$(COLOR_BOLD)✓ CI pipeline passed!$(COLOR_RESET)"
	@echo ""

.PHONY: ci-strict
ci-strict: tools-pin-check fmt-check clippy nextest-ready ## Format, lint, build and run library tests on the pinned toolchain
	@"$(CARGO)" build --workspace --all-targets
	@$(NEXTEST_RUN) --workspace --lib
	@echo "$(COLOR_GREEN)$(COLOR_BOLD)✓ ci-strict passed against $$(rustc --version)$(COLOR_RESET)"
	@echo ""

.PHONY: deny-ready
deny-ready: $(CHECK_BIN)/cargo-deny

.PHONY: deny
deny: deny-ready ## Run license/advisory audit (strict)
	@echo "$(COLOR_BLUE)▶ Running cargo-deny...$(COLOR_RESET)"
	@"$(CHECK_BIN)/cargo-deny" --log-level warn --manifest-path ./Cargo.toml --all-features check
	@echo "$(COLOR_GREEN)✓ Audit passed$(COLOR_RESET)"

.PHONY: update-dep
update-dep: ## Move one dependency to its newest semver-compatible release in Cargo.lock (and fuzz/Cargo.lock): PKG=<crate>
	@test -n "$(PKG)" || { echo "update-dep: PKG=<crate> is required" >&2; exit 2; }
	"$(CARGO)" update -p $(PKG)
	"$(CARGO)" update --manifest-path fuzz/Cargo.toml -p $(PKG)

.PHONY: deny-soft
deny-soft: deny-ready ## Run license/advisory audit (non-blocking)
	@echo "$(COLOR_BLUE)▶ Running cargo-deny (advisory)...$(COLOR_RESET)"
	@"$(CHECK_BIN)/cargo-deny" check 2>/dev/null || true

.PHONY: check-vt-qa
check-vt-qa: python-ready ## Require SOLID QA evidence from any diff that touches VT rendering
	@bash scripts/check-vt-qa-selftest.sh
	@bash scripts/check-vt-qa.sh
	@bash scripts/check-vt-fixtures.sh

.PHONY: check-vt-qa-pregate
check-vt-qa-pregate: python-ready ## Run the VT QA evidence + governance checks that need no gate report (before a gate agent starts)
	@VT_QA_STAGE=pregate bash scripts/check-vt-qa.sh

.PHONY: check-build-rerun
check-build-rerun: rust-ready ## A build with nothing changed compiles nothing (build-script rerun paths are stable, worktrees included)
	@bash scripts/check-build-rerun.sh

.PHONY: vt-neutrality
vt-neutrality: python-ready ## Prove a diff moves no VT cell/pixel: BASE=<merge-base sha> [SCOPE=<qa scope>] (corpus, live rich-TUI A/B, colour probe, fuzz, leaks)
	@BASE="$(BASE)" SCOPE="$(SCOPE)" .shux/scripts/no_leak_guard.sh bash scripts/vt-neutrality.sh

.PHONY: check-test-sleeps
check-test-sleeps: ## No raw sleeps in crates/*/tests, no waivers of the sleep ban (the hook's check; clippy covers the rest)
	@bash scripts/check-test-sleeps-selftest.sh
	@bash scripts/check-test-sleeps.sh

.PHONY: check-test-timing
check-test-timing: $(CHECK_BIN)/ast-grep ## Check test timing and production process-exit loops with ast-grep
	@bash scripts/check-test-timing-selftest.sh && bash scripts/check-test-timing.sh

.PHONY: check-test-ignores
check-test-ignores: ## Every #[ignore] names an open issue ("see #N") or is a "generator:"; issue state read with gh
	@bash scripts/check-test-ignores-selftest.sh
	@bash scripts/check-test-ignores.sh

.PHONY: check-test-shortcuts
check-test-shortcuts: python-ready ## Reject test shortcuts added since the merge base (BASE_REF, SHORTCUT_HEAD)
	@"$(abspath $(CHECK_BIN)/uv)" run --script scripts/check-test-shortcuts.py --base "$(or $(BASE_REF),origin/main)" $(if $(SHORTCUT_HEAD),--head "$(SHORTCUT_HEAD)") $(if $(SHORTCUT_PRE_PUSH),--pre-push) $(if $(SHORTCUT_HOOK),--hook,--self-test)

.PHONY: flake-gate-selftest
flake-gate-selftest: $(CHECK_BIN)/ast-grep ## Prove the flake gate selects, tiers and counts what it says (stub cargo; no build)
	@bash scripts/flake-gate-selftest.sh && bash scripts/test-stress-selftest.sh

.PHONY: check-loaded-runs
check-loaded-runs: python-ready ## Reject unguarded stress and suite repetitions; test the machine lock and the nightly flake search
	@"$(abspath $(CHECK_BIN)/python3)" scripts/check-loaded-runs.py
	@"$(abspath $(CHECK_BIN)/python3)" scripts/test-loaded-run.py
	@"$(abspath $(CHECK_BIN)/python3)" scripts/test-nightly-flakes.py

.PHONY: flake-gate
flake-gate: python-ready ## Run the tests a branch adds or edits FLAKE_COUNT times, and those it reaches through helpers FLAKE_HELPER_COUNT times, under CPU load (BASE=<ref>, FLAKE_LOAD)
	@NEXTEST_JOBS=$(NEXTEST_JOBS) $(LOADED_RUN) --allow-nested --load FLAKE_LOAD -- bash -ec '\
		"$(MAKE_COMMAND)" --no-print-directory nextest-ready flake-gate-selftest; \
		exec .shux/scripts/no_leak_guard.sh bash scripts/flake-gate.sh'

.PHONY: flake-gate-proof
flake-gate-proof: nextest-ready $(CHECK_BIN)/ast-grep ## On real builds: per kind of change, the flake gate selects fewer tests than the per-module one and keeps the changed test (MODE=count|time)
	@NEXTEST_JOBS=$(NEXTEST_JOBS) .shux/scripts/no_leak_guard.sh bash .shux/scripts/flake_gate_proof.sh $(or $(MODE),count)

.PHONY: flake-gate-replay
flake-gate-replay: nextest-ready $(CHECK_BIN)/ast-grep ## Replay merged PRs through the old and the new flake gate (COMMITS="<sha>...", FLAKE_REPLAY_COUNT, FLAKE_REPLAY_TIME)
	@NEXTEST_JOBS=$(NEXTEST_JOBS) .shux/scripts/no_leak_guard.sh bash .shux/scripts/flake_gate_replay.sh $(COMMITS)

.PHONY: flake-gate-misses
flake-gate-misses: nextest-ready $(CHECK_BIN)/ast-grep ## Every flake the gate caught in CI (.shux/flake-gate-catches.txt) is still selected at its commit
	@bash .shux/scripts/flake_gate_misses.sh

.PHONY: shellcheck
shellcheck: $(CHECK_BIN)/shellcheck ## shellcheck every tracked shell script (the layer the guards live in)
	@bash scripts/check-shell.sh "$(abspath $(CHECK_BIN)/shellcheck)"

.PHONY: tools-pin-check
tools-pin-check: nextest-ready deny-ready $(CHECK_BIN)/ast-grep $(CHECK_BIN)/shellcheck
	@bash scripts/tools-pin.test.sh "$(abspath $(CHECK_BIN))" "$(RUSTUP_BIN)"
	@bash scripts/tool-recipes.test.sh

.PHONY: cargo-nextest-version
cargo-nextest-version:
	@"$(CARGO)" nextest --version

.PHONY: check-tools-path python-tools-path ast-grep-path lefthook-path
check-tools-path: nextest-ready
	@printf '%s\n' "$(abspath $(CHECK_BIN))"

python-tools-path: python-ready
	@printf '%s\n' "$(abspath $(CHECK_BIN))"

ast-grep-path: $(CHECK_BIN)/ast-grep
	@printf '%s\n' "$(abspath $(CHECK_BIN)/ast-grep)"

.PHONY: coverage-tools-path
coverage-tools-path: $(CHECK_BIN)/cargo-llvm-cov check-tools-path

lefthook-path: $(CHECK_BIN)/lefthook
	@printf '%s\n' "$(abspath $(CHECK_BIN)/lefthook)"

.PHONY: check-tui-qa
check-tui-qa: ## Verify tracked general TUI QA evidence manifests
	@bash scripts/check-tui-qa.sh

.PHONY: check-gate-docs
check-gate-docs: ## Verify the lens-gate skill reference matches the shipped CLI + THIRD-PARTY-NOTICES
	@bash scripts/check-gate-docs.sh

.PHONY: check-action-pins
# PINS_BASH=/bin/bash runs both under macOS's Bash 3.2, as CI's macOS job does.
PINS_BASH ?= bash
check-action-pins: ## Every third-party GitHub Action is pinned to a commit SHA (PINS_BASH)
	@$(PINS_BASH) scripts/check-action-pins-selftest.sh
	@$(PINS_BASH) scripts/check-action-pins.sh

.PHONY: check-no-bin-mods
check-no-bin-mods: ## Assert crates/shux/src/main.rs declares no modules (lib/bin double-compile)
	@bash scripts/check-no-bin-mods.sh

.PHONY: check-skill-docs
check-skill-docs: ## Verify agent-facing skill gotchas match shipped CLI shapes
	@bash scripts/check-skill-docs.sh

.PHONY: check-installer
check-installer: ## install.sh asks for the shux skill by name and fails loudly when it does not install
	@bash scripts/install-skill-selftest.sh

FUZZ_SECONDS ?= 60
FUZZ_PROGRAM_STATUS := program_status_decode program_status_table scanner_vs_vte vt_program_status_stream vt_command_capture

.PHONY: fuzz
fuzz: fuzz-program-status fuzz-attach-keys fuzz-pane-mouse fuzz-pane-record fuzz-workspace fuzz-history ## Run every libFuzzer target (FUZZ_SECONDS each, default 60)

.PHONY: fuzz-workspace
fuzz-workspace: ## Saved-workspace decoding: any bytes on disk are refused or restored whole (FUZZ_SECONDS)
	@bash scripts/fuzz.sh $(FUZZ_SECONDS) workspace_decode

.PHONY: fuzz-history
fuzz-history: ## Saved-scrollback decoding: any bytes on disk are refused, or seed a grid that saves back whole (FUZZ_SECONDS)
	@bash scripts/fuzz.sh $(FUZZ_SECONDS) history_decode

.PHONY: fuzz-pane-record
fuzz-pane-record: ## Recording lifecycle: overlapping starts, stops, faults, shutdown (FUZZ_SECONDS)
	@bash scripts/fuzz.sh $(FUZZ_SECONDS) pane_record_lifecycle

.PHONY: fuzz-attach-keys
fuzz-attach-keys: ## Terminal input read as keys, mouse and pastes, and keys put in the form a pane asked for (FUZZ_SECONDS)
	@bash scripts/fuzz.sh $(FUZZ_SECONDS) attach_keys

.PHONY: fuzz-pane-mouse
fuzz-pane-mouse: ## Mouse-to-grid-cell mapping against the live compositor (FUZZ_SECONDS)
	@bash scripts/fuzz.sh $(FUZZ_SECONDS) pane_grid_cell

.PHONY: fuzz-command-capture
fuzz-command-capture: ## OSC 133 command capture: boundaries, output, screen record vs chunking (FUZZ_SECONDS)
	@bash scripts/fuzz.sh $(FUZZ_SECONDS) vt_command_capture

.PHONY: fuzz-program-status
fuzz-program-status: ## OSC 7501 libFuzzer targets in fuzz/ (FUZZ_SECONDS each)
	@bash scripts/fuzz.sh $(FUZZ_SECONDS) $(FUZZ_PROGRAM_STATUS)

.PHONY: setup
setup: ## Run full dev environment setup
	@echo "$(COLOR_BLUE)▶ Running dev setup...$(COLOR_RESET)"
	@bash scripts/setup-dev.sh
	@echo "$(COLOR_GREEN)✓ Dev environment ready$(COLOR_RESET)"

.PHONY: hooks
hooks: ## Install lefthook git hooks
	@bash scripts/ensure-hooks.sh --install

.PHONY: hooks-check
hooks-check: ## Fail if this checkout has no git hooks installed
	@bash scripts/ensure-hooks.sh --check

.PHONY: hooks-run
hooks-run: ## Run pre-commit hook manually
	@echo "$(COLOR_BLUE)▶ Running pre-commit hook...$(COLOR_RESET)"
	@bash scripts/run-lefthook.sh run pre-commit

.PHONY: doc
doc: rust-ready ## Build documentation
	@echo "$(COLOR_BLUE)▶ Building docs...$(COLOR_RESET)"
	@"$(CARGO)" doc --workspace --no-deps --document-private-items
	@echo "$(COLOR_GREEN)✓ Docs built: target/doc/$(COLOR_RESET)"

.PHONY: clean
clean: ## Clean build artifacts
	@echo "$(COLOR_BLUE)▶ Cleaning...$(COLOR_RESET)"
	@bash scripts/check-target-hygiene.sh --clean
	@rm -rf $(COVERAGE_DIR) lcov.info artifacts staging
	@echo "$(COLOR_GREEN)✓ Cleaned$(COLOR_RESET)"

# ══════════════════════════════════════════════════════════════════════════════
# Release
# ══════════════════════════════════════════════════════════════════════════════

.PHONY: release-build
release-build: rust-ready ## Build host-target release binary into target/<triple>/release/
	@echo "$(COLOR_BLUE)▶ Building release binary for host...$(COLOR_RESET)"
	@HOST_TRIPLE=$$(rustc -vV | awk '/^host:/{print $$2}'); \
		"$(CARGO)" build --release --bin shux --target $${HOST_TRIPLE} && \
		echo "$(COLOR_GREEN)✓ Built target/$${HOST_TRIPLE}/release/shux$(COLOR_RESET)"

.PHONY: release-package
release-package: ## Package whatever target/<triple>/release/shux exists into artifacts/
	@VERSION=$$(grep -m1 'version = ' Cargo.toml | sed 's/.*"\(.*\)".*/\1/'); \
		echo "$(COLOR_BLUE)▶ Packaging shux v$${VERSION} (HOST_ONLY)...$(COLOR_RESET)"; \
		HOST_ONLY=1 ./scripts/build-release.sh "$${VERSION}"
	@echo "$(COLOR_GREEN)✓ Artifacts in ./artifacts/$(COLOR_RESET)"

.PHONY: version
version: ## Show version info
	@echo "$(COLOR_MAGENTA)Binary:       $(BINARY_NAME)$(COLOR_RESET)"
	@echo "$(COLOR_MAGENTA)Version:      $(VERSION)$(COLOR_RESET)"
	@echo "$(COLOR_MAGENTA)Commit:       $(COMMIT)$(COLOR_RESET)"
	@echo "$(COLOR_MAGENTA)Rust Version: $(RUST_VERSION)$(COLOR_RESET)"

.PHONY: info
info: ## Show project info
	@echo ""
	@echo "$(COLOR_BOLD)shux$(COLOR_RESET) — modern terminal multiplexer"
	@echo ""
	@echo "$(COLOR_BLUE)Repository:$(COLOR_RESET)   https://github.com/indrasvat/shux"
	@echo "$(COLOR_BLUE)Rust:$(COLOR_RESET)         $(RUST_VERSION)"
	@echo "$(COLOR_BLUE)Build:$(COLOR_RESET)        $(VERSION) ($(COMMIT))"
	@echo ""
	@echo "$(COLOR_YELLOW)Architecture:$(COLOR_RESET)"
	@echo "  crates/shux/         CLI entrypoint (clap, daemon auto-start)"
	@echo "  crates/shux-core/    Core engine (SessionGraph, LayoutEngine, EventBus)"
	@echo "  crates/shux-pty/     PTY manager (pty-process, async I/O)"
	@echo "  crates/shux-vt/     Virtual terminal grid (vte, VecDeque)"
	@echo "  crates/shux-rpc/     JSON-RPC server (UDS + TCP)"
	@echo "  crates/shux-plugin/  Plugin host (process plugins over stdio JSON-RPC)"
	@echo "  crates/shux-ui/      TUI client (crossterm, hand-rolled chrome)"
	@echo ""
