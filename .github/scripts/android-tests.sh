#!/usr/bin/env bash
# Runs the cargo test binaries listed in $1 (one path per line) in the running Android emulator and
# prints a summary line per binary. Run from the emulator-runner action's `script:`; needs adb.
# Exits 0 when every binary passed, 1 when any failed, so the caller decides whether that is fatal.
set -uo pipefail

list=$1
dir=/data/local/tmp/rookery-tests
failed=0

mkdir -p android-logs
exec > >(tee android-logs/summary.txt) 2>&1

adb root > /dev/null 2>&1 || true
adb wait-for-device
adb shell "rm -rf $dir && mkdir -p $dir/tmp"
adb push crates/rookery/tests/differential "$dir/differential" > /dev/null
adb shell uname -a
adb shell getprop ro.build.version.release
adb shell id

while read -r exe; do
  [ -n "$exe" ] || continue
  name=$(basename "$exe")
  adb push "$exe" "$dir/$name" > /dev/null < /dev/null
  adb shell chmod 755 "$dir/$name" < /dev/null
  # adb shell's exit status is the command's on current platform-tools; the echo keeps it explicit.
  out=$(adb shell "cd $dir && TMPDIR=$dir/tmp ROOKERY_DIFF_DIR=$dir/differential RUST_BACKTRACE=1 ./$name 2>&1; echo __exit=\$?" < /dev/null)
  printf '%s\n' "$out" > "android-logs/$name.log"
  code=$(printf '%s\n' "$out" | sed -n 's/^__exit=//p' | tail -1)
  result=$(printf '%s\n' "$out" | grep -E '^test result:' | tail -1)
  if [ "${code:-1}" = 0 ]; then status=ok; else status=FAILED; failed=1; fi
  echo "$status  $name  exit=${code:-?}  ${result:-no test result line}"
  if [ "$status" = FAILED ]; then printf '%s\n' "$out" | grep -E -A2 'panicked at|^test .* FAILED' | head -80; fi
done < "$list"

exit "$failed"
