#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
merge_script="$script_dir/fork-upstream-merge.sh"
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT

make_fixture() {
  local name=$1 upstream_change=$2
  local root="$fixture/$name"
  mkdir -p "$root"
  git -C "$root" init -q
  git -C "$root" config user.email test@example.com
  git -C "$root" config user.name "Merge Test"
  printf 'base\n' > "$root/README.md"
  printf 'base\n' > "$root/upstream.txt"
  mkdir -p "$root/codex-rs"
  cat > "$root/codex-rs/Cargo.toml" <<'EOF'
[workspace]
members = ["cli", "core"]

[workspace.package]
version = "0.0.0"
EOF
  cat > "$root/codex-rs/Cargo.lock" <<'EOF'
version = 4

[[package]]
name = "codex-cli"
version = "0.0.0"
dependencies = [
 "codex-core",
 "upstream-dep",
]

[[package]]
name = "codex-core"
version = "0.0.0"
dependencies = [
 "serde",
]

[[package]]
name = "upstream-dep"
version = "1.2.3"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "serde"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
EOF
  git -C "$root" add .
  git -C "$root" commit -q -m base
  local base_sha
  base_sha=$(git -C "$root" rev-parse HEAD)

  git -C "$root" branch -M main
  printf 'fork\n' > "$root/README.md"
  git -C "$root" add README.md
  git -C "$root" commit -q -m fork
  local fork_sha
  fork_sha=$(git -C "$root" rev-parse HEAD)

  git -C "$root" switch -q -c upstream/main "$base_sha"
  if [[ "$upstream_change" == conflict ]]; then
    printf 'upstream\n' > "$root/README.md"
    git -C "$root" add README.md
  else
    printf 'upstream\n' > "$root/upstream.txt"
    git -C "$root" add upstream.txt
  fi
  sed -i.bak 's/^version = "0\.0\.0"$/version = "1.2.3"/' "$root/codex-rs/Cargo.toml"
  rm -f "$root/codex-rs/Cargo.toml.bak"
  sed -i.bak 's/^version = "0\.0\.0"$/version = "1.2.3"/' "$root/codex-rs/Cargo.lock"
  rm -f "$root/codex-rs/Cargo.lock.bak"
  git -C "$root" add codex-rs/Cargo.toml codex-rs/Cargo.lock
  git -C "$root" commit -q -m upstream
  local upstream_sha
  upstream_sha=$(git -C "$root" rev-parse HEAD)
  git -C "$root" tag rust-v1.2.3 "$upstream_sha"

  local upstream_remote="$root/upstream.git"
  local fork_remote="$root/fork.git"
  git init --bare -q "$upstream_remote"
  git -C "$root" push -q "$upstream_remote" \
    upstream/main:refs/heads/main refs/tags/rust-v1.2.3:refs/tags/rust-v1.2.3
  git init --bare -q "$fork_remote"
  git -C "$root" push -q "$fork_remote" \
    main:refs/heads/main
  git --git-dir="$fork_remote" symbolic-ref HEAD refs/heads/main
  git -C "$root" remote add origin "$fork_remote"

  printf '%s\n%s\n%s\n%s\n' "$root" "$fork_remote" "$upstream_remote" "$fork_sha" \
    > "$fixture/$name.env"
  printf '%s\n' "$upstream_sha" >> "$fixture/$name.env"
}

read_fixture() {
  local name=$1
  mapfile -t fixture_values < "$fixture/$name.env"
  root=${fixture_values[0]}
  fork_remote=${fixture_values[1]}
  upstream_remote=${fixture_values[2]}
  fork_sha=${fixture_values[3]}
  upstream_sha=${fixture_values[4]}
}

# What local recovery sends back: a merge of exactly the two commits.
make_candidate() {
  git -C "$root" checkout --detach -q "$fork_sha"
  git -C "$root" merge -q --no-ff -m candidate "$upstream_sha"
  candidate_sha=$(git -C "$root" rev-parse HEAD)
}

# prepare-upstream hands over every merge, with or without conflicts, and pushes nothing.
for name in clean conflict; do
  make_fixture "$name" "$name"
  read_fixture "$name"
  output="$fixture/$name-output"
  bash "$merge_script" \
    --mode prepare-upstream \
    --repo-root "$root" \
    --upstream-url "$upstream_remote" \
    --upstream-tag rust-v1.2.3 \
    --upstream-sha "$upstream_sha" \
    --fork-sha "$fork_sha" \
    --output "$output"
  [[ $(cat "$output") == result=handoff ]]
  [[ $(git ls-remote --heads "$fork_remote") == "$fork_sha"$'\t'refs/heads/main ]]
done

read_fixture clean
make_candidate
recovery_branch="fork-recovery/rust-v1.2.3/${fork_sha:0:12}"
git -C "$root" push -q origin "$candidate_sha:refs/heads/$recovery_branch"
recovery_output="$fixture/recovery-output"
bash "$merge_script" \
  --mode prepare-recovery \
  --repo-root "$root" \
  --upstream-url "$upstream_remote" \
  --upstream-tag rust-v1.2.3 \
  --upstream-sha "$upstream_sha" \
  --fork-sha "$fork_sha" \
  --candidate-sha "$candidate_sha" \
  --recovery-branch "$recovery_branch" \
  --output "$recovery_output"
grep -Fxq 'result=ready' "$recovery_output"
if bash "$merge_script" \
  --mode prepare-recovery \
  --repo-root "$root" \
  --upstream-url "$upstream_remote" \
  --upstream-tag rust-v1.2.3 \
  --upstream-sha "$upstream_sha" \
  --fork-sha "$fork_sha" \
  --candidate-sha "$candidate_sha" \
  --recovery-branch "fork-recovery/rust-v1.2.3/${fork_sha:0:11}x" \
  --output "$fixture/wrong-recovery-output"; then
  echo "expected recovery branch naming mismatch to fail" >&2
  exit 1
