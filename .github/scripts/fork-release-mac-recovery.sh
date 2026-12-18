#!/usr/bin/env bash
# Finish a fork-release run attempt whose hosted macOS job could not run, with
# a macOS archive built on a maintainer Mac (scripts/fork-release-mac-fallback.sh).
#
# This generalizes the one-off build 242.3 recovery (recover-release-242-3.sh):
# the Linux archives come from the failed attempt's own Actions artifacts, the
# macOS archive, symbols and receipt come from a staging draft release, and the
# release keeps the failed attempt's CI build identity, which the Mac build was
# compiled with. Nothing is rebuilt here.
#
# Operations (environment in parentheses; REPO defaults to epsalmond/codex):
#   check-run     Verify the original attempt is a completed fork-release run
#                 on main whose prepare, validate and both Linux builds
#                 succeeded, whose macOS build never got a runner (cancelled
#                 with no steps and no runner; a macOS build that ran and
#                 failed is refused), which published nothing, and which has
#                 not been re-run since. Prints run_number=, event=, head_sha=.
#                 (RECOVER_RUN_ID, RECOVER_RUN_ATTEMPT, RELEASE_SHA, GH_TOKEN)
#   identity      check-run, then resolve the release identity of that attempt
#                 with fork-release-metadata.sh into OUTPUT.
#                 (+ REPO_ROOT, UPSTREAM_URL, OUTPUT)
#   linux         check-run, download both Linux artifacts of that attempt
#                 into dist/, and run the x86_64 codex --version check.
#                 (+ REPO_ROOT, RELEASE_TAG, SOURCE_VERSION)
#   download-mac  Download the staging draft's three assets into dist/ and
#                 check GitHub's digests and the dispatched receipt SHA-256.
#                 (RELEASE_SHA, RELEASE_TAG, MAC_RECEIPT_SHA256, GH_TOKEN)
#   verify-mac    Run fork-release-mac-verify.py over dist/. With
#                 REFERENCE_ARCHIVE (the attempt's hosted x86_64 Linux
#                 archive), also require the hosted package layout.
#                 (REPO_ROOT, RELEASE_SHA, RELEASE_TAG, SOURCE_VERSION,
#                  BUILD_REVISION, MAC_RECEIPT_SHA256[, REFERENCE_ARCHIVE])
#   check-newer   Refuse when a published (non-draft) local-features-v*
#                 release sorts above RELEASE_TAG the way codex-shake-update
#                 orders releases, so a recovery never rolls users or the
#                 Homebrew formula back. (RELEASE_TAG, GH_TOKEN)
#   staging-tag   Print the staging draft's tag name for RELEASE_TAG.
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo=${REPO:-epsalmond/codex}
api="repos/$repo"
linux_targets=(x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu)
mac_target=aarch64-apple-darwin
mac_assets=(
  "codex-$mac_target.tar.gz"
  "codex-symbols-$mac_target.tar.gz"
  "fork-release-receipt-$mac_target.json"
)

die() {
  printf 'fork-release mac recovery: %s\n' "$1" >&2
  exit 1
}

need_sha() {
  [[ "${!1:-}" =~ ^[0-9a-f]{40}$ ]] || die "$1 must be a full lowercase commit SHA"
}

staging_tag() {
  printf 'staging-mac-%s\n' "${RELEASE_TAG:?RELEASE_TAG is required}"
}

