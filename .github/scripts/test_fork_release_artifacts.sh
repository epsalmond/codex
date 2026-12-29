#!/usr/bin/env bash
# Execute the publisher's real shell steps offline, including older source
# helpers, distinct Linux glibc versions, and missing ARM artifact failures.
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
workflow="$script_dir/../workflows/fork-release.yml"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# Extract a named step's literal run block without a third-party YAML parser.
step() {
  awk -v name="$1" '
    /^      - / { selected = ($0 == "      - name: " name); run = 0 }
    selected && /^        run: \|$/ { run = 1; next }
    run && /^          / { print substr($0, 11) }
  ' "$workflow"
}

mkdir -p "$work/.github/scripts" "$work/fork-release-tools/.github/scripts" \
  "$work/stubs" "$work/dist" "$work/payload" "$work/codex-rs/tui/src"
cp "$script_dir/build-fork-deb.sh" "$script_dir/fork-release-baseline.py" "$work/.github/scripts/"
cp "$script_dir/fork-release-notes.sh" "$script_dir/render-brew-formula.sh" \
  "$script_dir/update-homebrew-tap.sh" \
  "$work/fork-release-tools/.github/scripts/"
# Fail if a dispatch against old source accidentally uses its stale helpers.
for helper in fork-release-notes.sh render-brew-formula.sh update-homebrew-tap.sh; do
  printf '#!/bin/bash\nexit 99\n' > "$work/.github/scripts/$helper"
done
printf 'pub(crate) const SHAKE_FEATURE_VERSION: &str = "0.4.0";\n' > "$work/codex-rs/tui/src/fork_update.rs"
printf '#!/bin/sh\necho fixture\n' > "$work/payload/codex"
cp "$work/payload/codex" "$work/payload/codex-code-mode-host"

cd "$work"
export GIT_ALLOW_PROTOCOL=file GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
git init -q
git -c user.name=Test -c user.email=test@example.com add .
git -c user.name=Test -c user.email=test@example.com commit -qm source
export RELEASE_SHA
RELEASE_SHA=$(git rev-parse HEAD)
export GITHUB_WORKSPACE="$work" FORK_REPO=epsalmond/codex FORK_BRANCH=main
export RELEASE_TAG="local-features-v0.167.1-main-r20261111000000.abcdef123456"
export SOURCE_VERSION=0.167.1 STABLE_LINEAGE=none INCLUDED_UPSTREAM_MAIN_SHA=none
export SOURCE_KIND=branch-merge GH_TOKEN=offline BUILD_REVISION=fixture
export GITHUB_OUTPUT="$work/outputs" FORK_DEB_SKIP_SHLIBDEPS=1
export PATH="$work/stubs:$PATH"
cat > stubs/gh <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
if [[ "$1" == api && "$2" == --paginate ]]; then
  printf '[]\n'
