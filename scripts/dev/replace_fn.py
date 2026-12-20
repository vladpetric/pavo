#!/usr/bin/env python3
"""replace_fn.py FILE START_TEXT NEWFILE: replaces the Rust item that begins
at the unique line containing START_TEXT (through its matching closing brace)
with the contents of NEWFILE. Braces inside strings and chars are rare in
this code base; the matcher skips string and char literals and comments."""
import sys


def item_end(s, start):
    i = s.index("{", start)
    depth = 0
    n = len(s)
    while i < n:
        c = s[i]
        if c == "/" and s.startswith("//", i):
            i = s.index("\n", i)
            continue
        if c == '"':
            i += 1
            while s[i] != '"':
                i += 2 if s[i] == "\\" else 1
        elif c == "'" and i + 2 < n and (s[i + 2] == "'" or (s[i + 1] == "\\" and s[i + 3] == "'")):
            i += 3 if s[i + 2] == "'" else 4
            continue
        elif c == "{":
            depth += 1
        elif c == "}":
            depth -= 1
            if depth == 0:
                return i + 1
        i += 1
    raise SystemExit("unbalanced")


def main():
    path, start_text, newfile = sys.argv[1:4]
    s = open(path).read()
    if s.count(start_text) != 1:
        raise SystemExit(f"{start_text!r} occurs {s.count(start_text)} times")
    at = s.index(start_text)
    line_start = s.rfind("\n", 0, at) + 1
    # Include doc comments and attributes directly above.
    while True:
        prev = s.rfind("\n", 0, line_start - 1) + 1
        line = s[prev:line_start].strip()
        if line.startswith("///") or line.startswith("#["):
            line_start = prev
        else:
            break
    end = item_end(s, at)
    new = open(newfile).read().rstrip("\n")
    s = s[:line_start] + new + s[end:]
    open(path, "w").write(s)


main()
