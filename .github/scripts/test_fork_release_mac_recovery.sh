#!/usr/bin/env bash
# Offline checks for the macOS release fallback: fork-release-mac-recovery.sh
# (run checks, staging download) and fork-release-mac-verify.py (receipt,
# digests, Mach-O identity), plus the workflow wiring that keeps the hosted
# path the default.
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
recovery="$script_dir/fork-release-mac-recovery.sh"
workflow="$script_dir/../workflows/fork-release.yml"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

fail() {
  echo "test_fork_release_mac_recovery: $*" >&2
  exit 1
}

# expect_failure "message substring" command...
expect_failure() {
  local expected=$1 output
  shift
  if output=$("$@" 2>&1); then
    fail "expected failure containing '$expected', command succeeded"
  fi
  grep -Fq -- "$expected" <<< "$output" || fail "expected '$expected', got: $output"
}

release_sha=1111111111111111111111111111111111111111
release_tag=local-features-v0.179.0-main-r20261218191123.0000000000002996de34f6b6ecea000000000000011f00000002
ci_revision=287.2
mkdir -p "$work/repo/codex-rs/tui/src" "$work/stubs"
printf '[toolchain]\nchannel = "1.99.1"\n' > "$work/repo/codex-rs/rust-toolchain.toml"
printf '    pub(crate) const SHAKE_FEATURE_VERSION: &str = "0.4.0";\n' \
  > "$work/repo/codex-rs/tui/src/fork_update.rs"

# ---- fixture Mac build ----------------------------------------------------------
make_mac_build() {
  local dir=$1 dsym_uuid=${2:-} embedded_tag=${3:-$release_tag}
  rm -rf "$dir"
  mkdir -p "$dir/dist"
  python3 - "$dir" "$release_sha" "$embedded_tag" "$ci_revision" "${dsym_uuid}" "$release_tag" <<'PY'
import hashlib
import json
from pathlib import Path
import struct
import sys
import tarfile

root, sha, tag, revision, dsym_override, receipt_tag = sys.argv[1:]
root = Path(root)


def macho(filetype, uuid, payload=b""):
    uuid_cmd = struct.pack("<II", 0x1B, 24) + uuid
    header = struct.pack("<IIIIIIII", 0xFEEDFACF, 0x0100000C, 0, filetype, 1, len(uuid_cmd), 0, 0)
    return header + uuid_cmd + payload


stage = root / "stage"
symbols = root / "symbols" / "codex-symbols-aarch64-apple-darwin"
digests = {}
for index, name in enumerate(("codex", "codex-code-mode-host")):
    uuid = bytes([index + 1]) * 16
    payload = f"Release tag: {tag}\nSource commit: {sha}\n".encode() if name == "codex" else b""
    binary = macho(0x2, uuid, payload)
    (stage / "bin").mkdir(parents=True, exist_ok=True)
    (stage / "bin" / name).write_bytes(binary)
    digests[name.replace("-", "_")] = hashlib.sha256(binary).hexdigest()
    dwarf_dir = symbols / f"{name}.dSYM" / "Contents" / "Resources" / "DWARF"
    dwarf_dir.mkdir(parents=True, exist_ok=True)
    dsym_uuid = bytes.fromhex(dsym_override) if dsym_override and name == "codex" else uuid
    (dwarf_dir / name).write_bytes(macho(0xA, dsym_uuid))
dist = root / "dist"
package = dist / "codex-aarch64-apple-darwin.tar.gz"
with tarfile.open(package, "w:gz") as archive:
    archive.add(stage / "bin", arcname="bin")
symbols_archive = dist / "codex-symbols-aarch64-apple-darwin.tar.gz"
with tarfile.open(symbols_archive, "w:gz") as archive:
    archive.add(symbols, arcname=symbols.name)
receipt = {
    "schema": 1,
    "source_sha": sha,
    "release_tag": receipt_tag,
    "build_revision": revision,
    "source_version": "0.179.0",
    "target": "aarch64-apple-darwin",
    "build_profile": "release",
    "split_debuginfo": "packed",
    "source_head": sha,
    "source_worktree_changes": [" M codex-rs/Cargo.lock", " M codex-rs/Cargo.toml"],
    "rustc": "rustc 1.99.1 (fixture 2026-12-01)",
    "cargo": "cargo 1.99.1",
    "build_host": "macOS 15.7.5 arm64",
    "cli_version": [
        "codex-cli 0.179.0",
        "Shake feature version: 0.4.0",
        f"CLI build: {revision}",
        f"Source commit: {sha}",
        f"Release tag: {receipt_tag}",
    ],
    "cli_short_version": "codex-cli 0.179.0",
    "package_smoke": "pass",
    "package_sha256": hashlib.sha256(package.read_bytes()).hexdigest(),
    "symbols_sha256": hashlib.sha256(symbols_archive.read_bytes()).hexdigest(),
    **{f"{key}_sha256": value for key, value in digests.items()},
}
(dist / "fork-release-receipt-aarch64-apple-darwin.json").write_text(json.dumps(receipt, indent=2) + "\n")
PY
}

