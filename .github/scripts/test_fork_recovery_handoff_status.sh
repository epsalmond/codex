#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
status_script="$script_dir/fork-recovery-handoff-status.sh"
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT

upstream_sha=$(printf 'a%.0s' {1..40})
fork_sha=$(printf 'b%.0s' {1..40})
state_id="rust-v0.162.0-$fork_sha-$upstream_sha"
# 2026-10-08T20:15:00Z
created=1791490500
hour=3600

cat > "$fixture/deployment.json" <<EOF
{
  "id": 6945778021,
  "created_at": "2026-10-08T20:15:00Z",
  "payload": {
    "schema_version": 2,
    "recovery_kind": "merge_conflict",
    "upstream_tag": "rust-v0.162.0",
    "upstream_sha": "$upstream_sha",
    "fork_sha": "$fork_sha",
    "run_url": "https://github.com/epsalmond/codex/actions/runs/1"
  }
}
EOF

statuses() {
  # Each argument is "id state created_at description".
  local entries=() id state at description
  for entry in "$@"; do
    read -r id state at description <<< "$entry"
    entries+=("$(jq -n --argjson id "$id" --arg state "$state" --arg at "$at" --arg d "$description" \
      '{id: $id, state: $state, created_at: $at, description: $d}')")
  done
  if ((${#entries[@]} == 0)); then
    printf '[]\n'
  else
    printf '%s\n' "${entries[@]}" | jq -s .
  fi > "$fixture/statuses.json"
}

check() {
  local expected_exit=$1 now=$2
  shift 2
  local actual_exit=0
  : > "$fixture/summary.md"
  GITHUB_STEP_SUMMARY="$fixture/summary.md" bash "$status_script" \
    --deployment "$fixture/deployment.json" \
    --statuses "$fixture/statuses.json" \
    --now "$now" > "$fixture/out" 2>&1 || actual_exit=$?
  if [[ "$actual_exit" != "$expected_exit" ]]; then
    echo "expected exit $expected_exit, got $actual_exit:" >&2
    cat "$fixture/out" >&2
    exit 1
  fi
  for needle in "$@"; do
    grep -Fq -- "$needle" "$fixture/out" || {
      echo "missing '$needle' in output:" >&2
      cat "$fixture/out" >&2
      exit 1
    }
  done
}

# Failure is red with the error and the processor retry command.
statuses \
  "2 failure 2026-10-08T20:16:00Z git merge failed: refusing to merge unrelated histories 100%" \
  "1 in_progress 2026-10-08T20:15:30Z local Luna merge recovery started"
check 1 $((created + hour)) \
  "::error title=Automatic recovery failed::" \
  "refusing to merge unrelated histories 100%25" \
  "--retry-recovery $state_id"
grep -Fq -- "--retry-recovery $state_id" "$fixture/summary.md"

# Newest status wins even if GitHub lists it last.
statuses \
  "1 in_progress 2026-10-08T20:15:30Z started" \
  "3 success 2026-10-08T21:00:00Z dispatched" \
  "2 failure 2026-10-08T20:30:00Z transient"
check 0 $((created + 48 * hour)) "is success"

# No status yet: green while young, red once older than six hours.
statuses
check 0 $((created + 5 * hour)) "has no status" "waiting"
check 1 $((created + 7 * hour)) "::error title=Recovery handoff stalled::" "--retry-recovery $state_id"

# In progress: age counts from the latest status, so a fresh retry is green.
statuses "5 in_progress 2026-10-11T20:00:00Z local Luna merge recovery started"
check 0 $((created + 72 * hour + 30 * 60)) "has been in_progress"
check 1 $((created + 72 * hour + 7 * hour)) "Recovery handoff stalled" "has been in_progress for"

# Stale handoffs are superseded and stay green.
statuses "4 inactive 2026-10-08T20:20:00Z stale: fork branch advanced"
check 0 $((created + 100 * hour)) "is inactive"

# Validation feedback records immutable candidate/classification and preserves budget.
jq --arg candidate "$(printf 'c%.0s' {1..40})" \
  '.payload += {schema_version: 3, recovery_kind: "validation_failure", candidate_sha: $candidate, validation_result: "infrastructure_failure"}' \
  "$fixture/deployment.json" > "$fixture/v3.json"
mv "$fixture/v3.json" "$fixture/deployment.json"
statuses "6 failure 2026-10-08T20:30:00Z repair_exhausted: 2/2 invocations; last rustc E0308"
check 1 $((created + hour)) "failed candidate" "infrastructure_failure" "repair_exhausted" "preserves the consumed model budget" "operator escalation"
jq '.payload.schema_version = 4' "$fixture/deployment.json" > "$fixture/bad.json"
mv "$fixture/bad.json" "$fixture/deployment.json"
check 2 $((created + hour)) "unsupported recovery identity"

# Malformed deployment JSON is a usage error, not a silent pass.
printf '{}\n' > "$fixture/deployment.json"
statuses
check 2 $((created + hour)) "no id or created_at"

# --- Multi-deployment --fork-sha mode tests ---

upstream_sha_1=$(printf '1%.0s' {1..40})
upstream_sha_2=$(printf '2%.0s' {1..40})
candidate_sha_1=$(printf 'c%.0s' {1..40})
fork_sha_cur=$(printf 'd%.0s' {1..40})
fork_sha_old=$(printf 'e%.0s' {1..40})

make_v2_dep() {
  local id=$1 created_at=$2 tag=$3 u_sha=$4 f_sha=$5
  jq -n \
    --argjson id "$id" \
    --arg created_at "$created_at" \
    --arg tag "$tag" \
    --arg u_sha "$u_sha" \
    --arg f_sha "$f_sha" \
    '{
      id: $id,
      created_at: $created_at,
      payload: {
        schema_version: 2,
        recovery_kind: "merge_conflict",
        upstream_tag: $tag,
        upstream_sha: $u_sha,
        fork_sha: $f_sha,
        run_url: "https://github.com/epsalmond/codex/actions/runs/10"
      }
    }'
}

make_v3_dep() {
  local id=$1 created_at=$2 tag=$3 u_sha=$4 f_sha=$5 cand_sha=$6 v_result=$7
  jq -n \
    --argjson id "$id" \
    --arg created_at "$created_at" \
    --arg tag "$tag" \
    --arg u_sha "$u_sha" \
    --arg f_sha "$f_sha" \
    --arg cand_sha "$cand_sha" \
    --arg v_result "$v_result" \
    '{
      id: $id,
      created_at: $created_at,
      payload: {
        schema_version: 3,
        recovery_kind: "validation_failure",
        upstream_tag: $tag,
        upstream_sha: $u_sha,
        fork_sha: $f_sha,
        candidate_sha: $cand_sha,
        validation_result: $v_result,
        run_url: "https://github.com/epsalmond/codex/actions/runs/20"
      }
    }'
}

make_statuses() {
  local entries=() id state at description
  for entry in "$@"; do
    read -r id state at description <<< "$entry"
    entries+=("$(jq -n --argjson id "$id" --arg state "$state" --arg at "$at" --arg d "$description" \
      '{id: $id, state: $state, created_at: $at, description: $d}')")
  done
  if ((${#entries[@]} == 0)); then
    printf '[]\n'
  else
    printf '%s\n' "${entries[@]}" | jq -s .
  fi
}

make_handoff() {
  local dep_json=$1 statuses_json=$2
  jq -n --argjson deployment "$dep_json" --argjson statuses "$statuses_json" \
    '{deployment: $deployment, statuses: $statuses}'
}

write_handoffs() {
  if (($# == 0)); then
    printf '[]\n' > "$fixture/handoffs.json"
  else
    printf '%s\n' "$@" | jq -s '.' > "$fixture/handoffs.json"
  fi
}

check_fork() {
  local expected_exit=$1 target_fork_sha=$2 now=$3
  shift 3
  local actual_exit=0
  : > "$fixture/fork-summary.md"
  GITHUB_STEP_SUMMARY="$fixture/fork-summary.md" bash "$status_script" \
    --fork-sha "$target_fork_sha" \
    --handoffs "$fixture/handoffs.json" \
    --now "$now" > "$fixture/out" 2>&1 || actual_exit=$?
  if [[ "$actual_exit" != "$expected_exit" ]]; then
    echo "check_fork: expected exit $expected_exit, got $actual_exit:" >&2
    cat "$fixture/out" >&2
    exit 1
  fi
  for needle in "$@"; do
    grep -Fq -- "$needle" "$fixture/out" || {
      echo "check_fork: missing '$needle' in output:" >&2
      cat "$fixture/out" >&2
      exit 1
    }
  done
}

# 1. Empty handoffs for current main is healthy.
write_handoffs
check_fork 0 "$fork_sha_cur" $((created + hour)) "no recovery handoffs"

# 2. Failed v2 merge_conflict deployment on current main fails with diagnostic summary.
h_v2_fail=$(make_handoff \
  "$(make_v2_dep 1001 "2026-10-08T20:15:00Z" "rust-v0.173.0" "$upstream_sha_1" "$fork_sha_cur")" \
  "$(make_statuses \
    "1 in_progress 2026-10-08T20:15:30Z recovery started" \
    "2 failure 2026-10-08T20:20:00Z merge conflict 100% failed")")
write_handoffs "$h_v2_fail"
check_fork 1 "$fork_sha_cur" $((created + 2 * hour)) \
  "::error title=Stuck recovery handoff::" \
  "1001" \
  "rust-v0.173.0" \
  "$upstream_sha_1" \
  "failure" \
  "1h55m" \
  "merge conflict 100%25 failed" \
  "--retry-recovery rust-v0.173.0-$fork_sha_cur-$upstream_sha_1"
grep -Fq -- "1001" "$fixture/fork-summary.md"

# 3. Failed v3 validation_failure deployment on current main (superseding earlier v2 success
#    for the same upstream_sha + fork_sha group) fails with v3 candidate details.
h_v2_ok=$(make_handoff \
  "$(make_v2_dep 1002 "2026-10-08T20:15:00Z" "rust-v0.173.0" "$upstream_sha_1" "$fork_sha_cur")" \
  "$(make_statuses "10 success 2026-10-08T20:18:00Z dispatched recovery")")
h_v3_fail=$(make_handoff \
  "$(make_v3_dep 1003 "2026-10-08T20:25:00Z" "rust-v0.173.0" "$upstream_sha_1" "$fork_sha_cur" "$candidate_sha_1" "source_failure")" \
  "$(make_statuses "11 failure 2026-10-08T20:30:00Z repair_exhausted: 2/2 invocations")")
write_handoffs "$h_v2_ok" "$h_v3_fail"
check_fork 1 "$fork_sha_cur" $((created + 2 * hour)) \
  "::error title=Stuck recovery handoff::" \
  "1003" \
  "rust-v0.173.0" \
  "$upstream_sha_1" \
  "$candidate_sha_1" \
  "source_failure" \
  "failure" \
  "repair_exhausted"

# 4. Stalled (>6h) non-terminal deployment (both no status and in_progress/queued/pending) fails.
h_no_status=$(make_handoff \
  "$(make_v2_dep 1004 "2026-10-08T20:15:00Z" "rust-v0.174.0" "$upstream_sha_2" "$fork_sha_cur")" \
  "$(make_statuses)")
write_handoffs "$h_no_status"
check_fork 0 "$fork_sha_cur" $((created + 5 * hour)) "healthy"
check_fork 1 "$fork_sha_cur" $((created + 7 * hour)) \
  "::error title=Stuck recovery handoff::" \
  "1004" \
  "rust-v0.174.0" \
  "$upstream_sha_2" \
  "no_status" \
  "7h"

h_in_progress=$(make_handoff \
  "$(make_v2_dep 1005 "2026-10-08T20:15:00Z" "rust-v0.174.0" "$upstream_sha_2" "$fork_sha_cur")" \
  "$(make_statuses "20 in_progress 2026-10-08T21:15:00Z local processor running")")
write_handoffs "$h_in_progress"
# Healthy when <6h since latest status (21:15 + 5h = 02:15, i.e. created + 6h).
check_fork 0 "$fork_sha_cur" $((created + 6 * hour)) "healthy"
# Stalled when >6h since latest status (21:15 + 7h = 04:15, i.e. created + 8h).
check_fork 1 "$fork_sha_cur" $((created + 8 * hour)) \
  "::error title=Stuck recovery handoff::" \
  "1005" \
  "in_progress" \
  "7h" \
  "local processor running"

# 5. Failed deployment on current main stays red even when a newer upstream tag creates a
#    fresh in-progress deployment on the same fork_sha (no newer succeeded deployment).
h_new_in_progress=$(make_handoff \
  "$(make_v2_dep 1010 "2026-10-08T22:00:00Z" "rust-v0.174.0" "$upstream_sha_2" "$fork_sha_cur")" \
  "$(make_statuses "30 in_progress 2026-10-08T22:05:00Z recovery started")")
write_handoffs "$h_v2_fail" "$h_new_in_progress"
check_fork 1 "$fork_sha_cur" $((created + 2 * hour)) \
  "1001" \
  "rust-v0.173.0" \
  "failure"

# 6. Cleared failure after fork_sha advances (old_fork_sha failures ignored for new_fork_sha).
h_old_v2_fail=$(make_handoff \
  "$(make_v2_dep 1020 "2026-10-08T20:15:00Z" "rust-v0.173.0" "$upstream_sha_1" "$fork_sha_old")" \
  "$(make_statuses "40 failure 2026-10-08T20:20:00Z old failure")")
h_old_v3_fail=$(make_handoff \
  "$(make_v3_dep 1021 "2026-10-08T20:25:00Z" "rust-v0.174.0" "$upstream_sha_2" "$fork_sha_old" "$candidate_sha_1" "infrastructure_failure")" \
  "$(make_statuses "41 error 2026-10-08T20:30:00Z old v3 error")")
write_handoffs "$h_old_v2_fail" "$h_old_v3_fail"
check_fork 0 "$fork_sha_cur" $((created + 10 * hour)) "no recovery handoffs"

# 7. Recent success (<=6h) on the same fork_sha clears older failures.
#    Also checks highest-id status wins even when statuses are out of order.
#    2026-10-08T21:10:00Z is created + 55m.
h_newer_success=$(make_handoff \
  "$(make_v2_dep 1030 "2026-10-08T21:00:00Z" "rust-v0.174.0" "$upstream_sha_2" "$fork_sha_cur")" \
  "$(make_statuses \
    "50 in_progress 2026-10-08T21:01:00Z started" \
    "52 success 2026-10-08T21:10:00Z dispatched" \
    "51 failure 2026-10-08T21:05:00Z transient")")
write_handoffs "$h_v2_fail" "$h_newer_success"
# Healthy up to and including the 6h boundary after the success status.
check_fork 0 "$fork_sha_cur" $((created + 55 * 60 + 6 * hour)) "healthy" "1030"
# Once >6h without advancing main, the stale success fails as stuck AND no longer
# masks older failed deployments on the same fork_sha.
check_fork 1 "$fork_sha_cur" $((created + 55 * 60 + 6 * hour + 1)) \
  "Found 2 stuck recovery handoff(s)" \
  "1030" \
  "dispatched recovery did not advance main within 6h" \
  "1001" \
  "failure"

# Standalone stale success (>6h) on un-advanced current main fails as stuck.
write_handoffs "$h_newer_success"
check_fork 0 "$fork_sha_cur" $((created + 55 * 60 + 6 * hour)) "healthy" "1030"
check_fork 1 "$fork_sha_cur" $((created + 55 * 60 + 6 * hour + 1)) \
  "::error title=Stuck recovery handoff::" \
  "1030" \
  "success" \
  "dispatched recovery did not advance main within 6h" \
  "dispatched"

# Newer failure after an older success on the same fork_sha is still red.
h_older_success=$(make_handoff \
  "$(make_v2_dep 900 "2026-10-08T19:00:00Z" "rust-v0.174.0" "$upstream_sha_2" "$fork_sha_cur")" \
  "$(make_statuses "49 success 2026-10-08T19:05:00Z dispatched")")
write_handoffs "$h_older_success" "$h_v2_fail"
check_fork 1 "$fork_sha_cur" $((created + 2 * hour)) "1001" "failure"

# Inactive deployments stay green.
h_inactive=$(make_handoff \
  "$(make_v2_dep 1040 "2026-10-08T20:15:00Z" "rust-v0.173.0" "$upstream_sha_1" "$fork_sha_cur")" \
  "$(make_statuses "60 inactive 2026-10-08T20:20:00Z superseded")")
write_handoffs "$h_inactive"
check_fork 0 "$fork_sha_cur" $((created + 50 * hour)) "healthy"

# Error state and queued/pending >6h are also reported; multiple stuck handoffs all appear.
h_error=$(make_handoff \
  "$(make_v2_dep 1041 "2026-10-08T20:15:00Z" "rust-v0.173.0" "$upstream_sha_1" "$fork_sha_cur")" \
  "$(make_statuses "61 error 2026-10-08T20:20:00Z processor crashed")")
h_queued_stalled=$(make_handoff \
  "$(make_v2_dep 1042 "2026-10-08T20:15:00Z" "rust-v0.174.0" "$upstream_sha_2" "$fork_sha_cur")" \
  "$(make_statuses "62 queued 2026-10-08T20:16:00Z waiting in queue")")
write_handoffs "$h_error" "$h_queued_stalled"
check_fork 1 "$fork_sha_cur" $((created + 8 * hour)) \
  "Found 2 stuck recovery handoff(s)" \
  "1041" \
  "error" \
  "processor crashed" \
  "1042" \
  "queued" \
  "waiting in queue"

# Exact 6h boundary is healthy; >6h (including pending state) is stalled.
h_pending=$(make_handoff \
  "$(make_v2_dep 1043 "2026-10-08T20:15:00Z" "rust-v0.174.0" "$upstream_sha_2" "$fork_sha_cur")" \
  "$(make_statuses "63 pending 2026-10-08T20:15:00Z queued remotely")")
write_handoffs "$h_pending"
check_fork 0 "$fork_sha_cur" $((created + 6 * hour)) "healthy"
check_fork 1 "$fork_sha_cur" $((created + 6 * hour + 1)) \
  "1043" \
  "pending" \
  "stalled (limit 6h)"

# Unknown deployment status emits a warning and exits 0 unless another handoff is stuck.
h_unknown=$(make_handoff \
  "$(make_v2_dep 1044 "2026-10-08T20:15:00Z" "rust-v0.174.0" "$upstream_sha_2" "$fork_sha_cur")" \
  "$(make_statuses "64 mystery 2026-10-08T20:16:00Z unexpected state")")
write_handoffs "$h_unknown"
check_fork 0 "$fork_sha_cur" $((created + 10 * hour)) \
  "::warning title=Unknown recovery handoff status::" \
  "has status mystery" \
  "healthy"

# Same (upstream_sha, fork_sha) group: newer recent succeeded deployment supersedes older failure,
# but still fails as stuck once >6h pass without advancing main.
h_same_group_success=$(make_handoff \
  "$(make_v2_dep 1045 "2026-10-08T21:00:00Z" "rust-v0.173.0" "$upstream_sha_1" "$fork_sha_cur")" \
  "$(make_statuses "65 success 2026-10-08T21:05:00Z retried and dispatched")")
write_handoffs "$h_v2_fail" "$h_same_group_success"
check_fork 0 "$fork_sha_cur" $((created + 4 * hour)) "healthy" "1045"
check_fork 1 "$fork_sha_cur" $((created + 10 * hour)) \
  "1045" \
  "dispatched recovery did not advance main within 6h"

# Deployment ID 0 failure is still reported when no success deployment exists.
h_id_zero_fail=$(make_handoff \
  "$(make_v2_dep 0 "2026-10-08T20:15:00Z" "rust-v0.173.0" "$upstream_sha_1" "$fork_sha_cur")" \
  "$(make_statuses "1 failure 2026-10-08T20:20:00Z failed at id zero")")
write_handoffs "$h_id_zero_fail" "$h_new_in_progress"
check_fork 1 "$fork_sha_cur" $((created + 2 * hour)) "deployment 0" "failed at id zero"

# Usage/validation errors in --fork-sha mode fail closed with exit 2.
write_handoffs
check_fork 2 "not-a-sha" $((created + hour))
printf '{}\n' > "$fixture/handoffs.json"
check_fork 2 "$fork_sha_cur" $((created + hour))
h_bad_dep_id=$(make_handoff \
  "$(make_v2_dep 1049 "2026-10-08T20:15:00Z" "rust-v0.173.0" "$upstream_sha_1" "$fork_sha_cur" | jq '.id = -1')" \
  "$(make_statuses)")
write_handoffs "$h_bad_dep_id"
check_fork 2 "$fork_sha_cur" $((created + hour)) "no id or created_at"
h_bad_status_time=$(make_handoff \
  "$(make_v2_dep 1051 "2026-10-08T20:15:00Z" "rust-v0.173.0" "$upstream_sha_1" "$fork_sha_cur")" \
  "$(make_statuses "70 in_progress not-a-timestamp running")")
write_handoffs "$h_bad_status_time"
check_fork 2 "$fork_sha_cur" $((created + hour)) "deployment status JSON has no id or created_at"
h_bad_schema=$(make_handoff \
  "$(make_v2_dep 1050 "2026-10-08T20:15:00Z" "rust-v0.173.0" "$upstream_sha_1" "$fork_sha_cur" | jq '.payload.schema_version = 4')" \
  "$(make_statuses)")
write_handoffs "$h_bad_schema"
check_fork 2 "$fork_sha_cur" $((created + hour)) "unsupported recovery identity"

# Mixing single-deployment and --fork-sha flags is rejected with exit 2.
mix_exit=0
bash "$status_script" \
  --deployment "$fixture/deployment.json" \
  --statuses "$fixture/statuses.json" \
  --fork-sha "$fork_sha_cur" \
  --handoffs "$fixture/handoffs.json" >/dev/null 2>&1 || mix_exit=$?
if [[ "$mix_exit" != 2 ]]; then
  echo "expected exit 2 when mixing modes, got $mix_exit" >&2
  exit 1
fi

echo "fork recovery handoff status tests passed"
