#!/usr/bin/env bash
# Automated tests for scripts/shake-local-install.sh --build-host support.
# Uses stubbed bradpc-build, ssh, sha256sum, and remote cargo/rustc binaries
# in isolated temporary directories so no real network, Rust build, or /var/tmp
# state is touched.
set -euo pipefail

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
script="$repo_root/scripts/shake-local-install.sh"
identity_helper="$repo_root/.github/scripts/fork-build-identity.py"

test_root=$(mktemp -d)
trap 'rm -rf "$test_root"' EXIT

tests_run=0
tests_failed=0

fail() {
  printf 'FAIL: %s\n' "$*" >&2
  return 1
}

assert_contains() {
  local haystack=$1 needle=$2 label=${3:-output}
  if ! grep -Fq -- "$needle" <<< "$haystack"; then
    printf 'FAIL: expected %s to contain:\n  %s\nactual:\n%s\n' "$label" "$needle" "$haystack" >&2
    return 1
  fi
}

assert_not_contains() {
  local haystack=$1 needle=$2 label=${3:-output}
  if grep -Fq -- "$needle" <<< "$haystack"; then
    printf 'FAIL: expected %s NOT to contain:\n  %s\nactual:\n%s\n' "$label" "$needle" "$haystack" >&2
    return 1
  fi
}

assert_eq() {
  local actual=$1 expected=$2 label=${3:-value}
  if [[ "$actual" != "$expected" ]]; then
    printf 'FAIL: %s mismatch: actual=%q expected=%q\n' "$label" "$actual" "$expected" >&2
    return 1
  fi
}

run_test() {
  local name=$1 rc=0
  tests_run=$((tests_run + 1))
  printf '=== %s ===\n' "$name"
  set +e
  (
    set -euo pipefail
    "$name"
  )
  rc=$?
  set -e
  if ((rc == 0)); then
    printf 'PASS: %s\n' "$name"
  else
    printf 'FAILED: %s (exit %d)\n' "$name" "$rc" >&2
    tests_failed=$((tests_failed + 1))
  fi
}

# Create a self-contained git repo + bare origin remote matching the layout
# expected by shake-local-install.sh and fork-release-build.sh.
create_fixture_repo() {
  local dir=$1
  local with_origin=${2:-true}
  local repo="$dir/repo"
  local origin="$dir/origin.git"

  mkdir -p \
    "$repo/codex-rs/tui/src" \
    "$repo/codex-rs/docs/shake-bench/scripts" \
    "$repo/.github/actions/setup-rusty-v8" \
    "$repo/.github/scripts" \
    "$repo/scripts"

  cat > "$repo/codex-rs/Cargo.toml" <<'EOF'
[workspace.package]
version = "0.0.0"
EOF
  cat > "$repo/codex-rs/Cargo.lock" <<'EOF'
version = 4
[[package]]
name = "codex-cli"
version = "0.0.0"
EOF
  cat > "$repo/codex-rs/tui/src/fork_update.rs" <<'EOF'
pub(crate) const SHAKE_FEATURE_VERSION: &str = "0.4.0";
EOF
  cat > "$repo/.gitignore" <<'EOF'
target/
EOF

  cat > "$repo/codex-rs/docs/shake-bench/scripts/codex-shake-estimate" <<'EOF'
#!/bin/sh
exit 0
EOF
  cp "$repo/codex-rs/docs/shake-bench/scripts/codex-shake-estimate" \
    "$repo/codex-rs/docs/shake-bench/scripts/shake-savings-estimate.py"
  chmod 755 \
    "$repo/codex-rs/docs/shake-bench/scripts/codex-shake-estimate" \
    "$repo/codex-rs/docs/shake-bench/scripts/shake-savings-estimate.py"
  printf '# pricing\n' > "$repo/codex-rs/docs/shake-bench/scripts/pricing_lib.py"
  printf '{}\n' > "$repo/codex-rs/docs/shake-bench/pricing.json"

  cat > "$repo/.github/actions/setup-rusty-v8/action.yml" <<'EOF'
runs:
  steps:
    - name: setup rusty_v8
      run: |
        printf 'v8\n' > "$RUNNER_TEMP/v8.a"
        printf 'binding\n' > "$RUNNER_TEMP/v8.rs"
        printf 'RUSTY_V8_ARCHIVE=%s\n' "$RUNNER_TEMP/v8.a" >> "$GITHUB_ENV"
        printf 'RUSTY_V8_SRC_BINDING_PATH=%s\n' "$RUNNER_TEMP/v8.rs" >> "$GITHUB_ENV"
EOF

  cat > "$repo/.github/scripts/archive-release-symbols-and-strip-binaries.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
target="" archive_dir=""
while (($# > 0)); do
  case "$1" in
    --target) target=$2; shift 2 ;;
    --archive-dir) archive_dir=$2; shift 2 ;;
    *) shift ;;
  esac
done
printf 'symbols\n' > "$archive_dir/codex-symbols-$target.tar.gz"
EOF
  chmod 755 "$repo/.github/scripts/archive-release-symbols-and-strip-binaries.sh"

  cat > "$repo/scripts/build_codex_package.py" <<'EOF'
#!/usr/bin/env python3
import argparse
from pathlib import Path
import shutil

parser = argparse.ArgumentParser()
parser.add_argument("--entrypoint-bin", required=True)
parser.add_argument("--code-mode-host-bin", required=True)
parser.add_argument("--package-dir", required=True)
parser.add_argument("--bwrap-bin")
args, _ = parser.parse_known_args()

stage = Path(args.package_dir)
(stage / "bin").mkdir(parents=True, exist_ok=True)
(stage / "codex-path").mkdir(parents=True, exist_ok=True)
(stage / "codex-resources").mkdir(parents=True, exist_ok=True)
(stage / "codex-package.json").write_text("{}", encoding="utf-8")
shutil.copy2(args.entrypoint_bin, stage / "bin" / "codex")
shutil.copy2(args.code_mode_host_bin, stage / "bin" / "codex-code-mode-host")
rg = stage / "codex-path" / "rg"
rg.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
rg.chmod(0o755)
if args.bwrap_bin:
    shutil.copy2(args.bwrap_bin, stage / "codex-resources" / "bwrap")
EOF
  chmod 755 "$repo/scripts/build_codex_package.py"

  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null git -C "$repo" init -q -b main
  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null git -C "$repo" add .
  GIT_AUTHOR_NAME=Test GIT_AUTHOR_EMAIL=test@example.com \
    GIT_COMMITTER_NAME=Test GIT_COMMITTER_EMAIL=test@example.com \
    GIT_AUTHOR_DATE="2026-12-18T12:00:00Z" \
    GIT_COMMITTER_DATE="2026-12-18T12:00:00Z" \
    GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
    git -C "$repo" commit -qm "fixture commit"

  if [[ "$with_origin" == true ]]; then
    GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null git init --bare -q "$origin"
    GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null git -C "$repo" remote add origin "https://codex.invalid/epsalmond/codex.git"
    GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
      GIT_CONFIG_COUNT=1 \
      GIT_CONFIG_KEY_0="url.file://$origin.insteadOf" \
      GIT_CONFIG_VALUE_0="https://codex.invalid/epsalmond/codex.git" \
      git -C "$repo" push -q origin main
  fi
}

