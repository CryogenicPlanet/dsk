//! What `--help` adds below the options. `-h` leaves it out.
//!
//! Agents read this instead of guessing, so it says what the output means and
//! names the JSON fields. A test checks that every command in it exists.

pub const MAIN: &str = "\
Examples:
  dsk                        Free space, what grew today, and the biggest folders
  dsk ~/code                 Folders inside a folder, largest first (instead of `du -d 1`)
  dsk ~/code --tree          Nested folders, 3 levels deep (--tree 5 for five)
  dsk files ~/code           Largest files (instead of `find -size`)
  dsk grow --since 1h        What grew and shrank in the last hour
  dsk session                What this agent session added and has not cleaned up
  dsk blame ~/code           Which agent sessions made the files in a folder

Instead of du:
  alias du='dsk --compatibility'
  Takes every option of macOS's `du` and prints the same numbers, from the index when it can. What
  the index can't answer exactly, such as -a, -I or another volume, runs the real `du`.

Columns:
  ON DISK   Space it really uses. Blocks shared by clones or hardlinks count once.
  FREES     What you get back by deleting it. Go by this one when cleaning up.
  DU SAYS   What `du` would print for it.
  Sizes are decimal, as in Finder: 1 GB is 1,000,000,000 bytes.

For agents and scripts:
  dsk only reads. It never deletes files, and only `dsk setup` in a terminal asks a question.
  Answers include the changes made before you asked, or say that they are still catching up.
  The first run reads the whole disk, about a minute for a few million files. Until then, a
  question about one folder is answered straight from disk.
  --json prints one object. Sizes are in bytes and times are in Unix seconds.
  Errors go to stderr, with exit code 1, or 2 for a wrong option.
  In a sandbox that blocks the background process, dsk reads the folder you name straight from
  disk, and `session` and `agents` still work. Run the other commands outside the sandbox.

  `dsk <command> --help` has examples and the JSON fields of each command. -h is the short version.
";

pub const LS: &str = "\
`dsk <folder>` does the same.

Examples:
  dsk ls                     The current folder
  dsk ls ~/code -n 50        Up to 50 folders
  dsk ls ~/code --tree 2     Nested, 2 levels deep
  dsk ls ~/code --json | jq '.total.frees'

JSON:
  total, rows[]              Each has path, on_disk, frees, du, logical, files
                             (`logical` is what files claim; `files` is how many there are)
  loose                      Files directly inside the folder
  catching_up                True while many changes are still being read

JSON with --tree:
  root                       Has row (as above) and children[], which are nested the same way
  more, more_on_disk         Folders left out for being small
";

pub const TOP: &str = "\
Goes down past folders whose space is nearly all in one place, so you see
~/code/app/target and not ~, ~/code and ~/code/app too.

Examples:
  dsk top                    The whole disk
  dsk top ~ -n 40            Up to 40 folders in your home folder

JSON: the same as `dsk ls`.
";

pub const GROW: &str = "\
Goes back to when dsk first ran on this computer, to the nearest 5 minutes, or to the hour for changes
more than 2 days ago. The last line says when that was. For the whole disk it also shows what grew
outside your files, such as swap.

Examples:
  dsk grow                   The whole disk, last 24 hours
  dsk grow ~/code -s 10m     One folder, last 10 minutes

JSON:
  net                        Change in bytes; negative means it shrank
  changes[]                  path, bytes
  since, until               The time it covers
  recorded_from              When dsk's history starts
  disk_change                Change in used space on the whole disk, according to APFS
  swap, swap_change          Size of the swap files now, and its change, or null if not recorded
  swap_from                  When dsk began to record swap
";

pub const FILES: &str = "\
Smaller files are not listed. To see where many small files add up, use `dsk <folder> --tree`.

Examples:
  dsk files                  The whole disk
  dsk files ~/code -n 50     Up to 50 files in one folder

JSON:
  rows[]                     path, alloc (space on disk), logical (what the file claims), mtime,
                             shared (true if copies share its blocks, so deleting it may free less),
                             cloud (true if its contents are only in iCloud)
";

pub const SESSION: &str = "\
Needs the hooks from `dsk setup`. Inside Claude Code, Codex, Antigravity, OpenCode and GitHub
Copilot, leave the id out to mean the current session. Other agents get their id in a note when a
session starts.

The answer has three groups:
  In its scratch folder      Certainly its own.
  Likely its own             In its project, in folders its commands named, or in caches its tools use.
  Elsewhere                  Appeared while it ran commands, but may be someone else's. Not in the
                             total. Check before you delete any of it.

Examples:
  dsk session
  dsk session 5d1f0c2e       The start of an id is enough
  dsk session --json | jq -r '.likely_places[].path'

JSON:
  holds                      Still there: certain and likely together
  certain, likely, unsure    The three groups; the largest folders are in certain_places[],
                             likely_places[] and unsure_places[], each with path, bytes
  added                      Everything it ever added, including what is gone again
  freed                      What it freed that no session had added
  id, agent, cwd, started, seen, running
