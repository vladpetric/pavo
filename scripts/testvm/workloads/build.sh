# shellcheck shell=bash
# The builds themselves, for workloads.sh, which sources this in the namespace
# where the work tree is at $W.
# shellcheck disable=SC2154 # self, data: its variables
S=$W/src B=$W/build L=$W/log
T=$W/prefix/tools # the compiler, and other programs that build
P=$W/prefix/usr   # what they build
TRIPLE=x86_64-pc-linux-gnu
# shellcheck source=workloads/kde.sh
. "$data/kde.sh"
# shellcheck source=workloads/llvm.sh
. "$data/llvm.sh"

environment() {
    export CFLAGS=-O2 CXXFLAGS=-O2 TMPDIR=$B/tmp
    # no autotools or manuals again, whatever the order of the sources' mtimes
    export ACLOCAL=true AUTOCONF=true AUTOMAKE=true AUTOHEADER=true MAKEINFO=true HELP2MAN=true
    # a source without a repository must not take the work tree's for its own
    export GIT_CEILING_DIRECTORIES=$W/src:$W
    export PATH=$T/bin:$PATH
    mkdir -p "$B/.done" "$TMPDIR" "$L" "$HOME" "$T/bin" "$P"
    [[ -n ${VCACHE_DIR:-} ]] || return 0
    local c real
    real=$(command -v vcache) || die "no vcache"
    mkdir -p "$B/masq"
    for c in gcc g++ cc c++; do ln -sf "$real" "$B/masq/$c"; done
    export PATH=$B/masq:$PATH
    # A hit goes by the files that the compile read, and doesn't run the
    # preprocessor. Paths are the same in every build (workloads.sh): no maps.
    export VCACHE_CONFIG=/dev/null VCACHE_CXX_MANIFEST=1 VCACHE_MAP_CWD=0 \
        VCACHE_INCOMING_PREFIX_MAPS=strip VCACHE_CACHE_SIZE=100G
}

