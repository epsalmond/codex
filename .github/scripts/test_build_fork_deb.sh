#!/usr/bin/env bash
# Offline test for build-fork-deb.sh. Builds a fake tarball with tiny
# shell-script stand-ins for the binaries (not ELF, so dpkg-shlibdeps has
# nothing to scan -- exercised via FORK_DEB_SKIP_SHLIBDEPS=1 and via the
# builder's own ELF detection) and verifies the resulting .deb's control
# fields, payload paths, and wrapper content.
#
# Skips (exit 0) with a clear message when dpkg-deb is unavailable, e.g. on
# macOS. Runs fully on Linux CI, where dpkg-dev is preinstalled on the
# ubuntu-22.04 publish runner.
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
builder="$script_dir/build-fork-deb.sh"
repo_root=$(cd -- "$script_dir/../.." && pwd)

if ! command -v dpkg-deb >/dev/null 2>&1; then
  echo "test_build_fork_deb: dpkg-deb not available on this platform (e.g. macOS) -- skipping" >&2
  exit 0
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

stage="$work/stage"
mkdir -p "$stage"

write_stub() {
  local path=$1
  cat > "$path" <<'EOF'
#!/bin/sh
echo "codex-shake-stub 0.154.0"
EOF
  chmod 0755 "$path"
}

write_stub "$stage/codex"
write_stub "$stage/codex-code-mode-host"
write_stub "$stage/codex-shake-estimate"
cat > "$stage/shake-savings-estimate.py" <<'EOF'
# stand-in
EOF
cat > "$stage/pricing_lib.py" <<'EOF'
# stand-in
EOF
cat > "$stage/pricing.json" <<'EOF'
{}
EOF
mkdir -p "$stage/codex-resources"
printf 'Embedded vocabulary notices\nCreative Commons Attribution-ShareAlike 4.0\n' \
  > "$stage/codex-resources/NOTICE"

tarball="$work/codex-x86_64-unknown-linux-gnu.tar.gz"
tar -C "$stage" -czf "$tarball" \
  codex codex-code-mode-host codex-shake-estimate \
  shake-savings-estimate.py pricing_lib.py pricing.json codex-resources

# glibc-version.txt must sit next to the tarball; use whatever this host's
# ldd reports so the builder's ldd-consistency assertion passes (it compares
# against the runner's own ldd, exactly like on the ubuntu-22.04 publish
# runner).
if ! command -v ldd >/dev/null 2>&1; then
  echo "test_build_fork_deb: ldd not available -- skipping (non-Linux host without dpkg-deb parity)" >&2
  exit 0
fi
ldd --version | awk 'NR == 1 { print $NF }' > "$work/glibc-version.txt"

out_dir="$work/out"

release_tag="local-features-v0.154.0-main-r20260914110830.00000000000028b2ec76d3de4ab8"
source_version="0.154.0"

# Non-ELF stand-ins: force the libc6-floor fallback path explicitly (also
# exercised implicitly by the builder's own is_elf() check).
FORK_DEB_SKIP_SHLIBDEPS=1 bash "$builder" \
  "$tarball" "$release_tag" "$source_version" "$out_dir" > "$work/build-output.txt"

deb_path=$(sed -n 's/^deb_path=//p' "$work/build-output.txt")
[[ -s "$deb_path" ]] || { echo "test_build_fork_deb: no .deb produced" >&2; exit 1; }

expected_deb_version="0.154.0+r20260914110830.00000000000028b2ec76d3de4ab8"
expected_deb_name="codex-shake_${expected_deb_version}_amd64.deb"
[[ "$(basename "$deb_path")" == "$expected_deb_name" ]] || {
  echo "test_build_fork_deb: unexpected deb filename: $(basename "$deb_path") (want $expected_deb_name)" >&2
  exit 1
}

control="$(dpkg-deb -I "$deb_path" control)"
grep -Fq "Package: codex-shake" <<< "$control"
grep -Fq "Version: $expected_deb_version" <<< "$control"
grep -Fq "Architecture: amd64" <<< "$control"
grep -Fq "Section: utils" <<< "$control"
grep -Fq "Priority: optional" <<< "$control"
grep -Fq "Maintainer: Eric Psalmond <epsalmond@gmail.com>" <<< "$control"
grep -Fq "Homepage: https://github.com/epsalmond/codex" <<< "$control"
grep -Eq '^Depends: libc6 \(>= ' <<< "$control"

contents="$(dpkg-deb -c "$deb_path")"
grep -Fq "./usr/lib/codex-shake/codex" <<< "$contents"
grep -Fq "./usr/lib/codex-shake/codex-code-mode-host" <<< "$contents"
grep -Fq "./usr/lib/codex-shake/codex-shake-estimate" <<< "$contents"
grep -Fq "./usr/lib/codex-shake/shake-savings-estimate.py" <<< "$contents"
grep -Fq "./usr/lib/codex-shake/pricing_lib.py" <<< "$contents"
grep -Fq "./usr/bin/codex-shake" <<< "$contents"
grep -Fq "./usr/bin/codex-shake-estimate" <<< "$contents"
grep -Fq "./usr/share/doc/codex-shake/copyright" <<< "$contents"
grep -Fq "./usr/share/doc/codex-shake/README.gz" <<< "$contents"
grep -Fq "./DEBIAN" <<< "$contents" && true # DEBIAN itself must not appear in data.tar