receipt_sha() {
  sha256sum "$1/dist/fork-release-receipt-aarch64-apple-darwin.json" | cut -d' ' -f1
}

# Rewrite one receipt field and return the new receipt digest.
edit_receipt() {
  local dir=$1 program=$2 receipt="$1/dist/fork-release-receipt-aarch64-apple-darwin.json"
  jq "$program" "$receipt" > "$receipt.new"
  mv "$receipt.new" "$receipt"
}

verify_in() {
  local dir=$1 digest=$2 tag=${3:-$release_tag}
  (
    cd "$dir"
    REPO_ROOT="$work/repo" RELEASE_SHA=$release_sha RELEASE_TAG=$tag SOURCE_VERSION=0.179.0 \
      BUILD_REVISION=$ci_revision MAC_RECEIPT_SHA256=$digest bash "$recovery" verify-mac
  )
}

build="$work/build"
make_mac_build "$build"
verify_in "$build" "$(receipt_sha "$build")" >/dev/null

expect_failure "does not match the dispatched value" verify_in "$build" "$(printf '0%.0s' {1..64})"

local_tag=local-features-v0.179.0-main-r202612181911.0000000000002996de34f6b6ecea000000000000000500000000
make_mac_build "$build" "" "$local_tag"
edit_receipt "$build" ".release_tag = \"$local_tag\" | .cli_version[4] = \"Release tag: $local_tag\""
expect_failure "not a CI build identity" verify_in "$build" "$(receipt_sha "$build")" "$local_tag"

make_mac_build "$build"
edit_receipt "$build" '.rustc = "rustc 1.95.0 (fixture)"'
expect_failure "expected rustc 1.99.1" verify_in "$build" "$(receipt_sha "$build")"

make_mac_build "$build"
edit_receipt "$build" '.source_worktree_changes += [" M codex-rs/core/src/lib.rs"]'
expect_failure "changes beyond the version stamp" verify_in "$build" "$(receipt_sha "$build")"

make_mac_build "$build"
edit_receipt "$build" '.cli_version[2] = "CLI build: local 5"'
expect_failure "receipt cli_version" verify_in "$build" "$(receipt_sha "$build")"

make_mac_build "$build"
edit_receipt "$build" '.package_sha256 = "'"$(printf 'a%.0s' {1..64})"'"'
expect_failure "archive SHA-256 does not match" verify_in "$build" "$(receipt_sha "$build")"

make_mac_build "$build" "$(printf 'ff%.0s' {1..16})"
expect_failure "different UUIDs" verify_in "$build" "$(receipt_sha "$build")"

# A binary stamped with another identity cannot pass even with a matching receipt.
other_tag=${release_tag%00000002}00000001
make_mac_build "$build" "" "$other_tag"
expect_failure "does not embed" verify_in "$build" "$(receipt_sha "$build")"

# ---- check-run against stubbed Actions API responses -----------------------------
export PATH="$work/stubs:$PATH" STUB_DIR="$work/api"
mkdir -p "$STUB_DIR"
cat > "$work/stubs/gh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
[[ "$1" == api ]] || { echo "unexpected gh $*" >&2; exit 1; }
shift
args=()
for arg in "$@"; do
  case "$arg" in
    --paginate|--slurp|--method|GET|-H|Accept:*) ;;
    *) args+=("$arg") ;;
  esac
