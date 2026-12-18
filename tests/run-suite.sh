#!/usr/bin/env bash
# Runs the test suite of a build directory so that it leaves nothing behind.
#
#   tests/run-suite.sh <build-dir> [ctest arguments...]
#   tests/run-suite.sh build -j4 --output-on-failure
#
# Every test removes what it creates, by itself, when it ends (see
# tests/include/psitri_test/scratch.hpp). This script is for what a test
# cannot do for itself: a test program that is killed (a time limit, a crash)
# removes nothing. So the whole run gets ONE folder, every test's temporary
# folder ($TMPDIR) is that folder, and when ctest has ended the script
#
#   1. checks that the folder is empty, and fails the run if it is not,
#      naming what was left (a test that leaves files behind is a defect even
#      when every test passed);
#   2. removes the folder.
#
# PSITRI_TEST_KEEP=1 keeps everything: the tests remove nothing, the folder
# is not removed, and its path is printed. Off by default.
#
# Exit status: that of ctest if it failed; otherwise 3 if anything was left
# behind; otherwise 0.
set -u

if [ $# -lt 1 ] || [ ! -f "$1/CTestTestfile.cmake" ]; then
   echo "usage: $0 <build-dir> [ctest arguments...]" >&2
   exit 2
fi
build="$1"
shift

run="$(mktemp -d "${TMPDIR:-/tmp}/psitri-test-run-XXXXXX")" || exit 2
echo "run-suite: temporary folder of this run: $run"

(cd "$build" && TMPDIR="$run" ctest "$@")
status=$?

if [ "${PSITRI_TEST_KEEP:-0}" != 0 ] && [ -n "${PSITRI_TEST_KEEP:-}" ]; then
   echo "run-suite: PSITRI_TEST_KEEP is set; kept $run"
   exit $status
fi

left="$(ls -A "$run")"
if [ -n "$left" ]; then
   echo "run-suite: FAILED: the run left these behind in $run:" >&2
   (cd "$run" && du -sk -- * .[!.]* 2>/dev/null | sort -rn | head -50) >&2
   echo "run-suite: $(printf '%s\n' "$left" | wc -l | tr -d ' ') entries, $(du -sh "$run" | cut -f1) in all" >&2
   [ $status -eq 0 ] && status=3
fi
rm -rf -- "$run"
exit $status
