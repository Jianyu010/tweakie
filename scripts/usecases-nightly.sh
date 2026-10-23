#!/usr/bin/env bash
# The nightly use-case run on a Mac (docs/specs/2026-10-23-use-cases.md §11).
#
# Builds the runner, runs the nightly tier and keeps the results under $TWEAKIE_USECASE_RESULTS
# (default ~/Library/Logs/tweakie-usecases/<date>/). Exit status is the runner's: 0 no case failed,
# 1 a case failed, 2 a setup error. Called by the launchd job in docs/ops/2026-10-23-usecases-nightly.md;
# safe to run by hand.
#
# Environment:
#   TWEAKIE_REPO              a dedicated clone to update to origin/main and run from. Unset: the
#                             checkout this script is in, run as it is, never switched or pulled
#   TWEAKIE_USECASE_RESULTS   where results go
#   TWEAKIE_USECASE_ARGS      extra runner arguments, e.g. "--judge-model claude-sonnet-5-5"
set -euo pipefail

repo="${TWEAKIE_REPO:-$(cd "$(dirname "$0")/.." && pwd)}"
pull="${TWEAKIE_REPO:+yes}"
stamp="$(date -u +%Y-%m-%dT%H%M%SZ)"
results="${TWEAKIE_USECASE_RESULTS:-$HOME/Library/Logs/tweakie-usecases}/$stamp"
mkdir -p "$results"
exec > >(tee -a "$results/log.txt") 2>&1

cd "$repo"
if [[ -n "$pull" ]]; then
  if [[ -n "$(git status --porcelain --untracked-files=no)" ]]; then
    echo "tweakie-usecases: $repo has local changes; refusing to switch branches" >&2
    exit 2
  fi
  git fetch --quiet origin main
  git switch --quiet --detach origin/main
fi
echo "tweakie-usecases: nightly at $(git rev-parse --short HEAD), results in $results"

cargo build --quiet --release -p tweakie-usecase
# shellcheck disable=SC2086 # TWEAKIE_USECASE_ARGS is split on purpose
set +e
./target/release/tweakie-usecase run --tier nightly --out "$results" ${TWEAKIE_USECASE_ARGS:-}
status=$?
set -e
echo "tweakie-usecases: exit $status"
exit "$status"