done
case "${args[0]}" in
  repos/epsalmond/codex/actions/runs/287/attempts/2) cat "$STUB_DIR/attempt.json" ;;
  repos/epsalmond/codex/actions/runs/287) cat "$STUB_DIR/run.json" ;;
  repos/epsalmond/codex/actions/runs/287/attempts/2/jobs*) cat "$STUB_DIR/jobs.json" ;;
  repos/epsalmond/codex/releases\?per_page=100) cat "$STUB_DIR/releases.json" ;;
  repos/epsalmond/codex/releases/assets/*) cat "$STUB_DIR/asset-${args[0]##*/}" ;;
  *) echo "unexpected gh api ${args[*]}" >&2; exit 1 ;;
esac
STUB
chmod +x "$work/stubs/gh"

write_run_fixtures() {
  local event=${1:-push} head=${2:-$release_sha} latest_attempt=${3:-2}
  jq -n --arg event "$event" --arg head "$head" '{
    id: 287, run_attempt: 2, run_number: 287, path: ".github/workflows/fork-release.yml",
    repository: {full_name: "epsalmond/codex"}, head_branch: "main", event: $event,
    head_sha: $head, status: "completed", conclusion: "failure"}' > "$STUB_DIR/attempt.json"
  jq -n --argjson attempt "$latest_attempt" '{id: 287, run_attempt: $attempt, status: "completed"}' \
    > "$STUB_DIR/run.json"
  jq -n '
    def ok($name): {name: $name, conclusion: "success", status: "completed"};
    def steps: [ok("Verify binary version"), ok("Archive symbols and strip binaries"),
      ok("Record glibc version (Linux)"), ok("Package archive"),
      ok("Run actions/upload-artifact@bbbca2ddaa5d8feaa63e36b76fdaad77386f024f")];
    {jobs: [
      {name: "Prepare exact release identity", conclusion: "success", steps: []},
      {name: "Validate workflow and updater / Validate exact upstream merge", conclusion: "success", steps: []},
      {name: "Build - x86_64-unknown-linux-gnu", conclusion: "success", steps: steps},
      {name: "Build - aarch64-unknown-linux-gnu", conclusion: "success", steps: steps},
      {name: "Build - aarch64-apple-darwin", conclusion: "cancelled", steps: []},
      {name: "Publish release", conclusion: "skipped", steps: []}
    ] | map(. + {run_id: 287, run_attempt: 2})}' > "$STUB_DIR/jobs.json"
}

check_run() {
  RECOVER_RUN_ID=287 RECOVER_RUN_ATTEMPT=2 RELEASE_SHA=$release_sha bash "$recovery" check-run
}

write_run_fixtures
grep -Fxq run_number=287 <<< "$(check_run)"

write_run_fixtures push 2222222222222222222222222222222222222222
expect_failure "not $release_sha" check_run

write_run_fixtures push "$release_sha" 3
expect_failure "newer or unfinished attempt" check_run

write_run_fixtures
jq '(.jobs[] | select(.name == "Build - aarch64-apple-darwin") | .conclusion) = "success"' \
  "$STUB_DIR/jobs.json" > "$STUB_DIR/jobs.new" && mv "$STUB_DIR/jobs.new" "$STUB_DIR/jobs.json"
expect_failure "unsuccessful macOS build" check_run

write_run_fixtures
jq '(.jobs[] | select(.name == "Publish release") | .conclusion) = "failure"' \
  "$STUB_DIR/jobs.json" > "$STUB_DIR/jobs.new" && mv "$STUB_DIR/jobs.new" "$STUB_DIR/jobs.json"
expect_failure "no publish" check_run

write_run_fixtures
jq '(.jobs[] | select(.name == "Build - aarch64-unknown-linux-gnu") | .conclusion) = "failure"' \
  "$STUB_DIR/jobs.json" > "$STUB_DIR/jobs.new" && mv "$STUB_DIR/jobs.new" "$STUB_DIR/jobs.json"
expect_failure "Linux builds" check_run

# A dispatched run's head is main at dispatch time; the linux operation checks
# the built binary's source commit instead.
write_run_fixtures workflow_dispatch 3333333333333333333333333333333333333333
grep -Fxq event=workflow_dispatch <<< "$(check_run)"

