# `make check` is the full gate and is exactly what CI runs (ADR-0001).
# It runs the Linux-runnable checks (the Python helper-script tests and the Rust layer check);
# Swift is built and tested on a Mac with `make swift` / `make check-mac`, because the CI runner
# has no toolchain.

.DEFAULT_GOAL := check
.PHONY: check scripts-test layers swift check-mac bundle hygiene

check: scripts-test layers ## Full gate = CI (Linux; the scripts tests, the layer check)
scripts-test: ## pytest for scripts/ (ci_autolabel, ci_hygiene)
	python3 -m pytest -q scripts/tests
layers: ## Rust crates depend only downward (scripts/ci_layers.py; no cargo needed)
	python3 scripts/ci_layers.py
swift: ## Build and test the Swift package (Mac only)
	swift build && swift test
check-mac: check swift ## Full gate plus Swift (Mac only; run before opening a PR)
bundle: ## Build build/Tweakie.app
	./scripts/bundle.sh
hygiene: ## PR rules for the current branch's PR (needs gh)
	python3 scripts/ci_hygiene.py --from-gh
