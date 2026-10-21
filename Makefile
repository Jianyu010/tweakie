# `make check` is the full gate and is exactly what CI runs (ADR-0001).
# It runs the Linux-runnable checks (the Python helper-script tests); Swift is built and
# tested on a Mac with `make swift` / `make check-mac`, because the CI runner has no toolchain.

.DEFAULT_GOAL := check
.PHONY: check scripts-test swift check-mac bundle hygiene

check: scripts-test ## Full gate = CI (Linux; the scripts tests)
scripts-test: ## pytest for scripts/ (ci_autolabel, ci_hygiene)
	python3 -m pytest -q scripts/tests
swift: ## Build and test the Swift package (Mac only)
	swift build && swift test
check-mac: check swift ## Full gate plus Swift (Mac only; run before opening a PR)
bundle: ## Build build/Tweakie.app
	./scripts/bundle.sh
hygiene: ## PR rules for the current branch's PR (needs gh)
	python3 scripts/ci_hygiene.py --from-gh