# ---- download-mac from a stubbed staging draft -----------------------------------
make_mac_build "$build"
staging=$(RELEASE_TAG=$release_tag bash "$recovery" staging-tag)
[[ "$staging" == "staging-mac-$release_tag" ]]
write_releases() {
  local draft=${1:-true} target=${2:-$release_sha}
  local assets="[]" id=10 name digest
  for name in codex-aarch64-apple-darwin.tar.gz codex-symbols-aarch64-apple-darwin.tar.gz \
    fork-release-receipt-aarch64-apple-darwin.json; do
    cp "$build/dist/$name" "$STUB_DIR/asset-$id"
    digest=$(sha256sum "$build/dist/$name" | cut -d' ' -f1)
    assets=$(jq -c --arg name "$name" --argjson id "$id" --arg digest "sha256:$digest" \
      '. + [{name: $name, id: $id, state: "uploaded", size: 1, digest: $digest}]' <<< "$assets")
    id=$((id + 1))
  done
  jq -n --arg tag "$staging" --arg target "$target" --argjson draft "$draft" --argjson assets "$assets" \
    '[[{tag_name: $tag, draft: $draft, target_commitish: $target, assets: $assets},
       {tag_name: "unrelated", draft: false, target_commitish: $target, assets: []}]]' \
    > "$STUB_DIR/releases.json"
}
download_in() {
  local dir=$1 digest=$2
  rm -rf "$dir"
  mkdir -p "$dir"
  (cd "$dir" && RELEASE_SHA=$release_sha RELEASE_TAG=$release_tag MAC_RECEIPT_SHA256=$digest \
    bash "$recovery" download-mac)
}
write_releases
download_in "$work/download" "$(receipt_sha "$build")"
cmp "$work/download/dist/codex-aarch64-apple-darwin.tar.gz" "$build/dist/codex-aarch64-apple-darwin.tar.gz"
verify_in "$work/download" "$(receipt_sha "$build")" >/dev/null
expect_failure "does not match MAC_RECEIPT_SHA256" download_in "$work/download" "$(printf 'b%.0s' {1..64})"
write_releases false
expect_failure "is not a draft" download_in "$work/download" "$(receipt_sha "$build")"
write_releases true 4444444444444444444444444444444444444444
expect_failure "is not a draft for $release_sha" download_in "$work/download" "$(receipt_sha "$build")"
write_releases
printf 'tampered' >> "$STUB_DIR/asset-10"
expect_failure "does not match its digest" download_in "$work/download" "$(receipt_sha "$build")"

# ---- workflow wiring --------------------------------------------------------------
# The hosted path stays the default: recovery skips validate/build only when
# recover_mac_run_id is set, and the normal publish path requires all builds.
grep -Fq "if: \${{ !inputs.recover_build_242_3 && !inputs.recover_mac_run_id && needs.prepare.outputs.release_sha != '' }}" "$workflow" ||
  fail "validate/build must run unless a recovery is requested"
[[ $(grep -Fc "if: \${{ !inputs.recover_build_242_3 && !inputs.recover_mac_run_id && needs.prepare.outputs.release_sha != '' }}" "$workflow") == 2 ]] ||
  fail "both validate and build must use the recovery guard"
grep -Fq "(!inputs.recover_build_242_3 && !inputs.recover_mac_run_id && needs.validate.result == 'success' &&" "$workflow" ||
  fail "the hosted publish path must require validate and build"
grep -Fq 'bash fork-release-tools/.github/scripts/fork-release-mac-recovery.sh identity' "$workflow" ||
  fail "prepare must resolve the failed attempt's identity"
grep -Fq 'bash fork-release-tools/.github/scripts/fork-release-mac-recovery.sh linux' "$workflow" ||
  fail "publish must verify and download the failed attempt's Linux artifacts"
grep -Fq 'bash fork-release-tools/.github/scripts/fork-release-mac-recovery.sh verify-mac' "$workflow" ||
  fail "publish must verify the Mac build against the release commit"
prepare_job=$(sed -n '/^  prepare:$/,/^  validate:$/p' "$workflow")
grep -Fq 'actions: read' <<< "$prepare_job" || fail "prepare needs actions: read for the fallback"

echo "fork-release mac recovery tests passed"
