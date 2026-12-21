#!/bin/bash
# Races find, du and dsk with hyperfine, with output short enough to record.
#   ./demo.sh                  all three races below, on the whole disk
#   ./demo.sh cold  [folder]   dsk reads the folder from disk, without its index
#   ./demo.sh warm  [folder]   dsk answers from its index, as it normally does
#   ./demo.sh write [folder]   a file is written before every run, and dsk still has to count it
#   ./demo.sh       [folder]   all three on one folder
#   ./demo.sh live  [folder]   one race with all of them running at the same time, and a stopwatch for each
#
# find and du can take minutes to read a whole disk, so everything runs once there, and 5 times on a folder.
# RUNS=3 changes that.
#
# "cold" means without dsk's index. macOS keeps file metadata in memory, for du as much as for dsk. To clear
# that too, run PURGE=1 ./demo.sh cold: it runs `sudo purge` before every run, which slows down the whole Mac
# for a moment.
set -euo pipefail

modes="cold warm write"
case "${1:-}" in cold | warm | write | live) modes=$1; shift ;; esac
disk=/System/Volumes/Data
dir="$(cd "${1:-$disk}" && pwd)"
[ "$dir" = / ] && dir=$disk
if [ "$dir" = "$disk" ]; then
  name="Whole disk" runs="${RUNS:-1}" warmup=0 unit=s probe="$HOME/.dsk-demo-$$"
else
  name="$(basename "$dir")" runs="${RUNS:-5}" warmup=2 unit=ms probe="$dir/.dsk-demo-$$"
fi
command -v hyperfine >/dev/null || { echo "Install hyperfine first: brew install hyperfine"; exit 1; }
command -v dsk >/dev/null || { echo "Install dsk first: curl -fsSL https://dsk.slop.cryo.wtf/install | bash"; exit 1; }

# hyperfine picks minutes for find, which would show dsk as 0.0. Version 1 names units differently.
if hyperfine --help | grep -q -- --metrics; then
  unit=(--metrics "time_wall_clock:$unit")
elif [ "$unit" = s ]; then
  unit=(--time-unit second)
else
  unit=(--time-unit millisecond)
fi

cd "$dir"
trap 'rm -f "$probe"' EXIT

# Whether dsk has read the disk once and has seen the latest changes in this folder.
caught_up() { dsk --json ls . 2>/dev/null | grep -q '"catching_up":false'; }
# find, du and then the dsk command given. On the whole disk, find and du report an error at the end because
# macOS keeps some system folders from them. That's expected, so `|| :` ignores it.
race() {
  hyperfine -N "${unit[@]}" --runs "$runs" -n "find" "sh -c 'find -x . -type f -size +100M || :'" \
    -n "du" "sh -c 'du -shx . || :'" "$@"
}
# Runs find, du and dsk at the same time. They slow each other down, so quote times from the other races.
live() {
  perl -MTime::HiRes=time,sleep -e '
    $| = 1;
    my @racers = (["find", "find -x . -type f -size +100M"], ["du", "du -shx ."], ["dsk", "dsk ls ."]);
    my ($start, %name, %took) = (time);
    for (@racers) {
      my $pid = fork // die "cannot fork";
      if (!$pid) { open STDOUT, ">", "/dev/null"; open STDERR, ">", "/dev/null"; exec "sh", "-c", $_->[1]; exit 127; }
      $name{$pid} = $_->[0];
    }
    my $shown = 0;
    while (1) {
      while ((my $pid = waitpid -1, 1) > 0) {
        $took{$name{$pid}} = time - $start;
        die "$name{$pid} did not run\n" if $? >> 8 == 127 or ($? and $name{$pid} eq "dsk");
      }
      my $done = keys %took == @racers;
      if (-t STDOUT or $done) {
        print "\e[", scalar @racers, "A" if $shown++;
        for (map { $_->[0] } @racers) {
          my $t = $took{$_};
          printf "\e[2K  \e[1m%-5s\e[0m %s%10.3f s\e[0m\n", $_, defined $t ? "\e[1;32m" : "\e[2m", $t // time - $start;
        }
      }
      last if $done;
      sleep 0.03;
    }
  '
}
title() { printf '\n\033[1m%s\033[0m\n\n' "$*"; }

for wait in $(seq 1 90); do
  caught_up && break
  [ "$wait" = 1 ] && echo "Waiting for dsk to catch up with this folder…"
  [ "$wait" = 90 ] && echo "Still catching up, so dsk may look slower than usual."
  sleep 1
done

# The folder's own total comes first.
files="$(dsk --json ls . | grep -o '"files":[0-9]*' | head -1 | cut -d: -f2)"
title "$name: $(printf "%'d" "$files") files"

for mode in $modes; do
  case $mode in
    cold)
      title "Cold: no index, straight from disk"
      clear_cache=(--warmup "$warmup")
      if [ -n "${PURGE:-}" ]; then
        sudo -v
        clear_cache=(--prepare "sudo purge")
      fi
      race "${clear_cache[@]}" -n "dsk" "dsk --no-index ls ."
      ;;
    warm)
      title "Warm: from the index"
      race --warmup "$warmup" -n "dsk" "dsk ls ."
      ;;
    live)
      title "All at the same time"
      live
      ;;
    write)
      title "Right after writing a file"
      race --warmup "$warmup" --prepare "dd if=/dev/urandom of=$probe bs=1m count=1" -n "dsk" "dsk ls ."
      ;;
  esac
done
