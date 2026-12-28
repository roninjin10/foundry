#!/usr/bin/env bash
# No installer, compiler, network or checkout is needed to validate arguments.
set -eu
tool="$(cd "$(dirname "$0")" && pwd)/foundryup"
invoke() {
  PATH=/nonexistent "$BASH" "$tool" "$@" 2>&1
}
help=$(invoke --help)
[[ "$help" == *"--version"* ]]
for flag in -r --repo -b --branch -v --version -p --path -P --pr -C --commit; do
  for value in "" "--help"; do
    if message=$(invoke "$flag" "$value"); then
      echo "unexpected success for $flag" >&2
      exit 1
    fi
    [[ "$message" == *"$flag requires a value"* ]]
  done
  if message=$(invoke "$flag"); then exit 1; fi
  [[ "$message" == *"$flag requires a value"* ]]
  if message=$(invoke "$flag" 1); then exit 1; fi
  [[ "$message" == *"need 'git'"* ]]
done
echo "foundryup argument checks passed"