elif [[ "$1" == api && "$2" == repos/*/git/ref/tags/* ]]; then
  printf 'commit\t%s\n' "$RELEASE_SHA"
elif [[ "$1 $2" == 'release create' ]]; then
  printf '%s\n' "$@" > "$GITHUB_WORKSPACE/published-args"
elif [[ "$*" == "api repos/$FORK_REPO/releases/tags/$RELEASE_TAG" ]]; then
  test -s "$GITHUB_WORKSPACE/published-args"
  (
    cd "$GITHUB_WORKSPACE/dist"
    cat SHA256SUMS
    sha256sum SHA256SUMS
  ) | jq -Rn --arg tag "$RELEASE_TAG" '
    {tag_name: $tag, draft: false, published_at: "2026-11-11T00:00:00Z",
      assets: [inputs | split("  ") | {name: .[1], digest: ("sha256:" + .[0]), state: "uploaded"}]}
  '
elif [[ "$*" == "release download $RELEASE_TAG --repo $FORK_REPO --pattern SHA256SUMS --output "* ]]; then
  cp "$GITHUB_WORKSPACE/dist/SHA256SUMS" "${@: -1}"
else
  echo "Unexpected gh invocation: $*" >&2
  exit 1
fi
STUB
chmod +x stubs/gh

targets=(x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu aarch64-apple-darwin)
for target in "${targets[@]}"; do
  printf '%s\n' "$target" > payload/target
  tar -C payload -czf "dist/codex-$target.tar.gz" codex codex-code-mode-host target
  tar -C payload -czf "dist/codex-symbols-$target.tar.gz" codex
done
ldd --version | awk 'NR == 1 { print $NF }' > dist/glibc-version-x86_64-unknown-linux-gnu.txt
printf '9.99\n' > dist/glibc-version-aarch64-unknown-linux-gnu.txt
bash -c "$(step 'Prepare amd64 glibc metadata')"
cmp dist/glibc-version-x86_64-unknown-linux-gnu.txt dist/glibc-version.txt
bash -c "$(step 'Build .deb package')"
export DEB_NAME
DEB_NAME=$(sed -n 's/^deb_name=//p' "$GITHUB_OUTPUT")
[[ "$(dpkg-deb -f "dist/$DEB_NAME" Architecture)" == amd64 ]]
[[ "$(dpkg-deb -f "dist/$DEB_NAME" Depends)" == "libc6 (>= $(cat dist/glibc-version.txt))" ]]

verify=$(step 'Verify artifacts and compose release body')
bash -c "$verify"
expected=()
for target in "${targets[@]}"; do
  expected+=("codex-$target.tar.gz" "codex-symbols-$target.tar.gz")
done
expected+=("$DEB_NAME")
diff -u <(printf '%s\n' "${expected[@]}" | sort) <(awk '{print $2}' dist/SHA256SUMS | sort)
grep -Fq 'codex-aarch64-unknown-linux-gnu.tar.gz) (glibc 9.99+)' release-body.md

for missing in codex-aarch64-unknown-linux-gnu.tar.gz \
  codex-symbols-aarch64-unknown-linux-gnu.tar.gz glibc-version-aarch64-unknown-linux-gnu.txt; do
  mv "dist/$missing" "$work/missing"
  if bash -c "$verify" > "$work/negative.log" 2>&1; then
    echo "publisher accepted missing $missing" >&2
    exit 1
  fi
  mv "$work/missing" "dist/$missing"
done
# Recreate the manifest after the negative checks, then check exact upload args.
bash -c "$verify"
bash -c "$(step 'Create immutable release after identity verification')"
diff -u <(printf 'dist/%s\n' "${expected[@]}" SHA256SUMS | sort) \
  <(sed -n '/^dist\//p' published-args | sort)

# The real tap updater reads the mocked release and can only push to a local tap.
git init --quiet --bare --initial-branch=main "$work/tap.git"
git push --quiet "$work/tap.git" HEAD:main
GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0="url.file://$work/tap.git.insteadOf" \
  GIT_CONFIG_VALUE_0=https://github.com/epsalmond/homebrew-codex-shake.git \
  HOMEBREW_TAP_TOKEN=offline EXPECTED_TAP_HEAD='' bash -c "$(step 'Update Homebrew tap')"
git --git-dir="$work/tap.git" show HEAD:Formula/codex-shake.rb > rendered-codex-shake.rb
arm_sha=$(sha256sum dist/codex-aarch64-unknown-linux-gnu.tar.gz | cut -d ' ' -f1)
grep -Fq "sha256 \"$arm_sha\"" rendered-codex-shake.rb
grep -Fq '/codex-aarch64-unknown-linux-gnu.tar.gz"' rendered-codex-shake.rb

# The build job must smoke-test the packaged archive's installed daemon layout
# after packaging and before uploading release artifacts, with failure diagnostics.
build_job=$(sed -n '/^  build:$/,/^  recover_mac:$/p' "$workflow")
package_line=$(grep -Fn 'name: Package archive' <<< "$build_job" | cut -d: -f1)
smoke_line=$(grep -Fn 'fork-release-daemon-smoke.py' <<< "$build_job" | cut -d: -f1)
# shellcheck disable=SC2016 # GitHub expression is literal workflow text.
upload_line=$(grep -Fn 'name: release-${{ matrix.target }}' <<< "$build_job" | cut -d: -f1)
[[ -n "$package_line" && -n "$smoke_line" && -n "$upload_line" ]]
(( package_line < smoke_line && smoke_line < upload_line ))
# shellcheck disable=SC2016 # GitHub expression is literal workflow text.
grep -Fq 'name: daemon-smoke-diagnostics-${{ matrix.target }}' <<< "$build_job"

# The publisher's updated helpers must come from the workflow-commit checkout.
publish_job=$(sed -n '/^  publish:$/,$p' "$workflow")
# shellcheck disable=SC2016 # GitHub expression is literal workflow text.
grep -Fq 'ref: ${{ github.sha }}' <<< "$publish_job"
grep -Fq 'path: fork-release-tools' <<< "$publish_job"
grep -Fq 'runner: ubuntu-22.04-arm' "$workflow"
# The reusable validation also runs this regression from the workflow commit,
# since candidate_sha may predate both this test and the new publisher steps.
validation="$script_dir/../workflows/fork-upstream-validation.yml"
# shellcheck disable=SC2016 # Verify the literal path used by Actions.
grep -Fxq '          bash "$GITHUB_WORKSPACE/fork-release-tools/.github/scripts/test_fork_release_artifacts.sh"' "$validation"
# shellcheck disable=SC2016 # Verify the literal path used by Actions.
grep -Fxq '          bash "$GITHUB_WORKSPACE/fork-release-tools/.github/scripts/test_fork_release_mac_recovery.sh"' "$validation"
# shellcheck disable=SC2016 # Verify the literal path used by Actions.
grep -Fxq '          python3 "$GITHUB_WORKSPACE/fork-release-tools/.github/scripts/test_fork_release_daemon_smoke.py"' "$validation"
grep -Fxq '            .github/workflows' "$validation"
echo 'fork-release artifact tests passed'