# A module: NAME COMMAND.... Which there are is all that a build wants to know at
# first; make then runs this script again for each, with $only set.
module() {
    modules+=("$1")
    [[ ${only:-} != "$1" ]] || { run_module "$@"; exit; }
}
# Built by COMMAND in an empty $B/NAME.
run_module() {
    local name=$1 t0 t1 rc; shift
    rm -rf "${B:?}/$name"
    mkdir -p "$B/$name"
    t0=$(date +%s.%N)
    # not in a condition: there, errexit is off
    set +e
    (set -e; cd "$B/$name"; "$@") > "$L/$name.log" 2>&1 < /dev/null
    rc=$?
    set -e
    if ((rc)); then
        echo "$name FAILED"
        [[ -n ${KEEP_GOING:-} ]] || tail -n 40 "$L/$name.log" >&2
        exit 1
    fi
    t1=$(date +%s.%N)
    awk -v n="$name" -v a="$t0" -v b="$t1" 'BEGIN { printf "%s\t%.1f\n", n, b - a }' | tee -a "$L/times.tsv"
    touch "$B/.done/$name"
}
# The modules as make's targets. What each needs is in the file deps; one that
# isn't there needs all before it. All need the tools, of which meson is the last.
# With SERIAL, one after the other.
makefile() {
    local -A deps
    local m d prev='' tools=''
    while IFS=: read -r m d; do deps[$m]=$d; done < <(grep -v '^#' "$data/deps")
    echo "all:$(printf ' .done/%s' "${modules[@]}")"
    for m in "${modules[@]}"; do
        d="$tools ${deps[$m]-$prev}"
        [[ -z ${SERIAL:-} ]] || d=${prev##* }
        # shellcheck disable=SC2086
        echo ".done/$m:$([[ -z ${d// /} ]] || printf ' |'; [[ -z ${d// /} ]] || printf ' .done/%s' $d)"
        # "+": it is a make, and shares this one's jobs
        printf '\t+@%s one %s %s\n' "$self" "$1" "$m"
        prev+=" $m"
        [[ $m != meson ]] || tools=$prev
    done
}

# The compiler: what GCC needs as static libraries that only it uses.
gcc_lib() { # NAME CONFIGURE-ARGS...
    local n=$1; shift
    "$S/$n/configure" -q --build=$TRIPLE --prefix="$B/gcc-libs" --disable-shared --enable-static "$@"
    make
    make_install
}
gcc_zstd() {
    cp -a "$S/zstd/lib" .
    make -C lib PREFIX="$B/gcc-libs" install-static install-includes
}
binutils() {
    "$S/binutils/configure" -q --build=$TRIPLE --prefix="$T" --disable-nls --disable-gdb --disable-gdbserver \
        --disable-gprofng --disable-werror --enable-plugins --enable-deterministic-archives --with-zstd=no
    make
    make_install
}
gcc_() {
    local g=$B/gcc-libs
    "$S/gcc/configure" -q --build=$TRIPLE --prefix="$T" --with-gmp="$g" --with-mpfr="$g" --with-mpc="$g" \
        --with-isl="$g" --with-zstd="$g" --enable-languages=c,c++ --disable-bootstrap --disable-multilib \
        --disable-nls --enable-checking=release --enable-default-pie
    # the target's libraries are built by the new compiler, by its path
    make ${VCACHE_DIR:+STAGE_CC_WRAPPER=vcache}
    make_install
    ln -sf gcc "$T/bin/cc"
}
build_gcc() {
    module gmp gcc_lib gmp
    module mpfr gcc_lib mpfr --with-gmp="$B/gcc-libs"
    module mpc gcc_lib mpc --with-gmp="$B/gcc-libs" --with-mpfr="$B/gcc-libs"
    module isl gcc_lib isl --with-gmp-prefix="$B/gcc-libs"
    module zstd-gcc gcc_zstd
    module binutils binutils
    module gcc gcc_
}

# make install, one thing at a time: many can't do it otherwise
make_install() { env -u MAKEFLAGS -u MFLAGS make install; }

each_module() { # SET
    modules=()
    [[ $1 != llvm ]] || { build_llvm; return; }
    build_gcc
    [[ $1 != kde ]] || { kde_environment; build_kde; }
}
do_build() { # SET JOBS
    environment
    each_module "$1"
    # few, and each takes all the jobs there are
    [[ $1 != llvm ]] || SERIAL=1
    export JOBS=$2
    makefile "$1" > "$B/modules.mk"
    local run=(-C "$B" -f modules.mk --no-print-directory ${KEEP_GOING:+-k})
    if [[ $1 == kde ]]; then
        # ninja takes part in make's jobs only with a make as new as this one
        make "${run[@]}" -j"$2" .done/make
        run=(-j"$2" "${run[@]}")
        "$T/bin/make" "${run[@]}"
    else
        make "${run[@]}" -j"$2"
    fi
}
do_one() { # SET NAME
    unset MAKELEVEL
    environment
    only=$2
    each_module "$1"
}
do_run() {
    environment
    kde_environment
    "$@"
}

check_gcc() {
    local d; d=$(mktemp -d)
    cat > "$d/a.c" <<'C'
#include <stdio.h>
int main(void) { printf("C %ld, gcc %s\n", __STDC_VERSION__, __VERSION__); }
C
    cat > "$d/b.cc" <<'C'
#include <algorithm>
#include <iostream>
#include <print>
#include <vector>
int main() {
    std::vector v{3, 1, 2};
    std::ranges::sort(v);
    try { v.at(3) = 0; } catch (const std::exception &) { std::cout << "caught, "; }
    std::println("C++ {}, {}{}{}", __cplusplus, v[0], v[1], v[2]);
}
C
    "$T/bin/gcc" -O2 -Wall -o "$d/a" "$d/a.c"
    "$T/bin/g++" -std=c++23 -O2 -Wall -Wl,-rpath,"$T/lib64" -o "$d/b" "$d/b.cc"
    "$d/a"
    "$d/b" | tee "$d/out"
    [[ $(< "$d/out") == "caught, C++ "*", 123" ]]
    [[ $(ldd "$d/b") == *"$T/lib64/"*libstdc++.so* ]]
    "$T/bin/ld" --version | head -1
    rm -r "$d"
    echo "gcc: ok"
}
do_check() {
    [[ ! -e $P/bin/clang ]] || { check_llvm; return; }
    check_gcc
    [[ ! -e $P/bin/kwin_wayland ]] || check_kde
}
