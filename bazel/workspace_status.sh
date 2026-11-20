#!/bin/sh
set -eu

if [ -n "${AGENTWORKS_BUILD_NUMBER:-}" ]; then
  echo "STABLE_AGENTWORKS_BUILD_NUMBER $AGENTWORKS_BUILD_NUMBER"
  exit 0
fi

if [ "$(git rev-parse --is-shallow-repository 2>/dev/null || true)" = "false" ]; then
  if count=$(git rev-list --count HEAD 2>/dev/null); then
    echo "STABLE_AGENTWORKS_BUILD_NUMBER $count"
    exit 0
  fi
fi

echo "STABLE_AGENTWORKS_BUILD_NUMBER dev"
