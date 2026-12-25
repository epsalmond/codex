#!/usr/bin/env bash
# Build codex-shake from a commit on this machine and install it the way
# install.sh installs a published release. The steps match
# .github/workflows/fork-release.yml: the same version stamp, rusty_v8
# download, cargo flags, strip script, and package layout. The tag sorts
# above older releases and just below the official CI tag for the same
# commit, so a later `codex-shake-update` moves to the official build.
#
# Keep this compatible with macOS /bin/bash 3.2; --host runs it there over ssh.
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: scripts/shake-local-install.sh [options] <commit-ish>

Builds <commit-ish> in a detached worktree, packages it like a fork
release, unpacks it into $CODEX_SHAKE_HOME/<tag>, and points `current` at it.
Earlier release directories are kept for rollback.

The build runs in a work directory that is removed once the release is
installed. A failed build keeps it so the same command can resume; the next
build of another commit then removes it, unless it is in use, was ever built
with --keep-worktree, or its worktree was edited.

Options:
  --version X.Y.Z    Codex version to stamp. Default: the workspace version,
                     or the newest rust-vX.Y.Z tag merged into the commit
                     when the workspace is at 0.0.0 (as fork-release does).
  --repo DIR         Repository to build from. Default: this checkout.
  --work-dir DIR     Build worktree and outputs.
                     Default: ${XDG_CACHE_HOME:-~/.cache}/rust-builds/codex/<source-sha12>
                     Outside rust-builds/codex, only the worktree is removed;
                     DIR/out stays.
  --keep-worktree    Keep the work directory until --discard removes it.
  --discard          Remove the work directory of <commit-ish> and exit. With
                     --ci-identity, leave it if it is kept.
  --no-activate      Install under $CODEX_SHAKE_HOME/<tag> but leave `current`.
  --host SSH_HOST    Copy this script to SSH_HOST and run it there.
  --remote-repo DIR  Repository on SSH_HOST. Default: this repository's path
                     relative to $HOME.
  --dry-run          Resolve the commit, version, tag, Python, and bwrap
                     source, print the plan, and exit without building.
  --ci-identity RUN.ATTEMPT
                     macOS release fallback (scripts/fork-release-mac-fallback.sh):
                     stamp the CI build identity of fork-release run number
                     RUN, attempt ATTEMPT, instead of a local one. Builds and
                     packages only; nothing is installed, the local build
                     counter is untouched, and the outputs directory gets
                     fork-release-receipt-<target>.json for fork-release.yml.
                     The outputs stay until the caller runs --discard.
  -h, --help         Show this help.

Environment:
  CODEX_SHAKE_HOME     Install root (default ~/.local/share/codex-shake).
  CODEX_SHAKE_BUILD_COUNTER
                       Persistent per-host local build counter (default
                       $XDG_STATE_HOME/codex-shake/local-build-counter, or
                       ~/.local/state/codex-shake/local-build-counter).
  CODEX_SHAKE_BIN_DIR  Directory holding the codex-shake wrappers (default
                       ~/.local/bin); only checked, never rewritten.
  RUSTY_V8_ARCHIVE, RUSTY_V8_SRC_BINDING_PATH
                       Use these verified rusty_v8 files instead of downloading.
  CODEX_SKIP_BWRAP_BUILD
                       Linux: skip building bwrap and reuse the installed one.
EOF
}

say() { printf 'shake-local-install: %s\n' "$*" >&2; }
die() { say "$*"; exit 1; }
need() { command -v "$1" >/dev/null 2>&1 || die "missing required tool: $1"; }
quote() { printf '%q' "$1"; }

require_symlink_or_absent_current() {
  local current_path="$home_dir/current"
  if [[ -e "$current_path" && ! -L "$current_path" ]]; then
    die "$current_path exists and is not a symlink; move or remove it before activating (or pass --no-activate)"
  fi
}

activate_current() {
  local current_path="$home_dir/current"
  local tmp_link="$home_dir/.current.tmp.$$"
  require_symlink_or_absent_current
  rm -f "$tmp_link"
  ln -s "$tag" "$tmp_link"
  if mv -Tf "$tmp_link" "$current_path" 2>/dev/null; then
    :
  elif mv -hf "$tmp_link" "$current_path" 2>/dev/null; then
    :
  else
    rm -f "$tmp_link"
    require_symlink_or_absent_current
    ln -sfn "$tag" "$current_path"
  fi
  rm -f "$tmp_link"
}

verify_activated_current() {
  local current_path="$home_dir/current"
  local activated_target=""
  [[ -L "$current_path" ]] ||
    die "activation failed: $current_path is not a symlink"
  activated_target=$(readlink "$current_path" 2>/dev/null || true)
  [[ "$activated_target" == "$tag" ]] ||
    die "activation failed: $current_path points to '${activated_target:-<none>}', expected '$tag'"
  [[ -x "$current_path/codex" ]] ||
    die "activation failed: $current_path/codex is not executable"
  CODEX_VERSION_BINARY="$current_path/codex" bash "$helper" verify-version "$version" "$tag" "$sha" ||
    die "activation failed: $current_path/codex did not match version $version ($tag)"
}

