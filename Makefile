.PHONY: test test-rust test-bench test-release test-ci lint

# CI and local verification share this entry point; the Linux-only unit tests
# of ctrs-init run in the linux-musl CI job (the same cargo command in a builder image).
test: test-rust test-bench test-release

test-rust:
	cargo test --workspace --lib --tests --no-fail-fast

# Offline benchmark harness: manifest contract and Python unit tests.
# Durable-job tests require their scratch directories under the repository's .work.
test-bench: export TMPDIR := $(CURDIR)/.work/tmp
test-bench:
	mkdir -p $(TMPDIR)
	python3 bench/native/runner.py validate-manifest
	python3 -m unittest discover -s bench/native -p 'test_*.py' -v

# Offline tests of the release qualification script (tests/release).
test-release: export TMPDIR := $(CURDIR)/.work/tmp
test-release:
	mkdir -p $(TMPDIR)
	python3 -m unittest discover -s tests/release -p 'test_*.py' -v

# Offline tests of the CI evidence gate (tests/ci), run on the pinned XSH runtime
# (scripts/ci/xsh fetches it once; it needs sh, curl and sha256sum). Linux CI runs them.
test-ci:
	sh scripts/ci/xsh tests/ci/check_ci_evidence_test.xsh

lint:
	! git grep -nIE '^(<<<<<<<|\|\|\|\|\|\|\||>>>>>>>)( |$$)'
	CARGO_BUILD_WARNINGS=deny cargo check --workspace --all-targets

.PHONY: clean
clean:
	@if test -L ./target || { test -e ./target && ! test -d ./target; }; then \
	  printf '%s\n' 'make clean: ./target must be a local build directory' >&2; exit 1; \
	fi
	rm -rf -- ./target
