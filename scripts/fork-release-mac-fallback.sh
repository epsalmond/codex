#!/usr/bin/env bash
# Build the macOS release archive on a maintainer Mac when fork-release.yml's
# hosted macOS job could not get a runner, and stage it so a recovery dispatch
# of fork-release.yml can publish the failed attempt.
#
# The Mac compiles the exact release commit with the same build helper and
# the failed attempt's CI build identity (scripts/shake-local-install.sh
# --ci-identity). The archive, symbols and receipt are verified here with the
# workflow's own checker, then uploaded to a draft release that only
# collaborators can see. The recovery dispatch re-verifies everything and
# takes the Linux archives from the failed attempt's own artifacts.
#
# The Mac's build directory and the copy here are removed once the draft has
# been read back. A copy that a failed upload left here is replaced only by a
# newly verified one.
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: scripts/fork-release-mac-fallback.sh --run-id ID [options]

  --run-id ID         fork-release.yml run whose macOS build did not run.
  --attempt N         Run attempt to finish. Default: the run's latest attempt.
  --release-sha SHA   Commit the run released. Required for a dispatched run;
                      a push run releases its head commit.
  --host SSH_HOST     Mac to build on. Default: mbp.
  --dispatch          After staging, dispatch fork-release.yml to publish.
                      Without it, print the dispatch command.
  --keep              Keep the Mac's build directory and the copy here.
  -h, --help          Show this help.

Requires gh authenticated for epsalmond/codex with permission to create
draft releases and dispatch workflows. The failed attempt's Linux artifacts
expire 7 days after the run.

FORK_RELEASE_MAC_FALLBACK_DIR holds the copy of the build while it is
verified and uploaded (default /var/tmp/fork-release-mac-fallback).
EOF
}

say() { printf 'fork-release-mac-fallback: %s\n' "$*" >&2; }
die() { say "$*"; exit 1; }

repo_slug=epsalmond/codex
run_id="" attempt="" release_sha="" host=mbp dispatch=false keep=false
while (($# > 0)); do
  case "$1" in
    --run-id) run_id=${2:?--run-id requires a value}; shift 2 ;;
    --attempt) attempt=${2:?--attempt requires a value}; shift 2 ;;
    --release-sha) release_sha=${2:?--release-sha requires a value}; shift 2 ;;
    --host) host=${2:?--host requires a value}; shift 2 ;;
    --dispatch) dispatch=true; shift ;;
    --keep) keep=true; shift ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; die "unknown argument: $1" ;;
  esac
done
[[ "$run_id" =~ ^[1-9][0-9]*$ ]] || { usage >&2; die "--run-id is required"; }
[[ -z "$release_sha" || "$release_sha" =~ ^[0-9a-f]{40}$ ]] ||
  die "--release-sha must be a full lowercase commit SHA"
[[ "$host" != -* ]] || die "--host must be an ssh host name, not an option"
for tool in gh git jq python3 ssh tar sha256sum; do
  command -v "$tool" >/dev/null 2>&1 || die "missing required tool: $tool"
done

script_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
repo=$(git -C "$script_root" rev-parse --show-toplevel)
recovery="$script_root/.github/scripts/fork-release-mac-recovery.sh"

run_json=$(gh api "repos/$repo_slug/actions/runs/$run_id")
attempt=${attempt:-$(jq -r .run_attempt <<< "$run_json")}
if [[ -z "$release_sha" ]]; then
  [[ "$(jq -r .event <<< "$run_json")" == push ]] ||
    die "run $run_id was dispatched; pass --release-sha with its release_sha input"
  release_sha=$(jq -r .head_sha <<< "$run_json")
fi

