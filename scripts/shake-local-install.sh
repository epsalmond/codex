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
installed. A failed build leaves it so the same command can resume; the next
build of another commit removes it. It is a cache, not a place to edit: only
--keep-worktree keeps it, and anything else in it is removed.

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
  --build-host HOST  Build on HOST (`bradpc` or `USER@bradpc`, via `bradpc-build`
                     in WSL `BRADPC-Build` as `build`) and install on this host.
                     Allocates the local build counter here, seeds the build
                     host counter to N-1, runs a remote --dry-run to verify the
                     tag, builds with --no-activate under /var/tmp, transfers
                     the archive over WSL SSH with sha256 verification, and
                     installs, verifies, and activates it here. Without
                     --remote-repo, <commit-ish> must already be pushed to the
                     network origin/fork remote so HOST can clone it.
  --remote-repo DIR  Repository on SSH_HOST (with --host; default: this
                     repository's path relative to $HOME), or an existing git
                     checkout on --build-host (default: clone into remote work).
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
  BRADPC_BUILD_HOST    SSH target for --build-host bradpc (default epsal@bradpc).
  BRADPC_BUILD_DISTRO  WSL distro on bradpc (default BRADPC-Build).
  BRADPC_BUILD_SSH_COMMAND
                       SSH binary used for WSL transfers (default ssh).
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

sha256_file() {
  local path=$1
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -- "$path" | awk '{ print $1; exit }'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 -- "$path" | awk '{ print $1; exit }'
  else
    die "missing required tool: sha256sum (or shasum)"
  fi
}

wsl_run() {
  local remote_script=$1
  printf '%s\n' "$remote_script" |
    "$ssh_cmd" -o BatchMode=yes -o ConnectTimeout=15 -o ServerAliveInterval=15 -o ServerAliveCountMax=4 -T -e none -- \
      "$build_ssh_host" \
      "wsl.exe -d $wsl_distro -u $wsl_user --cd ~ --exec /bin/bash -s"
}

cleanup_remote_install() {
  local status=$?
  if [[ -n "${local_stage:-}" && -d "$local_stage" ]]; then
    rm -rf "$local_stage"
  fi
  if [[ -n "${install_dir:-}" && -e "$install_dir.partial" ]]; then
    rm -rf "$install_dir.partial"
  fi
  return "$status"
}

remote_commit_reachable() {
  local remote_refs tip local_tips
  [[ -n "$(git -C "$repo" for-each-ref --contains "$sha" "refs/remotes/$origin_remote" 2>/dev/null)" ]] && return 0
  git -C "$repo" fetch --no-tags --quiet "$origin_remote" 2>/dev/null || true
  [[ -n "$(git -C "$repo" for-each-ref --contains "$sha" "refs/remotes/$origin_remote" 2>/dev/null)" ]] && return 0
  remote_refs=$(git -C "$repo" ls-remote --heads --tags "$origin_remote" 2>/dev/null || true)
  [[ -n "$remote_refs" ]] || return 1
  # Exact match against any advertised branch tip or lightweight/peeled tag.
  if awk -v sha="$sha" '$1 == sha { found = 1; exit } END { exit !found }' <<< "$remote_refs"; then
    return 0
  fi
  # Ancestor match against any advertised head/tag commit present locally.
  local_tips=$(awk '{ print $1 }' <<< "$remote_refs" | sort -u |
    git -C "$repo" cat-file --batch-check='%(objecttype) %(objectname)' 2>/dev/null |
    awk '$1 == "commit" { print $2 }' || true)
  while IFS= read -r tip; do
    [[ -n "$tip" ]] || continue
    if git -C "$repo" merge-base --is-ancestor "$sha" "$tip" 2>/dev/null; then
      return 0
    fi
  done <<< "$local_tips"
  return 1
}

commitish="" version="" repo="" work_dir="" keep_worktree=false activate=true
host="" build_host="" remote_repo="" dry_run=false ci_identity="" discard=false
while (($# > 0)); do
  case "$1" in
    --version) version=${2:?--version requires a value}; shift 2 ;;
    --repo) repo=${2:?--repo requires a value}; shift 2 ;;
    --work-dir) work_dir=${2:?--work-dir requires a value}; shift 2 ;;
    --keep-worktree) keep_worktree=true; shift ;;
    --discard) discard=true activate=false; shift ;;
    --no-activate) activate=false; shift ;;
    --host) host=${2:?--host requires a value}; shift 2 ;;
    --build-host) build_host=${2:?--build-host requires a value}; shift 2 ;;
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
if [[ -n "$build_host" && -n "$ci_identity" ]]; then
  die "--build-host cannot be combined with --ci-identity"
