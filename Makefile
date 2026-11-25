# `make check` is the full gate and is exactly what CI runs (ADR-0001).
# It runs the Linux-runnable checks (the Python helper-script tests and the Rust layer and facade
# check). Rust is linted and tested on its own runner job (`rust.yml`), which skips the ui crate;
# `make check-mac` runs everything on a Mac, where the ui crate builds.

.DEFAULT_GOAL := check
.PHONY: check scripts-test layers i18n usecases rust check-mac bundle hygiene

check: scripts-test layers i18n usecases ## Full gate = CI (Linux; scripts tests, layer check, i18n, use-case tree)
scripts-test: ## pytest for scripts/ (ci_autolabel, ci_hygiene, ci_layers, …)
	python3 -m pytest -q scripts/tests
layers: ## Rust crates depend only downward, components are one `api` facade (no cargo needed)
	python3 scripts/ci_layers.py
i18n: ## Every interface string is keyed and has a zh-Hans translation (no cargo needed)
	python3 scripts/ci_i18n.py
usecases: ## The use-case tree is valid and its index current (`--write` regenerates it)
	python3 scripts/ci_usecases.py
rust: ## What rust.yml runs, plus the ui crate: fmt, clippy -D warnings, tests
	cargo fmt --all --check
	cargo clippy --workspace --all-targets --locked -- -D warnings
	cargo test --workspace --locked
check-mac: check rust ## Full gate plus the full Rust build (Mac only; run before opening a PR)
bundle: ## Build target/release/bundle/macos/Tweakie.app (needs the Tauri CLI)
	./scripts/bundle-app.sh
hygiene: ## PR rules for the current branch's PR (needs gh)
	python3 scripts/ci_hygiene.py --from-gh
