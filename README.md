# dsk

`dsk` shows where your Mac's disk space went, and which AI agent used it.

**[Over 4,000x faster than `du`](#full-benchmark)**, tested on 9.4M files.

- **Fast.** `du` reads every file each time you ask. `dsk` reads your disk once, then keeps up with changes.
- **Right about copies.** On APFS, copies can share space. `dsk` counts shared space once, and tells you what you'd
  really get back by deleting a folder.
- **Knows which agent did it.** Claude Code, Codex, OpenCode, Cursor, and [others](#supported-agents) hear how much
  space their session added, so they can clean up after themselves.

```console
$ dsk ~/code
  ON DISK      FREES    DU SAYS
  18.2 GB    17.9 GB    18.2 GB  ~/code/app/target
   6.1 GB     410 MB     9.8 GB  ~/code/app/node_modules
   2.4 GB     2.4 GB     2.4 GB  ~/code/site/.next
  26.7 GB    20.7 GB    30.4 GB  ~/code
```

Look at `node_modules`: `du` says 9.8 GB, but deleting it frees only 410 MB, because pnpm's store still holds the rest.

## Getting started

```sh
curl -fsSL https://dsk.clanking.cryo.wtf/install | bash
dsk          # the first run reads the whole disk, which takes about a minute
dsk setup    # optional: asks which agents to track, and teaches them dsk
```

That's it! `dsk` keeps up with your disk in the background from here on. When there's a new version, `dsk upgrade`
installs it.

Codex asks you to approve new hooks. Open `codex` in a terminal, run `/hooks`, and approve the ones from `dsk`.

<details>
<summary>What gets installed, and building it yourself</summary>

The [install script](site/install.sh) puts one binary in `~/.local/bin`, for Apple Silicon and Intel. It needs no
`sudo`. To build `dsk` yourself, you need [Rust](https://rustup.rs):

```sh
cargo install --git https://github.com/CryogenicPlanet/dsk
```

`dsk` has been tested on macOS 26 on Apple Silicon.

</details>

<details>
<summary>Counting Mail, Messages, and other protected folders</summary>

macOS hides these from your terminal, and so from `dsk`. To count them, give your terminal Full Disk Access in
System Settings → Privacy & Security, then run `dsk stop` and `dsk rescan`. `dsk status` shows how many folders it
couldn't read.

</details>

## Find what's using space

```sh
dsk                       # free space, what grew today, and the biggest folders
dsk ~/code --tree         # nested folders, 3 levels deep (--tree 5 for five)
dsk grow --since 1h       # what grew and shrank in the last hour, swap included
dsk files ~/code          # the largest files
dsk why                   # where every byte is, including what no file scan can see
```

| Column  | Meaning                                                                    |
| ------- | -------------------------------------------------------------------------- |
| ON DISK | The space it really uses. Blocks shared by clones or hardlinks count once. |
| FREES   | What you get back by deleting it.                                          |
| DU SAYS | What `du` would print for it.                                              |

<details>
<summary>More commands and options</summary>

| Command             | What it does                                                         |
| ------------------- | -------------------------------------------------------------------- |
| `dsk ls <folder>`   | Lists the folders inside a folder, largest first. `ls` is optional.  |
| `dsk top <folder>`  | Lists the folders that best explain a total, at any depth.           |
| `dsk status`        | Shows the background process, its memory, and folders it can't read. |
| `dsk rescan`        | Throws the index away and reads the disk again.                      |
| `dsk stop`          | Stops the background process. The next command restarts it.          |

Add `--json` for exact bytes, or `--no-index` to read a folder straight from disk without the background process.

</details>

### Use it as `du`

`dsk setup` offers to add this to your `~/.zshrc`, and then `du` gets its answers from `dsk`:

```sh
alias du='dsk --compatibility'
```

It takes every option of macOS's `du` and prints the same numbers. The index answers `-s`, `-d`, `-h`, `-k`, `-m`, `-g`,
`--si`, `-c`, `-x`, `-H` and `-P`. For anything it can't answer exactly, `dsk` runs the real `du`, which is as slow as ever:
other options such as `-a` and `-I`, other drives, and folders that share a hardlinked file when each gets its own line.
Folders are listed by name, so their order can differ.

Every command explains itself: `dsk files --help` has examples and the fields `--json` prints.

## See which agent used it

Agents fill disks with builds, worktrees, and scratch files, then move on. After `dsk setup`, an agent gets a note
when its session has added a lot:

> dsk: this session's commands added about 2.1 GB of disk space since the last note, mostly 1.9 GB in
> "~/code/app/target". It now holds 6.4 GB, and 103 GB is free. Delete what you created and no longer need;
> `dsk session 5d1f0c2e` lists it.

You can look for yourself, too:

```sh
dsk agents                # every session, by the space it still holds
dsk session <id>          # where that space is
dsk blame ~/code          # which sessions made the files here, even before you ran dsk setup
```

`dsk blame` compares when each file appeared with the commands in the chat logs of Claude Code, Codex, Antigravity, and
Pi. It only reads the logs, and nothing leaves your Mac.

### Supported agents

| `dsk setup` adds      | For                                                                                               |
| --------------------- | ------------------------------------------------------------------------------------------------- |
| Hooks and the skill   | Claude Code, Codex, OpenCode, Cursor, GitHub Copilot CLI, Droid, Antigravity, Pi                   |
| The skill only        | Amp, Augment, Cline, Continue, Crush, Goose, Grok Build, Hermes Agent, Junie, Kilo Code, Kiro, OpenClaw, OpenHands, Qwen Code, Roo Code, Trae, Windsurf |

Agents with hooks get the notes, and show up in `dsk agents`. The rest learn to use `dsk`, but aren't tracked.

<details>
<summary>Choosing when agents get a note</summary>

By default, an agent hears about every 500 MB, or a tenth of what its session already holds if that's more. With less
than 5% of the disk free, it's every 100 MB. To change that:

```sh
dsk alerts                            # shows the current setting
dsk alerts --every 5gb                # a note for every 5 GB
dsk alerts --every 1gb --below 20%    # only while less than 20% of the disk is free (or --below 100gb)
dsk alerts --off                      # no notes; --reset goes back to the default
```

</details>

<details>
<summary>How it knows, and how sure it is</summary>

macOS doesn't say which program changed a folder. `dsk` works it out from what each session was running at the time:

| Counted as | Where the space appeared                                                                                |
| ---------- | ------------------------------------------------------------------------------------------------------- |
| Its own    | In the session's own scratch folder.                                                                    |
| Likely     | In its project while it ran a command, in a folder that command made, or in a cache like `~/.cargo`.    |
| Unsure     | Anywhere else while it ran a command, or where another session was working too.                         |

Unsure space isn't part of a session's total, and agents aren't told to delete it. Reading or renaming a folder never
counts. If one agent starts another, the space goes to the one that did the work.

Note that `dsk` can't tell an agent's command from a program of yours that writes to the same project at the same time.

`dsk blame` has less to go on. LIKELY means one session was running a command there at that moment. MAYBE means it had
worked there in the two hours before, or was one of several. A `*` marks files that count for more than one session.
Check before you delete anything.

</details>

<details>
<summary>What <code>dsk setup</code> adds to your agents</summary>

**A skill.** It tells an agent to reach for `dsk` instead of `du` or `find -size`, and to ask you before it deletes
anything it didn't make. [It's short](src/skill.md), and points to `dsk --help` for the rest. `dsk upgrade` keeps
it up to date.

**Hooks.** They record the space each session adds. They take about 25 milliseconds per command, and never approve or
block one. If `dsk` is busy, a command waits 2.3 seconds at most. `dsk` keeps its records on your Mac for 30 days.

`dsk setup` asks which agents you want. `dsk setup claude pi` sets up the ones you name without asking, and a script that
names none gets all of them. `dsk setup --remove` takes the hooks, the skill
and the `du` alias out again.

</details>

## How fast is it?

On an M4 Max, for a project with 125,000 files:

| Command                                  |   Time |
| ---------------------------------------- | -----: |
| `find -size +100M`                       | 620 ms |
| `du -sh`                                 | 430 ms |
| `dsk --no-index ls`, straight from disk  | 240 ms |
| **`dsk`, just after a file was written** |  18 ms |
| **`dsk`**                                |  11 ms |

The gap grows with the folder. On a whole disk with 9.4 million files, `du` took 3.2 minutes and `dsk` took
45 milliseconds. The [full benchmark](#full-benchmark) is at the bottom.

To race them yourself with [hyperfine](https://github.com/sharkdp/hyperfine), run [`demo.sh`](demo.sh):

```sh
./demo.sh                 # the whole disk, about 7 minutes a race for 9 million files
./demo.sh warm ~/code     # from the index
./demo.sh cold ~/code     # straight from disk
```

## Why not just use du?

Most tools add up file sizes. On APFS that's wrong, because copies can share blocks and files can have holes. Here is
one disk, measured four ways:

| How it's counted                              |   Total |
| --------------------------------------------- | ------: |
| What the files claim, including sparse files  | 1.92 TB |
| What `du` adds up, counting every clone fully |  896 GB |
| **What's on disk, each block once**           |  793 GB |
| The disk itself                               |  995 GB |

You still see what `du` would say, in the DU SAYS column. `dsk` does the same sum itself, and a
test compares the two.

<details>
<summary>How it works</summary>

1. The first scan uses `getattrlistbulk`, which returns the attributes of many files in one call, along with which
   clones belong together. It uses 4 to 12 threads: more while they wait for the SSD, fewer when they get in each
   other's way.
2. A background process keeps every folder's totals in memory and re-reads only the folders that FSEvents reports.
   When it restarts, it loads its saved index and replays the FSEvents journal.
3. Before each answer, it writes a marker file and waits for the event. Events arrive in order, so by then it has seen
   every earlier change.

When a lot of files change at once, macOS can drop events and only say "something changed below here". `dsk` then
reads those folders again in the background. Until it's done, answers that could be affected say so.

FSEvents says nothing about a file that's still being written, so `dsk` also checks active folders and files over
32 MB itself.

Your first command starts the background process, so it has the same access to your files as your terminal. It uses
about 250 MB of memory for 9 million files.

</details>

## Why is there no Linux version?

We looked into it, and it isn't planned. `dsk` leans on three things that macOS gives every program:

| What `dsk` needs                              | macOS             | Linux                                                      |
| --------------------------------------------- | ----------------- | ---------------------------------------------------------- |
| Hearing about changes anywhere on the disk    | FSEvents          | `fanotify`, but only as root. `inotify` needs a watch on every folder. |
| Knowing what changed while it wasn't running  | FSEvents journal  | Nothing, so it would read the whole disk after every restart. |
| Knowing which files share space, and how much | APFS clone IDs    | Nothing to know on ext4. On Btrfs and XFS, it means comparing every file's extents. |

Working out which agent used the space would mostly carry over, but the scanner and everything that keeps the index
current would have to be written again. On ext4, copies don't share space either, so `du` is already right and only
slow. A Linux version would really be a different tool.

## Limits

- `dsk` covers your Mac's data volume, not external drives.
- When a clone is edited, macOS doesn't say which files its remaining shared blocks belong to. `dsk` counts those
  blocks in ON DISK and leaves them out of FREES. `dsk why` shows how many there are.
- If that clone's twin is deleted later, macOS reports nothing, so FREES can be a few percent off until you run
  `dsk rescan`.
- macOS can take back blocks that a new file didn't need without reporting it. `dsk` checks such files again for a day,
  but ON DISK and DU SAYS can be slightly high until then.

## Uninstalling

```sh
dsk setup --remove
dsk stop
rm ~/.local/bin/dsk
rm -r ~/Library/Application\ Support/dsk
```

## Development

```sh
cargo test --release      # runs against real clones, hardlinks, and sparse files
DSK_TRACE=1 dsk daemon    # logs where each answer's time goes
./release.sh              # publishes the version in Cargo.toml
```

`DSK_HOME` moves the index and socket somewhere else, so a development build can run beside the installed one.

## Full benchmark

<details>
<summary>Two whole disks, with 9.4 and 3.2 million files, and how much data dsk keeps</summary>

**9.4 million files:** `PURGE=1 ./demo.sh` on an M4 Max with 48 GB of memory and macOS 26.7.1. Each command ran once,
with macOS's file cache cleared before each one in the cold race.

| Whole disk                                | `find -size +100M` | `du -sh` |        `dsk` | `dsk` against `du` |
| ----------------------------------------- | -----------------: | -------: | -----------: | -----------------: |
| Cold: no index, straight from disk        |            230.8 s |  193.2 s |   **41.2 s** |        4.7x faster |
| Warm: from the index                      |            225.7 s |  192.0 s |  **0.045 s** | about 4,300x faster |
| Right after writing a file                |            219.8 s |  188.3 s |  **0.027 s** | about 6,900x faster |

**3.2 million files:** `RUNS=5 ./demo.sh` on an M1 Pro with 32 GB of memory and macOS 15.8.4. These are averages of 5 runs,
without clearing the cache.

| Whole disk                                | `find -size +100M` | `du -sh` |        `dsk` | `dsk` against `du` |
| ----------------------------------------- | -----------------: | -------: | -----------: | -----------------: |
| Cold: no index, straight from disk        |             80.0 s |   65.4 s |   **13.7 s** |        4.8x faster |
| Warm: from the index                      |             78.9 s |   66.0 s |  **0.018 s** | about 3,600x faster |
| Right after writing a file                |             79.1 s |   66.1 s |  **0.015 s** | about 4,500x faster |

The warm races show how `dsk` normally works: its background process keeps the index current, while `find` and `du` read
the whole disk every time. So the bigger the disk, the bigger the gap.

For the 9.4 million files, in 1.17 million folders, `dsk` keeps:

| What                                      |         Size |
| ----------------------------------------- | -----------: |
| The index, compressed on disk             |        45 MB |
| What each agent session added             |         1 MB |
| Memory, while the background process runs | about 220 MB |

That's about 5 bytes per file. The smaller disk needs 12 MB and about 40 MB of memory. `dsk` stores totals for each folder, and details only for the files that need them, such as
big ones and ones that share space with a copy. It stores names and sizes, never what's in your files, and all of it stays
on your Mac in `~/Library/Application Support/dsk`.

<details>
<summary>Raw output for 9.4 million files</summary>

```text
Whole disk: 9,410,374 files

Cold: no index, straight from disk

Benchmark 1: find (1 run)
  Wall Time  230.759 s
Benchmark 2: du (1 run)
  Wall Time  193.175 s            -16.3%
Benchmark 3: dsk (1 run)
  Wall Time   41.242 s            -82.1%  (5.6x faster)

Warm: from the index

Benchmark 1: find (1 run)
  Wall Time  225.691 s
Benchmark 2: du (1 run)
  Wall Time  192.044 s            -14.9%
Benchmark 3: dsk (1 run)
  Wall Time    0.045 s           -100.0%  (4996.1x faster)

Right after writing a file

Benchmark 1: find (1 run)
  Wall Time  219.813 s
Benchmark 2: du (1 run)
  Wall Time  188.302 s            -14.3%
Benchmark 3: dsk (1 run)
  Wall Time    0.027 s           -100.0%  (7998.8x faster)
```

`hyperfine` compares each command with the first one, `find`.

</details>

</details>

MIT licensed.