fi
build_ssh_host="" wsl_distro="" wsl_user="" ssh_cmd="${BRADPC_BUILD_SSH_COMMAND:-ssh}"
if [[ -n "$build_host" ]]; then
  case "$build_host" in
    -*) die "invalid --build-host '$build_host' (must not start with '-')" ;;
    bradpc) build_ssh_host="${BRADPC_BUILD_HOST:-epsal@bradpc}" ;;
    *@bradpc) build_ssh_host="$build_host" ;;
    *) die "unsupported --build-host '$build_host' (supported: bradpc or USER@bradpc)" ;;
  esac
  [[ "$build_ssh_host" != -* ]] || die "invalid BRADPC_BUILD_HOST: $build_ssh_host"
  wsl_distro="${BRADPC_BUILD_DISTRO:-BRADPC-Build}"
  wsl_user="${BRADPC_BUILD_USER:-build}"
  wsl_ident_re='^[A-Za-z0-9._-]+$'
  [[ "$wsl_distro" =~ $wsl_ident_re ]] || die "invalid BRADPC_BUILD_DISTRO: $wsl_distro"
  [[ "$wsl_user" =~ $wsl_ident_re ]] || die "invalid BRADPC_BUILD_USER: $wsl_user"
  if [[ "$wsl_user" != build ]]; then
    die "BRADPC_BUILD_USER=$wsl_user is not supported with --build-host $build_host (bradpc-build always runs jobs as WSL user 'build')"
  fi
fi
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
  case "$host" in
    bradpc|*@bradpc)
      die "--host $host cannot work because SSH to bradpc lands on Windows; use --build-host $host to build on bradpc and install here"
      ;;
  esac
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
  [[ -n "$build_host" ]] && forward+=(--build-host "$build_host")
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
need git; need tar; need readlink
if [[ -n "$build_host" ]]; then
  if ! $dry_run; then
    need "$ssh_cmd"
  fi
  if ! $dry_run && ! $discard; then
    need bradpc-build
    command -v sha256sum >/dev/null 2>&1 || command -v shasum >/dev/null 2>&1 ||
      die "missing required tool: sha256sum (or shasum)"
  fi
else
  need rustc; need curl
  $dry_run || $discard || need cargo
fi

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
# claim DIR SHA REPO KEEP MANAGED CI  Lock DIR through file descriptor 9, mark
#                                     it as ours in the standard folder, and
#                                     print whether it is to be kept.
# finish DIR                          Remove DIR; the caller holds its lock.
# discard DIR CI                      Remove DIR unless a build is using it.
# sweep SHA                           Remove leftovers of other commits.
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

LOCK = ".lock"
MARKER = ".shake-local-install"
base, mode, *args = sys.argv[1:]


def say(message):
    print(f"shake-local-install: {message}", file=sys.stderr)


def read_marker(path):
    """The marker of a directory this script made in the standard folder, or None."""
    path = os.path.normpath(path)
    try:
        if not os.path.isabs(path) or os.path.realpath(os.path.dirname(path)) != os.path.realpath(base):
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


def remove(path, fd, kept=False):
    """The only place that deletes a work directory: an absolute path to a real
    directory directly in the standard folder, with our marker, locked through fd.
    """
    if not lock(path, fd):
        return False
    marker = read_marker(path)
    if marker is None or (marker["keep"] and not kept):
        return False
    worktree = ["git", "-C", marker["repo"], "worktree"]
    src = os.path.join(path, "src")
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
    return True


def remove_unused(path, kept=False):
    fd = os.open(os.path.join(path, LOCK), os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o644)
    try:
        return remove(path, fd, kept)
    finally:
        os.close(fd)


def receipts(path):
    """--ci-identity outputs, which fork-release-mac-fallback.sh copies after the lock is released."""
    return list(Path(path, "out").glob("fork-release-receipt-*.json"))