commitish="" version="" repo="" work_dir="" keep_worktree=false activate=true
host="" remote_repo="" dry_run=false ci_identity="" discard=false
while (($# > 0)); do
  case "$1" in
    --version) version=${2:?--version requires a value}; shift 2 ;;
    --repo) repo=${2:?--repo requires a value}; shift 2 ;;
    --work-dir) work_dir=${2:?--work-dir requires a value}; shift 2 ;;
    --keep-worktree) keep_worktree=true; shift ;;
    --discard) discard=true activate=false; shift ;;
    --no-activate) activate=false; shift ;;
    --host) host=${2:?--host requires a value}; shift 2 ;;
    --remote-repo) remote_repo=${2:?--remote-repo requires a value}; shift 2 ;;
    --dry-run) dry_run=true; shift ;;
    --ci-identity) ci_identity=${2:?--ci-identity requires RUN.ATTEMPT}; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    -*) usage >&2; die "unknown option: $1" ;;
    *)
      [[ -z "$commitish" ]] || die "unexpected argument: $1"
      commitish=$1
      shift
      ;;
  esac
done
[[ -n "$commitish" ]] || { usage >&2; exit 2; }
if $discard && $dry_run; then die "--discard cannot be combined with --dry-run"; fi
ci_run="" ci_attempt=""
if [[ -n "$ci_identity" ]]; then
  [[ "$ci_identity" =~ ^([1-9][0-9]*)\.([1-9][0-9]*)$ ]] ||
    die "--ci-identity must be RUN.ATTEMPT (for example 287.2)"
  ci_run=${BASH_REMATCH[1]} ci_attempt=${BASH_REMATCH[2]}
  # An official identity is published by fork-release.yml, never installed here.
  activate=false
fi

script_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
own_helper="$script_root/.github/scripts/fork-release-build.sh"
[[ -f "$own_helper" ]] || die "missing $own_helper next to this script"
if [[ -z "$repo" ]]; then
  repo=$(git -C "$script_root" rev-parse --show-toplevel 2>/dev/null) ||
    die "$script_root is not a git checkout; pass --repo"
fi

