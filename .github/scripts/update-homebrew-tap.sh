#!/usr/bin/env bash
# Update the Codex Shake tap from an already-published release.
set -euo pipefail

die() {
  printf 'update-homebrew-tap: %s\n' "$*" >&2
  exit 1
}

[[ $# == 1 ]] || die 'usage: update-homebrew-tap.sh <release-tag>'
release_tag=$1
[[ "$release_tag" =~ ^local-features-v([0-9]+\.[0-9]+\.[0-9]+)(-main)?-r[0-9]{1,14}\.[0-9a-fA-F]+$ ]] ||
  die 'expected a local-features release tag with a build identity'
source_version=${BASH_REMATCH[1]}
: "${HOMEBREW_TAP_TOKEN:?HOMEBREW_TAP_TOKEN is required}"

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

release=$(gh api "repos/epsalmond/codex/releases/tags/$release_tag")
jq -e --arg tag "$release_tag" '
  .tag_name == $tag and .draft == false and (.published_at | type == "string")
' <<< "$release" >/dev/null || die "$release_tag is not a published release"
gh release download "$release_tag" --repo epsalmond/codex --pattern SHA256SUMS --output "$work/SHA256SUMS"

check_asset_digest() {
  local name=$1 digest=$2
  jq -e --arg name "$name" --arg digest "sha256:$digest" '
    any(.assets[]; .name == $name and .state == "uploaded" and .digest == $digest)
  ' <<< "$release" >/dev/null || die "$name does not match the published asset digest"
}

manifest_digest=$(sha256sum "$work/SHA256SUMS")
check_asset_digest SHA256SUMS "${manifest_digest%% *}"
digests=()
for target in aarch64-apple-darwin x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu; do
  asset="codex-$target.tar.gz"
  digest=$(awk -v asset="$asset" '$2 == asset { print $1 }' "$work/SHA256SUMS")
  [[ "$digest" =~ ^[0-9a-f]{64}$ ]] || die "expected one checksum for $asset in SHA256SUMS"
  check_asset_digest "$asset" "$digest"
  digests+=("$digest")
done
bash "$script_dir/render-brew-formula.sh" "$release_tag" "$source_version" "${digests[@]}" > "$work/formula"

# Keep the token out of the remote URL, git's argv, and credential caches.
cat > "$work/askpass" <<'ASKPASS'
#!/bin/sh
case "$1" in
  "Password for 'https://x-access-token@github.com': ")
    printf '%s\n' "$HOMEBREW_TAP_TOKEN"
    ;;
  *) exit 1 ;;
esac
ASKPASS
chmod 700 "$work/askpass"
tap_dir="$work/tap"
tap_ref=refs/heads/main

tap_git() {
  LC_ALL=C GIT_ASKPASS="$work/askpass" GIT_TERMINAL_PROMPT=0 \
    git -c credential.helper= -c credential.username=x-access-token -c credential.useHttpPath=false "$@"
}

retry() {
  local operation=$1 attempt status
  shift
  for attempt in 1 2 3; do
    if "$@"; then
      return 0
    else
      status=$?
    fi
    printf 'update-homebrew-tap: %s failed on attempt %s/3 (exit %s)\n' \
      "$operation" "$attempt" "$status" >&2
    if (( attempt < 3 )); then
      sleep "$((2 ** attempt))"
    fi
  done
  return "$status"
}

clone_tap() {
  rm -rf "$tap_dir" || return $?
  tap_git clone --quiet --depth 1 --single-branch --branch main \
    https://github.com/epsalmond/homebrew-codex-shake.git "$tap_dir"
}

retry 'git clone' clone_tap
base=$(git -C "$tap_dir" rev-parse HEAD)
if [[ -n "${EXPECTED_TAP_HEAD:-}" && "$base" != "$EXPECTED_TAP_HEAD" ]]; then
  die "tap head is $base, expected $EXPECTED_TAP_HEAD"
fi

formula="$tap_dir/Formula/codex-shake.rb"
if [[ -f "$formula" ]]; then
  if cmp -s "$work/formula" "$formula"; then
    echo 'Homebrew formula is unchanged; skipping tap commit'
    exit 0
  fi
  current_tag=$(sed -n 's/^# Source release: //p' "$formula")
  current_version=$(sed -n 's/^  version "\([0-9.]*\)"$/\1/p' "$formula")
  new_version=$(sed -n 's/^  version "\([0-9.]*\)"$/\1/p' "$work/formula")
  [[ -n "$current_tag" && "$current_version" =~ ^[0-9]+(\.[0-9]+)+$ ]] ||
    die 'could not identify the existing formula release and version'
  python3 -I - "$current_version" "$new_version" "$current_tag" "$release_tag" <<'PYTHON'
import sys

current, new, current_tag, new_tag = sys.argv[1:]
current_version = tuple(map(int, current.split(".")))
new_version = tuple(map(int, new.split(".")))
if new_version < current_version or (new_version == current_version and new_tag != current_tag):
    sys.exit(f"update-homebrew-tap: tap is already at a newer or equal version ({current_tag})")
PYTHON
fi

mkdir -p "$tap_dir/Formula"
cp "$work/formula" "$formula"
git -C "$tap_dir" add -- Formula/codex-shake.rb
git -C "$tap_dir" -c user.name=codex-fork-release -c user.email=epsalmond@gmail.com \
  commit --quiet -m "codex-shake $release_tag"

# The commit is a direct child of base. Reuse the same lease across retries
# so a concurrent tap update cannot be replaced, even if git saw a new tip.
retry 'git push' tap_git -C "$tap_dir" push --force-with-lease="$tap_ref:$base" origin "HEAD:$tap_ref"