fi

# Immutable repair attempts are new trees with the original exact two parents.
# They must not become child commits of the failed merge or reuse arbitrary refs.
for attempt in 1 2; do
  repair_branch="$recovery_branch-attempt-$attempt"
  git -C "$root" checkout --detach -q "$candidate_sha"
  printf 'repair %s\n' "$attempt" > "$root/repaired.txt"
  git -C "$root" add repaired.txt
  repair_tree=$(git -C "$root" write-tree)
  repair_sha=$(printf 'repair attempt %s\n' "$attempt" | git -C "$root" commit-tree "$repair_tree" -p "$fork_sha" -p "$upstream_sha")
  git -C "$root" push -q origin "$repair_sha:refs/heads/$repair_branch"
  bash "$merge_script" --mode prepare-recovery --repo-root "$root" \
    --upstream-url "$upstream_remote" --upstream-tag rust-v1.2.3 \
    --upstream-sha "$upstream_sha" --fork-sha "$fork_sha" \
    --candidate-sha "$repair_sha" --recovery-branch "$repair_branch" \
    --output "$fixture/repair-$attempt-output"
  grep -Fxq "candidate_sha=$repair_sha" "$fixture/repair-$attempt-output"
  if bash "$merge_script" --mode prepare-recovery --repo-root "$root" \
    --upstream-url "$upstream_remote" --upstream-tag rust-v1.2.3 \
    --upstream-sha "$upstream_sha" --fork-sha "$fork_sha" \
    --candidate-sha "$candidate_sha" --recovery-branch "$repair_branch" \
    --output "$fixture/wrong-tip-output"; then
    echo "expected exact repair branch tip mismatch to fail" >&2
    exit 1
  fi
done
for suffix in attempt-0 attempt-3 attempt-01 attempt-1/extra other; do
  if bash "$merge_script" --mode prepare-recovery --repo-root "$root" \
    --upstream-url "$upstream_remote" --upstream-tag rust-v1.2.3 \
    --upstream-sha "$upstream_sha" --fork-sha "$fork_sha" \
    --candidate-sha "$candidate_sha" --recovery-branch "$recovery_branch-$suffix" \
    --output "$fixture/wrong-suffix-output"; then
    echo "expected unbounded/malformed attempt branch to fail" >&2
    exit 1
  fi
done
# A child of a prior candidate is not an exact two-parent repair candidate.
bad_parent_sha=$(printf 'wrong parents\n' | git -C "$root" commit-tree "$repair_tree" -p "$candidate_sha" -p "$upstream_sha")
if bash "$merge_script" --mode verify --repo-root "$root" \
  --upstream-url "$upstream_remote" --upstream-tag rust-v1.2.3 \
  --upstream-sha "$upstream_sha" --fork-sha "$fork_sha" --candidate-sha "$bad_parent_sha"; then
  echo "expected repair-parent candidate to fail" >&2
  exit 1
fi
# Land the repaired candidate, then retry the exact accepted candidate to resume
# release dispatch. This retains the production compare-and-swap retry boundary.
candidate_sha=$repair_sha
recovery_branch=$repair_branch

bash "$merge_script" \
  --mode land \
  --repo-root "$root" \
  --upstream-url "$upstream_remote" \
  --upstream-tag rust-v1.2.3 \
  --upstream-sha "$upstream_sha" \
  --fork-sha "$fork_sha" \
  --candidate-branch "$recovery_branch" \
  --candidate-sha "$candidate_sha"
landed_sha=$(git ls-remote "$fork_remote" refs/heads/main | awk '{ print $1 }')
[[ "$landed_sha" == "$candidate_sha" ]]
bash "$merge_script" \
  --mode land \
  --repo-root "$root" \
  --upstream-url "$upstream_remote" \
  --upstream-tag rust-v1.2.3 \
  --upstream-sha "$upstream_sha" \
  --fork-sha "$fork_sha" \
  --candidate-branch "$recovery_branch" \
  --candidate-sha "$candidate_sha"
[[ "$(git ls-remote "$fork_remote" refs/heads/main | awk '{ print $1 }')" == "$candidate_sha" ]]

make_fixture stale clean
read_fixture stale
make_candidate
stale_candidate=$candidate_sha
stale_candidate_branch="fork-recovery/rust-v1.2.3/${fork_sha:0:12}"
git -C "$root" push -q origin "$stale_candidate:refs/heads/$stale_candidate_branch"
other="$fixture/other-checkout"
git clone -q "$fork_remote" "$other"
git -C "$other" config user.email test@example.com
git -C "$other" config user.name "Concurrent Writer"
git -C "$other" commit --allow-empty -q -m "advance fork while candidate validates"
git -C "$other" push -q origin main
if bash "$merge_script" \
  --mode land \
  --repo-root "$root" \
  --upstream-url "$upstream_remote" \
  --upstream-tag rust-v1.2.3 \
  --upstream-sha "$upstream_sha" \
  --fork-sha "$fork_sha" \
  --candidate-branch "$stale_candidate_branch" \
  --candidate-sha "$stale_candidate"; then
  echo "expected landing against a moved fork branch to fail" >&2
  exit 1
fi

if bash "$merge_script" --mode prepare-upstream --repo-root "$root" \
  --upstream-url "$upstream_remote" --upstream-tag rust-v1.2.3 \
  --upstream-sha "$upstream_sha" --fork-sha "$fork_sha" --output "$fixture/moved-output"; then
  echo "expected a handoff for a moved fork branch to fail" >&2
  exit 1
fi
[[ ! -s "$fixture/moved-output" ]]

echo "fork-upstream merge tests passed"