# ---- --host: run this script on another machine -----------------------------
# Quoted values expand here on purpose and are re-quoted for the remote shell.
# shellcheck disable=SC2029
if [[ -n "$host" ]]; then
  if [[ -z "$remote_repo" ]]; then
    # Default to the main checkout's path relative to $HOME, not a worktree's.
    main_checkout=$(cd "$repo" && cd "$(git rev-parse --git-common-dir)/.." && pwd)
    case "$main_checkout" in
      "$HOME"/*) remote_repo=${main_checkout#"$HOME"/} ;;
      *) die "$main_checkout is not under \$HOME; pass --remote-repo" ;;
    esac
  fi
  # Send the full SHA so the remote builds exactly what this checkout names.
  sha=$(git -C "$repo" rev-parse --verify --quiet "$commitish^{commit}" || printf '%s' "$commitish")
  forward=(--repo "$remote_repo")
  [[ -n "$version" ]] && forward+=(--version "$version")
  [[ -n "$work_dir" ]] && forward+=(--work-dir "$work_dir")
  $keep_worktree && forward+=(--keep-worktree)
  $activate || forward+=(--no-activate)
  $dry_run && forward+=(--dry-run)
  $discard && forward+=(--discard)
  [[ -n "$ci_identity" ]] && forward+=(--ci-identity "$ci_identity")
  forward+=("$sha")
  remote_args=""
  for arg in "${forward[@]}"; do
    remote_args="$remote_args $(quote "$arg")"
  done
  # Lets the remote run name the command that reaches it from here.
  via=" --host $(quote "$host") --remote-repo $(quote "$remote_repo")"
  ssh_tty=()
  [[ -t 0 && -t 1 ]] && ssh_tty=(-t)
  rdir=$(ssh "$host" 'mktemp -d "${TMPDIR:-/tmp}/shake-local-install.XXXXXX"')
  [[ -n "$rdir" ]] || die "could not create a temporary directory on $host"
  if ! tar -C "$script_root" -cf - scripts/shake-local-install.sh .github/scripts/fork-release-build.sh .github/scripts/fork-build-identity.py |
    ssh "$host" "tar -C $(quote "$rdir") -xf -"; then
    ssh "$host" "rm -rf $(quote "$rdir")" 2>/dev/null || true
    die "could not copy this script to $host:$rdir"
  fi
  say "running on $host from $remote_repo"
  # The remote command removes $rdir itself; a dropped session (ssh exits
  # 255) skips that, so retry the removal here before passing on the status.
  rc=0
  ssh ${ssh_tty[@]+"${ssh_tty[@]}"} "$host" \
    "SHAKE_LOCAL_INSTALL_VIA=$(quote "$via") bash $(quote "$rdir/scripts/shake-local-install.sh")$remote_args; rc=\$?; rm -rf $(quote "$rdir"); exit \$rc" ||
    rc=$?
  if ((rc == 255)); then
    ssh "$host" "rm -rf $(quote "$rdir")" 2>/dev/null || true
  fi
  exit "$rc"
fi

# Non-interactive ssh sessions often lack the toolchain directories.
for dir in /opt/homebrew/bin "$HOME/.cargo/bin"; do
  if [[ -d "$dir" ]]; then
    case ":$PATH:" in *":$dir:"*) ;; *) PATH="$dir:$PATH" ;; esac
  fi
done
export PATH
need git; need rustc; need curl; need tar; need readlink
$dry_run || $discard || need cargo

repo=$(cd "$repo" 2>/dev/null && git rev-parse --show-toplevel) || die "$repo is not a git checkout"
home_dir="${CODEX_SHAKE_HOME:-$HOME/.local/share/codex-shake}"
bin_dir="${CODEX_SHAKE_BIN_DIR:-$HOME/.local/bin}"

if $activate; then
  require_symlink_or_absent_current
fi

# ---- Python (the rusty_v8 resolver needs tomllib, so 3.11+) ------------------
python=""
for candidate in python3 python3.14 python3.13 python3.12 python3.11 /opt/homebrew/bin/python3.*; do
  candidate_path=$(command -v "$candidate" 2>/dev/null) || continue
  # sys.executable sees through version-manager shims, which the python3
  # symlink made for the build steps could not.
  if python=$("$candidate_path" -c 'import sys; assert sys.version_info >= (3, 11); print(sys.executable)' 2>/dev/null) &&
    [[ -n "$python" ]]; then
    break
  fi
  python=""
done
[[ -n "$python" ]] || die "need Python 3.11 or newer (python3, python3.1x, or /opt/homebrew/bin/python3.1x)"

# ---- work directories --------------------------------------------------------
# claim DIR MANAGED CI     Lock DIR through file descriptor 9 and print whether
#                          an earlier run marked it to be kept.
# check DIR SHA VERSION    Fail if DIR/src was edited, and keep DIR from then on.
# mark DIR SHA REPO KEEP   Mark DIR as ours.
# finish DIR               Remove DIR; the caller holds its lock.
# discard DIR CI           Remove DIR unless a build is using it.
# sweep SHA                Remove leftovers of commits other than SHA.
# Nothing is removed unless it is a real directory directly under the standard
# folder that carries the marker written by claim.
work_base="${XDG_CACHE_HOME:-$HOME/.cache}/rust-builds/codex"
work_dirs() {
  "$python" -I - "$work_base" "$@" <<'PY'
import fcntl
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import time
import tomllib

LOCK = ".lock"
MARKER = ".shake-local-install"
base, mode, *args = sys.argv[1:]


def say(message):
    print(f"shake-local-install: {message}", file=sys.stderr)


def read_marker(path):
    """The marker of a directory this script made in the standard folder, or None."""
    path = os.path.normpath(path)
    try:
        if os.path.realpath(os.path.dirname(path)) != os.path.realpath(base):
            return None
        marker = os.path.join(path, MARKER)
        if not stat.S_ISDIR(os.lstat(path).st_mode) or not stat.S_ISREG(os.lstat(marker).st_mode):
            return None
        data = json.loads(Path(marker).read_text(encoding="utf-8"))
        return data if {"sha", "repo", "keep"} <= data.keys() else None
    except (OSError, ValueError, AttributeError):
        return None


def lock(path, fd):
    """Lock a work directory; False if a build holds it or it was just replaced."""
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        return os.path.samestat(os.fstat(fd), os.lstat(os.path.join(path, LOCK)))
    except (BlockingIOError, FileNotFoundError):
        return False


def write_marker(path, sha, repo, keep):
    pending = Path(path, f"{MARKER}.tmp")
    pending.write_text(json.dumps({"sha": sha, "repo": repo, "keep": keep}) + "\n", encoding="utf-8")
    os.replace(pending, Path(path, MARKER))


def edits(path, sha, version=None):
    """Why the worktree in a work directory is not just sha as a build leaves it, or None.

    A build leaves only the version stamp and its lockfile updates. Without a
    version, accept whichever one was stamped.
    """
    root = Path(path, "src")
    if root.is_symlink() or not root.exists():
        return None

    def git(*args):
        return subprocess.check_output(
            ["git", "-C", root, *args], text=True, stderr=subprocess.DEVNULL
        )

    try:
        if git("rev-parse", "HEAD").strip() != sha:
            return f"build worktree is not at {sha[:12]}"
        changed = set(git("diff", "--name-only", sha).splitlines())
        allowed = {"codex-rs/Cargo.toml", "codex-rs/Cargo.lock"}
        if changed - allowed or git("ls-files", "--others", "--exclude-standard").strip():
            return "build worktree contains source edits"
        if version is None:
            manifest = tomllib.loads((root / "codex-rs/Cargo.toml").read_text())
            version = manifest["workspace"]["package"]["version"]
        for name in sorted(changed):
            original = tomllib.loads(git("show", f"{sha}:{name}"))
            actual = tomllib.loads((root / name).read_text())
            if name.endswith("Cargo.toml"):
                if original["workspace"]["package"]["version"] == "0.0.0":
                    original["workspace"]["package"]["version"] = version
            else:
                local_names = {
                    package["name"] for package in original["package"]
                    if package["version"] == "0.0.0" and "source" not in package
                }
                replacements = {f"{name} 0.0.0": f"{name} {version}" for name in local_names}
                for package in original["package"]:
                    if package["name"] in local_names and "source" not in package:
                        package["version"] = version
                    if "dependencies" in package:
                        package["dependencies"] = [
                            replacements.get(dep, dep) for dep in package["dependencies"]
                        ]
            if actual != original:
                return f"build worktree has unexpected changes in {name}"
    except (subprocess.CalledProcessError, OSError, ValueError, KeyError, TypeError):
        return "build worktree could not be checked for edits"
    return None


def remove(path, marker):
    worktree = ["git", "-C", marker["repo"], "worktree"]
    for name in ("src", "src.new"):
        src = os.path.join(path, name)
        if os.path.isdir(src) and not os.path.islink(src):
            # Twice, because an interrupted `worktree add` leaves the worktree locked.
            subprocess.run([*worktree, "remove", "--force", "--force", src],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    # The marker and lock go last, so an interrupted removal can be repeated.
    for entry in list(os.scandir(path)):
        if entry.name in (LOCK, MARKER):
            continue
        if entry.is_dir(follow_symlinks=False):
            shutil.rmtree(entry.path)
        else:
            os.unlink(entry.path)
    for name in (MARKER, LOCK):
        Path(path, name).unlink(missing_ok=True)
    os.rmdir(path)
    subprocess.run([*worktree, "prune"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def remove_unused(path, spare=True):
    """Remove under the lock. Return why it was left instead, or None.

    With spare, leave a directory that is kept or holds edits.
    """
    fd = os.open(os.path.join(path, LOCK), os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o644)
    try:
        if not lock(path, fd):
            return "another build is using it"
        marker = read_marker(path)
        if marker is None:
            return "this script did not make it"
        if spare and marker["keep"]:
            return "it was built with --keep-worktree"
        reason = edits(path, marker["sha"]) if spare else None
        if reason is None:
            remove(path, marker)
        return reason
    finally:
        os.close(fd)


def receipts(path):
    """--ci-identity outputs, which fork-release-mac-fallback.sh copies after the lock is released."""
    return list(Path(path, "out").glob("fork-release-receipt-*.json"))


if mode == "claim":
    path, managed, ci = args
    if not lock(path, 9):
        sys.exit(f"another build owns {path}; wait for it or pass --work-dir")
    marker = read_marker(path) if managed == "true" else None
    if managed == "true" and marker is None and (
        os.path.islink(path) or set(os.listdir(path)) - {LOCK, f"{MARKER}.tmp"}
    ):
        sys.exit(f"{path} was not made by this script; move it away or pass --work-dir")
    if not ci and receipts(path):
        remedy = "run --discard" if managed == "true" else "move them away"
        sys.exit(f"{path}/out holds release outputs of a --ci-identity build; "
                 f"copy them and {remedy}, or pass --work-dir")
    print("true" if marker and marker["keep"] else "false")
elif mode == "check":
    path, sha, version = args
    reason = edits(path, sha, version)
    if reason is not None:
        marker = read_marker(path)
        if marker is not None:
            write_marker(path, marker["sha"], marker["repo"], True)
        sys.exit(f"cached {reason}")
elif mode == "mark":
    path, sha, repo, keep = args
    write_marker(path, sha, repo, keep == "true")
elif mode == "finish":
    marker = read_marker(args[0])
    if marker is None:
        sys.exit(f"{args[0]} is not a work directory this script made")
    remove(args[0], marker)
elif mode == "discard":
    path, ci = args
    if not os.path.lexists(path):
        say(f"nothing to remove at {path}")
    elif read_marker(path) is None:
        sys.exit(f"{path} is not a work directory this script made in {base}; not removing it")
    else:
        reason = remove_unused(path, spare=bool(ci))
        if reason is None:
            say(f"removed {path}")
        elif ci:
            say(f"leaving {path}: {reason}")
        else:
            sys.exit(f"not removing {path}: {reason}")
elif mode == "sweep":
    for name in sorted(os.listdir(base)) if os.path.isdir(base) else []:
        path = os.path.join(base, name)
        marker = read_marker(path)
        if marker is None or marker["sha"] == args[0] or marker["keep"]:
            continue
        try:
            if any(time.time() - receipt.stat().st_mtime < 3600 for receipt in receipts(path)):
                reason = "its release outputs are less than an hour old"
            else:
                reason = remove_unused(path)
            say(f"removed leftover {path}" if reason is None else f"leaving {path}: {reason}")
        except OSError as error:
            say(f"warning: could not remove leftover {path}: {error}")
PY
}

# Before the final cleanup: keep the worktree if someone edited it meanwhile.
keep_if_edited() {
  $keep_worktree || work_dirs check "$work_dir" "$sha" "$version" || keep_worktree=true
}

# ---- resolve commit, version, and tag ----------------------------------------
if ! sha=$(git -C "$repo" rev-parse --verify --quiet "$commitish^{commit}"); then
  say "$commitish is not in $repo; fetching all remotes"
  git -C "$repo" fetch --quiet --all
  sha=$(git -C "$repo" rev-parse --verify --quiet "$commitish^{commit}") ||
    die "$commitish is not a commit in $repo"
fi
sha12=${sha:0:12}
work_dir=${work_dir:-$work_base/$sha12}
if $discard; then
  work_dirs discard "$work_dir" "$ci_identity"
  exit 0
fi
# Whether the work directory is in the standard folder, so this script may
# remove all of it.
managed=false
work_parent=$(dirname "$work_dir")
if [[ "$work_parent" == "$work_base" || "$work_parent" -ef "$work_base" ]]; then
  managed=true
fi

if [[ -n "$version" ]]; then
  version_source="--version"
else
  version=$(bash "$own_helper" workspace-version --repo-root "$repo" --sha "$sha")
  version_source="codex-rs/Cargo.toml"
  if [[ "$version" == 0.0.0 ]]; then
    # A checkout without the newest upstream tags would quietly resolve an
    # older version. Fetch them as fork-release-metadata.sh does, but outside
    # refs/tags so `git push --tags` from this checkout never sends them.
    upstream_tags=refs/fork-release-upstream/tags
    git -C "$repo" fetch --no-tags --quiet https://github.com/openai/codex.git \
      "+refs/tags/rust-v*:$upstream_tags/rust-v*" ||
      say "warning: could not fetch upstream rust-v* tags; using local tags"
    lineage=$(bash "$own_helper" stable-lineage --repo-root "$repo" --sha "$sha" \
      --upstream-tag-namespace "$upstream_tags")
    [[ "$lineage" != none ]] ||
      die "no rust-vX.Y.Z tag is merged into $sha12; fetch upstream tags or pass --version"
    version=${lineage#rust-v}
    version_source="merged tag $lineage"
  fi
fi
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "version $version is not X.Y.Z"

target=$(rustc -vV | awk '$1 == "host:" { print $2 }')
case "$target" in
  *-apple-darwin)
    split_debuginfo=packed
    # macOS tar stores extended attributes (such as com.apple.provenance) as
    # AppleDouble ._* entries. Hosted runners' files have none, so keep the
    # package and symbols archives free of them too.
    export COPYFILE_DISABLE=1
    ;;
  *-unknown-linux-gnu) split_debuginfo=off ;;
  *) die "unsupported host target $target (fork releases cover Linux glibc and macOS)" ;;
esac
if [[ -n "$ci_identity" && "$target" != *-apple-darwin ]]; then
  die "--ci-identity builds the macOS release fallback; $target is published by the hosted runners"
fi

# Allocate once per invocation, under a process lock. A dry run only previews
# the next counter; it never reserves an identity or touches the install root.
identity_args=(--repo-root "$repo" --sha "$sha" --version "$version")
if [[ -n "$ci_identity" ]]; then
  # The failed fork-release attempt's identity: the official tag sorts above
  # local builds of the same commit, and the release publishes it.
  identity_args+=(--kind ci --run-number "$ci_run" --run-attempt "$ci_attempt")
else
  identity_args+=(--kind local
    --counter-file "${CODEX_SHAKE_BUILD_COUNTER:-${XDG_STATE_HOME:-$HOME/.local/state}/codex-shake/local-build-counter}")
  $dry_run && identity_args+=(--preview)
fi
identity=$("$python" "$script_root/.github/scripts/fork-build-identity.py" allocate "${identity_args[@]}")
tag=$(sed -n 's/^release_tag=//p' <<< "$identity")
build_revision=$(sed -n 's/^build_revision=//p' <<< "$identity")

# ---- bwrap (Linux packages bundle codex-resources/bwrap) ---------------------
bwrap_mode=none bwrap_note=""
current_tag=$(readlink "$home_dir/current" 2>/dev/null || true)
if [[ "$target" == *linux* ]]; then
  if [[ -z "${CODEX_SKIP_BWRAP_BUILD:-}" ]] &&
    command -v pkg-config >/dev/null 2>&1 && pkg-config --exists libcap; then
    bwrap_mode=build
    bwrap_note="cargo build --bin bwrap"
  else
    # Reuse the installed bwrap only when its sources match this commit.
    reason="libcap headers are not available via pkg-config"
    [[ -n "${CODEX_SKIP_BWRAP_BUILD:-}" ]] && reason="CODEX_SKIP_BWRAP_BUILD is set"
    current_bwrap="$home_dir/current/codex-resources/bwrap"
    [[ -n "$current_tag" && -x "$current_bwrap" ]] ||
      die "cannot build bwrap ($reason) and the current release ($home_dir/current) has no codex-resources/bwrap to reuse; install pkg-config and libcap-dev (sudo apt-get install pkg-config libcap-dev)"
    # Structured tags put the SHA after the 16-hex source sequence; newer
    # tags also append the rebuild number and attempt.
    current_hex=${current_tag##*.}
    if ((${#current_hex} == 28 || ${#current_hex} == 52)); then
      current_hex=${current_hex:16:12}
    elif ((${#current_hex} > 12)); then
      current_hex=${current_hex: -12}
    fi
    current_sha=$(git -C "$repo" rev-parse --verify --quiet "$current_hex^{commit}") ||
      die "cannot build bwrap ($reason) and the commit of installed release $current_tag is unknown here; install pkg-config and libcap-dev"
    git -C "$repo" diff --quiet "$current_sha" "$sha" -- codex-rs/bwrap codex-rs/vendor/bubblewrap ||
      die "cannot build bwrap ($reason) and bwrap sources changed since $current_tag; install pkg-config and libcap-dev (sudo apt-get install pkg-config libcap-dev)"
    bwrap_mode=copy
    bwrap_note="copy $current_bwrap (sources unchanged since ${current_sha:0:12}; $reason)"
  fi
fi

wt="$work_dir/src"
out="$work_dir/out"
install_dir="$home_dir/$tag"
bins=(--bin codex --bin codex-code-mode-host)
[[ "$bwrap_mode" == build ]] && bins+=(--bin bwrap)
install_note=""
if [[ -n "$ci_identity" ]]; then
  install_note=" (not installed; --ci-identity)"
elif [[ -x "$install_dir/codex" && -x "$install_dir/codex-code-mode-host" ]]; then
  install_note=" (already present; reused)"
elif [[ -e "$install_dir" ]]; then
  install_note=" (incomplete; replaced)"
fi

out_note=""
if $managed && ! $keep_worktree && [[ -z "$ci_identity" ]]; then
  out_note=" (removed on success)"
fi

current_display="${current_tag:-<none>}"
if [[ -e "$home_dir/current" && ! -L "$home_dir/current" ]]; then
  current_display="<non-symlink>"
fi

cat <<EOF
commit        $sha
version       $version ($version_source)
tag           $tag
CLI build     $build_revision
target        $target (split-debuginfo=$split_debuginfo)
python        $python
repository    $repo
worktree      $wt$($keep_worktree && printf ' (kept)' || printf ' (removed on success)')
outputs       $out$out_note
cargo         CODEX_FORK_RELEASE_TAG=$tag CODEX_FORK_SOURCE_SHA=$sha cargo build --release ${bins[*]}
bwrap         ${bwrap_note:-not packaged on $target}
install       $install_dir$install_note
current       ${current_display}$($activate && printf ' -> %s' "$tag" || printf ' (unchanged; --no-activate)')
EOF
if $dry_run; then
  exit 0
fi
[[ -n "$ci_identity" || ! -e "$install_dir" ]] ||
  die "allocated install path $install_dir already exists; preserve the persistent build counter"

# ---- build -------------------------------------------------------------------
mkdir -p "$work_dir"
# Keep the lock on the shell's open file description through packaging and
# cleanup. fcntl is available on both Linux and macOS; flock(1) is not.
exec 9>"$work_dir/.lock"
kept=$(work_dirs claim "$work_dir" "$managed" "$ci_identity") || exit 1
if [[ "$kept" == true ]] && ! $keep_worktree; then
  say "$work_dir was built with --keep-worktree and stays until --discard"
  keep_worktree=true
fi
resumable=true
on_exit() {
  local status=$?
  if [[ $status -ne 0 ]]; then
    if $resumable; then
      say "failed (exit $status); work directory kept at $work_dir, rerun the same command to resume"
    else
      say "failed (exit $status); this command cannot resume in $work_dir, which is kept"
    fi
    if $managed; then
      $keep_worktree || say "the next build of another commit removes it"
      say "to remove it now: scripts/shake-local-install.sh${SHAKE_LOCAL_INSTALL_VIA:-} --discard $sha12"
    else
      say "to remove it, run: git -C $(quote "$repo") worktree remove --force $(quote "$wt"), then delete $out"
    fi
  fi
}
trap on_exit EXIT
if [[ "$target" == *-apple-darwin ]] && command -v caffeinate >/dev/null 2>&1; then
  # Keep the Mac from idle-sleeping; caffeinate exits when this process does.
  caffeinate -i -w $$ </dev/null >/dev/null 2>&1 9>&- &
fi
work_dirs sweep "$sha" || say "warning: could not check $work_base for leftovers"
mkdir -p "$out"
# Never claim the source SHA for a cached worktree with other changes in it.
# Check before marking, so a refused run leaves edits and the marker alone.
if ! work_dirs check "$work_dir" "$sha" "$version"; then
  resumable=false
  if $managed; then keep_worktree=true; fi
  die "preserving cached worktree $wt; use --work-dir for a separate build"
fi
if $managed; then
  work_dirs mark "$work_dir" "$sha" "$repo" "$keep_worktree"
fi
if [[ -e "$wt" ]]; then
  say "resuming in existing worktree $wt"
else
  # A worktree deleted by hand is still registered until pruned.
  git -C "$repo" worktree prune
  # Check out under another name, so $wt only ever exists complete. An
  # interrupted checkout holds no work and is still locked, hence twice.
  if [[ -e "$wt.new" ]]; then
    git -C "$repo" worktree remove --force --force "$wt.new"
  fi
  git -C "$repo" worktree add --detach "$wt.new" "$sha"
  git -C "$repo" worktree move "$wt.new" "$wt"
  # A fresh worktree builds unstripped binaries, so outputs left by an
  # earlier run of this commit must not make the steps below skip them.
  rm -rf "$out/codex-symbols-$target.tar.gz" "$out/codex-$target.tar.gz" \
    "$out/codex-package-$target" "$out/runner-tmp"
fi
log="$out/build.log"
say "logging to $log"
exec > >(tee -a "$log" 9>&-) 2>&1

# Allocation, verification, and packaging all use this invocation's helper,
# matching CI's helper checkout from the workflow commit.
helper=$own_helper

# The release steps call `python3`; point it at the interpreter chosen above.
mkdir -p "$out/python-shim"
ln -sfn "$python" "$out/python-shim/python3"
PATH="$out/python-shim:$PATH"
# The release steps' tar calls would also record those attributes as pax
# headers; leave them out so the archives match a hosted runner's.
if [[ "$target" == *-apple-darwin ]]; then
  mkdir -p "$out/tar-shim"
  # bsdtar accepts --no-xattrs only when creating an archive.
  cat > "$out/tar-shim/tar" <<'SHIM'
#!/bin/sh
for arg in "$@"; do
  case "$arg" in
    --create) exec /usr/bin/tar --no-xattrs "$@" ;;
    --*) ;;
    -*c*) exec /usr/bin/tar --no-xattrs "$@" ;;
  esac
done
exec /usr/bin/tar "$@"
SHIM
  chmod 755 "$out/tar-shim/tar"
  PATH="$out/tar-shim:$PATH"
fi

# rusty_v8: run the setup-rusty-v8 action's own script so the download and
# checksum checks stay identical to the workflow.
if [[ -z "${RUSTY_V8_ARCHIVE:-}" || -z "${RUSTY_V8_SRC_BINDING_PATH:-}" ]]; then
  action="$wt/.github/actions/setup-rusty-v8/action.yml"
  v8_script=$(awk '/^ *run: \|$/ { body = 1; next } body' "$action" | sed 's/^        //')
  grep -q 'GITHUB_ENV' <<<"$v8_script" || die "could not read the run script from $action"
  : >"$out/rusty-v8.env"
  GITHUB_WORKSPACE="$wt" RUNNER_TEMP="$out" GITHUB_ENV="$out/rusty-v8.env" TARGET="$target" \
    bash -c "$v8_script"
  RUSTY_V8_ARCHIVE=$(sed -n 's/^RUSTY_V8_ARCHIVE=//p' "$out/rusty-v8.env")
  RUSTY_V8_SRC_BINDING_PATH=$(sed -n 's/^RUSTY_V8_SRC_BINDING_PATH=//p' "$out/rusty-v8.env")
fi
[[ -s "$RUSTY_V8_ARCHIVE" && -s "$RUSTY_V8_SRC_BINDING_PATH" ]] || die "rusty_v8 artifacts are missing"
export RUSTY_V8_ARCHIVE RUSTY_V8_SRC_BINDING_PATH

cd "$wt/codex-rs"
if [[ -n "$ci_identity" ]]; then
  # fork-release.yml's build job runs this before building; so does its fallback.
  say "python3 docs/shake-bench/scripts/test_shake_savings_estimate.py"
  python3 docs/shake-bench/scripts/test_shake_savings_estimate.py
fi
bash "$helper" stamp-version "$version"

export CARGO_TARGET_DIR="$wt/codex-rs/target"
# Intermediate files follow target-dir only when build.build-dir is not set in
# the user's Cargo configuration; the environment overrides that setting.
export CARGO_BUILD_BUILD_DIR="$CARGO_TARGET_DIR"
export CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO="$split_debuginfo"
[[ "$bwrap_mode" == copy ]] && export CODEX_SKIP_BWRAP_BUILD=1
say "cargo build --release ${bins[*]}"
# Build tools may start persistent compiler-cache daemons; do not let those
# descendants retain the work-directory lock after this script exits.
CODEX_FORK_RELEASE_TAG="$tag" CODEX_FORK_SOURCE_SHA="$sha" cargo build --release "${bins[@]}" 9>&-
bash "$helper" verify-version "$version" "$tag" "$sha"

# ---- package -----------------------------------------------------------------
# Every invocation has a fresh identity. Never reuse a package from a previous
# invocation, including when --work-dir reuses the source/build directory.
rm -rf "$out/codex-symbols-$target.tar.gz" "$out/codex-$target.tar.gz" \
  "$out/codex-package-$target" "$out/runner-tmp"
if [[ ! -s "$out/codex-symbols-$target.tar.gz" ]]; then
  mkdir -p "$out/runner-tmp"
  RUNNER_TEMP="$out/runner-tmp" bash "$wt/.github/scripts/archive-release-symbols-and-strip-binaries.sh" \
    --target "$target" --artifact-name "$target" --release-dir target/release \
    --archive-dir "$out" --binaries "codex codex-code-mode-host"
fi

package_args=(
  --repo-root "$wt"
  --target "$target"
  --version "$version"
  --stage-dir "$out/codex-package-$target"
  --archive "$out/codex-$target.tar.gz"
)
case "$bwrap_mode" in
  build) package_args+=(--bwrap-bin target/release/bwrap) ;;
  copy)
    cp "$home_dir/current/codex-resources/bwrap" "$out/bwrap"
    package_args+=(--bwrap-bin "$out/bwrap")
    ;;
esac
rm -rf "$out/codex-package-$target"
CODEX_REPO_ROOT="$wt" bash "$helper" package-archive "${package_args[@]}"
archive="$out/codex-$target.tar.gz"

# ---- --ci-identity: receipt for fork-release.yml, no install -----------------
if [[ -n "$ci_identity" ]]; then
  rm -f "$out/fork-release-receipt-$target.json"
  smoke_dir="$out/package-smoke"
  rm -rf "$smoke_dir"
  mkdir -p "$smoke_dir"
  tar -xzf "$archive" -C "$smoke_dir"
  "$python" - "$out/fork-release-receipt-$target.json" "$archive" \
    "$out/codex-symbols-$target.tar.gz" "$smoke_dir" "$sha" "$tag" "$build_revision" \
    "$version" "$target" "$split_debuginfo" "$wt" <<'PY'
import hashlib
import json
from pathlib import Path
import platform
import subprocess
import sys

(receipt, archive, symbols, smoke, sha, tag, build_revision, version, target,
 split_debuginfo, worktree) = sys.argv[1:]


def digest(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def run(*cmd, cwd=None):
    return subprocess.check_output(cmd, cwd=cwd, text=True).strip()


# The binary below was built in this worktree and stripped by the release
# script; the unpacked package must report the same identity.
cli_version = run(f"{worktree}/codex-rs/target/release/codex", "--version").splitlines()
smoke_version = run(f"{smoke}/bin/codex", "--version").splitlines()
smoke_short = run(f"{smoke}/bin/codex", "-V")
data = {
    "schema": 1,
    "source_sha": sha,
    "release_tag": tag,
    "build_revision": build_revision,
    "source_version": version,
    "target": target,
    "build_profile": "release",
    "split_debuginfo": split_debuginfo,
    "source_head": run("git", "-C", worktree, "rev-parse", "HEAD"),
    "source_worktree_changes": [
        line for line in subprocess.check_output(
            ["git", "-C", worktree, "status", "--porcelain"], text=True
        ).splitlines() if line
    ],
    "rustc": run("rustc", "-V", cwd=f"{worktree}/codex-rs"),
    "cargo": run("cargo", "-V", cwd=f"{worktree}/codex-rs"),
    "build_host": f"macOS {platform.mac_ver()[0]} {platform.machine()}",
    "cli_version": cli_version,
    "cli_short_version": smoke_short,
    "package_smoke": "pass" if smoke_version == cli_version else "fail",
    # The script stops before packaging if this test fails.
    "estimator_test": "pass",
    "package_sha256": digest(archive),
    "symbols_sha256": digest(symbols),
    "codex_sha256": digest(f"{smoke}/bin/codex"),
    "codex_code_mode_host_sha256": digest(f"{smoke}/bin/codex-code-mode-host"),
}
if data["source_head"] != sha:
    sys.exit(f"build worktree is at {data['source_head']}, not {sha}")
if data["package_smoke"] != "pass":
    sys.exit("unpacked package reports a different version than the build")
Path(receipt).write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
PY
  rm -rf "$smoke_dir"
  cd "$repo"
  keep_if_edited
  rm -rf "$out/codex-package-$target" "$out/runner-tmp" "$out/rusty_v8" "$out/python-shim" "$out/tar-shim"
  if $keep_worktree; then
    say "kept $work_dir"
  else
    git -C "$repo" worktree remove --force "$wt"
  fi
  say "done: $tag (archive, symbols, receipt, and build.log in $out)"
  printf 'fork-release-outputs=%s\n' "$out"
  exit 0
fi

# ---- install like install.sh -------------------------------------------------
if [[ -x "$install_dir/codex" && -x "$install_dir/codex-code-mode-host" ]]; then
  say "$tag already installed; leaving it as is"
else
  mkdir -p "$home_dir"
  # An incomplete $install_dir can only be an earlier try at this same tag;
  # mv would nest the new copy inside it.
  rm -rf "$install_dir" "$install_dir.partial"
  mkdir -p "$install_dir.partial"
  tar -xzf "$archive" -C "$install_dir.partial"
  chmod 755 "$install_dir.partial/codex" "$install_dir.partial/codex-code-mode-host"
  if [[ "$target" == *apple-darwin ]] && command -v xattr >/dev/null 2>&1; then
    xattr -dr com.apple.quarantine "$install_dir.partial" 2>/dev/null || true
  fi
  mv "$install_dir.partial" "$install_dir"
fi
"$install_dir/codex" --version

if $activate; then
  activate_current
  verify_activated_current
  printf '{\n  "oldTarget": "%s",\n  "newTarget": "%s",\n  "sourceCommit": "%s",\n  "activatedAtUtc": "%s"\n}\n' \
    "$current_tag" "$tag" "$sha12" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" >"$home_dir/last-local-deploy.json"
  say "current: ${current_tag:-<none>} -> $(readlink "$home_dir/current")"
fi
[[ -x "$bin_dir/codex-shake" ]] ||
  say "note: $bin_dir/codex-shake is missing; run install.sh once to create the codex-shake wrappers"

# ---- clean up ----------------------------------------------------------------
cd "$repo"
keep_if_edited
if $managed && ! $keep_worktree; then
  work_dirs finish "$work_dir" || say "warning: could not remove $work_dir"
  say "done: $tag"
  exit 0
fi
rm -rf "$out/codex-package-$target" "$out/runner-tmp" "$out/rusty_v8" "$out/python-shim" "$out/tar-shim" "$out/bwrap"
if $keep_worktree; then
  say "kept $work_dir"
else
  git -C "$repo" worktree remove --force "$wt"
fi
say "done: $tag (archive, symbols, and build.log in $out)"
