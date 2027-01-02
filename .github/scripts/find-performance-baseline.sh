#!/usr/bin/env bash
# Print the CI run to download, if main has a baseline for this PR.
set -euo pipefail

base=$1
export ARTIFACT_NAME=$2

# List retained artifacts once. The name alone isn't enough to trust
# a baseline, so only consider completed CI pushes to main.
retained="$(
  gh api --paginate "repos/{owner}/{repo}/actions/artifacts?name=$ARTIFACT_NAME&per_page=100" \
    --jq '.artifacts[] | select(.name == env.ARTIFACT_NAME and (.expired | not)) | .workflow_run.id'
)"

if [[ -n "$retained" ]]; then
  pushes=(--workflow ci.yml --branch main --event push --status completed)
  exact="$(gh run list "${pushes[@]}" --commit "$base" --limit 1 \
    --json databaseId --jq '.[0].databaseId // ""')"
  if [[ -n "$exact" ]] && grep -Fxq "$exact" <<< "$retained"; then
    candidates="$exact $base"
  else
    candidates="$(gh run list "${pushes[@]}" --limit 50 \
      --json databaseId,headSha --jq '.[] | [.databaseId, .headSha] | @tsv')"
  fi
  while read -r run_id head_sha; do
    if [[ -z "$run_id" ]] || ! grep -Fxq "$run_id" <<< "$retained"; then
      continue
    fi
    # Never compare against a newer main revision than this PR's base.
    if [[ "$head_sha" != "$base" ]]; then
      status="$(gh api "repos/{owner}/{repo}/compare/$head_sha...$base" --jq '.status' || true)"
      if [[ "$status" != ahead ]]; then
        continue
      fi
    fi

    echo "run-id=$run_id"
    echo "Selected \`$ARTIFACT_NAME\` from CI run \`$run_id\` at \`$head_sha\`." >> "${GITHUB_STEP_SUMMARY:-/dev/stderr}"
    exit 0
  done <<< "$candidates"
fi

echo "No retained \`$ARTIFACT_NAME\` found for base \`$base\`." >> "${GITHUB_STEP_SUMMARY:-/dev/stderr}"
