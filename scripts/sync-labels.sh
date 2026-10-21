#!/usr/bin/env bash
# Create or update every label in the LABELING.md manifest (gh label create --force).
# Usage: scripts/sync-labels.sh [--repo OWNER/NAME]
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
repo_args=("$@")
awk -F'|' '
  /^## Manifest/ {on=1; next}
  on && /^\| *[a-z]/ {
    for (i=2;i<=4;i++) gsub(/^ +| +$/, "", $i)
    if ($2 == "Label" || $2 ~ /</) next
    print $2 "\t" $3 "\t" $4
  }' "$root/LABELING.md" |
while IFS=$'\t' read -r name color desc; do
  gh label create "$name" --color "$color" --description "$desc" --force ${repo_args[@]+"${repo_args[@]}"}
done
