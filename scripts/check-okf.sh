#!/usr/bin/env bash
# Required OKF external validators for the local quality gate.
# No installation or network access occurs here. Both tools must be on PATH.
# Both JSON outputs are checked for errors and warnings, even if a tool exits 0.
#
# PATH trust boundary: same as the rest of scripts/check.sh (cargo/rustc/mdbook)
# — the gate executes whatever the operator's PATH resolves. A spoofed validator
# could only forge a PASS, never escalate beyond an attacker already on PATH.
set -euo pipefail
cd "$(dirname "$0")/.."

target="docs/morinet-docs"

for tool in okflint okforest; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "error: $tool not found on PATH; see README developer quality gate" >&2
    exit 1
  fi
done

# --- okflint (Python; mattdav/okflint) --------------------------------------
echo "==> okflint"
json="$(okflint validate --json --manifest "$target/okf-base.yaml" "$target")"
printf '%s\n' "$json"
printf '%s\n' "$json" | python3 -c '
import json, sys
data = json.load(sys.stdin)
if not isinstance(data, list) or any(
    not isinstance(f, dict) or f.get("severity") not in ("info", "warning", "error")
    for f in data
):
    sys.exit("okflint: unrecognized JSON output")
bad = [f for f in data if f["severity"] in ("warning", "error")]
if bad:
    sys.exit(f"okflint: {len(bad)} error/warning finding(s)")
'

# --- OKForest CLI (npm; okforest) --------------------------------------------
if command -v okforest >/dev/null 2>&1; then
  echo "==> okforest"
  # set -e: a non-zero exit here means okforest saw ERRORS — gate fails.
  json="$(okforest validate "$target" --format json)"
  printf '%s\n' "$json"
  # D-04: warnings fail here even though okforest itself exits 0 on warnings.
  # 20-R4 defense-in-depth: also assert the summary counters, and fail
  # closed on an unrecognized schema instead of treating it as clean.
  printf '%s\n' "$json" | python3 -c '
import json, sys
data = json.load(sys.stdin)
if not isinstance(data, dict):
    sys.exit("okforest: unrecognized JSON output")
findings = data.get("findings")
summary = data.get("summary")
if (not isinstance(findings, list) or not isinstance(summary, dict)
    or any(type(summary.get(k)) is not int or summary[k] < 0 for k in ("errors", "warnings"))
    or any(not isinstance(f, dict) or f.get("severity") not in ("info", "warning", "error") for f in findings)):
    sys.exit("okforest: unrecognized JSON output")
bad = [f for f in findings
       if f.get("severity") in ("error", "warning")]
if bad:
    print(f"okforest: {len(bad)} error/warning finding(s) — D-04 bar is 0 errors / 0 warnings")
    for f in bad:
        print("  [%s] %s %s: %s" % (f.get("severity"), f.get("ruleId"), f.get("file", ""), f.get("message", "")))
    sys.exit(1)
for key in ("errors", "warnings"):
    n = summary[key]
    if n:
        print(f"okforest: summary.{key} = {n} — D-04 bar is 0 errors / 0 warnings")
        sys.exit(1)
'
else
  echo "error: okforest not found on PATH" >&2
  exit 1
fi

echo "okf-check: OK"
