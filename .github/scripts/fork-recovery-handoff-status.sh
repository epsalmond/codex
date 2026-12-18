#!/usr/bin/env bash
# Decide whether existing automatic recovery handoffs are healthy.
#
# The management-plane processor reports progress as deployment statuses on the
# handoff deployment.
#
# Modes:
#   1. Single handoff (--deployment FILE --statuses FILE):
#      Used by fork-upstream-update.yml when a matching handoff already exists.
#   2. Fork-wide check (--fork-sha SHA --handoffs FILE):
#      Used by fork-upstream-poll.yml to check all v2 (merge_conflict) and
#      v3 (validation_failure) handoffs for the current main commit so failed
#      or stalled recoveries surface as failed poll runs.
set -euo pipefail

deployment_file=""
statuses_file=""
fork_sha_filter=""
handoffs_file=""
now=""
stall_hours=6
processor="/usr/local/libexec/management-plane/codex-fork-release-processor"

usage() {
  cat >&2 <<EOF
usage:
  $0 --deployment FILE --statuses FILE [--now EPOCH] [--stall-hours N]
  $0 --fork-sha SHA --handoffs FILE [--now EPOCH] [--stall-hours N]
EOF
}

while (($# > 0)); do
  case "$1" in
    --deployment)
      deployment_file=${2:?--deployment requires a value}
      shift 2
      ;;
    --statuses)
      statuses_file=${2:?--statuses requires a value}
      shift 2
      ;;
    --fork-sha)
      fork_sha_filter=${2:?--fork-sha requires a value}
      shift 2
      ;;
    --handoffs)
      handoffs_file=${2:?--handoffs requires a value}
      shift 2
      ;;
    --now)
      now=${2:?--now requires a value}
      shift 2
      ;;
    --stall-hours)
      stall_hours=${2:?--stall-hours requires a value}
      shift 2
      ;;
    --help|-h)
      usage
      exit 0
      ;;
    *)
      usage
      exit 2
      ;;
  esac
done

single_mode=false
fork_mode=false
if [[ -n "$deployment_file" || -n "$statuses_file" ]]; then
  single_mode=true
fi
if [[ -n "$fork_sha_filter" || -n "$handoffs_file" ]]; then
  fork_mode=true
fi

if [[ "$single_mode" == "$fork_mode" ]]; then
  usage
  exit 2
fi

if [[ "$single_mode" == true ]]; then
  [[ -n "$deployment_file" && -n "$statuses_file" ]] || {
    usage
    exit 2
  }
else
  [[ -n "$fork_sha_filter" && -n "$handoffs_file" && "$fork_sha_filter" =~ ^[0-9a-f]{40}$ ]] || {
    usage
    exit 2
  }
fi

now=${now:-$(date -u +%s)}
[[ "$now" =~ ^[0-9]+$ && "$stall_hours" =~ ^[0-9]+$ ]] || {
  usage
  exit 2
}
stall_seconds=$((stall_hours * 3600))

