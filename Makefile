# `make check` is the full gate and is exactly what CI runs (ADR-0001).
# It runs the Linux-runnable checks (the Python helper-script tests and the Rust layer and facade
# check). Rust is linted and tested on its own runner job (`rust.yml`), which skips tweakie-app;
# `make check-mac` runs everything on a Mac, where Swift and tweakie-app build.

.DEFAULT_GOAL := check
.PHONY: check scripts-test layers usecases rust swift check-mac bundle hygiene

check: scripts-test layers usecases ## Full gate = CI (Linux; scripts tests, layer check, use-case tree)
scripts-test: ## pytest for scripts/ (ci_autolabel, ci_hygiene, ci_layers, …)
	python3 -m pytest -q scripts/tests
layers: ## Rust crates depend only downward, components are one `api` facade (no cargo needed)
	python3 scripts/ci_layers.py
usecases: ## The use-case tree is valid and its index current (`--write` regenerates it)
	python3 scripts/ci_usecases.py
rust: ## What rust.yml runs, plus tweakie-app: fmt, clippy -D warnings, tests
	cargo fmt --all --check
	cargo clippy --workspace --all-targets --locked -- -D warnings
	cargo test --workspace --locked
swift: ## Build and test the Swift package (Mac only)
	swift build && swift test
check-mac: check rust swift ## Full gate plus Rust and Swift (Mac only; run before opening a PR)
bundle: ## Build build/Tweakie.app
	./scripts/bundle.sh
hygiene: ## PR rules for the current branch's PR (needs gh)
	python3 scripts/ci_hygiene.py --from-gh
