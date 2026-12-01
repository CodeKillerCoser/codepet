#!/usr/bin/env bash
set -eu

args=(--remote remote-client)
if [[ -n "${QA_PACKAGE:-}" ]]; then
  if [[ -n "${QA_INSTANCE:-}" ]]; then
    args+=(--instance "$QA_INSTANCE")
  fi
  if [[ "${QA_EXERCISE_CONTROLS:-}" == true ]]; then args+=(--exercise-controls); fi
  if [[ -n "${QA_LONG_TASK_SECONDS:-}" ]]; then
    args+=(--long-task-seconds "$QA_LONG_TASK_SECONDS")
  fi
  read -ra methods <<< "${QA_REQUIRED_METHODS:-}"
  for method in "${methods[@]}"; do args+=(--require-method "$method"); done
  if [[ "${QA_REQUIRE_STREAM:-}" == true ]]; then args+=(--require-stream); fi
  npm run providers:accept -- "${args[@]}" --package "$QA_PACKAGE"
else
  npm run providers:accept -- "${args[@]}" --package examples/providers/independent/packages/jsonl --require-stream --long-task-seconds 0
  npm run providers:accept:opencode -- "${args[@]}" --long-task-seconds "${QA_LONG_TASK_SECONDS:-120}"
fi