if mode == "claim":
    path, sha, repo, keep, managed, ci = args
    if not lock(path, 9):
        sys.exit(f"another build owns {path}; wait for it or pass --work-dir")
    marker = read_marker(path)
    pending = f"{MARKER}.tmp"
    if managed == "true":
        if marker is None and (os.path.islink(path) or set(os.listdir(path)) - {LOCK, pending}):
            sys.exit(f"{path} was not made by this script; move it away or pass --work-dir")
        if marker and marker["keep"]:
            keep = "true"
        Path(path, pending).write_text(
            json.dumps({"sha": sha, "repo": repo, "keep": keep == "true"}) + "\n", encoding="utf-8"
        )
        os.replace(Path(path, pending), Path(path, MARKER))
    if not ci and receipts(path):
        remedy = "run --discard" if managed == "true" else "move them away"
        sys.exit(f"{path}/out holds release outputs of a --ci-identity build; "
                 f"copy them and {remedy}, or pass --work-dir")
    print(keep)
elif mode == "finish":
    if not remove(args[0], 9):
        sys.exit(f"{args[0]} is not a work directory this script made")
elif mode == "discard":
    path, ci = args
    if not os.path.lexists(path):
        say(f"nothing to remove at {path}")
    elif read_marker(path) is None:
        sys.exit(f"{path} is not a work directory this script made in {base}; not removing it. "
                 "If nothing in it is needed, remove that path by hand")
    elif ci and read_marker(path)["keep"]:
        say(f"leaving {path}: it was built with --keep-worktree")
    elif remove_unused(path, kept=True):
        say(f"removed {path}")
    else:
        sys.exit(f"another build is using {path}; not removing it")
elif mode == "sweep":
    for name in sorted(os.listdir(base)) if os.path.isdir(base) else []:
        path = os.path.join(base, name)
        marker = read_marker(path)
        if marker is None or marker["sha"] == args[0]:
            continue
        try:
            if marker["keep"]:
                size = subprocess.run(["du", "-sh", path], capture_output=True, text=True).stdout.split()
                say(f"kept {path} ({size[0] if size else 'size unknown'}); --discard {marker['sha'][:12]} --work-dir {path} removes it")
            elif any(time.time() - receipt.stat().st_mtime < 3600 for receipt in receipts(path)):
                say(f"leaving {path}: its release outputs are less than an hour old")
            elif remove_unused(path):
                say(f"removed leftover {path}")
            else:
                say(f"leaving {path}: another build is using it")
        except OSError as error:
            say(f"warning: could not remove leftover {path}: {error}")
PY
}

# ---- resolve commit, version, and tag ----------------------------------------
if ! sha=$(git -C "$repo" rev-parse --verify --quiet "$commitish^{commit}"); then
  say "$commitish is not in $repo; fetching all remotes"
  git -C "$repo" fetch --quiet --all
  sha=$(git -C "$repo" rev-parse --verify --quiet "$commitish^{commit}") ||
    die "$commitish is not a commit in $repo"