";

pub const AGENTS: &str = "\
Needs the hooks from `dsk setup`. For sessions from before that, use `dsk blame`.

HOLDS is what a session added that is still there. UNSURE appeared elsewhere while it ran
commands, and is not part of HOLDS.

Examples:
  dsk agents -n 5
  dsk agents --json | jq '.sessions[] | {id, agent, cwd, holds}'

JSON:
  sessions[]                 Each as in `dsk session`, and never cut to --limit
";

pub const BLAME: &str = "\
Compares when each file appeared with the commands in the chat logs of Claude Code, Codex,
Antigravity and Pi. It also covers sessions from before `dsk setup`. Nothing leaves this computer.

  LIKELY    One session was running a command there at that moment.
  MAYBE     It had worked there in the two hours before, or was one of several. A * marks files that
            count for other sessions too, so these don't add up.

This is worked out afterwards, so check before you delete anything. Name a folder: the whole
disk can take a minute or more.

Examples:
  dsk blame ~/code/app
  dsk blame ~/code --json | jq '.culprits[] | {agent, title, likely}'

JSON:
  total                      Bytes in the folder
  culprits[]                 id, agent, title, transcript, likely, maybe, shared, places[], first,
                             last; `shared` is the part of maybe that other sessions have too
  sessions                   How many sessions there are, beyond those listed too
  maybe, unknown             Not tied to one session, and made while none was working there
  not_read                   Bytes it did not look at
";

pub const ALERTS: &str = "\
Without options, shows the current setting. By default an agent hears about every 500 MB, or a
tenth of what its session holds if that is more. With under 5% of the disk free, every 100 MB.
Agents should not change this unless their user asks.

Examples:
  dsk alerts --every 5gb
  dsk alerts --every 1gb --below 20%   Only while less than 20% of the disk is free
  dsk alerts --off
  dsk alerts --reset                   Back to the default
";

pub const SETUP: &str = "\
In a terminal, it lists the agents on this computer and asks which to set up. Name them to skip the
question. Scripts aren't asked, and get all of them.

What it adds:
  Hooks     Record the space each session adds, and tell the agent when it is a lot. They never
            approve or block a command. For claude, codex, opencode, cursor, copilot, droid,
            antigravity and pi.
  A skill   Teaches the agent to use dsk instead of `du` and `find -size`, and how to clean up.
            For those, and for amp, augment, cline, continue, crush, goose, grok, hermes, junie,
            kilo, kiro, openclaw, openhands, qwen, roo, trae and windsurf.

In a terminal on macOS it also offers to add an alias to ~/.zshrc that has dsk answer `du`. On Linux
with btrfs, it offers a helper that makes restarts faster.

Everything else in the agents' settings stays as it is. `dsk upgrade` updates the hooks and the
skill too, for the agents that have them. Codex skips new hooks until you approve them: open codex and run /hooks.

Examples:
  dsk setup                  Asks which agents
  dsk setup claude pi        Only these agents, without asking
  dsk setup --update         Refreshes the agents already set up; `dsk upgrade` does this too
  dsk setup --remove         Takes out the hooks, the skill, the alias and the helper
";

pub const UPGRADE: &str = "\
Downloads the latest release from GitHub, checks its SHA-256, and replaces this binary where it is.
Then it restarts the background process, and updates the hooks and the skill of agents that are
already set up. The index and its history stay. dsk looks for new versions only when you run this.

Examples:
  dsk upgrade
  dsk upgrade --check        Only says whether there is a newer version
";

pub const WHY: &str = "\
For when the disk is fuller than its folders explain. Lists APFS volumes, purgeable space, space in
no mounted volume, deleted files that a program still holds open, and folders dsk can't read.

/System/Volumes/VM is swap: memory that macOS moved to disk. A restart clears it. Don't delete the
swap files, because they are in use.

On Linux there are no volumes to list. Compressed files take less than dsk and du say, so on btrfs
the files can add up to more than the filesystem uses.

JSON:
  total, free, free_with_purgeable
  volumes[]                  [mount point, bytes]
  files_on_disk, files_du, files_logical
  hidden                     Used, but not by any file dsk can see
  deleted_but_open[]         command, pid, size, name; quitting the program frees the space
  snapshots, unreadable[], unmounted, double_count_risk
";

pub const STATUS: &str = "\
Shows whether the first scan is done, how many files and folders are indexed, how much memory the
background process uses, and which folders it can't read. To let it read protected ones such as Mail,
give your terminal Full Disk Access, then run `dsk stop` and `dsk rescan`.

On Linux it also says when folders can't be watched for changes, because there are more of them than
fs.inotify.max_user_watches allows. Those are read again when you ask about them.

After a restart, Linux can't tell dsk what it missed. Files edited in place are then found in the
background. On btrfs, `dsk setup --btrfs-helper` makes that exact and immediate.
";
