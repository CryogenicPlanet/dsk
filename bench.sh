#!/bin/bash
# Compares dsk with the commands Claude sessions actually use to check space.
#   ./bench.sh <folder> [runs]
set -euo pipefail
dir=${1:?folder}; runs=${2:-5}
dsk="$(cd "$(dirname "$0")" && pwd)/target/release/dsk"
probe="$dir/.dsk-bench-probe"
out=$(mktemp); trap 'rm -f "$probe" "$out"' EXIT
"$dsk" status >/dev/null   # make sure the index is up

echo "## $dir ($(find "$dir" | wc -l | tr -d ' ') entries)"
hyperfine --shell=default --warmup 1 --runs "$runs" --export-markdown "$out" --style none \
  -n 'du -sh DIR'                    "du -sh '$dir'" \
  -n 'du -xhd1 DIR | sort -rh'       "du -xhd1 '$dir' | sort -rh" \
  -n 'find DIR -size +100M'          "find '$dir' -type f -size +100M" \
  -n 'dsk, no index (cold)'          "'$dsk' --no-index ls '$dir'" \
  -n 'dsk'                           "'$dsk' ls '$dir'" \
  -n 'dsk --tree 4'                  "'$dsk' '$dir' --tree 4" \
  -n 'dsk files'                     "'$dsk' files '$dir'" >/dev/null 2>&1
cat "$out"

echo "## after writing one new file, before each run"
hyperfine --shell=default --runs "$runs" --export-markdown "$out" --style none \
  --prepare "head -c 1000000 /dev/urandom > '$probe'" \
  -n 'du -sh DIR'  "du -sh '$dir'" \
  -n 'dsk'         "'$dsk' ls '$dir'" >/dev/null 2>&1
cat "$out"