# GitHub workflow commands need %, CR, and LF escaped in their message.
annotation_escape() {
  local value=$1
  value=${value//'%'/'%25'}
  value=${value//$'\r'/'%0D'}
  value=${value//$'\n'/'%0A'}
  printf '%s' "$value"
}

fail() {
  local title=$1 message=$2
  printf '::error title=%s::%s\n' "$title" "$(annotation_escape "$message")"
  if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
    printf '### %s\n\n%s\n' "$title" "$message" >> "$GITHUB_STEP_SUMMARY"
  fi
  exit 1
}

format_age() {
  local seconds=$1
  if ((seconds < 0)); then
    seconds=0
  fi
  if ((seconds >= 3600)); then
    local hours=$((seconds / 3600))
    local mins=$(((seconds % 3600) / 60))
    if ((mins == 0)); then
      printf '%dh' "$hours"
    else
      printf '%dh%dm' "$hours" "$mins"
    fi
  else
    printf '%dm' "$((seconds / 60))"
  fi
}

if [[ "$fork_mode" == true ]]; then
  if ! jq -e '
      (type == "array")
      and all(.[]; (type == "object") and ((.deployment | type) == "object") and ((.statuses | type) == "array"))
    ' "$handoffs_file" >/dev/null 2>&1; then
    echo "fork-recovery-handoff-status: handoffs JSON must be an array of {deployment, statuses}" >&2
    exit 2
  fi

  # Scope to deployments targeting current main's fork_sha and fail closed if any
  # matching deployment has malformed metadata or an unsupported schema.
  if ! jq -e --arg fork_sha "$fork_sha_filter" '
      [ .[] | select((.deployment.payload | type) == "object" and .deployment.payload.fork_sha == $fork_sha) ]
      | all(.[];
          ((.deployment.id | type) == "number" and .deployment.id >= 0 and (.deployment.id | floor) == .deployment.id)
          and ((try (.deployment.created_at | fromdateiso8601) catch null) | type == "number")
        )
    ' "$handoffs_file" >/dev/null; then
    echo "fork-recovery-handoff-status: deployment JSON has no id or created_at" >&2
    exit 2
  fi

  if ! jq -e --arg fork_sha "$fork_sha_filter" '
      [ .[] | select((.deployment.payload | type) == "object" and .deployment.payload.fork_sha == $fork_sha) ]
      | all(.[];
          (.deployment.payload.upstream_tag | type) == "string"
          and (.deployment.payload.upstream_tag | test("^rust-v[0-9]+\\.[0-9]+\\.[0-9]+$"))
          and (.deployment.payload.upstream_sha | type) == "string"
          and (.deployment.payload.upstream_sha | test("^[0-9a-f]{40}$"))
          and (.deployment.payload.fork_sha | type) == "string"
          and (.deployment.payload.fork_sha | test("^[0-9a-f]{40}$"))
          and (
            (.deployment.payload.schema_version == 2 and .deployment.payload.recovery_kind == "merge_conflict")
            or (
              .deployment.payload.schema_version == 3
              and .deployment.payload.recovery_kind == "validation_failure"
              and (.deployment.payload.candidate_sha | type) == "string"
              and (.deployment.payload.candidate_sha | test("^[0-9a-f]{40}$"))
              and (.deployment.payload.validation_result == "source_failure" or .deployment.payload.validation_result == "infrastructure_failure")
            )
          )
        )
    ' "$handoffs_file" >/dev/null; then
    echo "fork-recovery-handoff-status: unsupported recovery identity" >&2
    exit 2
  fi

  if ! jq -e --arg fork_sha "$fork_sha_filter" '
      [ .[] | select((.deployment.payload | type) == "object" and .deployment.payload.fork_sha == $fork_sha) ]
      | all(.[];
          (.statuses | length == 0)
          or (
            (.statuses | all(.[]; (type == "object") and ((.id | type) == "number") and .id >= 0 and ((.id | floor) == .id)))
            and ((.statuses | max_by(.id) | try (.created_at | fromdateiso8601) catch null) | type == "number")
          )
        )
    ' "$handoffs_file" >/dev/null; then
    echo "fork-recovery-handoff-status: deployment status JSON has no id or created_at" >&2
    exit 2
  fi

  evaluated=$(jq --arg fork_sha "$fork_sha_filter" \
    --argjson now "$now" \
    --argjson stall_seconds "$stall_seconds" '
      [ .[] | select((.deployment.payload | type) == "object" and .deployment.payload.fork_sha == $fork_sha) ]
      | group_by([.deployment.payload.upstream_sha, .deployment.payload.fork_sha])
      | map(max_by(.deployment.id))
      | map(
          (.deployment.created_at | fromdateiso8601) as $dep_created
          | (if (.statuses | length) > 0 then (.statuses | max_by(.id)) else null end) as $latest
          | (if $latest != null then ($latest.state // "") else "" end) as $state
          | (if $latest != null then ($latest.created_at | fromdateiso8601) else $dep_created end) as $since
          | (if $latest != null then ($latest.description // "") else "" end) as $desc
          | {
              deployment_id: .deployment.id,
              schema_version: .deployment.payload.schema_version,
              recovery_kind: .deployment.payload.recovery_kind,
              upstream_tag: .deployment.payload.upstream_tag,
              upstream_sha: .deployment.payload.upstream_sha,
              fork_sha: .deployment.payload.fork_sha,
              candidate_sha: (.deployment.payload.candidate_sha // ""),
              validation_result: (.deployment.payload.validation_result // ""),
              state: $state,
              since: $since,
              age: ($now - $since),
              description: $desc
            }
        )
      | sort_by(.deployment_id) | reverse
      | ([.[] | select(.state == "success") | .deployment_id] | max) as $newest_success_id
      | ([.[] | select(.state == "success" and .age <= $stall_seconds) | .deployment_id] | max) as $max_fresh_success_id
      | map(
          . + {
            stuck_reason: (
              if (.state == "failure" or .state == "error") and ($max_fresh_success_id == null or .deployment_id > $max_fresh_success_id) then
                "failed"
              elif (.state == "" or .state == "in_progress" or .state == "queued" or .state == "pending") and (.age > $stall_seconds) then
                "stalled"
              elif .state == "success" and .deployment_id == $newest_success_id and .age > $stall_seconds then
                "dispatched_stalled"
              else
                ""
              end
            )
          }
        )
    ' "$handoffs_file")

  group_count=$(jq 'length' <<<"$evaluated")
  if ((group_count == 0)); then
    echo "no recovery handoffs found for fork ${fork_sha_filter:0:12}; nothing to do"
    exit 0
  fi

  # Emit warnings for any unknown deployment states, matching single-handoff behavior.
  while IFS= read -r entry; do
    [[ -n "$entry" ]] || continue
    u_id=$(jq -r '.deployment_id' <<<"$entry")
    u_tag=$(jq -r '.upstream_tag' <<<"$entry")
    u_state=$(jq -r '.state' <<<"$entry")
    echo "::warning title=Unknown recovery handoff status::recovery handoff $u_id for $u_tag at fork ${fork_sha_filter:0:12} has status $(annotation_escape "$u_state")"
  done < <(jq -c '.[] | select((.state | IN("", "failure", "error", "success", "inactive", "in_progress", "queued", "pending")) | not)' <<<"$evaluated")

  stuck_count=$(jq '[.[] | select(.stuck_reason != "")] | length' <<<"$evaluated")
  if ((stuck_count == 0)); then
    newest_id=$(jq -r '.[0].deployment_id' <<<"$evaluated")
    newest_tag=$(jq -r '.[0].upstream_tag' <<<"$evaluated")
    newest_state=$(jq -r '.[0].state' <<<"$evaluated")
    newest_age=$(jq -r '.[0].age' <<<"$evaluated")
    newest_status_label=${newest_state:-no_status}
    echo "recovery handoffs for fork ${fork_sha_filter:0:12} are healthy (${group_count} tracked; latest deployment ${newest_id} for ${newest_tag} is ${newest_status_label}, age $(format_age "$newest_age"))"
    exit 0
  fi

  summary="Found ${stuck_count} stuck recovery handoff(s) for fork ${fork_sha_filter:0:12}:"
  has_stalled=false
  has_dispatched_stalled=false
  while IFS= read -r entry; do
    [[ -n "$entry" ]] || continue
    d_id=$(jq -r '.deployment_id' <<<"$entry")
    d_schema=$(jq -r '.schema_version' <<<"$entry")
    d_kind=$(jq -r '.recovery_kind' <<<"$entry")
    d_tag=$(jq -r '.upstream_tag' <<<"$entry")
    d_usha=$(jq -r '.upstream_sha' <<<"$entry")
    d_fsha=$(jq -r '.fork_sha' <<<"$entry")
    d_cand=$(jq -r '.candidate_sha' <<<"$entry")
    d_vres=$(jq -r '.validation_result' <<<"$entry")
    d_state=$(jq -r '.state' <<<"$entry")
    d_age=$(jq -r '.age' <<<"$entry")
    d_desc=$(jq -r '.description' <<<"$entry")
    d_reason=$(jq -r '.stuck_reason' <<<"$entry")

    status_label=${d_state:-no_status}
    age_label=$(format_age "$d_age")
    reason_label="$d_reason"
    if [[ "$d_reason" == "stalled" ]]; then
      reason_label="stalled (limit ${stall_hours}h)"
      has_stalled=true
    elif [[ "$d_reason" == "dispatched_stalled" ]]; then
      reason_label="dispatched recovery did not advance main within ${stall_hours}h"
      has_dispatched_stalled=true
    fi
    kind_detail="$d_kind"
    if [[ "$d_schema" == "3" ]]; then
      kind_detail="$d_kind, failed candidate $d_cand ($d_vres)"
    fi
    state_id="$d_tag-$d_fsha-$d_usha"
    summary+=$'\n'"- deployment $d_id ($kind_detail): $d_tag ($d_usha) — status=$status_label ($reason_label), age=$age_label, description=${d_desc:-no description}; retry: $processor --retry-recovery $state_id"
  done < <(jq -c '.[] | select(.stuck_reason != "")' <<<"$evaluated")

  if [[ "$has_stalled" == true ]]; then
    summary+=$'\n'"Check the codex-fork-release-processor unit on nas."
  fi
  if [[ "$has_dispatched_stalled" == true ]]; then
    summary+=$'\n'"Inspect the dispatched fork-upstream-update.yml recovery run on GitHub Actions; main has not advanced."
  fi
  summary+=$'\n'"Inspect the terminal processor status and fix its prerequisite before retry on nas. Retry preserves the consumed model budget; exhausted attempts require operator escalation."

  printf '%s\n' "$summary"
  fail "Stuck recovery handoff" "$summary"
fi

IFS=$'\t' read -r deployment_id deployment_created upstream_tag upstream_sha fork_sha < <(
  jq -r '[
      (.id // ""),
      (try (.created_at | fromdateiso8601) catch ""),
      (.payload.upstream_tag // ""),
      (.payload.upstream_sha // ""),
      (.payload.fork_sha // "")
    ] | @tsv' "$deployment_file"
) || true
[[ "$deployment_id" =~ ^[0-9]+$ && "$deployment_created" =~ ^[0-9]+$ ]] || {
  echo "fork-recovery-handoff-status: deployment JSON has no id or created_at" >&2
  exit 2
}

if ! jq -e '
    (.payload | type) == "object" and
    (.payload.upstream_tag | type) == "string" and (.payload.upstream_tag | test("^rust-v[0-9]+\\.[0-9]+\\.[0-9]+$")) and
    (.payload.upstream_sha | type) == "string" and (.payload.upstream_sha | test("^[0-9a-f]{40}$")) and
    (.payload.fork_sha | type) == "string" and (.payload.fork_sha | test("^[0-9a-f]{40}$")) and
    ((.payload.schema_version == 2 and .payload.recovery_kind == "merge_conflict") or
     (.payload.schema_version == 3 and .payload.recovery_kind == "validation_failure" and
      (.payload.candidate_sha | type) == "string" and (.payload.candidate_sha | test("^[0-9a-f]{40}$")) and
      (.payload.validation_result == "source_failure" or .payload.validation_result == "infrastructure_failure")))
  ' "$deployment_file" >/dev/null; then
  echo "fork-recovery-handoff-status: unsupported recovery identity" >&2
  exit 2
fi

# Statuses are listed newest first, but pick the highest id so ordering never matters.
IFS=$'\t' read -r state status_created description < <(
  jq -r 'if type == "array" and length > 0
      then max_by(.id) | [.state, (.created_at | fromdateiso8601), (.description // "")]
      else ["", "", ""]
      end | @tsv' "$statuses_file"
) || true

state_id="$upstream_tag-$fork_sha-$upstream_sha"
retry_hint="Inspect the terminal processor status and fix its prerequisite before retry on nas: $processor --retry-recovery $state_id. Retry preserves the consumed model budget; exhausted attempts require operator escalation."
handoff="recovery handoff $deployment_id for $upstream_tag at fork ${fork_sha:0:12}"

if [[ $(jq -r '.payload.schema_version' "$deployment_file") == 3 ]]; then
  candidate=$(jq -r '.payload.candidate_sha' "$deployment_file")
  classification=$(jq -r '.payload.validation_result' "$deployment_file")
  handoff="$handoff, failed candidate $candidate ($classification)"
fi

case "$state" in
  failure|error)
    fail "Automatic recovery failed" \
      "$handoff failed: ${description:-no description}. $retry_hint"
    ;;
  success|inactive)
    echo "$handoff is $state; nothing to do"
    ;;
  ""|in_progress|queued|pending)
    since=$deployment_created
    label="has no status from the local processor"
    if [[ -n "$state" ]]; then
      since=$status_created
      label="has been $state"
    fi
    age=$((now - since))
    if ((age > stall_seconds)); then
      fail "Recovery handoff stalled" \
        "$handoff $label for $((age / 3600))h (limit ${stall_hours}h). Check the codex-fork-release-processor unit on nas. $retry_hint"
    fi
    echo "$handoff $label for $((age / 60))m; waiting for the local processor"
    ;;
  *)
    echo "::warning title=Unknown recovery handoff status::$handoff has status $(annotation_escape "$state")"
    ;;
esac
