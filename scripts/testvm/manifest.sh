#!/usr/bin/env bash
# Prints a manifest of a tree: path, type, mode, owner, size, mtime, content
# hash or link target, and xattrs. Two trees with equal manifests are equal as
# far as PAVO promises (ctime and atime excluded; directory sizes and mtimes
# excluded unless MANIFEST_DIR_MTIME=1). Skips .pavo and lost+found at the root.
set -euo pipefail
root=$1
cd "$root"
find . -mindepth 1 \( -path ./.pavo -o -path ./lost+found \) -prune -o -print0 | sort -z |
while IFS= read -r -d '' p; do
    t=$(stat -c %F "$p")
    meta=$(stat -c '%f %u %g' "$p")
    case $t in
        "regular file"|"regular empty file")
            echo "$p F $meta $(stat -c '%s|%y' "$p") $(sha256sum < "$p" | cut -c1-16)" ;;
        "symbolic link")
            echo "$p L $meta -> $(readlink "$p")" ;;
        directory)
            if [[ ${MANIFEST_DIR_MTIME:-0} == 1 ]]; then
                echo "$p D $meta $(stat -c %Y "$p")"
            else
                echo "$p D $meta"
            fi ;;
        *)
            echo "$p S $meta $(stat -c '%t:%T' "$p")" ;;
    esac
    getfattr -h -d -m - --absolute-names "$p" 2>/dev/null | grep -v '^#\|^$\|^trusted.pavo' | sed "s|^|$p X |" || true
done
