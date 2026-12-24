#!/usr/bin/env bash
# Three big builds from source, as the work a file system does in real life: GCC
# with its dependencies, KDE Plasma (Wayland) with Qt and everything below it down
# to the C library, and LLVM with Clang, its other tools and its runtimes. In the test VM, as root or a user with sudo.
#   workloads.sh deps             the Ubuntu packages the builds start from
#   workloads.sh fetch [SET]      every source (sources.tsv), once, to $WL_DL
#   workloads.sh tree SET DIR     a new git work tree: SET's sources, committed,
#   in DIR/src; what a build makes is in DIR/build, DIR/prefix and DIR/log, which
#   git ignores. A clean build is one with these three removed.
#   workloads.sh gcc DIR [JOBS]   build GCC in a gcc tree, without the network
#   workloads.sh kde DIR [JOBS]   build Plasma in a kde tree: first that GCC, then
#   the rest with it
#   workloads.sh llvm DIR [JOBS]  build LLVM in an llvm tree, with the system's GCC
#   workloads.sh check DIR        does what was built work?
#   workloads.sh clean DIR        remove build, prefix and log
# SET is gcc, kde or llvm. A build that failed goes on where it stopped; the modules
# done are in DIR/build/.done, and how long each took in DIR/log/times.tsv. With
# KEEP_GOING set, a module that fails isn't the end: the ones that don't need it are
# built. Modules build at once, as far as they don't need each other, and share JOBS
# jobs; with SERIAL set, one after the other.
#
# With VCACHE_DIR set, compiles go through vcache, which must be in PATH, with
# its results there. For them to be found again, a build looks the same wherever
# DIR is: it runs in a mount namespace of its own, with DIR at $W, and with
# nothing of the caller's environment.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
self=$here/workloads.sh
data=$here/workloads
DL=${WL_DL:-/mnt/work/dl}
W=/run/w
EPOCH=1767225600 # 2026-01-01

die() { echo "workloads: $*" >&2; exit 1; }
as_root() { if ((EUID == 0)); then "$@"; else sudo "$@"; fi; }

# The rows of sources.tsv for set $1: NAME VERSION SHA256 URL [ONLY]. The kde
# set has the gcc one in it, and the llvm one two of its tools. ONLY: the one directory of the archive to extract.
sources() {
    awk -F'\t' -v s="$1" '!/^#/ && NF && ($1 == s || s == "kde" && $1 == "gcc" ||
            s == "llvm" && $2 ~ /^(cmake|ninja)$/) { print $2, $3, $4, $5 ($6 ? " " $6 : "") }' "$data/sources.tsv"
}

fetch() {
    mkdir -p "$DL"
    export DL
    sources "${1:-kde}" | xargs -P 8 -L 1 "$self" fetch-one
}
fetch_one() { # NAME VERSION SHA256 URL
    local f=$DL/${1//\//-}-$2.${4##*.}
    if [[ ! -e $f ]]; then
        curl -sfL --retry 5 --retry-all-errors -o "$f.part" "$4" || { echo "workloads: no $4" >&2; return 1; }
        # "-": a source not pinned yet; its line for sources.tsv
        if [[ $3 == - ]]; then
            sha256sum "$f.part" | awk -v n="$1" -v v="$2" '{ print "unpinned", n, v, $1 }'
        fi
        mv "$f.part" "$f"
    fi
    [[ $3 == - ]] || echo "$3  $f" | sha256sum -c --quiet || return 1
}

tree() { # SET DIR
    local name ver sha url only f patch
    [[ ! -e $2/src ]] || die "$2/src is there already"
    mkdir -p "$2/src"
    while read -r name ver sha url only; do
        f=$DL/${name//\//-}-$ver.${url##*.}
        [[ -e $f ]] || die "no $f: fetch first"
        mkdir -p "$2/src/$name"
        # shellcheck disable=SC2086
        tar -C "$2/src/$name" --no-same-owner -xf "$f" --strip-components=1 ${only:+--wildcards --no-wildcards-match-slash "*/$only"}
        # what cargo wants beside a crate that it doesn't download
        [[ $name != vendor/* ]] || printf '{"files":{},"package":"%s"}' "$sha" > "$2/src/$name/.cargo-checksum.json"
        for patch in "$data/patches/$name"-*.patch; do
            [[ ! -e $patch ]] || patch -d "$2/src/$name" -p1 -s < "$patch"
        done
    done < <(sources "$1")
    # the sources' own ignore rules and attributes would hide files from git here
    find "$2/src" \( -name .gitignore -o -name .gitattributes -o -name .git \) -prune -exec rm -rf {} +
    echo "$1" > "$2/workload"
    # and what builds make beside their sources: Python's, meson's lock, and Kirigami's
    printf '%s\n' /build/ /prefix/ /log/ __pycache__/ '/src/*/subprojects/.wraplock' /src/kirigami/.qmllint.ini > "$2/.gitignore"
    cd "$2"
    git init -q
    git config gc.auto 0
    git add -A
    GIT_AUTHOR_DATE="@$EPOCH +0000" GIT_COMMITTER_DATE="@$EPOCH +0000" \
        git -c user.email=bench@pavo -c user.name=bench commit -qm "$1: sources"
    echo "$(git ls-files | wc -l) files"
}

# In a mount namespace with DIR ($1) at $W, as the caller, the rest of the
# arguments to this script again.
inside() {
    local dir
    dir=$(cd "$1" && pwd -P); shift
    as_root mkdir -p "$W"
    # shellcheck disable=SC2016
    as_root unshare -m bash -c 'mount --bind "$1" "$2" && cd "$2" && shift 2 && exec "$@"' - "$dir" "$W" \
        setpriv --reuid "$(id -u)" --regid "$(id -g)" --init-groups \
        env -i PATH=/usr/local/bin:/usr/bin:/bin HOME="$W/build/home" LC_ALL=C.UTF-8 TZ=UTC \
        SOURCE_DATE_EPOCH=$EPOCH ${KEEP_GOING:+KEEP_GOING=1} ${SERIAL:+SERIAL=1} ${VCACHE_DIR:+VCACHE_DIR="$VCACHE_DIR"} \
        "$self" "$@"
}

case ${1:-} in
    deps) # shellcheck disable=SC2046
        as_root apt-get install -qq -y --no-install-recommends $(grep -v '^#' "$data/apt.txt") ;;
    fetch) fetch "${2:-}" ;;
    fetch-one) shift; fetch_one "$@" ;;
    tree) tree "$2" "$(realpath -m "$3")" ;;
    gcc | kde | llvm)
        has=$(< "$2/workload")
        [[ $1 == "$has" || $1 == gcc && $has == kde ]] || die "$2 has the sources for $has"
        [[ -z ${VCACHE_DIR:-} ]] || { mkdir -p "$VCACHE_DIR"; VCACHE_DIR=$(realpath "$VCACHE_DIR"); }
        inside "$2" build "$1" "${3:-$(nproc)}" ;;
    check) inside "$2" check-inside ;;
    build | one | check-inside | run)
        # shellcheck source=workloads/build.sh
        . "$data/build.sh"
        "do_${1%-inside}" "${@:2}" ;;
    sh) d=$2; shift 2; inside "$d" run "$@" ;; # a command as the build runs them
    clean) rm -rf "${2:?}/build" "$2/prefix" "$2/log" ;;
    *) sed -n '2,/^set /p' "$0" | sed '/^set /d; s/^# \{0,1\}//' >&2; exit 2 ;;
esac
