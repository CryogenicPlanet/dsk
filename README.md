# dsk

`dsk` shows where your Mac's disk space went, and answers in about 10 milliseconds. It counts what's really on
disk, so you see what you'd actually get back by deleting something.

Most tools add up file sizes. On APFS that's wrong, because copies can share blocks. Here is one disk, measured
four ways:

| How it's counted                              |   Total |
| --------------------------------------------- | ------: |
| What the files claim, including sparse files  | 1.92 TB |
| What `du` adds up, counting every clone fully |  896 GB |
| **What's on disk, each block once**           |  793 GB |
| The disk itself                               |  995 GB |

## Install

```sh
curl -fsSL https://dsk.slop.cryo.wtf/install.sh | bash
```

It puts one binary in `~/.local/bin`, for Apple Silicon and Intel. You can
[read the script](site/install.sh) first. To build it yourself, you need [Rust](https://rustup.rs):

```sh
cargo install --git https://github.com/CryogenicPlanet/dsk
```

`dsk` has been tested on macOS 26 on Apple Silicon. Give your terminal Full Disk Access in System Settings →
Privacy & Security, or folders like Mail and Messages can't be counted.

## Use

```sh
dsk                       # free space, what grew in the last 24 hours, and where space is
dsk ~/code --tree         # nested folders, 3 levels deep (--tree 5 for five)
dsk grow --since 1h       # what grew and shrank
dsk files ~/code          # the largest single files
dsk why                   # where every byte is, including what no file scan can see
```

The first run reads the whole disk, which takes a minute or so. After that, `dsk` only re-reads folders that
changed.

| Command                    | What it does                                                 |
| -------------------------- | ------------------------------------------------------------ |
| `dsk <folder>`, `dsk ls`   | Lists the folders inside a folder, largest first.            |
| `dsk top <folder>`         | Lists the folders that best explain a total, at any depth.   |
| `dsk status`               | Shows the background process, its memory, and unreadable folders. |
| `dsk rescan`               | Throws the index away and reads the disk again.              |
| `dsk stop`                 | Stops the background process. The next command restarts it.  |

Sizes are human readable. For exact bytes, add `--json`. To read a folder straight from disk without the
background process, add `--no-index`.

## What the columns mean

| Column  | Meaning                                                                    |
| ------- | -------------------------------------------------------------------------- |
| ON DISK | The space it really uses. Blocks shared by clones or hardlinks count once. |
| FREES   | What you get back by deleting it.                                          |
| DU SAYS | What `du` would print for it.                                              |

FREES can be far below ON DISK. A `node_modules` that pnpm cloned from its store might be 300 MB on disk and
free nothing, because the store still holds every block.

`dsk` never runs `du`. `du` adds up each file's allocated blocks and counts a hardlinked file once, and `dsk`
does the same sum with the same numbers. A test compares the two.

## How fast it is

Measured with [hyperfine](https://github.com/sharkdp/hyperfine) on an M4 Max, on a project with 125,000 files:

| Command                                  |   Time |
| ---------------------------------------- | -----: |
| `du -sh`                                 | 650 ms |
| `find -size +100M`                       | 950 ms |
| `dsk --no-index ls`                      | 310 ms |
| **`dsk`**                                |   7 ms |
| **`dsk`, just after a file was written** |  14 ms |

On a folder with 3.3 million files, `du` took 78 seconds and `dsk` took 12 milliseconds. To try it on your own
code, run `./bench.sh ~/code`.

## How it works

1. The first scan uses `getattrlistbulk`, which returns the attributes of many files in one call, along with
   which clones belong together. It uses 4 threads, and 8 more if they're mostly waiting for the SSD.
2. A background process keeps every folder's totals in memory and re-reads only the folders that FSEvents
   reports. When it restarts, it loads its saved index and replays the FSEvents journal.
3. Before each answer, it writes a marker file and waits for the event. Events arrive in order, so by then it
   has seen every earlier change.

FSEvents says nothing about a file that's still being written, so `dsk` also checks active folders and files
over 32 MB itself.

Your first command starts the background process, so it has the same access to your files as your terminal. It
uses about 300 MB of memory for 9 million files. Nothing leaves your Mac.

## Limits

- `dsk` covers your Mac's data volume, not external drives.
- When a clone is edited, macOS doesn't say which files its remaining shared blocks belong to. `dsk` counts those
  blocks in ON DISK and leaves them out of FREES. `dsk why` shows how many there are.
- If that clone's twin is deleted later, macOS reports nothing, so FREES can be a few percent off until you run
  `dsk rescan`.

## Uninstall

```sh
dsk stop
rm ~/.local/bin/dsk
rm -r ~/Library/Application\ Support/dsk
```

## Develop

```sh
cargo test --release      # runs against real clones, hardlinks, and sparse files
DSK_TRACE=1 dsk daemon    # logs where each answer's time goes
./release.sh              # publishes the version in Cargo.toml
```

`DSK_HOME` moves the index and socket somewhere else, so a development build can run beside the installed one.

MIT licensed.