fi
sha12=${sha:0:12}
remote_work_base="/var/tmp/codex-shake-build"
remote_work_dir="" remote_managed=false
if [[ -n "$build_host" ]]; then
  remote_work_dir=${work_dir:-$remote_work_base/$sha12}
  while [[ "$remote_work_dir" != "/" && "$remote_work_dir" == */ ]]; do
    remote_work_dir=${remote_work_dir%/}
  done
  [[ "$remote_work_dir" == /* && "$remote_work_dir" != "/" ]] ||
    die "--work-dir with --build-host must be an absolute path: $remote_work_dir"
  case "/$remote_work_dir/" in
    */../* | */./*)
      die "--work-dir with --build-host must not contain '.' or '..' segments: $remote_work_dir"
      ;;
  esac
  [[ "$remote_work_dir" != "$remote_work_base" ]] ||
    die "--work-dir with --build-host must be a subdirectory, not $remote_work_base itself"
  if [[ "$(dirname "$remote_work_dir")" == "$remote_work_base" ]]; then
    remote_managed=true
  fi
  if $discard; then
    $remote_managed ||
      die "$remote_work_dir is not a work directory this script made in $remote_work_base; not removing it. If nothing in it is needed, remove that path on $build_host by hand"
    # shellcheck disable=SC2016
    discard_script='set -euo pipefail
rwork=$1
if [[ ! -e "$rwork" && ! -L "$rwork" ]]; then
  printf "shake-local-install: nothing to remove at %s\n" "$rwork" >&2
  exit 0
fi
if [[ -L "$rwork" || ! -d "$rwork" || ! -f "$rwork/.shake-remote-build" ]]; then
  printf "shake-local-install: %s is not a work directory this script made; not removing it\n" "$rwork" >&2
  exit 1
fi
rm -rf "$rwork"
printf "shake-local-install: removed %s\n" "$rwork" >&2'
    wsl_run "bash -c $(quote "$discard_script") _ $(quote "$remote_work_dir")" ||
      die "could not remove $remote_work_dir on $build_host"
    exit 0
  fi
else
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

# ---- --build-host: build on bradpc via bradpc-build, install here ------------
if [[ -n "$build_host" ]]; then
  if [[ -n "${SHAKE_LOCAL_INSTALL_TARGET:-}" ]]; then
    target=$SHAKE_LOCAL_INSTALL_TARGET
  else
    case "$(uname -s):$(uname -m)" in
      Linux:x86_64) target=x86_64-unknown-linux-gnu ;;
      *) die "--build-host $build_host builds x86_64-unknown-linux-gnu, which does not match this host ($(uname -s) $(uname -m))" ;;
    esac
  fi
  [[ "$target" == x86_64-unknown-linux-gnu ]] ||
    die "--build-host $build_host only supports x86_64-unknown-linux-gnu (got $target)"

  # Preflight everything we can check locally before allocating a counter
  # number so rejected runs never burn local build identities.
  git -C "$repo" cat-file -e "$sha:codex-rs/tui/src/fork_update.rs" 2>/dev/null ||
    die "commit $sha12 is missing codex-rs/tui/src/fork_update.rs needed for verify-version"

  bradpc_cwd=$repo
  if git -C "$script_root" rev-parse --show-toplevel >/dev/null 2>&1; then
    bradpc_cwd=$script_root
  else
    for rel in scripts/shake-local-install.sh .github/scripts/fork-release-build.sh .github/scripts/fork-build-identity.py; do
      if [[ ! -f "$repo/$rel" ]] || ! cmp -s "$script_root/$rel" "$repo/$rel"; then
        die "$script_root is not a git checkout and $repo/$rel differs from this script; update $repo or run from a checkout containing this script"
      fi
    done
  fi

  origin_remote="" origin_url=""
  if [[ -z "$remote_repo" ]]; then
    if origin_url=$(git -C "$repo" remote get-url origin 2>/dev/null); then
      origin_remote=origin
    elif origin_url=$(git -C "$repo" remote get-url fork 2>/dev/null); then
      origin_remote=fork
    fi
    [[ -n "$origin_url" ]] ||
      die "cannot determine remote clone URL from $repo (no origin or fork remote); pass --remote-repo"
    case "$origin_url" in
      https://* | http://* | ssh://* | git://*) ;;
      /* | ./* | ../* | file://*)
        die "remote '$origin_remote' URL ($origin_url) is a local path that $build_host cannot clone; push to a network remote or pass --remote-repo"
        ;;
      *:*) ;;
      *)
        die "remote '$origin_remote' URL ($origin_url) is not a network clone URL that $build_host can reach; pass --remote-repo"
        ;;
    esac
    remote_commit_reachable ||
      die "commit $sha12 is not reachable from $origin_remote ($origin_url); push it to $origin_remote or pass --remote-repo"
  fi

  # Step 1: Allocate (or preview on --dry-run) the local build counter on the
  # install host so the build host can be seeded to N-1 and produce the same tag.
  counter_file="${CODEX_SHAKE_BUILD_COUNTER:-${XDG_STATE_HOME:-$HOME/.local/state}/codex-shake/local-build-counter}"
  identity_args=(--repo-root "$repo" --sha "$sha" --version "$version" --kind local --counter-file "$counter_file")
  $dry_run && identity_args+=(--preview)
  identity=$("$python" "$script_root/.github/scripts/fork-build-identity.py" allocate "${identity_args[@]}")
  tag=$(sed -n 's/^release_tag=//p' <<< "$identity")
  build_revision=$(sed -n 's/^build_revision=//p' <<< "$identity")
  local_rev_re='^local ([1-9][0-9]*)$'
  [[ "$build_revision" =~ $local_rev_re ]] ||
    die "unexpected local build revision: ${build_revision:-<empty>}"
  build_num=${BASH_REMATCH[1]}

  current_tag=$(readlink "$home_dir/current" 2>/dev/null || true)
  install_dir="$home_dir/$tag"
  install_note=""
  if [[ -x "$install_dir/codex" && -x "$install_dir/codex-code-mode-host" ]]; then
    install_note=" (already present; reused)"
  elif [[ -e "$install_dir" ]]; then
    install_note=" (incomplete; replaced)"
  fi
  current_display="${current_tag:-<none>}"
  if [[ -e "$home_dir/current" && ! -L "$home_dir/current" ]]; then
    current_display="<non-symlink>"
  fi
  remote_work_note="kept"
  if $remote_managed && ! $keep_worktree; then
    remote_work_note="removed on success"
  elif ! $remote_managed && ! $keep_worktree; then
    remote_work_note="worktree removed; work/out stays"
  fi

  cat <<EOF
commit        $sha
version       $version ($version_source)
tag           $tag
CLI build     $build_revision
target        $target
build host    $build_host ($build_ssh_host, WSL $wsl_distro as $wsl_user)
python        $python
repository    $repo
remote repo   ${remote_repo:-$remote_work_dir/repo (clone from $origin_url)}
remote work   $remote_work_dir ($remote_work_note)
install       $install_dir$install_note
current       ${current_display}$($activate && printf ' -> %s' "$tag" || printf ' (unchanged; --no-activate)')
EOF
  if $dry_run; then
    exit 0
  fi

  [[ ! -e "$install_dir" ]] ||
    die "allocated install path $install_dir already exists; preserve the persistent build counter"

  local_stage=$(mktemp -d "${TMPDIR:-/tmp}/shake-local-install.XXXXXX")
  trap cleanup_remote_install EXIT

  # Extract tui/src/fork_update.rs for $sha before starting a long remote build
  # so fork-release-build.sh verify-version checks against this exact commit.
  verify_dir="$local_stage/verify"
  mkdir -p "$verify_dir/tui/src" "$local_stage/python-shim"
  git -C "$repo" show "$sha:codex-rs/tui/src/fork_update.rs" > "$verify_dir/tui/src/fork_update.rs" ||
    die "commit $sha12 is missing codex-rs/tui/src/fork_update.rs needed for verify-version"
  ln -sfn "$python" "$local_stage/python-shim/python3"

  # Step 2: Seed build host counter to N-1 (absent when N=1), verify the tag
  # with --dry-run, and run the build inside bradpc-build with --no-activate,
  # a throwaway CODEX_SHAKE_HOME, and a work dir under /var/tmp.
  # shellcheck disable=SC2016
  remote_build_script='set -euo pipefail
sha=$1 version=$2 expected_tag=$3 build_num=$4 target=$5
rwork=$6 rrepo_arg=$7 origin_url=$8 keep_wt=$9 rmanaged=${10}

# Clear rusty_v8 env set by bradpc-build setup for caller Cargo.lock, not $sha.
unset RUSTY_V8_ARCHIVE RUSTY_V8_SRC_BINDING_PATH RUSTY_V8_TARGET

no_link() {
  [[ ! -L "$1" ]] || {
    printf "shake-local-install: %s is a symlink, which this script does not follow\n" "$1" >&2
    exit 1
  }
}

[[ -f scripts/shake-local-install.sh ]] || {
  printf "shake-local-install: scripts/shake-local-install.sh not found in %s\n" "$PWD" >&2
  exit 1
}

no_link "$rwork"
if [[ "$rmanaged" == true ]]; then
  if [[ -e "$rwork" && ! -f "$rwork/.shake-remote-build" ]]; then
    if [[ ! -d "$rwork" ]] || [[ -n "$(ls -A "$rwork" 2>/dev/null)" ]]; then
      printf "shake-local-install: %s was not made by this script; move it away or pass --work-dir\n" "$rwork" >&2
      exit 1
    fi
  fi
  mkdir -p "$rwork"
  printf "%s\n" "$sha" > "$rwork/.shake-remote-build"
else
  mkdir -p "$rwork"
fi

rhome="$rwork/shake-home"
rcounter="$rwork/local-build-counter"
no_link "$rhome"
no_link "$rwork/work"
rm -rf "$rhome"
mkdir -p "$rhome"

rm -f "$rcounter" "$rcounter.lock"
if ((build_num > 1)); then
  printf "%s\n" "$((build_num - 1))" > "$rcounter"
fi

if [[ -n "$rrepo_arg" ]]; then
  rrepo=$rrepo_arg
  git -C "$rrepo" rev-parse --show-toplevel >/dev/null
  if ! git -C "$rrepo" rev-parse --verify --quiet "$sha^{commit}" >/dev/null; then
    git -C "$rrepo" fetch --quiet --all || true
    git -C "$rrepo" rev-parse --verify --quiet "$sha^{commit}" >/dev/null ||
      git -C "$rrepo" fetch --no-tags --quiet origin "$sha"
  fi
else
  rrepo="$rwork/repo"
  no_link "$rrepo"
  if [[ -d "$rrepo/.git" ]]; then
    if ! git -C "$rrepo" rev-parse --verify --quiet "$sha^{commit}" >/dev/null; then
      git -C "$rrepo" fetch --quiet --all || true
      git -C "$rrepo" rev-parse --verify --quiet "$sha^{commit}" >/dev/null ||
        git -C "$rrepo" fetch --no-tags --quiet origin "$sha"
    fi
  else
    no_link "$rwork/work/src"
    rm -rf "$rrepo" "$rwork/work/src"
    git clone --no-checkout --quiet "$origin_url" "$rrepo"
    if ! git -C "$rrepo" rev-parse --verify --quiet "$sha^{commit}" >/dev/null; then
      git -C "$rrepo" fetch --no-tags --quiet origin "$sha"
    fi
  fi
fi
git -C "$rrepo" rev-parse --verify --quiet "$sha^{commit}" >/dev/null || {
  printf "shake-local-install: commit %s is not available in %s\n" "$sha" "$rrepo" >&2
  exit 1
}

common_args=(
  --repo "$rrepo"
  --version "$version"
  --work-dir "$rwork/work"
  --no-activate
)
[[ "$keep_wt" == true ]] && common_args+=(--keep-worktree)

dry_rc=0
dry_out=$(CODEX_SHAKE_HOME="$rhome" CODEX_SHAKE_BUILD_COUNTER="$rcounter" \
  bash scripts/shake-local-install.sh --dry-run "${common_args[@]}" "$sha") || dry_rc=$?
[[ -n "$dry_out" ]] && printf "%s\n" "$dry_out"
if ((dry_rc != 0)); then
  exit "$dry_rc"
fi
remote_tag=$(printf "%s\n" "$dry_out" | awk '\''$1 == "tag" { print $2; exit }'\'')
if [[ "$remote_tag" != "$expected_tag" ]]; then
  printf "shake-local-install: build host tag mismatch: got %s, expected %s\n" \
    "${remote_tag:-<empty>}" "$expected_tag" >&2
  exit 1
fi

CODEX_SHAKE_HOME="$rhome" CODEX_SHAKE_BUILD_COUNTER="$rcounter" \
  bash scripts/shake-local-install.sh "${common_args[@]}" "$sha"

archive="$rwork/work/out/codex-$target.tar.gz"
[[ -s "$archive" ]] || {
  printf "shake-local-install: remote build did not produce %s\n" "$archive" >&2
  exit 1
}
sha256sum -- "$archive" > "$archive.sha256"'

  # Preserve bradpc-build Wake-on-LAN: bradpc-build disables WAKE_MAC whenever
  # BRADPC_BUILD_HOST is present in the environment, so only pass it when the
  # target differs from the default or BRADPC_BUILD_HOST was already set.
  bradpc_env=()
  if [[ "$build_host" != bradpc && "$build_host" != epsal@bradpc ]]; then
    bradpc_env+=(BRADPC_BUILD_HOST="$build_ssh_host")
  elif [[ "$build_host" == epsal@bradpc && -n "${BRADPC_BUILD_HOST:-}" ]]; then
    bradpc_env+=(BRADPC_BUILD_HOST="$build_ssh_host")
  fi
  if [[ -n "${BRADPC_BUILD_DISTRO:-}" ]]; then
    bradpc_env+=(BRADPC_BUILD_DISTRO="$wsl_distro")
  fi

  say "building $tag on $build_host via bradpc-build ($remote_work_dir)"
  bradpc_rc=0
  (
    cd "$bradpc_cwd"
    env ${bradpc_env[@]+"${bradpc_env[@]}"} \
      bradpc-build --bradpc-only --wait-for-slot -- \
        bash -c "$remote_build_script" _ \
          "$sha" "$version" "$tag" "$build_num" "$target" \
          "$remote_work_dir" "$remote_repo" "$origin_url" \
          "$keep_worktree" "$remote_managed"
  ) || bradpc_rc=$?
  if ((bradpc_rc != 0)); then
    say "remote build on $build_host failed (exit $bradpc_rc); remote work dir kept at $remote_work_dir"
    if $remote_managed; then
      say "to remove it: scripts/shake-local-install.sh${SHAKE_LOCAL_INSTALL_VIA:-} --build-host $(quote "$build_host") --discard $sha12"
    else
      say "to remove it on $build_host: rm -rf $(quote "$remote_work_dir")"
    fi
    exit "$bradpc_rc"
  fi

  # Step 3: Transfer the built archive back over WSL SSH and verify sha256.
  remote_archive="$remote_work_dir/work/out/codex-$target.tar.gz"
  local_archive="$local_stage/codex-$target.tar.gz"
  say "fetching sha256 and archive from $build_host:$remote_archive"
  remote_sha_out=$(wsl_run "set -euo pipefail; sha256sum -- $(quote "$remote_archive")") ||
    die "could not read sha256 of $remote_archive from $build_host"
  remote_sha_out=$(tr -d '\r' <<< "$remote_sha_out")
  remote_sha256=$(awk '{ print $1; exit }' <<< "$remote_sha_out")
  hex64_re='^[0-9a-fA-F]{64}$'
  [[ "$remote_sha256" =~ $hex64_re ]] ||
    die "invalid remote sha256 from $build_host: ${remote_sha_out:-<empty>}"

  wsl_run "set -euo pipefail; exec cat -- $(quote "$remote_archive")" > "$local_archive" ||
    die "could not transfer $remote_archive from $build_host"
  [[ -s "$local_archive" ]] ||
    die "transferred archive $local_archive is empty"

  local_sha256=$(sha256_file "$local_archive")
  [[ "$local_sha256" =~ $hex64_re ]] ||
    die "could not compute local sha256 for $local_archive"
  remote_sha256=$(tr '[:upper:]' '[:lower:]' <<< "$remote_sha256")
  local_sha256=$(tr '[:upper:]' '[:lower:]' <<< "$local_sha256")
  if [[ "$local_sha256" != "$remote_sha256" ]]; then
    die "sha256 mismatch for codex-$target.tar.gz: remote=$remote_sha256 local=$local_sha256"
  fi
  say "verified sha256 ($local_sha256) for codex-$target.tar.gz"

  # Step 4: Install, verify-version, and activate on the install host.
  mkdir -p "$home_dir"
  rm -rf "$install_dir" "$install_dir.partial"
  mkdir -p "$install_dir.partial"
  tar -xzf "$local_archive" -C "$install_dir.partial"
  chmod 755 "$install_dir.partial/codex" "$install_dir.partial/codex-code-mode-host"
  (
    cd "$verify_dir"
    PATH="$local_stage/python-shim:$PATH" \
      CODEX_VERSION_BINARY="$install_dir.partial/codex" \
      bash "$own_helper" verify-version "$version" "$tag" "$sha"
  ) || die "installed binary verification failed for $version ($tag)"
  mv "$install_dir.partial" "$install_dir"
  "$install_dir/codex" --version

  if $activate; then
    activate_current
    (
      cd "$verify_dir"
      helper="$own_helper"
      PATH="$local_stage/python-shim:$PATH" verify_activated_current
    )
    printf '{\n  "oldTarget": "%s",\n  "newTarget": "%s",\n  "sourceCommit": "%s",\n  "activatedAtUtc": "%s"\n}\n' \
      "$current_tag" "$tag" "$sha12" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" >"$home_dir/last-local-deploy.json"
    say "current: ${current_tag:-<none>} -> $(readlink "$home_dir/current")"
  fi
  [[ -x "$bin_dir/codex-shake" ]] ||
    say "note: $bin_dir/codex-shake is missing; run install.sh once to create the codex-shake wrappers"

  # Clean up remote build artifacts on bradpc unless --keep-worktree was passed.
  if $remote_managed && ! $keep_worktree; then
    # shellcheck disable=SC2016
    remote_cleanup_script='set -euo pipefail
rwork=$1
if [[ -d "$rwork" && ! -L "$rwork" && -f "$rwork/.shake-remote-build" ]]; then
  rm -rf "$rwork"
fi'
    wsl_run "bash -c $(quote "$remote_cleanup_script") _ $(quote "$remote_work_dir")" ||
      say "warning: could not remove $remote_work_dir on $build_host; run: scripts/shake-local-install.sh --build-host $(quote "$build_host") --discard $sha12"
    say "done: $tag"
  elif ! $remote_managed && ! $keep_worktree; then
    # shellcheck disable=SC2016
    remote_trim_script='set -euo pipefail
rwork=$1 rrepo_arg=$2
rm -rf "$rwork/shake-home" "$rwork/local-build-counter" "$rwork/local-build-counter.lock"
if [[ -z "$rrepo_arg" ]]; then
  rm -rf "$rwork/repo"
fi'
    wsl_run "bash -c $(quote "$remote_trim_script") _ $(quote "$remote_work_dir") $(quote "$remote_repo")" ||
      say "warning: could not clean temporary build state under $remote_work_dir on $build_host"
    say "done: $tag (remote outputs kept in $build_host:$remote_work_dir/work/out)"
  else
    say "done: $tag (remote work dir kept at $build_host:$remote_work_dir)"
  fi
  exit 0
fi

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
keep_worktree=$(work_dirs claim "$work_dir" "$sha" "$repo" "$keep_worktree" "$managed" "$ci_identity") || exit 1
remove_hint="run: scripts/shake-local-install.sh${SHAKE_LOCAL_INSTALL_VIA:-} --discard $sha12 --work-dir $(quote "$work_dir")"
$managed || remove_hint="run: git -C $(quote "$repo") worktree remove --force $(quote "$wt"), then delete $out"
for path in "$wt" "$out"; do
  [[ ! -L "$path" ]] || die "$path is a symlink, which this script does not follow; remove it"
done
if [[ "$target" == *-apple-darwin ]] && command -v caffeinate >/dev/null 2>&1; then
  # Keep the Mac from idle-sleeping; caffeinate exits when this process does.
  caffeinate -i -w $$ </dev/null >/dev/null 2>&1 9>&- &
fi
work_dirs sweep "$sha" || say "warning: could not check $work_base for leftovers"
mkdir -p "$out"
if [[ -e "$wt" ]]; then
  [[ "$(git -C "$wt" rev-parse HEAD 2>/dev/null)" == "$sha" ]] ||
    die "$wt is not a worktree at $sha12; to remove it, $remove_hint"
  # A failed Cargo build leaves only the version stamp and its lockfile
  # updates. Accept those generated changes, but never claim the source SHA
  # for a cached worktree containing additional source or dependency edits.
  "$python" - "$wt" "$sha" "$version" <<'PY' ||
import pathlib
import subprocess
import sys
import tomllib

root, sha, version = sys.argv[1:]

def git(*args):
    return subprocess.check_output(["git", "-C", root, *args], text=True)

changed = set(git("diff", "--name-only", sha).splitlines())
allowed = {"codex-rs/Cargo.toml", "codex-rs/Cargo.lock"}
if changed - allowed or git("ls-files", "--others", "--exclude-standard").strip():
    sys.exit("cached build worktree contains source edits")
for name in changed:
    original = tomllib.loads(git("show", f"{sha}:{name}"))
    actual = tomllib.loads((pathlib.Path(root) / name).read_text())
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
                package["dependencies"] = [replacements.get(dep, dep) for dep in package["dependencies"]]
    if actual != original:
        sys.exit(f"cached build worktree has unexpected changes in {name}")
PY
    die "cannot resume in $wt; to remove it, $remove_hint"
  say "resuming in existing worktree $wt"
else
  # A worktree deleted by hand is still registered until pruned.
  git -C "$repo" worktree prune
  git -C "$repo" worktree add --detach "$wt" "$sha" ||
    die "could not check out $sha12; to remove what is left, $remove_hint"
  # A fresh worktree builds unstripped binaries, so outputs left by an
  # earlier run of this commit must not make the steps below skip them.
  rm -rf "$out/codex-symbols-$target.tar.gz" "$out/codex-$target.tar.gz" \
    "$out/codex-package-$target" "$out/runner-tmp"
fi
on_exit() {
  local status=$?
  if [[ $status -ne 0 ]]; then
    say "failed (exit $status); work directory kept at $work_dir, rerun the same command to resume"
    say "to remove it, $remove_hint"
  fi
}
trap on_exit EXIT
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
