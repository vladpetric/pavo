# shellcheck shell=bash
# LLVM, for build.sh, which sources this: all its targets, Clang and the other
# tools but Flang, and then the runtimes, by the Clang just built.
# shellcheck disable=SC2154 # S, T, P: build.sh's

llvm_() {
    local wrap=()
    # the new Clang is run by its path, not found in PATH
    [[ -z ${VCACHE_DIR:-} ]] ||
        wrap=(-DRUNTIMES_CMAKE_ARGS="-DCMAKE_C_COMPILER_LAUNCHER=vcache;-DCMAKE_CXX_COMPILER_LAUNCHER=vcache")
    "$T/bin/cmake" "$S/llvm/llvm" -G Ninja -DCMAKE_INSTALL_PREFIX="$P" -DCMAKE_BUILD_TYPE=Release \
        -DLLVM_ENABLE_PROJECTS="clang;clang-tools-extra;lld;lldb;mlir;polly;bolt" \
        -DLLVM_ENABLE_RUNTIMES="compiler-rt;libcxx;libcxxabi;libunwind;openmp" -DLLVM_TARGETS_TO_BUILD=all \
        -DLLVM_LINK_LLVM_DYLIB=ON -DCLANG_LINK_CLANG_DYLIB=ON -DLLVM_PARALLEL_LINK_JOBS=8 \
        -DLLVM_INCLUDE_TESTS=OFF -DLLVM_INCLUDE_BENCHMARKS=OFF -DLLVM_INCLUDE_EXAMPLES=OFF -DLLVM_APPEND_VC_REV=OFF \
        -DLLVM_ENABLE_ZLIB=OFF -DLLVM_ENABLE_ZSTD=OFF -DLLVM_ENABLE_LIBXML2=OFF -DLLVM_ENABLE_LIBEDIT=OFF \
        -DLLDB_ENABLE_PYTHON=OFF -DLLDB_ENABLE_LUA=OFF -DLLDB_ENABLE_CURSES=OFF -DLLDB_ENABLE_LZMA=OFF "${wrap[@]}"
    ninja -j"$JOBS"
    ninja install
}
build_llvm() {
    module ninja ninja_
    module cmake cmake_bootstrap
    module llvm llvm_
}

check_llvm() {
    local d; d=$(mktemp -d)
    cat > "$d/a.cc" <<'C'
#include <algorithm>
#include <print>
#include <vector>
int main() {
    std::vector v{3, 1, 2};
#pragma omp parallel for
    for (int i = 0; i < 3; i++) v[i] *= 2;
    std::ranges::sort(v);
    std::println("clang {}, {}{}{}", __clang_major__, v[0], v[1], v[2]);
}
C
    "$P/bin/clang++" -std=c++23 -stdlib=libc++ -rtlib=compiler-rt -unwindlib=libunwind -fuse-ld=lld -fopenmp -O2 -Wall \
        -L"$P/lib/x86_64-unknown-linux-gnu" -Wl,-rpath,"$P/lib/x86_64-unknown-linux-gnu" -o "$d/a" "$d/a.cc"
    "$d/a" | tee "$d/out"
    [[ $(< "$d/out") == "clang 23, 246" ]]
    [[ $(ldd "$d/a") == *"$P/lib/"*libc++.so* ]]
    "$P/bin/llc" --version | grep -c ' - ' | sed 's/$/ targets/'
    for i in ld.lld lldb mlir-opt llvm-bolt clang-tidy; do
        "$P/bin/$i" --version | grep -m1 -F 23.1.8
    done
    rm -r "$d"
    echo "llvm: ok"
}