# Build a stubbed environment containing:
# - local PATH with stubbed bradpc-build and ssh (and NO rustc/cargo to prove
#   the install host does not require Rust toolchains)
# - remote toolchain bin (stubbed rustc, cargo, pkg-config) used when the
#   stubbed bradpc-build executes the remote build script
# - staged checkout copy of scripts/shake-local-install.sh and .github/scripts/*
# - fake remote root mapping /var/tmp/codex-shake-build -> $dir/remote-var-tmp/codex-shake-build
setup_stub_env() {
  local dir=$1
  mkdir -p \
    "$dir/local-bin" \
    "$dir/remote-bin" \
    "$dir/remote-stage/scripts" \
    "$dir/remote-stage/.github/scripts" \
    "$dir/remote-var-tmp/codex-shake-build" \
    "$dir/tmp" \
    "$dir/logs"

  cp "$script" "$dir/remote-stage/scripts/shake-local-install.sh"
  cp "$repo_root/.github/scripts/fork-release-build.sh" \
    "$repo_root/.github/scripts/fork-build-identity.py" \
    "$dir/remote-stage/.github/scripts/"
  chmod 755 "$dir/remote-stage/scripts/shake-local-install.sh" \
    "$dir/remote-stage/.github/scripts/fork-release-build.sh"

  # Remote toolchain stubs (only on PATH inside stubbed bradpc-build).
  cat > "$dir/remote-bin/rustc" <<'EOF'
#!/bin/sh
if [ "${1:-}" = "-V" ]; then
  echo "rustc 1.99.1 (fixture)"
  exit 0
fi
printf 'host: x86_64-unknown-linux-gnu\n'
EOF
  cat > "$dir/remote-bin/pkg-config" <<'EOF'
#!/bin/sh
exit 0
EOF
  cat > "$dir/remote-bin/curl" <<'EOF'
#!/bin/sh
exit 0
EOF
  cat > "$dir/remote-bin/cargo" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
if [[ "${1:-}" == "-V" ]]; then
  echo "cargo 1.99.1 (fixture)"
  exit 0
fi
printf '%s\n' "$CODEX_FORK_RELEASE_TAG" >> "$STUB_LOGS/remote-cargo.log"
printf 'ARCHIVE=%s BINDING=%s TARGET=%s\n' \
  "${RUSTY_V8_ARCHIVE:-}" "${RUSTY_V8_SRC_BINDING_PATH:-}" "${RUSTY_V8_TARGET:-}" >> "$STUB_LOGS/remote-rusty-v8.log"
mkdir -p target/release
build_rev=$(python3 "$STUB_IDENTITY_HELPER" describe "$CODEX_FORK_RELEASE_TAG")
cat > target/release/codex <<BIN
#!/bin/sh
if [ "\$1" = "-V" ]; then
  printf 'codex-cli 0.163.0\n'
  exit 0
fi
printf 'codex-cli 0.163.0\nShake feature version: 0.4.0\nCLI build: %s\nSource commit: %s\nRelease tag: %s\n' \
  "$build_rev" "$CODEX_FORK_SOURCE_SHA" "$CODEX_FORK_RELEASE_TAG"
BIN
cat > target/release/codex-code-mode-host <<'BIN'
#!/bin/sh
exit 0
BIN
cat > target/release/bwrap <<'BIN'
#!/bin/sh
exit 0
BIN
chmod 755 target/release/codex target/release/codex-code-mode-host target/release/bwrap
EOF
  chmod 755 "$dir/remote-bin/rustc" "$dir/remote-bin/pkg-config" "$dir/remote-bin/curl" "$dir/remote-bin/cargo"

  # Stub bradpc-build on local PATH.
  cat > "$dir/local-bin/bradpc-build" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf 'HOST_SET=%s HOST=%s DISTRO_SET=%s DISTRO=%s ARGS=%s\n' \
  "${BRADPC_BUILD_HOST+1}" "${BRADPC_BUILD_HOST:-}" \
  "${BRADPC_BUILD_DISTRO+1}" "${BRADPC_BUILD_DISTRO:-}" "$*" >> "$STUB_LOGS/bradpc-build.log"

if [[ -n "${STUB_BRADPC_EXIT:-}" ]]; then
  exit "$STUB_BRADPC_EXIT"
fi

# Verify expected bradpc-build flags precede "--".
flags=()
while (($# > 0)); do
  if [[ "$1" == "--" ]]; then
    shift
    break
  fi
  flags+=("$1")
  shift
done
printf '%s\n' "${flags[*]}" > "$STUB_LOGS/bradpc-flags.log"

if [[ "${1:-}" != "bash" || "${2:-}" != "-c" ]]; then
  printf 'stub bradpc-build: unexpected command: %s\n' "$*" >&2
  exit 91
fi
remote_script=$3
shift 3
# $1 is "_" (bash $0 placeholder); remaining args are $1..$10 of remote_build_script.
script_argv0=$1
shift
args=("$@")

# Record the raw remote work dir argument before mapping /var/tmp -> fake root.
printf '%s\n' "${args[5]}" > "$STUB_LOGS/bradpc-raw-rwork.log"
printf '%s\n' "${args[3]}" > "$STUB_LOGS/bradpc-build-num.log"

# Map /var/tmp/codex-shake-build into our isolated fake remote dir.
if [[ "${args[5]}" == /var/tmp/codex-shake-build/* || "${args[5]}" == /var/tmp/codex-shake-build ]]; then
  args[5]="${STUB_REMOTE_VAR_TMP}${args[5]#/var/tmp}"
fi

# Optional hook: force a tag mismatch during remote --dry-run by bumping build_num.
if [[ "${STUB_FORCE_TAG_MISMATCH:-}" == "1" ]]; then
  args[3]=$((args[3] + 5))
fi

# Optional hook: record seeded counter before shake-local-install.sh runs.
if [[ "${STUB_RECORD_SEEDED_COUNTER:-}" == "1" ]]; then
  remote_script="${remote_script/dry_rc=0/if [[ -f \"\$rcounter\" ]]; then cat \"\$rcounter\" > \"$STUB_LOGS/seeded-counter.txt\"; else printf \"%s\\n\" ABSENT > \"$STUB_LOGS/seeded-counter.txt\"; fi
dry_rc=0}"
fi

# Optional hook: force remote --dry-run to print stdout and fail with exit 17.
if [[ "${STUB_FORCE_REMOTE_DRY_RUN_FAIL:-}" == "1" ]]; then
  cat > "$STUB_REMOTE_STAGE/scripts/shake-local-install.sh" <<'DRYFAIL'
#!/bin/sh
printf 'captured-dry-run-stdout\n'
exit 17
DRYFAIL
  chmod 755 "$STUB_REMOTE_STAGE/scripts/shake-local-install.sh"
fi

# Simulate bradpc-build's codex setup hook exporting rusty_v8 env vars for a
# different Cargo.lock, plus rewrite the test fixture's network origin URL to
# the local bare origin repo.
(
  cd "$STUB_REMOTE_STAGE"
  if [[ -n "${STUB_ORIGIN_BARE:-}" ]]; then
    export GIT_CONFIG_COUNT=1
    export GIT_CONFIG_KEY_0="url.file://${STUB_ORIGIN_BARE}.insteadOf"
    export GIT_CONFIG_VALUE_0="https://codex.invalid/epsalmond/codex.git"
  fi
  if [[ -n "${STUB_LEAK_RUSTY_V8:-}" ]]; then
    export RUSTY_V8_ARCHIVE="$STUB_LEAK_RUSTY_V8/wrong-v8.a"
    export RUSTY_V8_SRC_BINDING_PATH="$STUB_LEAK_RUSTY_V8/wrong-v8.rs"
    export RUSTY_V8_TARGET="wrong-target"
  fi
  PATH="$STUB_REMOTE_BIN:$PATH" \
    bash -c "$remote_script" "$script_argv0" "${args[@]}"
)

# Optional hook: replace the built tarball's codex binary with one reporting
# a bad version (keeping sha256 valid) to test install-host verify-version.
if [[ "${STUB_CORRUPT_BINARY_VERSION:-}" == "1" ]]; then
  archive="${args[5]}/work/out/codex-${args[4]}.tar.gz"
  repack=$(mktemp -d)
  tar -xzf "$archive" -C "$repack"
  cat > "$repack/bin/codex" <<'BADBIN'
#!/bin/sh
if [ "$1" = "-V" ]; then
  printf 'codex-cli 0.163.0\n'
  exit 0
fi
printf 'codex-cli 0.163.0\nShake feature version: 0.4.0\nCLI build: local 999\nSource commit: 0000000000000000000000000000000000000000\nRelease tag: wrong-tag\n'
BADBIN
  chmod 755 "$repack/bin/codex"
  tar -C "$repack" -czf "$archive" .
  rm -rf "$repack"
fi
EOF
  chmod 755 "$dir/local-bin/bradpc-build"

  # Stub ssh on local PATH.
  cat > "$dir/local-bin/ssh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >> "$STUB_LOGS/ssh.log"

if [[ -n "${STUB_SSH_EXIT:-}" ]]; then
  exit "$STUB_SSH_EXIT"
fi

# Support --host forwarding tests (non-WSL ssh commands).
remote_cmd=${*: -1}
if [[ "$remote_cmd" != wsl.exe* ]]; then
  if [[ "$remote_cmd" == *mktemp* ]]; then
    mktemp -d "$STUB_TMP/fake-host.XXXXXX"
    exit 0
  fi
  if [[ "$remote_cmd" == *"tar -C"* ]]; then
    cat >/dev/null
    exit 0
  fi
  printf '%s\n' "$remote_cmd" >> "$STUB_LOGS/ssh-host-cmd.log"
  exit 0
fi

# WSL SSH command: read stdin script, map /var/tmp/codex-shake-build into fake remote root.
stdin_script=$(cat)
printf '%s\n' "$stdin_script" >> "$STUB_LOGS/wsl-stdin.log"
mapped_script=${stdin_script//\/var\/tmp\/codex-shake-build/${STUB_REMOTE_VAR_TMP}\/codex-shake-build}

if [[ "${STUB_CORRUPT_TRANSFER:-}" == "1" && "$stdin_script" == *"exec cat --"* ]]; then
  # Corrupt transferred bytes so local sha256 != remote sha256.
  printf 'corrupted-archive-bytes\n'
  exit 0
fi

bash -s <<< "$mapped_script"
EOF
  chmod 755 "$dir/local-bin/ssh"

  # Populate a rustc/cargo-free wrapper bin directory so we verify --build-host
  # does not require rustc or cargo on the install host.
  for tool in bash sh env git tar gzip readlink ln ls cp cmp install tee awk sed tr grep sort mkdir rm mv chmod cat mktemp dirname uname python3 sha256sum date head tail cut; do
    real_path=$(command -v "$tool" 2>/dev/null || true)
    if [[ -n "$real_path" && ! -e "$dir/local-bin/$tool" ]]; then
      ln -s "$real_path" "$dir/local-bin/$tool"
    fi
  done
}

# ---- Tests -------------------------------------------------------------------

test_help_and_argument_validation() {
  local d="$test_root/arg-validation"
  mkdir -p "$d"
  create_fixture_repo "$d" true

  local out rc
  out=$(bash "$script" --help)
  assert_contains "$out" "--build-host HOST" "--help"
  assert_contains "$out" "BRADPC_BUILD_DISTRO" "--help"

  rc=0; out=$(bash "$script" --build-host bradpc 2>&1) || rc=$?
  assert_eq "$rc" "2" "missing commitish exit code"

  rc=0; out=$(bash "$script" --repo "$d/repo" --build-host other-box HEAD 2>&1) || rc=$?
  assert_eq "$rc" "1" "unsupported build-host exit code"
  assert_contains "$out" "unsupported --build-host 'other-box'"

  rc=0; out=$(bash "$script" --repo "$d/repo" --host bradpc HEAD 2>&1) || rc=$?
  assert_eq "$rc" "1" "--host bradpc exit code"
  assert_contains "$out" "use --build-host bradpc"

  rc=0; out=$(bash "$script" --repo "$d/repo" --build-host bradpc --ci-identity 10.1 HEAD 2>&1) || rc=$?
  assert_eq "$rc" "1" "--build-host + --ci-identity exit code"
  assert_contains "$out" "--build-host cannot be combined with --ci-identity"

  rc=0; out=$(bash "$script" --repo "$d/repo" --build-host bradpc --discard --dry-run HEAD 2>&1) || rc=$?
  assert_eq "$rc" "1" "--discard + --dry-run exit code"
  assert_contains "$out" "--discard cannot be combined with --dry-run"

  rc=0; out=$(bash "$script" --repo "$d/repo" --build-host bradpc --work-dir relative/dir HEAD 2>&1) || rc=$?
  assert_eq "$rc" "1" "relative --work-dir exit code"
  assert_contains "$out" "must be an absolute path"

  rc=0; out=$(bash "$script" --repo "$d/repo" --build-host -oProxyCommand=bad HEAD 2>&1) || rc=$?
  assert_eq "$rc" "1" "leading-dash --build-host exit code"
  assert_contains "$out" "must not start with '-'"

  rc=0; out=$(BRADPC_BUILD_HOST='-bad' bash "$script" --repo "$d/repo" --build-host bradpc HEAD 2>&1) || rc=$?
  assert_eq "$rc" "1" "leading-dash BRADPC_BUILD_HOST exit code"
  assert_contains "$out" "invalid BRADPC_BUILD_HOST"

  rc=0; out=$(bash "$script" --repo "$d/repo" --build-host bradpc --work-dir /var/tmp/codex-shake-build/../escape HEAD 2>&1) || rc=$?
  assert_eq "$rc" "1" "dotdot --work-dir exit code"
  assert_contains "$out" "must not contain '.' or '..' segments"

  rc=0; out=$(bash "$script" --repo "$d/repo" --build-host bradpc --work-dir /var/tmp/codex-shake-build/. HEAD 2>&1) || rc=$?
  assert_eq "$rc" "1" "dot --work-dir exit code"
  assert_contains "$out" "must not contain '.' or '..' segments"

  rc=0; out=$(bash "$script" --repo "$d/repo" --build-host bradpc --work-dir /var/tmp/codex-shake-build/./sub HEAD 2>&1) || rc=$?
  assert_eq "$rc" "1" "mid-dot --work-dir exit code"
  assert_contains "$out" "must not contain '.' or '..' segments"

  rc=0; out=$(bash "$script" --repo "$d/repo" --build-host bradpc --work-dir /var/tmp/codex-shake-build HEAD 2>&1) || rc=$?
  assert_eq "$rc" "1" "base --work-dir exit code"
  assert_contains "$out" "must be a subdirectory, not /var/tmp/codex-shake-build itself"

  rc=0; out=$(BRADPC_BUILD_DISTRO='bad;distro' bash "$script" --repo "$d/repo" --build-host bradpc HEAD 2>&1) || rc=$?
  assert_eq "$rc" "1" "invalid distro exit code"
  assert_contains "$out" "invalid BRADPC_BUILD_DISTRO"

  rc=0; out=$(BRADPC_BUILD_USER='bad user' bash "$script" --repo "$d/repo" --build-host bradpc HEAD 2>&1) || rc=$?
  assert_eq "$rc" "1" "invalid user exit code"
  assert_contains "$out" "invalid BRADPC_BUILD_USER"

  rc=0; out=$(BRADPC_BUILD_USER='root' bash "$script" --repo "$d/repo" --build-host bradpc HEAD 2>&1) || rc=$?
  assert_eq "$rc" "1" "non-build BRADPC_BUILD_USER exit code"
  assert_contains "$out" "BRADPC_BUILD_USER=root is not supported"

  # Repo without origin/fork remote fails before incrementing counter.
  local d2="$test_root/no-origin"
  mkdir -p "$d2"
  create_fixture_repo "$d2" false
  rc=0
  out=$(CODEX_SHAKE_HOME="$d2/home" CODEX_SHAKE_BUILD_COUNTER="$d2/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    bash "$script" --repo "$d2/repo" --version 0.163.0 --build-host bradpc --dry-run HEAD 2>&1) || rc=$?
  assert_eq "$rc" "1" "missing remote exit code"
  assert_contains "$out" "cannot determine remote clone URL"
  [[ ! -e "$d2/counter" ]] || fail "counter should not be created on remote-URL failure"

  # Non-symlink current refuses before counter allocation or dry-run.
  mkdir -p "$d/bad-home/current"
  rc=0
  out=$(CODEX_SHAKE_HOME="$d/bad-home" CODEX_SHAKE_BUILD_COUNTER="$d/bad-counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc --dry-run HEAD 2>&1) || rc=$?
  assert_eq "$rc" "1" "non-symlink current exit code"
  assert_contains "$out" "not a symlink"
  [[ ! -e "$d/bad-counter" ]] || fail "counter should not be created when current is not a symlink"
}

test_dry_run_without_rust_toolchain() {
  local d="$test_root/dry-run"
  mkdir -p "$d"
  create_fixture_repo "$d" true
  setup_stub_env "$d"
  printf '7\n' > "$d/counter"

  local sha sha12 out
  sha=$(git -C "$d/repo" rev-parse HEAD)
  sha12=${sha:0:12}

  out=$(
    PATH="$d/local-bin" \
    TMPDIR="$d/tmp" \
    CODEX_SHAKE_HOME="$d/home" \
    CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    STUB_LOGS="$d/logs" \
    STUB_TMP="$d/tmp" \
    STUB_REMOTE_VAR_TMP="$d/remote-var-tmp" \
    STUB_REMOTE_STAGE="$d/remote-stage" \
    STUB_REMOTE_BIN="$d/remote-bin" \
    STUB_IDENTITY_HELPER="$identity_helper" \
    bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc --dry-run HEAD
  )

  assert_contains "$out" "commit        $sha"
  assert_contains "$out" "CLI build     local 8"
  assert_contains "$out" "build host    bradpc (epsal@bradpc, WSL BRADPC-Build as build)"
  assert_contains "$out" "remote work   /var/tmp/codex-shake-build/$sha12 (removed on success)"
  assert_eq "$(cat "$d/counter")" "7" "dry-run must not advance counter"
  [[ ! -e "$d/home" ]] || fail "dry-run must not create CODEX_SHAKE_HOME"
  [[ ! -e "$d/logs/bradpc-build.log" ]] || fail "dry-run must not invoke bradpc-build"
  [[ ! -e "$d/logs/ssh.log" ]] || fail "dry-run must not invoke ssh"
}

test_end_to_end_counter_seed_build_transfer_verify_activate_cleanup() {
  local d="$test_root/e2e-n42"
  mkdir -p "$d/home" "$d/bin"
  create_fixture_repo "$d" true
  setup_stub_env "$d"
  printf '41\n' > "$d/counter"
  ln -s "previous-tag" "$d/home/current"

  local sha sha12 expected_tag out
  sha=$(git -C "$d/repo" rev-parse HEAD)
  sha12=${sha:0:12}
  expected_tag=$(python3 "$identity_helper" allocate \
    --repo-root "$d/repo" --sha "$sha" --version 0.163.0 \
    --kind local --counter-file "$d/counter" --preview | sed -n 's/^release_tag=//p')

  out=$(
    PATH="$d/local-bin" \
    TMPDIR="$d/tmp" \
    CODEX_SHAKE_HOME="$d/home" \
    CODEX_SHAKE_BIN_DIR="$d/bin" \
    CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    STUB_LOGS="$d/logs" \
    STUB_TMP="$d/tmp" \
    STUB_REMOTE_VAR_TMP="$d/remote-var-tmp" \
    STUB_REMOTE_STAGE="$d/remote-stage" \
    STUB_REMOTE_BIN="$d/remote-bin" \
    STUB_ORIGIN_BARE="$d/origin.git" \
    STUB_IDENTITY_HELPER="$identity_helper" \
    STUB_RECORD_SEEDED_COUNTER=1 \
    STUB_LEAK_RUSTY_V8="$d/leaked-v8" \
    bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc HEAD 2>&1
  )

  # 1. Install host allocated 42 and seeded build host counter to 41 (N-1).
  assert_eq "$(cat "$d/counter")" "42" "install host counter"
  assert_eq "$(cat "$d/logs/seeded-counter.txt")" "41" "seeded remote counter (N-1)"
  assert_eq "$(cat "$d/logs/bradpc-build-num.log")" "42" "build_num passed to bradpc-build"

  # 2. bradpc-build used --bradpc-only --wait-for-slot, did NOT set
  #    BRADPC_BUILD_HOST (preserving Wake-on-LAN), and cleared leaked RUSTY_V8_*.
  assert_eq "$(cat "$d/logs/bradpc-flags.log")" "--bradpc-only --wait-for-slot" "bradpc-build flags"
  assert_eq "$(cat "$d/logs/bradpc-raw-rwork.log")" "/var/tmp/codex-shake-build/$sha12" "default remote work dir"
  assert_contains "$(cat "$d/logs/bradpc-build.log")" "HOST_SET= HOST= DISTRO_SET= DISTRO="
  assert_eq "$(cat "$d/logs/remote-cargo.log")" "$expected_tag" "remote cargo stamped tag"
  assert_not_contains "$(cat "$d/logs/remote-rusty-v8.log")" "wrong-v8" "leaked RUSTY_V8_* must be cleared"
  assert_not_contains "$(cat "$d/logs/remote-rusty-v8.log")" "wrong-target" "leaked RUSTY_V8_TARGET must be cleared"
  assert_contains "$(cat "$d/logs/remote-rusty-v8.log")" "/work/out/v8.a" "inner build must resolve rusty_v8 for sha"

  # 3. Transfer used WSL SSH path with ConnectTimeout and -- separator, and verified sha256.
  assert_contains "$(cat "$d/logs/ssh.log")" "-o ConnectTimeout=15"
  assert_contains "$(cat "$d/logs/ssh.log")" "-- epsal@bradpc wsl.exe -d BRADPC-Build -u build --cd ~ --exec /bin/bash -s"
  assert_contains "$out" "verified sha256"

  # 4. Install, verify-version, activate, and last-local-deploy.json succeeded.
  [[ -x "$d/home/$expected_tag/codex" ]] || fail "installed codex binary missing"
  assert_eq "$(readlink "$d/home/current")" "$expected_tag" "activated current symlink"
  [[ -f "$d/home/last-local-deploy.json" ]] || fail "last-local-deploy.json missing"
  assert_contains "$(cat "$d/home/last-local-deploy.json")" "\"oldTarget\": \"previous-tag\""
  assert_contains "$(cat "$d/home/last-local-deploy.json")" "\"newTarget\": \"$expected_tag\""
  assert_contains "$(cat "$d/home/last-local-deploy.json")" "\"sourceCommit\": \"$sha12\""

  # 5. Cleanup: local staging dir and remote managed work dir both removed.
  [[ ! -e "$d/home/$expected_tag.partial" ]] || fail "partial install dir left behind"
  [[ -z "$(ls -A "$d/tmp")" ]] || fail "local staging dir left in TMPDIR: $(ls -A "$d/tmp")"
  [[ ! -e "$d/remote-var-tmp/codex-shake-build/$sha12" ]] || fail "remote managed work dir was not cleaned up"
}

test_first_build_counter_n1_leaves_remote_counter_absent() {
  local d="$test_root/e2e-n1"
  mkdir -p "$d/home" "$d/bin"
  create_fixture_repo "$d" true
  setup_stub_env "$d"

  local sha expected_tag
  sha=$(git -C "$d/repo" rev-parse HEAD)
  expected_tag=$(python3 "$identity_helper" allocate \
    --repo-root "$d/repo" --sha "$sha" --version 0.163.0 \
    --kind local --counter-file "$d/counter" --preview | sed -n 's/^release_tag=//p')

  PATH="$d/local-bin" \
  TMPDIR="$d/tmp" \
  CODEX_SHAKE_HOME="$d/home" \
  CODEX_SHAKE_BIN_DIR="$d/bin" \
  CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
  SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
  STUB_LOGS="$d/logs" \
  STUB_TMP="$d/tmp" \
  STUB_REMOTE_VAR_TMP="$d/remote-var-tmp" \
  STUB_REMOTE_STAGE="$d/remote-stage" \
  STUB_REMOTE_BIN="$d/remote-bin" \
  STUB_ORIGIN_BARE="$d/origin.git" \
  STUB_IDENTITY_HELPER="$identity_helper" \
  STUB_RECORD_SEEDED_COUNTER=1 \
  bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc HEAD >/dev/null 2>&1

  assert_eq "$(cat "$d/counter")" "1" "first install counter"
  assert_eq "$(cat "$d/logs/seeded-counter.txt")" "ABSENT" "remote counter absent when N=1"
  assert_eq "$(readlink "$d/home/current")" "$expected_tag" "activated N=1 tag"
}

test_no_activate_keep_worktree_explicit_user_remote_repo_and_discard() {
  local d="$test_root/keep-and-discard"
  mkdir -p "$d/home" "$d/bin"
  create_fixture_repo "$d" true
  setup_stub_env "$d"
  ln -s "keep-current-tag" "$d/home/current"

  local sha sha12 expected_tag out
  sha=$(git -C "$d/repo" rev-parse HEAD)
  sha12=${sha:0:12}
  expected_tag=$(python3 "$identity_helper" allocate \
    --repo-root "$d/repo" --sha "$sha" --version 0.163.0 \
    --kind local --counter-file "$d/counter" --preview | sed -n 's/^release_tag=//p')

  out=$(
    PATH="$d/local-bin" \
    TMPDIR="$d/tmp" \
    CODEX_SHAKE_HOME="$d/home" \
    CODEX_SHAKE_BIN_DIR="$d/bin" \
    CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    STUB_LOGS="$d/logs" \
    STUB_TMP="$d/tmp" \
    STUB_REMOTE_VAR_TMP="$d/remote-var-tmp" \
    STUB_REMOTE_STAGE="$d/remote-stage" \
    STUB_REMOTE_BIN="$d/remote-bin" \
    STUB_IDENTITY_HELPER="$identity_helper" \
    bash "$script" --repo "$d/repo" --remote-repo "$d/repo" --version 0.163.0 \
      --build-host alice@bradpc --no-activate --keep-worktree HEAD 2>&1
  )

  assert_contains "$(cat "$d/logs/bradpc-build.log")" "HOST_SET=1 HOST=alice@bradpc"
  assert_contains "$(cat "$d/logs/ssh.log")" "-- alice@bradpc wsl.exe -d BRADPC-Build -u build"
  [[ -x "$d/home/$expected_tag/codex" ]] || fail "installed binary missing with --no-activate"
  assert_eq "$(readlink "$d/home/current")" "keep-current-tag" "current must stay unchanged with --no-activate"
  [[ ! -e "$d/home/last-local-deploy.json" ]] || fail "last-local-deploy.json must not be written with --no-activate"
  [[ -d "$d/remote-var-tmp/codex-shake-build/$sha12/work/src" ]] || fail "remote worktree should be kept with --keep-worktree"
  [[ ! -e "$d/remote-var-tmp/codex-shake-build/$sha12/repo" ]] || fail "remote clone should not be created when --remote-repo is passed"

  # --discard removes the kept remote work dir.
  out=$(
    PATH="$d/local-bin" \
    TMPDIR="$d/tmp" \
    STUB_LOGS="$d/logs" \
    STUB_TMP="$d/tmp" \
    STUB_REMOTE_VAR_TMP="$d/remote-var-tmp" \
    bash "$script" --repo "$d/repo" --build-host alice@bradpc --discard "$sha12" 2>&1
  )
  assert_contains "$out" "removed "
  assert_contains "$out" "/codex-shake-build/$sha12"
  [[ ! -e "$d/remote-var-tmp/codex-shake-build/$sha12" ]] || fail "--discard did not remove remote work dir"

  # Second --discard is a clean no-op.
  out=$(
    PATH="$d/local-bin" \
    TMPDIR="$d/tmp" \
    STUB_LOGS="$d/logs" \
    STUB_TMP="$d/tmp" \
    STUB_REMOTE_VAR_TMP="$d/remote-var-tmp" \
    bash "$script" --repo "$d/repo" --build-host alice@bradpc --discard "$sha12" 2>&1
  )
  assert_contains "$out" "nothing to remove"

  # --discard refuses to remove an unmarked directory.
  mkdir -p "$d/remote-var-tmp/codex-shake-build/$sha12"
  printf 'user data\n' > "$d/remote-var-tmp/codex-shake-build/$sha12/keep.txt"
  local rc=0
  out=$(
    PATH="$d/local-bin" \
    TMPDIR="$d/tmp" \
    STUB_LOGS="$d/logs" \
    STUB_TMP="$d/tmp" \
    STUB_REMOTE_VAR_TMP="$d/remote-var-tmp" \
    bash "$script" --repo "$d/repo" --build-host alice@bradpc --discard "$sha12" 2>&1
  ) || rc=$?
  assert_eq "$rc" "1" "unmarked discard exit code"
  assert_contains "$out" "not a work directory this script made"
  [[ -f "$d/remote-var-tmp/codex-shake-build/$sha12/keep.txt" ]] || fail "unmarked dir must not be deleted"
}

test_remote_dry_run_tag_mismatch_stops_before_cargo() {
  local d="$test_root/tag-mismatch"
  mkdir -p "$d/home" "$d/bin"
  create_fixture_repo "$d" true
  setup_stub_env "$d"
  printf '5\n' > "$d/counter"

  local rc=0 out
  out=$(
    PATH="$d/local-bin" \
    TMPDIR="$d/tmp" \
    CODEX_SHAKE_HOME="$d/home" \
    CODEX_SHAKE_BIN_DIR="$d/bin" \
    CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    STUB_LOGS="$d/logs" \
    STUB_TMP="$d/tmp" \
    STUB_REMOTE_VAR_TMP="$d/remote-var-tmp" \
    STUB_REMOTE_STAGE="$d/remote-stage" \
    STUB_REMOTE_BIN="$d/remote-bin" \
    STUB_ORIGIN_BARE="$d/origin.git" \
    STUB_IDENTITY_HELPER="$identity_helper" \
    STUB_FORCE_TAG_MISMATCH=1 \
    bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc HEAD 2>&1
  ) || rc=$?

  assert_eq "$rc" "1" "tag mismatch exit code"
  assert_contains "$out" "build host tag mismatch"
  [[ ! -e "$d/logs/remote-cargo.log" ]] || fail "cargo must not run after tag mismatch"
  [[ ! -e "$d/logs/ssh.log" ]] || fail "ssh transfer must not run after tag mismatch"
  [[ -z "$(ls -A "$d/home")" ]] || fail "nothing should be installed on tag mismatch"
  [[ -z "$(ls -A "$d/tmp")" ]] || fail "local temp dir must be cleaned on tag mismatch"
}

test_sha256_mismatch_aborts_install_and_cleans_local_tmp() {
  local d="$test_root/sha-mismatch"
  mkdir -p "$d/home" "$d/bin"
  create_fixture_repo "$d" true
  setup_stub_env "$d"
  ln -s "old-good-tag" "$d/home/current"

  local sha sha12 rc=0 out
  sha=$(git -C "$d/repo" rev-parse HEAD)
  sha12=${sha:0:12}

  out=$(
    PATH="$d/local-bin" \
    TMPDIR="$d/tmp" \
    CODEX_SHAKE_HOME="$d/home" \
    CODEX_SHAKE_BIN_DIR="$d/bin" \
    CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    STUB_LOGS="$d/logs" \
    STUB_TMP="$d/tmp" \
    STUB_REMOTE_VAR_TMP="$d/remote-var-tmp" \
    STUB_REMOTE_STAGE="$d/remote-stage" \
    STUB_REMOTE_BIN="$d/remote-bin" \
    STUB_ORIGIN_BARE="$d/origin.git" \
    STUB_IDENTITY_HELPER="$identity_helper" \
    STUB_CORRUPT_TRANSFER=1 \
    bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc HEAD 2>&1
  ) || rc=$?

  assert_eq "$rc" "1" "sha256 mismatch exit code"
  assert_contains "$out" "sha256 mismatch"
  assert_eq "$(readlink "$d/home/current")" "old-good-tag" "current untouched on sha256 mismatch"
  assert_eq "$(ls "$d/home")" "current" "no release dir installed on sha256 mismatch"
  [[ -z "$(ls -A "$d/tmp")" ]] || fail "local staging dir must be cleaned on sha256 mismatch"
  [[ -d "$d/remote-var-tmp/codex-shake-build/$sha12" ]] || fail "remote work dir should remain for retry/inspection on transfer failure"
}

test_verify_version_failure_on_install_host_aborts_before_activation() {
  local d="$test_root/verify-fail"
  mkdir -p "$d/home" "$d/bin"
  create_fixture_repo "$d" true
  setup_stub_env "$d"
  ln -s "old-good-tag" "$d/home/current"

  local rc=0 out
  out=$(
    PATH="$d/local-bin" \
    TMPDIR="$d/tmp" \
    CODEX_SHAKE_HOME="$d/home" \
    CODEX_SHAKE_BIN_DIR="$d/bin" \
    CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    STUB_LOGS="$d/logs" \
    STUB_TMP="$d/tmp" \
    STUB_REMOTE_VAR_TMP="$d/remote-var-tmp" \
    STUB_REMOTE_STAGE="$d/remote-stage" \
    STUB_REMOTE_BIN="$d/remote-bin" \
    STUB_ORIGIN_BARE="$d/origin.git" \
    STUB_IDENTITY_HELPER="$identity_helper" \
    STUB_CORRUPT_BINARY_VERSION=1 \
    bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc HEAD 2>&1
  ) || rc=$?

  assert_eq "$rc" "1" "verify-version failure exit code"
  assert_contains "$out" "installed binary verification failed"
  assert_eq "$(readlink "$d/home/current")" "old-good-tag" "current untouched on verify failure"
  assert_eq "$(ls "$d/home")" "current" "partial dir cleaned and final dir not created"
  [[ -z "$(ls -A "$d/tmp")" ]] || fail "local staging dir must be cleaned on verify failure"
}

test_bradpc_build_failure_propagates_exit_code_and_cleans_local_tmp() {
  local d="$test_root/bradpc-fail"
  mkdir -p "$d/home" "$d/bin"
  create_fixture_repo "$d" true
  setup_stub_env "$d"

  local sha sha12 rc=0 out
  sha=$(git -C "$d/repo" rev-parse HEAD)
  sha12=${sha:0:12}

  out=$(
    PATH="$d/local-bin" \
    TMPDIR="$d/tmp" \
    CODEX_SHAKE_HOME="$d/home" \
    CODEX_SHAKE_BIN_DIR="$d/bin" \
    CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    STUB_LOGS="$d/logs" \
    STUB_TMP="$d/tmp" \
    STUB_REMOTE_VAR_TMP="$d/remote-var-tmp" \
    STUB_REMOTE_STAGE="$d/remote-stage" \
    STUB_REMOTE_BIN="$d/remote-bin" \
    STUB_IDENTITY_HELPER="$identity_helper" \
    STUB_BRADPC_EXIT=75 \
    bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc HEAD 2>&1
  ) || rc=$?

  assert_eq "$rc" "75" "bradpc-build exit code propagation"
  assert_contains "$out" "remote build on bradpc failed (exit 75)"
  assert_contains "$out" "--build-host bradpc --discard $sha12"
  [[ ! -e "$d/logs/ssh.log" ]] || fail "ssh transfer must not run when bradpc-build fails"
  [[ -z "$(ls -A "$d/home")" ]] || fail "nothing installed when bradpc-build fails"
  [[ -z "$(ls -A "$d/tmp")" ]] || fail "local staging dir must be cleaned on bradpc-build failure"
}

test_custom_work_dir_keeps_remote_out_and_refuses_discard() {
  local d="$test_root/custom-work-dir"
  local custom_rwork="$d/custom-remote-work"
  mkdir -p "$d/home" "$d/bin"
  create_fixture_repo "$d" true
  setup_stub_env "$d"

  PATH="$d/local-bin" \
  TMPDIR="$d/tmp" \
  CODEX_SHAKE_HOME="$d/home" \
  CODEX_SHAKE_BIN_DIR="$d/bin" \
  CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
  SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
  STUB_LOGS="$d/logs" \
  STUB_TMP="$d/tmp" \
  STUB_REMOTE_VAR_TMP="$d/remote-var-tmp" \
  STUB_REMOTE_STAGE="$d/remote-stage" \
  STUB_REMOTE_BIN="$d/remote-bin" \
  STUB_ORIGIN_BARE="$d/origin.git" \
  STUB_IDENTITY_HELPER="$identity_helper" \
  bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc \
    --work-dir "$custom_rwork" HEAD >/dev/null 2>&1

  [[ -s "$custom_rwork/work/out/codex-x86_64-unknown-linux-gnu.tar.gz" ]] ||
    fail "custom --work-dir should keep work/out archive"
  [[ ! -e "$custom_rwork/shake-home" ]] || fail "throwaway shake-home should be cleaned"
  [[ ! -e "$custom_rwork/local-build-counter" ]] || fail "throwaway counter should be cleaned"
  [[ ! -e "$custom_rwork/repo" ]] || fail "cloned repo under custom work dir should be cleaned"

  local rc=0 out
  out=$(
    PATH="$d/local-bin" \
    TMPDIR="$d/tmp" \
    STUB_LOGS="$d/logs" \
    STUB_TMP="$d/tmp" \
    STUB_REMOTE_VAR_TMP="$d/remote-var-tmp" \
    bash "$script" --repo "$d/repo" --build-host bradpc --work-dir "$custom_rwork" --discard HEAD 2>&1
  ) || rc=$?
  assert_eq "$rc" "1" "discard on unmanaged custom work-dir exit code"
  assert_contains "$out" "is not a work directory this script made in /var/tmp/codex-shake-build"
  [[ -s "$custom_rwork/work/out/codex-x86_64-unknown-linux-gnu.tar.gz" ]] ||
    fail "unmanaged custom work-dir must remain untouched"
}

test_host_forwards_build_host() {
  local d="$test_root/host-forwards"
  mkdir -p "$d"
  create_fixture_repo "$d" true
  setup_stub_env "$d"

  PATH="$d/local-bin" \
  TMPDIR="$d/tmp" \
  STUB_LOGS="$d/logs" \
  STUB_TMP="$d/tmp" \
  STUB_REMOTE_VAR_TMP="$d/remote-var-tmp" \
  bash "$script" --repo "$d/repo" --host nas --remote-repo git/codex \
    --build-host bradpc --dry-run HEAD >/dev/null 2>&1

  assert_contains "$(cat "$d/logs/ssh-host-cmd.log")" "--build-host bradpc"
  assert_contains "$(cat "$d/logs/ssh-host-cmd.log")" "--dry-run"
}

test_preflight_checks_before_counter_allocation() {
  local d="$test_root/preflight"
  mkdir -p "$d"
  create_fixture_repo "$d" true
  setup_stub_env "$d"

  local rc out

  # 1. Local filesystem origin URL is rejected before allocating counter (dry-run & real).
  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
    git -C "$d/repo" remote set-url origin "$d/origin.git"
  rc=0
  out=$(
    PATH="$d/local-bin" TMPDIR="$d/tmp" \
    CODEX_SHAKE_HOME="$d/home" CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc HEAD 2>&1
  ) || rc=$?
  assert_eq "$rc" "1" "local origin path exit code"
  assert_contains "$out" "is a local path that bradpc cannot clone"
  [[ ! -e "$d/counter" ]] || fail "counter must not be created for local origin URL"

  # 2. file:// origin URL is also rejected.
  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
    git -C "$d/repo" remote set-url origin "file://$d/origin.git"
  rc=0
  out=$(
    PATH="$d/local-bin" TMPDIR="$d/tmp" \
    CODEX_SHAKE_HOME="$d/home" CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc --dry-run HEAD 2>&1
  ) || rc=$?
  assert_eq "$rc" "1" "file:// origin URL exit code"
  assert_contains "$out" "is a local path that bradpc cannot clone"
  [[ ! -e "$d/counter" ]] || fail "counter must not be created for file:// origin URL"

  # Restore network origin URL.
  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
    git -C "$d/repo" remote set-url origin "https://codex.invalid/epsalmond/codex.git"

  # 3. Unpushed commit is rejected before counter allocation (dry-run & real).
  printf 'unpushed\n' > "$d/repo/unpushed.txt"
  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null git -C "$d/repo" add unpushed.txt
  GIT_AUTHOR_NAME=Test GIT_AUTHOR_EMAIL=test@example.com \
    GIT_COMMITTER_NAME=Test GIT_COMMITTER_EMAIL=test@example.com \
    GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
    git -C "$d/repo" commit -qm "unpushed commit"
  rc=0
  out=$(
    PATH="$d/local-bin" TMPDIR="$d/tmp" \
    CODEX_SHAKE_HOME="$d/home" CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc HEAD 2>&1
  ) || rc=$?
  assert_eq "$rc" "1" "unpushed commit exit code"
  assert_contains "$out" "is not reachable from origin"
  [[ ! -e "$d/counter" ]] || fail "counter must not be created for unpushed commit"

  # 4. Commit missing codex-rs/tui/src/fork_update.rs is rejected before counter allocation.
  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null git -C "$d/repo" rm -q codex-rs/tui/src/fork_update.rs
  GIT_AUTHOR_NAME=Test GIT_AUTHOR_EMAIL=test@example.com \
    GIT_COMMITTER_NAME=Test GIT_COMMITTER_EMAIL=test@example.com \
    GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
    git -C "$d/repo" commit -qm "remove fork_update"
  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
    GIT_CONFIG_COUNT=1 \
    GIT_CONFIG_KEY_0="url.file://$d/origin.git.insteadOf" \
    GIT_CONFIG_VALUE_0="https://codex.invalid/epsalmond/codex.git" \
    git -C "$d/repo" push -q origin main
  rc=0
  out=$(
    PATH="$d/local-bin" TMPDIR="$d/tmp" \
    CODEX_SHAKE_HOME="$d/home" CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc HEAD 2>&1
  ) || rc=$?
  assert_eq "$rc" "1" "missing fork_update.rs exit code"
  assert_contains "$out" "missing codex-rs/tui/src/fork_update.rs"
  [[ ! -e "$d/counter" ]] || fail "counter must not be created when fork_update.rs is missing"
}

test_remote_symlink_hardening_and_failed_dry_run_output() {
  local d="$test_root/symlink-hardening"
  mkdir -p "$d/home" "$d/bin" "$d/real-target"
  create_fixture_repo "$d" true
  setup_stub_env "$d"

  local sha sha12 rc out
  sha=$(git -C "$d/repo" rev-parse HEAD)
  sha12=${sha:0:12}

  # 1. Symlink $rwork pointing to a directory WITH .shake-remote-build must still be rejected.
  printf '%s\n' "$sha" > "$d/real-target/.shake-remote-build"
  ln -s "$d/real-target" "$d/remote-var-tmp/codex-shake-build/$sha12"
  rc=0
  out=$(
    PATH="$d/local-bin" TMPDIR="$d/tmp" \
    CODEX_SHAKE_HOME="$d/home" CODEX_SHAKE_BIN_DIR="$d/bin" \
    CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    STUB_LOGS="$d/logs" STUB_TMP="$d/tmp" \
    STUB_REMOTE_VAR_TMP="$d/remote-var-tmp" \
    STUB_REMOTE_STAGE="$d/remote-stage" STUB_REMOTE_BIN="$d/remote-bin" \
    STUB_ORIGIN_BARE="$d/origin.git" STUB_IDENTITY_HELPER="$identity_helper" \
    bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc HEAD 2>&1
  ) || rc=$?
  assert_eq "$rc" "1" "symlink rwork exit code"
  assert_contains "$out" "is a symlink, which this script does not follow"
  rm -f "$d/remote-var-tmp/codex-shake-build/$sha12"

  # 2. Symlink $rrepo inside $rwork must be rejected before rm -rf.
  mkdir -p "$d/remote-var-tmp/codex-shake-build/$sha12" "$d/victim"
  printf '%s\n' "$sha" > "$d/remote-var-tmp/codex-shake-build/$sha12/.shake-remote-build"
  printf 'precious\n' > "$d/victim/keep.txt"
  ln -s "$d/victim" "$d/remote-var-tmp/codex-shake-build/$sha12/repo"
  rc=0
  out=$(
    PATH="$d/local-bin" TMPDIR="$d/tmp" \
    CODEX_SHAKE_HOME="$d/home" CODEX_SHAKE_BIN_DIR="$d/bin" \
    CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    STUB_LOGS="$d/logs" STUB_TMP="$d/tmp" \
    STUB_REMOTE_VAR_TMP="$d/remote-var-tmp" \
    STUB_REMOTE_STAGE="$d/remote-stage" STUB_REMOTE_BIN="$d/remote-bin" \
    STUB_ORIGIN_BARE="$d/origin.git" STUB_IDENTITY_HELPER="$identity_helper" \
    bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc HEAD 2>&1
  ) || rc=$?
  assert_eq "$rc" "1" "symlink rrepo exit code"
  assert_contains "$out" "is a symlink, which this script does not follow"
  [[ -f "$d/victim/keep.txt" ]] || fail "symlink target must not be deleted"
  rm -rf "$d/remote-var-tmp/codex-shake-build/$sha12"

  # 2b. Symlink $rwork/work must be rejected before rm -rf $rwork/work/src.
  mkdir -p "$d/remote-var-tmp/codex-shake-build/$sha12" "$d/victim/src"
  printf '%s\n' "$sha" > "$d/remote-var-tmp/codex-shake-build/$sha12/.shake-remote-build"
  printf 'precious\n' > "$d/victim/src/keep.txt"
  ln -s "$d/victim" "$d/remote-var-tmp/codex-shake-build/$sha12/work"
  rc=0
  out=$(
    PATH="$d/local-bin" TMPDIR="$d/tmp" \
    CODEX_SHAKE_HOME="$d/home" CODEX_SHAKE_BIN_DIR="$d/bin" \
    CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    STUB_LOGS="$d/logs" STUB_TMP="$d/tmp" \
    STUB_REMOTE_VAR_TMP="$d/remote-var-tmp" \
    STUB_REMOTE_STAGE="$d/remote-stage" STUB_REMOTE_BIN="$d/remote-bin" \
    STUB_ORIGIN_BARE="$d/origin.git" STUB_IDENTITY_HELPER="$identity_helper" \
    bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc HEAD 2>&1
  ) || rc=$?
  assert_eq "$rc" "1" "symlink rwork/work exit code"
  assert_contains "$out" "is a symlink, which this script does not follow"
  [[ -f "$d/victim/src/keep.txt" ]] || fail "symlinked work target src must not be deleted"
  rm -rf "$d/remote-var-tmp/codex-shake-build/$sha12"

  # 3. Failed remote --dry-run exits non-zero and prints diagnostics.
  rc=0
  out=$(
    PATH="$d/local-bin" TMPDIR="$d/tmp" \
    CODEX_SHAKE_HOME="$d/home" CODEX_SHAKE_BIN_DIR="$d/bin" \
    CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    STUB_LOGS="$d/logs" STUB_TMP="$d/tmp" \
    STUB_REMOTE_VAR_TMP="$d/remote-var-tmp" \
    STUB_REMOTE_STAGE="$d/remote-stage" STUB_REMOTE_BIN="$d/remote-bin" \
    STUB_ORIGIN_BARE="$d/origin.git" STUB_IDENTITY_HELPER="$identity_helper" \
    STUB_FORCE_REMOTE_DRY_RUN_FAIL=1 \
    bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc HEAD 2>&1
  ) || rc=$?
  assert_eq "$rc" "17" "failed remote dry-run exit code"
  assert_contains "$out" "captured-dry-run-stdout"
}

test_non_git_script_root_requires_matching_repo_scripts() {
  local d="$test_root/non-git-root"
  mkdir -p "$d/copied/scripts" "$d/copied/.github/scripts"
  create_fixture_repo "$d" true
  setup_stub_env "$d"

  cp "$script" "$d/copied/scripts/shake-local-install.sh"
  cp "$repo_root/.github/scripts/fork-release-build.sh" \
    "$repo_root/.github/scripts/fork-build-identity.py" \
    "$d/copied/.github/scripts/"

  # 1. When $repo lacks matching scripts (simulating stale checkout via --host),
  #    it fails loudly BEFORE allocating counter N.
  local rc=0 out
  out=$(
    PATH="$d/local-bin" TMPDIR="$d/tmp" \
    CODEX_SHAKE_HOME="$d/home" CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    bash "$d/copied/scripts/shake-local-install.sh" \
      --repo "$d/repo" --version 0.163.0 --build-host bradpc --dry-run HEAD 2>&1
  ) || rc=$?
  assert_eq "$rc" "1" "mismatched repo scripts exit code"
  assert_contains "$out" "differs from this script"
  [[ ! -e "$d/counter" ]] || fail "counter must not be created when repo scripts differ"

  # 2. When $repo has matching scripts, --dry-run succeeds cleanly.
  cp "$script" "$d/repo/scripts/shake-local-install.sh"
  cp "$repo_root/.github/scripts/fork-release-build.sh" \
    "$repo_root/.github/scripts/fork-build-identity.py" \
    "$d/repo/.github/scripts/"
  out=$(
    PATH="$d/local-bin" TMPDIR="$d/tmp" \
    CODEX_SHAKE_HOME="$d/home" CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    bash "$d/copied/scripts/shake-local-install.sh" \
      --repo "$d/repo" --version 0.163.0 --build-host bradpc --dry-run HEAD 2>&1
  )
  assert_contains "$out" "build host    bradpc"
}

test_tag_only_reachability_without_mutating_local_tags() {
  local d="$test_root/tag-only"
  mkdir -p "$d"
  create_fixture_repo "$d" true
  setup_stub_env "$d"

  # Point origin at a network ssh:// URL backed by a tiny GIT_SSH_COMMAND
  # talking real git-upload-pack / git-receive-pack to $d/origin.git.
  cat > "$d/git-ssh-stub" <<'SSHSTUB'
#!/bin/sh
cmd=$(printf '%s' "$2" | awk '{ print $1 }')
exec "$cmd" "$STUB_SSH_BARE_REPO"
SSHSTUB
  chmod 755 "$d/git-ssh-stub"
  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
    git -C "$d/repo" remote set-url origin "ssh://codex.invalid/origin.git"

  # Create commits that are NOT on origin/main:
  # - commit_light: pushed only via lightweight tag
  # - commit_parent -> commit_annot: pushed only via annotated tag on commit_annot
  # - commit_unpushed: never pushed anywhere
  local commit_light commit_parent commit_annot commit_unpushed out rc
  printf 'light\n' > "$d/repo/light.txt"
  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null git -C "$d/repo" add light.txt
  GIT_AUTHOR_NAME=Test GIT_AUTHOR_EMAIL=test@example.com \
    GIT_COMMITTER_NAME=Test GIT_COMMITTER_EMAIL=test@example.com \
    GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
    git -C "$d/repo" commit -qm "lightweight tag commit"
  commit_light=$(git -C "$d/repo" rev-parse HEAD)
  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
    GIT_SSH_COMMAND="$d/git-ssh-stub" STUB_SSH_BARE_REPO="$d/origin.git" \
    git -C "$d/repo" push -q origin "$commit_light:refs/tags/lightweight-only"

  printf 'parent\n' > "$d/repo/parent.txt"
  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null git -C "$d/repo" add parent.txt
  GIT_AUTHOR_NAME=Test GIT_AUTHOR_EMAIL=test@example.com \
    GIT_COMMITTER_NAME=Test GIT_COMMITTER_EMAIL=test@example.com \
    GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
    git -C "$d/repo" commit -qm "parent of annotated tag"
  commit_parent=$(git -C "$d/repo" rev-parse HEAD)

  printf 'annot\n' > "$d/repo/annot.txt"
  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null git -C "$d/repo" add annot.txt
  GIT_AUTHOR_NAME=Test GIT_AUTHOR_EMAIL=test@example.com \
    GIT_COMMITTER_NAME=Test GIT_COMMITTER_EMAIL=test@example.com \
    GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
    git -C "$d/repo" commit -qm "annotated tag commit"
  commit_annot=$(git -C "$d/repo" rev-parse HEAD)
  GIT_COMMITTER_NAME=Test GIT_COMMITTER_EMAIL=test@example.com \
    GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
    git -C "$d/repo" tag -a -m "annotated release" annotated-only "$commit_annot"
  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
    GIT_SSH_COMMAND="$d/git-ssh-stub" STUB_SSH_BARE_REPO="$d/origin.git" \
    git -C "$d/repo" push -q origin refs/tags/annotated-only
  # Remove local tag so reachability must come from remote ls-remote (not local tags).
  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
    git -C "$d/repo" tag -d annotated-only >/dev/null

  printf 'unpushed\n' > "$d/repo/unpushed.txt"
  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null git -C "$d/repo" add unpushed.txt
  GIT_AUTHOR_NAME=Test GIT_AUTHOR_EMAIL=test@example.com \
    GIT_COMMITTER_NAME=Test GIT_COMMITTER_EMAIL=test@example.com \
    GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
    git -C "$d/repo" commit -qm "unpushed commit"
  commit_unpushed=$(git -C "$d/repo" rev-parse HEAD)

  # 1. Lightweight tag commit succeeds on --dry-run.
  out=$(
    PATH="$d/local-bin" TMPDIR="$d/tmp" \
    GIT_SSH_COMMAND="$d/git-ssh-stub" STUB_SSH_BARE_REPO="$d/origin.git" \
    CODEX_SHAKE_HOME="$d/home" CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc --dry-run "$commit_light" 2>&1
  )
  assert_contains "$out" "commit        $commit_light"

  # 2. Peeled annotated tag commit succeeds on --dry-run.
  out=$(
    PATH="$d/local-bin" TMPDIR="$d/tmp" \
    GIT_SSH_COMMAND="$d/git-ssh-stub" STUB_SSH_BARE_REPO="$d/origin.git" \
    CODEX_SHAKE_HOME="$d/home" CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc --dry-run "$commit_annot" 2>&1
  )
  assert_contains "$out" "commit        $commit_annot"

  # 3. Ancestor of a pushed annotated tag succeeds on --dry-run.
  out=$(
    PATH="$d/local-bin" TMPDIR="$d/tmp" \
    GIT_SSH_COMMAND="$d/git-ssh-stub" STUB_SSH_BARE_REPO="$d/origin.git" \
    CODEX_SHAKE_HOME="$d/home" CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc --dry-run "$commit_parent" 2>&1
  )
  assert_contains "$out" "commit        $commit_parent"

  # Local refs/tags must remain empty (ls-remote must not mutate local tags).
  assert_eq "$(git -C "$d/repo" tag -l)" "" "local refs/tags must stay untouched"

  # 4. Unpushed commit still fails before counter allocation.
  rc=0
  out=$(
    PATH="$d/local-bin" TMPDIR="$d/tmp" \
    GIT_SSH_COMMAND="$d/git-ssh-stub" STUB_SSH_BARE_REPO="$d/origin.git" \
    CODEX_SHAKE_HOME="$d/home" CODEX_SHAKE_BUILD_COUNTER="$d/counter" \
    SHAKE_LOCAL_INSTALL_TARGET=x86_64-unknown-linux-gnu \
    bash "$script" --repo "$d/repo" --version 0.163.0 --build-host bradpc "$commit_unpushed" 2>&1
  ) || rc=$?
  assert_eq "$rc" "1" "unpushed commit exit code"
  assert_contains "$out" "is not reachable from origin"
  [[ ! -e "$d/counter" ]] || fail "counter must not be created for unpushed commit"
}

run_test test_help_and_argument_validation
run_test test_dry_run_without_rust_toolchain
run_test test_end_to_end_counter_seed_build_transfer_verify_activate_cleanup
run_test test_first_build_counter_n1_leaves_remote_counter_absent
run_test test_no_activate_keep_worktree_explicit_user_remote_repo_and_discard
run_test test_remote_dry_run_tag_mismatch_stops_before_cargo
run_test test_sha256_mismatch_aborts_install_and_cleans_local_tmp
run_test test_verify_version_failure_on_install_host_aborts_before_activation
run_test test_bradpc_build_failure_propagates_exit_code_and_cleans_local_tmp
run_test test_custom_work_dir_keeps_remote_out_and_refuses_discard
run_test test_host_forwards_build_host
run_test test_preflight_checks_before_counter_allocation
run_test test_remote_symlink_hardening_and_failed_dry_run_output
run_test test_non_git_script_root_requires_matching_repo_scripts
run_test test_tag_only_reachability_without_mutating_local_tags

printf '\nRan %d tests, %d failed\n' "$tests_run" "$tests_failed"
((tests_failed == 0))
