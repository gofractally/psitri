#!/bin/sh
# Builds psitri_interop_gen by compiling it together with the SAL sources of this
# checkout: no CMake tree is needed, only the `ucc` headers.
#
#   rust/interop/cpp/build.sh [out-dir]          (default: build/interop)
#
# Produces two binaries from the same sources:
#   psitri_interop_gen        -O1 with assert() on: the one the tests use to write stores
#   psitri_interop_gen_rel    -O3 -DNDEBUG: for the read benchmark (--bench-get)
#
# UCC_INCLUDE names the ucc include directory. By default it is taken from the build
# tree in PSITRI_BUILD_TREE (default /Users/dlarimer/psitri-findings/build/asserts),
# else $HOME/gofractally/ucc/include.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../../.." && pwd)
out=${1:-$root/build/interop}
tree=${PSITRI_BUILD_TREE:-/Users/dlarimer/psitri-findings/build/asserts}
if [ -z "${UCC_INCLUDE:-}" ]; then
   if [ -f "$tree/CMakeCache.txt" ]; then
      src=$(sed -n 's/^ucc_SOURCE_DIR:STATIC=//p; s/^FETCHCONTENT_SOURCE_DIR_UCC:PATH=//p' \
               "$tree/CMakeCache.txt" | grep -v '^$' | head -1 || true)
      [ -n "$src" ] && [ -d "$src/include" ] && UCC_INCLUDE=$src/include
   fi
   # the copy CMake fetched for this checkout (vendor/ucc), or into a build tree
   if [ -z "${UCC_INCLUDE:-}" ]; then
      for d in "$root"/vendor/ucc/include "$root"/build/*/_deps/ucc-src/include "$root"/build/_deps/ucc-src/include; do
         [ -f "$d/ucc/typed_int.hpp" ] && { UCC_INCLUDE=$d; break; }
      done
   fi
   : "${UCC_INCLUDE:=$HOME/gofractally/ucc/include}"
fi
[ -f "$UCC_INCLUDE/ucc/typed_int.hpp" ] || {
   echo "ucc headers not found in $UCC_INCLUDE" >&2
   echo "set UCC_INCLUDE to a ucc include directory, or configure a CMake build tree first (it fetches ucc into $root/vendor/ucc)" >&2
   exit 1
}
mkdir -p "$out"
CXX=${CXX:-c++}
inc="-I$root/libraries/psitri_api/include -I$root/libraries/adb/include \
 -I$root/libraries/art/include \
 -I$root/libraries/sal/include -I$root/libraries/sal_art_ref/include \
 -I$root/libraries/start_ref/include -I$UCC_INCLUDE -isystem /opt/homebrew/include"
srcs="$here/psitri_interop_gen.cpp $root/libraries/sal/src/block_allocator.cpp \
 $root/libraries/sal/src/allocator.cpp $root/libraries/sal/src/mapping.cpp \
 $root/libraries/sal/src/control_block_alloc.cpp $root/libraries/sal/src/allocator_session.cpp \
 $root/libraries/sal/src/segment_thread.cpp"
build() {  # name, flags
   name=$1; shift
   objs=""
   # A header newer than an object makes every object stale: objects built
   # against different versions of a class do not agree on its layout (the
   # generator then aborts at run time, e.g. "mutex lock failed").
   for o in "$out/$name".*.o; do
      [ -f "$o" ] || continue
      if [ -n "$(find "$root/libraries" "$here" -name '*.hpp' -newer "$o" -print -quit)" ]; then
         rm -f "$out/$name".*.o
         break
      fi
   done
   for s in $srcs; do
      o="$out/$name.$(basename "$s" .cpp).o"
      objs="$objs $o"
      if [ ! -f "$o" ] || [ "$s" -nt "$o" ] || { [ "$s" = "$here/psitri_interop_gen.cpp" ] && [ "$here/delta_script.hpp" -nt "$o" ]; }; then
         # shellcheck disable=SC2086
         $CXX -std=gnu++23 -DXXH_INLINE_ALL "$@" $inc -c "$s" -o "$o" &
      fi
   done
   wait
   # shellcheck disable=SC2086
   $CXX -std=gnu++23 "$@" $objs -o "$out/$name" -lpthread
   echo "built $out/$name"
}
build psitri_interop_gen -O1 -g
build psitri_interop_gen_rel -O3 -DNDEBUG