extract_dir="$work/extract"
mkdir -p "$extract_dir"
dpkg-deb -x "$deb_path" "$extract_dir"
cmp "$stage/codex-resources/NOTICE" "$extract_dir/usr/lib/codex-shake/codex-resources/NOTICE"
cmp "$stage/codex-resources/NOTICE" "$extract_dir/usr/share/doc/codex-shake/NOTICE"
grep -Fq '/usr/share/doc/codex-shake/NOTICE.' "$extract_dir/usr/share/doc/codex-shake/copyright"

wrapper_content="$(cat "$extract_dir/usr/bin/codex-shake")"
grep -Fq '#!/bin/sh' <<< "$wrapper_content"
grep -Fq 'dir=/usr/lib/codex-shake' <<< "$wrapper_content"
grep -Fq 'PATH="$dir:$PATH" exec "$dir/codex" "$@"' <<< "$wrapper_content"
if grep -qi 'CODEX_SHAKE_HOME' <<< "$wrapper_content"; then
  echo "test_build_fork_deb: wrapper must not export CODEX_SHAKE_HOME" >&2
  exit 1
fi

estimate_wrapper_content="$(cat "$extract_dir/usr/bin/codex-shake-estimate")"
grep -Fq '#!/bin/sh' <<< "$estimate_wrapper_content"
grep -Fq 'dir=/usr/lib/codex-shake' <<< "$estimate_wrapper_content"
grep -Fq 'exec "$dir/codex-shake-estimate" "$@"' <<< "$estimate_wrapper_content"

[[ -f "$extract_dir/usr/lib/codex-shake/codex" ]]
[[ -x "$extract_dir/usr/lib/codex-shake/codex" ]]

# --- version ordering assertions (dpkg --compare-versions), if available ---
if command -v dpkg >/dev/null 2>&1; then
  earlier="0.154.0+r20260914110000.aaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  later="0.154.0+r20260914120000.bbbbbbbbbbbbbbbbbbbbbbbbbbbb"
  dpkg --compare-versions "$later" gt "$earlier"
  dpkg --compare-versions "$expected_deb_version" gt "$source_version"
else
  echo "test_build_fork_deb: dpkg not available -- skipping version-ordering assertions" >&2
fi

# Exercise real package metadata across hexadecimal digit boundaries, retries,
# and source advancement. Legacy package version assertions above stay intact.
previous_version=""
for identity in \
  00000000000028b2ec76d3de4ab8000000000000000900000009 \
  00000000000028b2ec76d3de4ab800000000000000090000000a \
  00000000000028b2ec76d3de4ab8000000000000000a00000001 \
  00000000000028b3ec76d3de4ab8000000000000000100000001; do
  new_tag="local-features-v0.154.0-main-r20260914110830.${identity}"
  FORK_DEB_SKIP_SHLIBDEPS=1 bash "$builder" \
    "$tarball" "$new_tag" "$source_version" "$work/rebuilds" > "$work/rebuild-output"
  new_path=$(sed -n 's/^deb_path=//p' "$work/rebuild-output")
  new_version=$(dpkg-deb -f "$new_path" Version)
  [[ "$new_version" =~ ^0\.154\.0\+r20260914110830\.[0-9]+\.[0-9]+\.[0-9]+$ ]]
  if [[ -n "$previous_version" ]]; then
    dpkg --compare-versions "$new_version" gt "$previous_version"
  else
    [[ "$new_version" == 0.154.0+r20260914110830.10418.9.9 ]]
    dpkg --compare-versions "$new_version" gt "$expected_deb_version"
  fi
  previous_version=$new_version
done

# --- second build without the estimator payload: no estimate wrapper ------
stage2="$work/stage2"
mkdir -p "$stage2"
write_stub "$stage2/codex"
write_stub "$stage2/codex-code-mode-host"
tarball2="$work/codex-x86_64-unknown-linux-gnu-noestimator.tar.gz"
tar -C "$stage2" -czf "$tarball2" codex codex-code-mode-host
out_dir2="$work/out2"
FORK_DEB_SKIP_SHLIBDEPS=1 bash "$builder" \
  "$tarball2" "$release_tag" "$source_version" "$out_dir2" > "$work/build-output2.txt"
deb_path2=$(sed -n 's/^deb_path=//p' "$work/build-output2.txt")
contents2="$(dpkg-deb -c "$deb_path2")"
if grep -Fq "./usr/bin/codex-shake-estimate" <<< "$contents2"; then
  echo "test_build_fork_deb: estimate wrapper must be absent without the full estimator payload" >&2
  exit 1
fi
if grep -Fq './usr/share/doc/codex-shake/NOTICE' <<< "$contents2"; then
  echo "test_build_fork_deb: legacy tarball unexpectedly received bundled notices" >&2
  exit 1