check_run() {
  local run=${RECOVER_RUN_ID:-} attempt=${RECOVER_RUN_ATTEMPT:-} run_json latest_json jobs_json
  [[ "$run" =~ ^[1-9][0-9]*$ ]] || die "RECOVER_RUN_ID must be a run ID"
  [[ "$attempt" =~ ^[1-9][0-9]*$ ]] || die "RECOVER_RUN_ATTEMPT must be a run attempt"
  need_sha RELEASE_SHA

  run_json=$(gh api "$api/actions/runs/$run/attempts/$attempt")
  jq -e --argjson run "$run" --argjson attempt "$attempt" --arg repo "$repo" '
    .id == $run and .run_attempt == $attempt
    and .path == ".github/workflows/fork-release.yml"
    and .repository.full_name == $repo and .head_branch == "main"
    and (.event == "push" or .event == "workflow_dispatch")
    and .status == "completed" and (.conclusion == "failure" or .conclusion == "cancelled")' \
    <<< "$run_json" >/dev/null ||
    die "run $run attempt $attempt is not a completed, unsuccessful fork-release run on main"
  # A push run builds its own head; a dispatched run builds the release_sha
  # input, which the linux operation later checks in the built binary.
  if [[ "$(jq -r .event <<< "$run_json")" == push ]]; then
    [[ "$(jq -r .head_sha <<< "$run_json")" == "$RELEASE_SHA" ]] ||
      die "push run $run built $(jq -r .head_sha <<< "$run_json"), not $RELEASE_SHA"
  fi

  # Publishing an older attempt after a newer one started would race it.
  latest_json=$(gh api "$api/actions/runs/$run")
  jq -e --argjson attempt "$attempt" '.run_attempt == $attempt and .status == "completed"' \
    <<< "$latest_json" >/dev/null ||
    die "run $run has a newer or unfinished attempt; recover the latest completed attempt"

  jobs_json=$(gh api "$api/actions/runs/$run/attempts/$attempt/jobs?per_page=50")
  jq -e --argjson run "$run" --argjson attempt "$attempt" '
    def one($name): [.jobs[] | select(.name == $name and .run_id == $run and .run_attempt == $attempt)]
      | if length == 1 then .[0] else error("expected one job named " + $name) end;
    def step($name): any(.steps[]; .name == $name and .conclusion == "success");
    def linux($target):
      one("Build - " + $target) | .conclusion == "success" and step("Verify binary version")
      and step("Archive symbols and strip binaries") and step("Record glibc version (Linux)")
      and step("Package archive")
      and any(.steps[]; (.name | startswith("Run actions/upload-artifact@")) and .conclusion == "success");
    (one("Prepare exact release identity") | .conclusion == "success")
    and (one("Validate workflow and updater / Validate exact upstream merge") | .conclusion == "success")
    and linux("x86_64-unknown-linux-gnu") and linux("aarch64-unknown-linux-gnu")
    and (one("Publish release") | .conclusion == "skipped")' <<< "$jobs_json" >/dev/null ||
    die "run $run attempt $attempt does not have successful prepare, validate and Linux builds and a skipped publish"
  # Only a job that never got a runner may be replaced. A macOS build that ran
  # and failed (version check, estimator test, compile) must be fixed instead.
  # Exactly one macOS job, from this attempt, like the other jobs above.
  jq -e --argjson run "$run" --argjson attempt "$attempt" '
    [.jobs[] | select(.name == "Build - aarch64-apple-darwin"
      and .run_id == $run and .run_attempt == $attempt)]
    | length == 1 and (.[0] | .conclusion == "cancelled" and (.steps | length) == 0
      and ((.runner_name // "") == "") and ((.runner_id // 0) == 0))' \
    <<< "$jobs_json" >/dev/null ||
    die "the macOS job of run $run attempt $attempt actually ran (or did not end waiting for a runner); fix that failure instead of publishing around it"

  printf 'run_number=%s\n' "$(jq -r .run_number <<< "$run_json")"
  printf 'event=%s\n' "$(jq -r .event <<< "$run_json")"
  printf 'head_sha=%s\n' "$(jq -r .head_sha <<< "$run_json")"
}

identity() {
  local run_info run_number first_parent
  : "${REPO_ROOT:?REPO_ROOT is required}" "${OUTPUT:?OUTPUT is required}"
  run_info=$(check_run)
  run_number=$(sed -n 's/^run_number=//p' <<< "$run_info")
  first_parent=$(git -C "$REPO_ROOT" rev-parse --verify "$RELEASE_SHA^1^{commit}") ||
    die "$RELEASE_SHA has no first parent"
  # The original attempt's prepare job already accepted this event (checked
  # above). Resolve the same identity again: the helper re-checks the
  # two-parent merge, version, lineage and upstream provenance, and uses the
  # original run number and attempt, which the Mac build was stamped with.
  bash "$script_dir/fork-release-metadata.sh" \
    --repo-root "$REPO_ROOT" \
    --event-name push \
    --event-ref refs/heads/main \
    --event-sha "$RELEASE_SHA" \
    --event-before "$first_parent" \
    --upstream-url "${UPSTREAM_URL:-https://github.com/openai/codex.git}" \
    --run-number "$run_number" \
    --run-attempt "$RECOVER_RUN_ATTEMPT" \
    --output "$OUTPUT"
}

download_linux_target() {
  local target=$1 jobs_json=$2 start finish artifacts id digest zip
  start=$(jq -er --arg name "Build - $target" '
    .jobs[] | select(.name == $name) | .steps[]
    | select(.name | startswith("Run actions/upload-artifact@")) | .started_at' <<< "$jobs_json")
  finish=$(jq -er --arg name "Build - $target" '
    .jobs[] | select(.name == $name) | .steps[]
    | select(.name | startswith("Run actions/upload-artifact@")) | .completed_at' <<< "$jobs_json")
  # A re-run uploads a new artifact under the same name; take the one this
  # attempt's upload step created.
  artifacts=$(gh api "$api/actions/runs/$RECOVER_RUN_ID/artifacts?per_page=100&name=release-$target" |
    jq -c --argjson run "$RECOVER_RUN_ID" --arg name "release-$target" \
      --arg start "$start" --arg finish "$finish" '
      [.artifacts[] | select(.name == $name and .workflow_run.id == $run
        and .created_at >= $start and .created_at <= $finish)]')
  [[ "$(jq length <<< "$artifacts")" == 1 ]] ||
    die "expected exactly one release-$target artifact from attempt $RECOVER_RUN_ATTEMPT"
  jq -e '.[0].expired == false and (.[0].digest | test("^sha256:[0-9a-f]{64}$"))' \
    <<< "$artifacts" >/dev/null || die "release-$target artifact has expired or has no digest"
  id=$(jq -r '.[0].id' <<< "$artifacts")
  digest=$(jq -r '.[0].digest | ltrimstr("sha256:")' <<< "$artifacts")
  zip="dist/recovery-$target.zip"
  gh api "$api/actions/artifacts/$id/zip" > "$zip"
  printf '%s  %s\n' "$digest" "$zip" | sha256sum --check --quiet - ||
    die "release-$target artifact does not match its digest"
  python3 - "$zip" "$target" <<'PY'
from pathlib import Path
import shutil
import sys
import zipfile

zip_path, target = sys.argv[1:]
expected = {
    f"codex-{target}.tar.gz",
    f"codex-symbols-{target}.tar.gz",
    f"glibc-version-{target}.txt",
}
with zipfile.ZipFile(zip_path) as archive:
    if set(archive.namelist()) != expected or len(archive.infolist()) != len(expected):
        raise SystemExit(f"release-{target} artifact contains unexpected or duplicate paths")
    for name in sorted(expected):
        with archive.open(name) as source, (Path("dist") / name).open("xb") as destination:
            shutil.copyfileobj(source, destination)
PY
  rm -f "$zip"
}

linux() {
  local run_info target unpack jobs_json
  : "${REPO_ROOT:?REPO_ROOT is required}" "${RELEASE_TAG:?RELEASE_TAG is required}"
  : "${SOURCE_VERSION:?SOURCE_VERSION is required}"
  run_info=$(check_run)
  jobs_json=$(gh api "$api/actions/runs/$RECOVER_RUN_ID/attempts/$RECOVER_RUN_ATTEMPT/jobs?per_page=50")
  mkdir -p dist
  for target in "${linux_targets[@]}"; do
    download_linux_target "$target" "$jobs_json"
  done
  # The x86_64 binary runs on this runner: it must report the exact source
  # commit, version and CI identity, as the original build job checked.
  unpack=$(mktemp -d)
  tar -xzf "dist/codex-x86_64-unknown-linux-gnu.tar.gz" -C "$unpack" bin/codex
  (
    cd "$REPO_ROOT/codex-rs"
    CODEX_VERSION_BINARY="$unpack/bin/codex" bash "$script_dir/fork-release-build.sh" \
      verify-version "$SOURCE_VERSION" "$RELEASE_TAG" "$RELEASE_SHA"
  )
  rm -rf "$unpack"
  unpack=$(mktemp -d)
  tar -xzf "dist/codex-aarch64-unknown-linux-gnu.tar.gz" -C "$unpack" bin/codex
  if ! grep -aFq "$RELEASE_TAG" "$unpack/bin/codex" || ! grep -aFq "$RELEASE_SHA" "$unpack/bin/codex"; then
    die "aarch64 Linux codex does not embed $RELEASE_TAG and $RELEASE_SHA"
  fi
  rm -rf "$unpack"
  printf '%s\n' "$run_info"
}

download_mac() {
  local tag drafts draft name id digest
  need_sha RELEASE_SHA
  [[ "${MAC_RECEIPT_SHA256:-}" =~ ^[0-9a-f]{64}$ ]] || die "MAC_RECEIPT_SHA256 must be a SHA-256"
  tag=$(staging_tag)
  drafts=$(gh api --paginate --slurp "$api/releases?per_page=100" |
    jq -c --arg tag "$tag" '[.[][] | select(.tag_name == $tag)]')
  [[ "$(jq length <<< "$drafts")" == 1 ]] || die "expected exactly one release named $tag"
  draft=$(jq -c '.[0]' <<< "$drafts")
  jq -e --arg sha "$RELEASE_SHA" '.draft == true and .target_commitish == $sha
    and (.assets | length) == 3' <<< "$draft" >/dev/null ||
    die "$tag is not a draft for $RELEASE_SHA with exactly three assets"
  mkdir -p dist
  for name in "${mac_assets[@]}"; do
    id=$(jq -er --arg name "$name" '
      [.assets[] | select(.name == $name and .state == "uploaded" and .size > 0)]
      | if length == 1 then .[0].id else error("missing " + $name) end' <<< "$draft") ||
      die "$tag has no uploaded $name"
    digest=$(jq -er --arg name "$name" '.assets[] | select(.name == $name) | .digest
      | select(test("^sha256:[0-9a-f]{64}$")) | ltrimstr("sha256:")' <<< "$draft") ||
      die "$tag asset $name has no digest"
    gh api --method GET -H 'Accept: application/octet-stream' "$api/releases/assets/$id" > "dist/$name"
    printf '%s  %s\n' "$digest" "dist/$name" | sha256sum --check --quiet - ||
      die "downloaded $name does not match its digest"
  done
  printf '%s  %s\n' "$MAC_RECEIPT_SHA256" "dist/fork-release-receipt-$mac_target.json" |
    sha256sum --check --quiet - || die "staged receipt does not match MAC_RECEIPT_SHA256"
}

check_newer() {
  local releases status=0
  : "${RELEASE_TAG:?RELEASE_TAG is required}"
  releases=$(mktemp)
  gh api --paginate --slurp "$api/releases?per_page=100" > "$releases"
  python3 -I - "$RELEASE_TAG" "$releases" <<'PY' || status=$?
import json
import re
import sys

# Same order as codex-shake-update's release selection in install.sh: the
# 14-digit timestamp (12-digit local stamps padded), precision, source
# sequence, rebuild run, rebuild attempt, then version and suffix.
PATTERN = re.compile(
    r"^local-features-v([0-9]+\.[0-9]+\.[0-9]+)(?:-main)?-r([0-9]{1,14})\.([0-9a-fA-F]+)$"
)


def key(tag):
    match = PATTERN.fullmatch(tag)
    if match is None:
        return None
    version, digits, suffix = match.groups()
    suffix = suffix.lower()
    normalized = int(digits + "00") if len(digits) == 12 else int(digits)
    source = suffix[:16] if len(suffix) in (28, 52) else ""
    run = suffix[28:44] if len(suffix) == 52 else "0" * 16
    attempt = suffix[44:52] if len(suffix) == 52 else "0" * 8
    return (normalized, len(digits), source, run, attempt, f"{version.lower()}:{suffix}")


target, releases_path = sys.argv[1:]
target_key = key(target)
if target_key is None:
    sys.exit(f"fork-release mac recovery: {target} is not a structured release tag")
with open(releases_path, encoding="utf-8") as releases:
    pages = json.load(releases)
newer = sorted(
    (key(release["tag_name"]), release["tag_name"])
    for page in pages
    for release in page
    if not release.get("draft")
    and release["tag_name"].startswith("local-features-v")
    and key(release["tag_name"]) is not None
    and key(release["tag_name"]) >= target_key
)
if newer:
    tag = newer[-1][1]
    if tag == target:
        sys.exit(f"fork-release mac recovery: {target} is already published")
    sys.exit(
        f"fork-release mac recovery: newer release {tag} is already published; "
        f"publishing {target} would roll codex-shake-update and Homebrew back"
    )
PY
  rm -f "$releases"
  return "$status"
}

verify_mac() {
  local reference=()
  : "${REPO_ROOT:?REPO_ROOT is required}"
  if [[ -n "${REFERENCE_ARCHIVE:-}" ]]; then
    reference=(--reference-archive "$REFERENCE_ARCHIVE")
  fi
  python3 -I "$script_dir/fork-release-mac-verify.py" "${reference[@]}" \
    --dist dist \
    --repo-root "$REPO_ROOT" \
    --release-sha "${RELEASE_SHA:?RELEASE_SHA is required}" \
    --release-tag "${RELEASE_TAG:?RELEASE_TAG is required}" \
    --source-version "${SOURCE_VERSION:?SOURCE_VERSION is required}" \
    --build-revision "${BUILD_REVISION:?BUILD_REVISION is required}" \
    --receipt-sha256 "${MAC_RECEIPT_SHA256:?MAC_RECEIPT_SHA256 is required}"
}

case "${1:-}" in
  check-run) check_run ;;
  identity) identity ;;
  linux) linux ;;
  download-mac) download_mac ;;
  verify-mac) verify_mac ;;
  check-newer) check_newer ;;
  staging-tag) staging_tag ;;
  *) die "pass check-run, identity, linux, download-mac, verify-mac, check-newer, or staging-tag" ;;
esac