work=$(mktemp -d "${TMPDIR:-/tmp}/fork-release-mac-fallback.XXXXXX")
: > "$work/.fork-release-mac-fallback"
dist_root="${FORK_RELEASE_MAC_FALLBACK_DIR:-/var/tmp/fork-release-mac-fallback}"
# The verified copy, and the one being received and verified.
dist="" incoming=""
locked=false on_mac=false verified_here=false
# Whether $1 is a folder this script made: an absolute path to a real directory
# of ours directly in the folder $2, with the marker written when it was made.
is_ours() {
  [[ "$1" == /* && "$(dirname -- "$1")" -ef "$2" && -d "$1" && ! -L "$1" && -O "$1" &&
    -f "$1/.fork-release-mac-fallback" ]]
}
# The only place that deletes a folder. Copies also need the attempt's lock.
remove_ours() {
  [[ -e "$1" || -L "$1" ]] || return 0
  if ! is_ours "$1" "$2" || { [[ "$2" == "$dist_root" ]] && ! $locked; }; then
    say "$1 was not made by this script; move it away"
    return 1
  fi
  rm -rf -- "$1"
}
on_exit() {
  local status=$?
  remove_ours "$work" "${TMPDIR:-/tmp}" || true
  if $locked; then
    remove_ours "$incoming" "$dist_root" || true
    rm -f "$dist.lock"
    rmdir "$dist_root" 2>/dev/null || true
  fi
  [[ $status -ne 0 ]] || return 0
  if $on_mac; then
    say "the build outputs are still on $host; to remove them: scripts/shake-local-install.sh --host $host --discard $release_sha"
  fi
  if $verified_here; then
    say "verified files are kept in $dist until a newly verified build replaces them; to remove them now: rm -r $dist"
  fi
}
trap on_exit EXIT
# Resolve the identity in a scratch repository that borrows this checkout's
# objects, so the upstream refs the metadata helper fetches stay out of it.
git init -q "$work/git"
common=$(cd "$repo" && cd "$(git rev-parse --git-common-dir)" && pwd)
printf '%s/objects\n' "$common" > "$work/git/.git/objects/info/alternates"
git -C "$work/git" fetch -q "https://github.com/$repo_slug.git" "$release_sha" ||
  die "could not fetch $release_sha from $repo_slug"

export REPO=$repo_slug RECOVER_RUN_ID=$run_id RECOVER_RUN_ATTEMPT=$attempt RELEASE_SHA=$release_sha
REPO_ROOT="$work/git" OUTPUT="$work/identity" bash "$recovery" identity
release_tag=$(sed -n 's/^release_tag=//p' "$work/identity")
source_version=$(sed -n 's/^source_version=//p' "$work/identity")
build_revision=$(sed -n 's/^build_revision=//p' "$work/identity")
stable_lineage=$(sed -n 's/^stable_lineage=//p' "$work/identity")
[[ "$build_revision" == "$(jq -r .run_number <<< "$run_json").$attempt" ]] ||
  die "resolved build revision $build_revision does not match run $run_id attempt $attempt"
[[ "$build_revision" =~ ^[1-9][0-9]*\.[1-9][0-9]*$ ]] || die "unexpected build revision $build_revision"
staging=$(RELEASE_TAG=$release_tag bash "$recovery" staging-tag)
if gh api --paginate --slurp "repos/$repo_slug/releases?per_page=100" |
  jq -e --arg tag "$staging" 'any(.[][]; .tag_name == $tag)' >/dev/null; then
  die "release $staging already exists; delete it (gh release delete $staging -R $repo_slug) to rebuild"
fi
# The workflow refuses to publish behind a newer release; find out before
# spending an hour on the Mac.
RELEASE_TAG=$release_tag bash "$recovery" check-newer

# Build with the helpers the failed attempt's hosted jobs used: the build job
# runs fork-release-build.sh from the workflow commit (the run's head), and
# the rest (strip script, package builder, rusty_v8 setup) from the release
# checkout, as shake-local-install.sh does. Only the driver comes from here.
workflow_sha=$(jq -r .head_sha <<< "$run_json")
git -C "$work/git" cat-file -e "$workflow_sha^{commit}" 2>/dev/null ||
  git -C "$work/git" fetch -q "https://github.com/$repo_slug.git" "$workflow_sha" ||
  die "could not fetch the run's workflow commit $workflow_sha"
tools="$work/tools"
mkdir -p "$tools/scripts" "$tools/.github/scripts"
cp "$script_root/scripts/shake-local-install.sh" "$tools/scripts/"
for helper in fork-release-build.sh fork-build-identity.py; do
  git -C "$work/git" show "$workflow_sha:.github/scripts/$helper" > "$tools/.github/scripts/$helper"
done

cat <<EOF
run           $run_id attempt $attempt (workflow commit $workflow_sha)
commit        $release_sha
version       $source_version ($stable_lineage)
tag           $release_tag
CLI build     $build_revision
build host    $host
staging draft $staging
EOF

# One run per attempt, until this script exits. Children that can outlive it
# (ssh, compilers) get descriptor 8 closed.
dist="$dist_root/$build_revision" incoming="$dist_root/$build_revision.incoming"
if ! { [[ "$dist_root" == /* ]] && mkdir -p "$dist_root" && [[ ! -L "$dist_root" && -O "$dist_root" ]] &&
  : >> "$dist.lock"; }; then
  die "cannot write to $dist_root, or it is not a folder of yours with an absolute path"
fi
exec 8>> "$dist.lock"
python3 -I - "$dist.lock" <<'PY' || die "another run is finishing $build_revision on this machine"
import fcntl
import os
import sys

try:
    fcntl.flock(8, fcntl.LOCK_EX | fcntl.LOCK_NB)
    # The last run removes the file; a lock on the removed one protects nothing.
    sys.exit(not os.path.samestat(os.fstat(8), os.stat(sys.argv[1])))
except (BlockingIOError, FileNotFoundError):
    sys.exit(1)
PY
locked=true
if [[ -e "$dist" || -L "$dist" ]]; then
  is_ours "$dist" "$dist_root" || die "$dist was not made by this script; move it away"
  verified_here=true
fi
remove_ours "$incoming" "$dist_root" || exit 1
# The outputs are about 600 MB, and the read-back stores them again in $work.
for dir in "$dist_root" "$work"; do
  free_kb=$(df -Pk "$dir" | awk 'NR == 2 { print $4 }')
  [[ "$free_kb" =~ ^[0-9]+$ ]] || die "could not read the free space of $dir"
  ((free_kb >= 2 * 1024 * 1024)) || die "$dir needs 2 GB of free space, has $((free_kb / 1024)) MB"
done
build_args=(--repo "$repo" --host "$host" --version "$source_version" --ci-identity "$build_revision")
$keep && build_args+=(--keep-worktree)
started=$(date +%s)
say "building on $host (started $(date '+%F %T %Z'))"
bash "$tools/scripts/shake-local-install.sh" "${build_args[@]}" "$release_sha" 8>&-
on_mac=true
say "build finished in $(( ($(date +%s) - started) / 60 )) minutes"

target=aarch64-apple-darwin
files=("codex-$target.tar.gz" "codex-symbols-$target.tar.gz" "fork-release-receipt-$target.json")
mkdir "$incoming"
: > "$incoming/.fork-release-mac-fallback"
mkdir "$incoming/dist"
# shellcheck disable=SC2029 # The out path is meant to expand on the Mac.
ssh "$host" "cd \"\${XDG_CACHE_HOME:-\$HOME/.cache}/rust-builds/codex/${release_sha:0:12}/out\" && COPYFILE_DISABLE=1 tar --no-xattrs -cf - ${files[*]}" 8>&- |
  tar -C "$incoming/dist" -xf -
receipt_sha256=$(sha256sum "$incoming/dist/fork-release-receipt-$target.json" | cut -d' ' -f1)

mkdir -p "$work/src"
git -C "$work/git" archive "$release_sha" codex-rs/rust-toolchain.toml codex-rs/tui/src/fork_update.rs |
  tar -C "$work/src" -xf -
# `set -e` ignores a failed subshell in bash 3.2, so these check explicitly.
(
  cd "$incoming" &&
  REPO_ROOT="$work/src" RELEASE_TAG=$release_tag SOURCE_VERSION=$source_version \
    BUILD_REVISION=$build_revision MAC_RECEIPT_SHA256=$receipt_sha256 bash "$recovery" verify-mac
) || die "the build from $host did not pass verification"
remove_ours "$dist" "$dist_root" || exit 1
mv "$incoming" "$dist"
verified_here=true

say "uploading to draft release $staging"
(
  cd "$dist/dist" &&
  gh release create "$staging" -R "$repo_slug" --draft --target "$release_sha" \
    --title "Staging macOS build for $release_tag" \
    --notes "Built on a maintainer Mac by scripts/fork-release-mac-fallback.sh for fork-release run $run_id attempt $attempt. fork-release.yml publishes these files after verification." \
    "${files[@]}" >/dev/null
) || die "could not upload to $staging"
# Read the staged files back the way the workflow will.
mkdir -p "$work/readback"
(
  cd "$work/readback" &&
  RELEASE_TAG=$release_tag MAC_RECEIPT_SHA256=$receipt_sha256 bash "$recovery" download-mac || exit 1
  for name in "${files[@]}"; do
    cmp -s "dist/$name" "$dist/dist/$name" || die "staged $name differs from the verified build"
  done
) || die "could not read back $staging; delete it (gh release delete $staging -R $repo_slug) before a retry"
if $keep; then
  say "kept $dist"
else
  # With --ci-identity this leaves a directory kept by --keep-worktree.
  bash "$tools/scripts/shake-local-install.sh" --repo "$repo" --host "$host" \
    --ci-identity "$build_revision" --discard "$release_sha" 8>&- ||
    say "warning: could not remove the build on $host; retry with: scripts/shake-local-install.sh --host $host --discard $release_sha"
  remove_ours "$dist" "$dist_root" || true
fi
on_mac=false verified_here=false
older=""
for copy in "$dist_root/${build_revision%.*}".*; do
  if [[ "$copy" != "$dist" ]] && is_ours "$copy" "$dist_root"; then older="$older $copy"; fi
done
[[ -z "$older" ]] || say "older copies of this run are still here, remove them with rm -r:$older"

dispatch_cmd=(gh workflow run fork-release.yml -R "$repo_slug" --ref main
  -f "release_sha=$release_sha"
  -f "recover_mac_run_id=$run_id"
  -f "recover_mac_run_attempt=$attempt"
  -f "mac_receipt_sha256=$receipt_sha256")
if $dispatch && "${dispatch_cmd[@]}"; then
  say "dispatched fork-release.yml; it publishes $release_tag"
else
  if $dispatch; then say "the dispatch failed"; fi
  say "staged; publish with:"
  printf '%q ' "${dispatch_cmd[@]}"
  printf '\n'
  if $dispatch; then exit 1; fi
fi
