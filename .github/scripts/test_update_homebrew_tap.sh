#!/usr/bin/env bash
# Exercise the updater with a local bare tap and a read-only GitHub fixture.
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export TEST_DIR="$work" REAL_GIT
REAL_GIT=$(command -v git)
export GIT_ALLOW_PROTOCOL=file GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0="url.file://$work/tap.git.insteadOf"
export GIT_CONFIG_VALUE_0=https://github.com/epsalmond/homebrew-codex-shake.git
export HOMEBREW_TAP_TOKEN=fixture-secret-value

git init --quiet --bare --initial-branch=main "$work/tap.git"
git clone --quiet "$work/tap.git" "$work/seed"
git -C "$work/seed" -c user.name=test -c user.email=test@example.com commit --quiet --allow-empty -m seed
git -C "$work/seed" push --quiet origin main
mkdir "$work/bin"
export TEST_RELEASE_TAG
TEST_RELEASE_TAG=local-features-v0.179.0-main-r20261219135845.000000000000299bb5f104c426ed000000000000012600000002

for target in aarch64-apple-darwin x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu; do
  printf '%064d  codex-%s.tar.gz\n' 1 "$target"
done > "$work/SHA256SUMS"

cat > "$work/bin/gh" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
case "$*" in
  "api repos/epsalmond/codex/releases/tags/$TEST_RELEASE_TAG")
    manifest_digest=$(sha256sum "$TEST_DIR/${TEST_MANIFEST:-SHA256SUMS}")
    jq -Rn --arg manifest_digest "sha256:${manifest_digest%% *}" --arg tag "$TEST_RELEASE_TAG" --argjson draft "${TEST_DRAFT:-false}" '
      {tag_name: $tag, draft: $draft, published_at: "2026-12-19T14:00:00Z",
        assets: ([inputs | split("  ") | {name: .[1], digest: ("sha256:" + .[0]), state: "uploaded"}] +
          [{name: "SHA256SUMS", digest: $manifest_digest, state: "uploaded"}])}
    ' < "$TEST_DIR/SHA256SUMS"
    ;;
  "release download $TEST_RELEASE_TAG --repo epsalmond/codex --pattern SHA256SUMS --output "*)
    cp "$TEST_DIR/${TEST_MANIFEST:-SHA256SUMS}" "${@: -1}"
    ;;
  *) printf 'Unexpected gh arguments: %s\n' "$*" >&2; exit 1 ;;
esac
MOCK

cat > "$work/bin/git" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
[[ "$*" != *"$HOMEBREW_TAP_TOKEN"* ]]
if [[ " $* " == *" clone "* ]]; then
  [[ " $* " == *" $GIT_CONFIG_VALUE_0 "* ]]
  [[ -n "${GIT_ASKPASS:-}" && "$GIT_TERMINAL_PROMPT" == 0 ]]
  [[ $("$GIT_ASKPASS" "Password for 'https://x-access-token@github.com': ") == "$HOMEBREW_TAP_TOKEN" ]]
  if [[ ! -e "$TEST_DIR/clone-failed" ]]; then
    touch "$TEST_DIR/clone-failed"
    echo 'fatal: simulated clone connection failure' >&2
    exit 128
  fi
elif [[ " $* " == *" push "* ]]; then
  printf '%s\n' "$*" >> "$TEST_DIR/pushes"
  if [[ "${TEST_RACE:-}" == 1 && ! -e "$TEST_DIR/race" ]]; then
    "$REAL_GIT" -C "$TEST_DIR/seed" pull --quiet --ff-only
    "$REAL_GIT" -C "$TEST_DIR/seed" -c user.name=test -c user.email=test@example.com \
      commit --quiet --allow-empty -m concurrent
    "$REAL_GIT" -C "$TEST_DIR/seed" push --quiet origin main
    "$REAL_GIT" -C "$TEST_DIR/seed" rev-parse HEAD > "$TEST_DIR/race"
  fi
  if [[ ! -e "$TEST_DIR/push-failed" ]]; then
    touch "$TEST_DIR/push-failed"
    echo 'fatal: simulated push connection failure' >&2
    exit 128
  fi
fi
exec "$REAL_GIT" "$@"
MOCK

printf '#!/bin/sh\nexit 0\n' > "$work/bin/sleep"
chmod +x "$work/bin/"*
export PATH="$work/bin:$PATH"
update() {
  bash "$script_dir/update-homebrew-tap.sh" "$TEST_RELEASE_TAG" > "$work/log" 2>&1
}
expect_failure() {
  local diagnostic=$1
  if update || ! grep -Fq "$diagnostic" "$work/log"; then
    printf 'Expected update to fail with: %s\n' "$diagnostic" >&2
    cat "$work/log" >&2
    exit 1
  fi
}
assert_secret_hidden() {
  if grep -Fq "$HOMEBREW_TAP_TOKEN" "$work/log"; then
    echo 'Unexpected credential in update output' >&2
    exit 1
  fi
}
tip() {
  "$REAL_GIT" -C "$work/tap.git" rev-parse HEAD
}

base=$(tip)
update || { cat "$work/log" >&2; exit 1; }
grep -Fq 'git clone' "$work/log"
grep -Fq 'fatal: simulated clone connection failure' "$work/log"
grep -Fq 'git push' "$work/log"
grep -Fq 'fatal: simulated push connection failure' "$work/log"
assert_secret_hidden
[[ $(wc -l < "$work/pushes") == 2 ]]
grep -Fq -- "--force-with-lease=refs/heads/main:$base" "$work/pushes"
"$REAL_GIT" -C "$work/tap.git" show HEAD:Formula/codex-shake.rb > "$work/formula"
grep -Fxq "# Source release: $TEST_RELEASE_TAG" "$work/formula"
[[ $("$REAL_GIT" -C "$work/tap.git" rev-parse HEAD^) == "$base" ]]

published=$(tip)
update || { cat "$work/log" >&2; exit 1; }
[[ $(tip) == "$published" && $(wc -l < "$work/pushes") == 2 ]]

new_tag=$TEST_RELEASE_TAG
TEST_RELEASE_TAG=${new_tag%2}1
expect_failure 'already at a newer or equal version'
[[ $(tip) == "$published" && $(wc -l < "$work/pushes") == 2 ]]

TEST_RELEASE_TAG=${new_tag%2}3
TEST_DRAFT=true expect_failure 'is not a published release'
sed '1s/^0/1/' "$work/SHA256SUMS" > "$work/mismatch"
TEST_MANIFEST=mismatch expect_failure 'does not match the published asset digest'
EXPECTED_TAP_HEAD="$base" expect_failure "tap head is $published, expected $base"
[[ $(tip) == "$published" && $(wc -l < "$work/pushes") == 2 ]]

TEST_RACE=1 expect_failure 'stale info'
[[ $(tip) == "$(cat "$work/race")" ]]
[[ $(wc -l < "$work/pushes") == 5 ]]
assert_secret_hidden

echo 'Update Homebrew tap tests passed'
