# Verification only: nothing here starts a server or binds a port.
GO       ?= go
FUZZTIME ?= 10s
FUZZ     := ./internal/cronexpr:FuzzParse ./internal/crontab:FuzzParse ./internal/assert:FuzzParseSize \
            ./internal/shadow:FuzzFeed ./internal/doctor:FuzzCommandWords

.PHONY: all test race cover vet fmt fuzz-short build

all: vet test

test:
	$(GO) test ./...

race:
	$(GO) test -race ./...

# Per-package coverage with -race; fails below 85% (cmd/*: 75%). See scripts/coverage.sh.
cover:
	./scripts/coverage.sh

vet: fmt
	$(GO) vet ./...

fmt:
	@out=$$(gofmt -l .); if [ -n "$$out" ]; then echo "gofmt needed:"; echo "$$out"; exit 1; fi

# Every fuzz target for FUZZTIME each (default 10s).
fuzz-short:
	@set -e; for t in $(FUZZ); do \
		pkg=$${t%%:*}; fn=$${t##*:}; \
		echo "fuzz $$pkg $$fn ($(FUZZTIME))"; \
		$(GO) test $$pkg -run '^$$' -fuzz "^$$fn$$" -fuzztime $(FUZZTIME); \
	done

build:
	$(GO) build ./...
