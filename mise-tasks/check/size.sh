#!/usr/bin/env bash
#MISE description="Report or check unixd release .text size per feature tier on linux-x64"
set -euo pipefail

platform="$(uname -s)-$(uname -m)"
if [[ "${platform}" != "Linux-x86_64" ]]; then
  echo "check:size: linux-x64 size budgets skipped on ${platform}" >&2
  exit 0
fi

text_section_size() {
  local binary="${1}"
  local section size _rest
  while read -r section size _rest; do
    if [[ "${section}" == ".text" ]]; then
      printf '%s\n' "${size}"
      return 0
    fi
  done < <(size -A "${binary}")
}

config="$(cargo metadata --format-version 1 --no-deps --locked | jq -c '.metadata.size // empty')"
if [[ -z "${config}" ]]; then
  for features in "client" "mux" "rpc" "client,cache" "client,cache-lz4" "client,service" "client,secrets" "client,mcp" "client,tokio"; do
    binary="$(cargo build --locked --release --package unixd --example size \
      --no-default-features --features "${features}" --message-format json-render-diagnostics |
      jq -r 'select(.reason == "compiler-artifact" and .target.name == "size") | .executable')"
    text="$(text_section_size "${binary}")"
    echo "check:size: (${features}): .text ${text} bytes"
  done
  exit 0
fi

tolerance="$(jq -r '.["tolerance-percent"]' <<<"${config}")"
status=0
while IFS=$'\t' read -r tier features budget; do
  binary="$(cargo build --locked --release --package unixd --example size \
    --no-default-features --features "${features}" --message-format json-render-diagnostics |
    jq -r 'select(.reason == "compiler-artifact" and .target.name == "size") | .executable')"
  text="$(text_section_size "${binary}")"
  if [[ ! "${text}" =~ ^[0-9]+$ ]]; then
    echo "check:size: ${tier}: size -A found no .text size in ${binary}" >&2
    status=1
    continue
  fi
  limit=$((budget + budget * tolerance / 100))
  echo "check:size: ${tier} (${features}): .text ${text} bytes, budget ${budget}, limit ${limit}"
  if ((text > limit)); then
    echo "check:size: ${tier} is ${text} bytes, over its limit of ${limit}" >&2
    status=1
  fi
done < <(jq -r '.tiers | to_entries[] | [.key, .value.features, .value.text] | @tsv' <<<"${config}")
exit "${status}"
