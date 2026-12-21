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
curl -fsSL https://dsk.slop.cryo.wtf/install | bash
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

## See what each agent added

Coding agents fill disks with builds, worktrees, and scratch files. `dsk` can keep track of which session added
what, so they can clean up after themselves:

```sh
dsk setup                 # adds hooks to the agents on this Mac (--remove takes them out)
dsk agents                # every session, by the space it still holds
dsk session <id>          # where that space is; most agents can leave out the id
```

It works with Claude Code, Codex, Antigravity, and Pi. Codex skips new hooks until you approve them, so open
`codex` and run `/hooks` once. To set up only some agents, name them: `dsk setup claude pi`.

After a command, the agent gets a note if its session has grown a lot:

> dsk: this session's commands added about 2.1 GB of disk space since the last note, mostly 1.9 GB in
> ~/code/app/target. It now holds 6.4 GB, and 103 GB is free. Delete what you created and no longer need;
> `dsk session` lists it.

You choose how much is a lot, and whether it matters while there's plenty of space:

```sh
dsk alerts                            # shows the current setting
dsk alerts --every 5gb                # a note for every 5 GB
dsk alerts --every 1gb --below 20%    # only while less than 20% of the disk is free (or --below 100gb)
dsk alerts --off                      # no notes; --reset goes back to the default
```

By default, that's every 500 MB, or a tenth of what the session already holds if that's more. With less than 5% of
the disk free, it's every 100 MB.

macOS doesn't say which program changed a folder, so `dsk` works it out and tells you how sure it is:

| Counted as | Where the space appeared                                                                     |
| ---------- | -------------------------------------------------------------------------------------------- |
| Its own    | In the session's own scratch folder.                                                         |
| Likely     | In its project while it ran a command, in a folder that command made, or in a cache it fills, like `~/.cargo`. |
| Unsure     | Anywhere else while it ran a command, or where another session was working too.              |

Unsure space isn't part of a session's total, and agents aren't told to delete it. Only reading a folder never
counts, and neither does renaming one. If an agent starts another one, the space goes to the one that did the work.
If a program without hooks writes to a session's project while it runs a command, `dsk` can't tell them apart.

The hooks add about 25 milliseconds to each command, and never approve or block one. If `dsk` is stuck, a command
waits 2.3 seconds at most. The records stay on your Mac for 30 days.

### Who made this folder?

`dsk blame` also covers sessions from before you ran `dsk setup`:

```sh
dsk blame ~/code/app      # which sessions made the files in here
dsk blame                 # the whole disk; takes a minute or so
```

It compares the time each file was put in its folder with the commands in your agents' transcripts. Unpacked and
copied files keep their old dates, but not that one. LIKELY means one session was running a command there at that
moment. MAYBE means it had worked there in the two hours before, or was one of several sessions there. Transcripts
are only read, and nothing leaves your Mac.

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
   which clones belong together. It uses 4 to 12 threads: more while they
   wait for the SSD, fewer when they get in each other's way.
2. A background process keeps every folder's totals in memory and re-reads only the folders that FSEvents
   reports. When it restarts, it loads its saved index and replays the FSEvents journal.
3. Before each answer, it writes a marker file and waits for the event. Events arrive in order, so by then it
   has seen every earlier change.

FSEvents says nothing about a file that's still being written, so `dsk` also checks active folders and files
over 32 MB itself.

Your first command starts the background process, so it has the same access to your files as your terminal. It
uses about 250 MB of memory for 9 million files. Nothing leaves your Mac.

## Limits

- `dsk` covers your Mac's data volume, not external drives.
- When a clone is edited, macOS doesn't say which files its remaining shared blocks belong to. `dsk` counts those
  blocks in ON DISK and leaves them out of FREES. `dsk why` shows how many there are.
- If that clone's twin is deleted later, macOS reports nothing, so FREES can be a few percent off until you run
  `dsk rescan`.

## Uninstall

```sh
dsk setup --remove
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
