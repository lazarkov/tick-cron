# Verification only: nothing here starts a server or binds a fixed port.
CARGO        ?= cargo
# Property-test cases per proptest for fuzz-short (the default runs use 256-512).
FUZZ_CASES   ?= 20000
FUZZ_CRATES  := tick-cronexpr tick-crontab tick-assert tick-shadow tick-doctor tick-journal
# cargo llvm-cov needs llvm tools matching rustc's LLVM; Homebrew's llvm by default.
LLVM_PREFIX  ?= $(firstword $(wildcard /opt/homebrew/opt/llvm@23 /opt/homebrew/opt/llvm /usr/local/opt/llvm))
ifneq ($(LLVM_PREFIX),)
export LLVM_COV      ?= $(LLVM_PREFIX)/bin/llvm-cov
export LLVM_PROFDATA ?= $(LLVM_PREFIX)/bin/llvm-profdata
endif

.PHONY: all build release test cover lint fmt clippy fuzz-short smoke

all: lint test

build:
	$(CARGO) build --workspace

release:
	$(CARGO) build --release

test:
	$(CARGO) test --workspace

# Per-crate line coverage; fails below 85% (tick-cli, tickd: 75%). See scripts/coverage.sh.
cover:
	./scripts/coverage.sh

lint: fmt clippy

fmt:
	$(CARGO) fmt --all -- --check

clippy:
	$(CARGO) clippy --workspace --all-targets -- -D warnings

# The property tests with FUZZ_CASES cases each, optimized.
fuzz-short:
	PROPTEST_CASES=$(FUZZ_CASES) $(CARGO) test --release $(addprefix -p ,$(FUZZ_CRATES))

# The release binaries on the bundled fixtures and a throwaway journal.
smoke: release
	./scripts/smoke.sh
