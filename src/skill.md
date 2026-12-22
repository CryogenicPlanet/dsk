---
name: dsk
description: Find what uses disk space on this Mac with the `dsk` CLI, and clean up what this agent session added. Use instead of `du`, `find -size`, `df` or `ncdu` whenever you are about to measure a folder, look for large files, or check free space. Also use when the disk is full or low ("No space left on device", ENOSPC), when asked what takes up space, what grew, or which agent used it, and after a note from dsk about space this session added.
---

<!-- Installed by `dsk setup`, which overwrites this file. `dsk setup --remove` deletes it. -->

# dsk

`dsk` answers from an index that it keeps up to date, so it takes milliseconds where `du` and `find` read every file
again. It also counts APFS clones correctly, which they don't. It only reads: nothing here deletes files.

| Instead of                 | Run                                                     |
| -------------------------- | ------------------------------------------------------- |
| `du -sh DIR`, `du -d 1`    | `dsk DIR`                                               |
| `du -d 3 DIR \| sort -h`   | `dsk DIR --tree` (`--tree 5` goes deeper)               |
| `find DIR -size +100M`     | `dsk files DIR` (files of 32 MB and up, largest first)  |
| `df -h`                    | `dsk` (free space, what grew today, the biggest folders) |

Decide by the FREES column: it's what deleting a folder gives back. ON DISK is the space it uses, and some of that may
be shared with copies elsewhere, so a large `node_modules` can free very little.

`du` is still right for other volumes, such as external drives and mounted disk images. If `dsk` says a sandbox blocks
it, ask to run that command outside the sandbox. `dsk DIR` and `dsk session` work inside one.

## Other questions

```sh
dsk session            # what this session added and has not cleaned up
dsk grow --since 1h    # what grew and shrank; also 10m, 2d, 1w
dsk blame DIR          # which agent sessions made the files in a folder
dsk why                # where every byte of the disk is, for space no folder explains
```

Add `--json` for exact bytes. `dsk --help` has examples and all commands, and `dsk COMMAND --help` explains one command
and its JSON fields. Read those rather than guess.

## Cleaning up

1. Start with `dsk session`. Its first two groups are this session's own: delete what you made and no longer need.
2. The "elsewhere" group may belong to someone else. Leave it alone unless you know that you made it.
3. For anything this session didn't make, show the user the paths and what each one FREES, and ask before you delete.
4. Prefer a tool's own cleanup, such as `cargo clean` or `pnpm store prune`, to deleting its folders.
5. Never delete swap files or the sleep image. If `dsk why` shows a lot of swap, tell the user that a restart clears it.
6. Run `dsk` again and report the free space before and after.
