# shellcheck shell=bash
# The builds themselves, for workloads.sh, which sources this in the namespace
# where the work tree is at $W.
S=$W/src B=$W/build L=$W/log
T=$W/prefix/tools # the compiler, and other programs that build
P=$W/prefix/usr   # what they build
TRIPLE=x86_64-pc-linux-gnu

environment() {
    export CFLAGS=-O2 CXXFLAGS=-O2
    # no autotools or manuals again, whatever the order of the sources' mtimes
    export ACLOCAL=true AUTOCONF=true AUTOMAKE=true AUTOHEADER=true MAKEINFO=true HELP2MAN=true
    # a source without a repository must not take the work tree's for its own
    export GIT_CEILING_DIRECTORIES=$W/src:$W
    export PATH=$T/bin:$PATH
    mkdir -p "$B/.done" "$L" "$HOME" "$T/bin" "$P"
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

# Module $1, built by the rest of the arguments in an empty $B/$1, unless done.
module() {
    local name=$1 t0 t1; shift
    [[ ! -e $B/.done/$name ]] || return 0
    rm -rf "${B:?}/$name"
    mkdir -p "$B/$name"
    t0=$(date +%s.%N)
    # not in a condition: there, errexit is off
    set +e
    (set -e; cd "$B/$name"; "$@") > "$L/$name.log" 2>&1 < /dev/null
    local rc=$?
    set -e
    if ((rc)); then
        failed+=" $name"
        if [[ -n ${KEEP_GOING:-} ]]; then echo "$name FAILED"; return 0; fi
        tail -n 40 "$L/$name.log" >&2
        die "$name failed; see log/$name.log"
    fi
    t1=$(date +%s.%N)
    awk -v n="$name" -v a="$t0" -v b="$t1" 'BEGIN { printf "%s\t%.1f\n", n, b - a }' | tee -a "$L/times.tsv"
    touch "$B/.done/$name"
}

# The compiler: what GCC needs as static libraries that only it uses.
gcc_lib() { # NAME CONFIGURE-ARGS...
    local n=$1; shift
    "$S/$n/configure" -q --build=$TRIPLE --prefix="$B/gcc-libs" --disable-shared --enable-static "$@"
    make -j"$JOBS"
    make install
}
gcc_zstd() {
    cp -a "$S/zstd/lib" .
    make -C lib -j"$JOBS" PREFIX="$B/gcc-libs" install-static install-includes
}
binutils() {
    "$S/binutils/configure" -q --build=$TRIPLE --prefix="$T" --disable-nls --disable-gdb --disable-gdbserver \
        --disable-gprofng --disable-werror --enable-plugins --enable-deterministic-archives --with-zstd=no
    make -j"$JOBS"
    make install
}
gcc_() {
    local g=$B/gcc-libs
    "$S/gcc/configure" -q --build=$TRIPLE --prefix="$T" --with-gmp="$g" --with-mpfr="$g" --with-mpc="$g" \
        --with-isl="$g" --with-zstd="$g" --enable-languages=c,c++ --disable-bootstrap --disable-multilib \
        --disable-nls --enable-checking=release --enable-default-pie
    # the target's libraries are built by the new compiler, by its path
    make -j"$JOBS" ${VCACHE_DIR:+STAGE_CC_WRAPPER=vcache}
    make install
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

do_build() { # SET JOBS
    JOBS=$2
    environment
    failed=
    build_gcc
    [[ $1 != kde ]] || { . "$data/kde.sh"; build_kde; }
    [[ -z $failed ]] || die "failed:$failed"
}
do_run() {
    JOBS=$(nproc)
    environment
    . "$data/kde.sh"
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
    ldd "$d/b" | grep -q "$T/lib64/libstdc++.so"
    "$T/bin/ld" --version | head -1
    rm -r "$d"
    echo "gcc: ok"
}
do_check() {
    check_gcc
    [[ ! -e $P/bin/kwin_wayland ]] || { . "$data/kde.sh"; check_kde; }
}