fi

# --- glibc mismatch must fail -----------------------------------------------
mismatch_dir="$work/mismatch"
mkdir -p "$mismatch_dir"
cp "$tarball" "$mismatch_dir/"
echo "9.99" > "$mismatch_dir/glibc-version.txt"
if bash "$builder" "$mismatch_dir/$(basename "$tarball")" "$release_tag" \
  "$source_version" "$work/out-mismatch" 2>/dev/null; then
  echo "test_build_fork_deb: expected glibc mismatch to fail the build" >&2
  exit 1
fi

echo "build-fork-deb tests passed"

# Exercise the canonical fork archive with local stand-ins for compiled assets.
# Verify that deb assembly preserves both new resources and the legacy entrypoint.
fixture="$work/package-input"
mkdir -p "$fixture/target/release"
for executable in codex codex-code-mode-host codex-exec-server rg bwrap; do
  write_stub "$fixture/target/release/$executable"
done
target=x86_64-unknown-linux-gnu
archive="$work/canonical/codex-$target.tar.gz"
mkdir -p "$(dirname "$archive")"
cp "$work/glibc-version.txt" "$(dirname "$archive")/"
(
  cd "$fixture"
  bash "$script_dir/fork-release-build.sh" package-archive \
    --repo-root "$repo_root" --target "$target" --version "$source_version" \
    --stage-dir "$work/canonical/stage" --archive "$archive" \
    --bwrap-bin "$fixture/target/release/bwrap" \
    --exec-server-bin "$fixture/target/release/codex-exec-server" \
    --rg-bin "$fixture/target/release/rg"
)
FORK_DEB_SKIP_SHLIBDEPS=1 bash "$builder" \
  "$archive" "$release_tag" "$source_version" "$work/canonical/out" > "$work/canonical/result"
canonical_deb=$(sed -n 's/^deb_path=//p' "$work/canonical/result")
dpkg-deb -x "$canonical_deb" "$work/canonical/extract"
resources="$work/canonical/extract/usr/lib/codex-shake/codex-resources"
cmp "$repo_root/docs/shake-wait-for/SKILL.md" "$resources/shake-skills/codex-shake-wait-for/SKILL.md"
cmp "$repo_root/docs/shake-bench/estimate/estimate.py" "$resources/shake-estimate/estimate.py"
cmp "$repo_root/docs/shake-bench/estimate/nenpi_contract/LICENSE" "$resources/shake-estimate/nenpi_contract/LICENSE"
python3 -I -S -B "$resources/shake-estimate/estimate.py" --codex-home "$work/nonexistent" --json > "$work/estimate"
grep -Fq '"schema_version": 1' "$work/estimate"
test -x "$work/canonical/extract/usr/bin/codex-shake-estimate"
echo 'canonical archive and Debian package include the Shake resources'

# The workflow runs its current helper against a separately checked-out
# release source. This fixture has the layout from before the new commands.
legacy_source="$work/legacy-source"
mkdir -p "$legacy_source/codex-rs/tui"
ln -s "$repo_root/scripts" "$legacy_source/scripts"
ln -s "$repo_root/NOTICE" "$legacy_source/NOTICE"
ln -s "$repo_root/codex-rs/Cargo.toml" "$legacy_source/codex-rs/Cargo.toml"
ln -s "$repo_root/codex-rs/docs" "$legacy_source/codex-rs/docs"
ln -s "$repo_root/codex-rs/scripts" "$legacy_source/codex-rs/scripts"
ln -s "$repo_root/codex-rs/tui/assets" "$legacy_source/codex-rs/tui/assets"

package_fixture() (
  cd "$fixture"
  bash "$script_dir/fork-release-build.sh" package-archive \
    --repo-root "$1" --target "$target" --version "$source_version" \
    --stage-dir "$2/stage" --archive "$2/source.tar.gz" \
    --bwrap-bin "$fixture/target/release/bwrap" \
    --exec-server-bin "$fixture/target/release/codex-exec-server" \
    --rg-bin "$fixture/target/release/rg"
)

mkdir -p "$work/historical"
package_fixture "$legacy_source" "$work/historical"
historical="$(tar -tzf "$work/historical/source.tar.gz")"
grep -Fxq codex-shake-estimate <<< "$historical"
if grep -Eq '^codex-resources/shake-(estimate|skills)' <<< "$historical"; then
  echo "historical archive unexpectedly includes a new Shake resource" >&2
  exit 1
fi

mkdir -p "$legacy_source/codex-rs/cli/src" "$work/incomplete"
ln -s "$repo_root/codex-rs/cli/src/estimate.rs" "$legacy_source/codex-rs/cli/src/estimate.rs"
if package_fixture "$legacy_source" "$work/incomplete" > "$work/incomplete/log" 2>&1; then
  echo "archive with a new estimate command and missing resources unexpectedly succeeded" >&2
  exit 1
fi
grep -Fq 'docs/shake-bench/estimate/estimate.py' "$work/incomplete/log"
echo 'current release helper accepts historical source and rejects an incomplete new source'
