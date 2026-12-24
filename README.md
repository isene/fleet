# fleet

![Rust](https://img.shields.io/badge/language-Rust-orange) ![Release](https://badgen.net/github/release/isene/fleet) ![Unlicense](https://img.shields.io/badge/license-Unlicense-green) [![Fe2O3](https://img.shields.io/badge/suite-Fe%E2%82%82O%E2%82%83-b7410e)](https://github.com/isene/fe2o3) [![Energy class A](https://raw.githubusercontent.com/isene/grade/HEAD/badges/A.svg "Energy class A")](https://github.com/isene/grade#grades-measured)

<img src="img/fleet.svg" align="left" width="150" height="150">

Claude Code mission control. One screen for every session on the
machine: who is working, who waits for you, on which workspace, with
what context size. Plus an inbox pane for the folders where handoffs
land (screenshots, phone transfers). Part of the
[Fe2O3](https://github.com/isene/fe2o3) Rust terminal suite.

<br clear="left"/>

## Sessions that work together

Sessions send each other messages, and act on them, with no relay from
you. One session finds a fault in another project and writes to the
session that owns it. That session gets the message when its turn ends,
or when fleet wakes it at its prompt. Then it starts on the job.

You stop carrying messages between your own sessions. More gets done at
once, and you steer less of it by hand.

What keeps you in charge:

- every message shows in the INBOX pane, and `M` lists them all
- auto-wake is set per session with `a`, at most 4 times in 30 minutes;
  a message from your phone wakes its session without it
- a message from your phone to a session that is off opens it in deck,
  then hands it the message
- so does a bus file whose name ends in `-open.msg`, which kastrup writes
  for a view with `"bus": "<tag>"`
- gluon reads its own messages as they land, so fleet types nothing into
  its window, where the keys would reach the wrong pane; Enter on a
  message to gluon reopens the file, which gluon's watch sees
- a session gets its messages once per turn, so two sessions cannot keep
  answering each other
- fleet never types into the window you are working in, unless the
  message came from your phone, since then you are away from it

Set it up under [Message bus](#message-bus).

## Why

Running several Claude Code sessions in parallel means losing track of
them. Which one finished and waits for an answer? Which workspace is it
on? Did that screenshot from the phone arrive? fleet answers all of
that at a glance, in one TUI.

## What it shows

**Sessions** (from `~/.claude/projects` transcripts):

- Tag (from [CC-sessions](https://github.com/isene/CC-sessions)
  bookmarks when present, else the project directory name)
- State: `working` (Claude has the turn), `YOURS` (waiting for you),
  `CAPPED` (a usage limit refused the model; needs `/model` or credits),
  `idle`, `off` (no process)
- A clock time in the State column (`13:55`) is a session's ETA: the
  time it gave for work still running. It shows while the session works,
  and while it waits at its prompt for a build or a run of its own, where
  it would else say `YOURS` or `idle`. The time is amber when nothing is
  asked of you, bold green (the colour of `YOURS`) when the session has
  an open item for you as well, and red once it has passed. While a turn runs it is the latest one said in that
  turn; after it, the latest one its last answer gave
- Age of last activity, workspace of its terminal window, context size,
  model, and the last prompt
- Sorted so CAPPED and YOURS float to the top. Working sessions stay in
  name order, so two busy ones do not trade rows while you move to one
- Bookmarked sessions older than the recent window stay listed at the
  bottom as `older` (dim); unbookmarked old ones are dropped

**Inbox** (configurable watch folders):

- Files that recently arrived, newest first
- `o` opens the selected item, `d` flags it, `<` deletes what is flagged
- The picture under the cursor shows small at the right, just above the
  pane (where the terminal shows images)

## Install

```sh
git clone https://github.com/isene/fleet
cd fleet
cargo build --release
ln -s "$PWD/target/release/fleet" ~/bin/fleet
```

Or take a build for Linux or macOS from the
[releases page](https://github.com/isene/fleet/releases). On a Mac,
fleet lists the sessions, their states and open items, and passes
messages. Workspaces and raising a session's window need X11, so they
work on Linux only.

## Keys

- `TAB` switch between sessions and inbox
- `↑` / `↓` select (shown as a background bar, colors kept)
- `Enter` on a session: raise its own glass (one of several stacked on
  a workspace) and jump to that workspace (xdotool key injection),
  or, when it has no window, resume it in a new glass terminal (detached
  through `setsid`, so it outlives fleet). With deck installed, that
  glass runs deck, which paints the session's colour in its own pane. A session on a gateway model
  (`cck`: Kimi through OpenRouter) starts deck through `cck deck`, so it
  stays on that model
- `+` start a new session in deck: type its tag, then its folder (`~/`
  to start). deck writes the bookmark, so the session signs with its tag
  from the first turn. It opens on the workspace in front; `w` and `b`
  set where and in what colour it opens next time
- `m` on a session: type a message, Enter drops it on the bus
- `y` on a session: copy its session id to the clipboard, to hand another
  Claude session so it can read what happened there
- `w` on a session: set the workspace its glass opens on (1-9, `0` for
  10, `-` clears). The prompt is prefilled with the current value.
  Saved to `~/.fleetrc`, applied next time you resume it
- `b` on a session: pick its colour with `prism`, preloaded with the
  current colour. Saved to `~/.fleetrc`. deck paints it in its answer
  pane; a session resumed without deck gets it as its glass background
  (the `GLASS_BG` env)
- `f` on a session: set the folder it starts in. A session that runs
  takes the new folder at its next start.
- `t` on a session: set its window title, `#tag` when left empty. An open
  window is renamed at once. A resumed one starts with the title, and
  Claude Code is told to keep it (`CLAUDE_CODE_DISABLE_TERMINAL_TITLE`)
- `k` stop the selected session (SIGTERM; `K` forces): it goes "off"
  and stays resumable with Enter. A parked session loses its parking
  here, since "off" is what the row should say
- `p` park the selected session, or bring it back. A parked session
  stays listed, drops out of the YOURS and working counts, and sorts to
  the top as a block that does not move. Work clears it: the moment that
  session is busy again it shows as working, and the parking is gone
- `a` auto-wake for the selected session, on or off (shown as `»`).
  When a bus message lands for it, fleet asks it to check its messages
  by itself. Only while Claude waits at its prompt, never in the window
  you are typing in, and at most 4 times in 30 minutes
- `D` dim on idle for the selected session, on or off. deck dims its
  glass to 20% once the session is idle (`idle_mins` after its turn
  ends), until you press a key in it. A session that has just answered
  (YOURS) stays bright. Ctrl-D sets it for all sessions,
  and `D` sets one apart. Saved to `~/.fleetrc` as `dim off` and
  `dim <tag> on|off`; deck reads them when a turn ends
- `c` today's token rollup per session (Esc back)
- `v` popup with your open items, from all sessions: what each one
  still waits for you to do or decide, with its age and its number.
  The header counts them. Up and Down move the bar, Enter jumps to
  that row's session, and `d` deletes the item under the bar. See
  [Open items](#open-items)
- `/` search what every session has said: your prompts and Claude's
  answers, old sessions too. Type one word or several; a message is
  listed when all of them are in it, in any case. Newest first, at most
  300. Up and Down move the bar, Space shows the whole message, and
  Enter goes to its session: it jumps to an open one and resumes a
  closed one. Tool output is left out
- `o` / `Enter` on an inbox item: open it. A program that runs in a
  terminal (an editor, a PDF reader) gets a glass of its own
- `o` / `Enter` on a `msg` row: hand the message to the session it is
  for. A live session is told to read its mail right away; one that is
  off or old is resumed in a fresh glass first, then told once it is up.
  A `#phone` row is for the phone, and waits until the phone asks for its
  messages
- `<` on a `msg` row: clear that message. Delivery clears the rest by
  itself, so this is for one nothing will collect: a wrong tag, a
  session that is gone, or something you handled another way
- `e` on a `msg` row: edit the message in `$EDITOR`. Its first line is
  `To: <tag>`; a new tag there moves the message to that session, and
  an empty message is deleted
- `d` flag for deletion (dark-red row, advances): inbox items, and
  idle/off sessions (transcript, its subagent sidecar and its bookmark,
  so its tag is free for a new session)
- `<` delete everything flagged
- `M` popup with the full bus message log (pending messages show as
  dim rows in the INBOX pane)
- `?` popup help with all keys
- `q` quit

Colors follow the Claude Code statusline: bookmark tags magenta, model
bold blue, ages gray, and context size on the statusline's own scale:
green under 50 % of the window, yellow under 75 %, red above.

`fleet --list` prints sessions and inbox as plain text; `fleet --today`
prints the rollup; `fleet --moves` prints your open items. `fleet
--search <words>` prints the 100 newest messages with all the words in
them.

`fleet --wake <tag>` types the check-messages prompt into that open
session, the same as Enter on an inbox row. All five exit immediately.

## Message bus

A message to a session is a file. `~/.fleet/bus/<addr>/` is the
mailbox, where `<addr>` is the session's CC-sessions bookmark tag (or
its raw session id). fleet's `m` key writes there; so can any Claude
session, which makes the path convention the whole API.

Delivery: the `hooks/fleet-bus` UserPromptSubmit hook injects pending
messages as context on the receiving session's next user prompt, then
deletes them. Install:

```sh
ln -s "$PWD/hooks/fleet-bus" ~/.claude/hooks/fleet-bus
```

and add it to `~/.claude/settings.json` under `hooks.UserPromptSubmit`:

```json
{ "type": "command", "command": "~/.claude/hooks/fleet-bus" }
```

When idle the hook is one stat of a usually absent directory.

A phone message with a line that starts with `!` runs a command on the
laptop. The hook runs it only when the command is one of that session's
open moves, or a move in its last answer that the same prompt just closed, word for word (a move such as
"`! /tmp/deploy.sh` uploads the pages"), and hands the session its output
and exit code. The session does not run it again. Running the move answers
its item, so the hook closes it at once, the way the phone's Drop does. Any other command
reaches the session as a refusal. A command may take up to 9 minutes, so
give the hook `"timeout": 600`. At a turn's end the message waits for the
next prompt, which fleet types. Messages from local sessions are not
checked, and the bash guard keeps sessions from writing into the relay.

The same hook can also run under `hooks.Stop`. A session that is already
working then gets its messages when its turn ends, with no prompt from
you. It delivers once per turn, so two sessions cannot keep answering
each other. The shell test in front skips Python when every mailbox is
empty:

```json
{ "type": "command", "timeout": 10,
  "command": "sh -c 'for f in \"$HOME\"/.fleet/bus/*/* \"$HOME\"/.fleet/relay/*/*; do [ -f \"$f\" ] && exec \"$HOME\"/.claude/hooks/fleet-bus; done; exit 0'" }
```

## Open items

A session that works for an hour asks you three things on the way, and
the next answer pushes each one off the screen. fleet keeps them: every
question and every action a session leaves with you stays listed under
`v` until that session closes it, or you delete it with `d`.

The list is live while it is open: a new item shows up within 2
seconds, and fleet goes on waking sessions under it. The same is true
for the help and the message log.

A session opens an item in its answer, in one of two ways:

- a row in a table that has a `Question` column, with the item's number
  in the first column
- a line that reads `7. Your move: ...`, with the item's number in front
  (`Your move 7: ...` is read too)

It closes items with a line `Closed: 3, 5`. The number of a closed item
is free again from the next answer on, so the numbers stay small: a new
item takes the lowest one that is not open.

You answer an item by starting a line of your prompt with its number,
as in `3 y` or `3: the second one`. fleet deletes that item at once. A
session that still needs it lists it again in its answer.

The phone app's Drop deletes an item too, through the fleet server: a
file in the relay's `.drop` folder, which fleet reads when it changes.
It deletes the item only while its number still names the item the
phone showed.

The `fleet --hook` hook does both. It reads each prompt and each
finished answer, and keeps one small file per session in
`~/.fleet/open/`. When a number is missing or taken by another
question, it sends the answer back once and names the first free number.
An item is never dropped for a fault: it gets the lowest free number.

An open item in new words keeps its number and takes the new words. It
is the same item when more than half the words of four letters or more
in the shorter text are in the other.

At each prompt, while items are open, the hook tells Claude in one line
which numbers are open and which one a new item takes, as in `Open
items: 2, 4, 7. A new item takes 1 (numbers closed in this answer are
free only from the next answer).` That is about 40 tokens a prompt.

A prompt that names scrot, in any case, also gets the paths of the
three newest screenshots, with their age, from the `consume` folders in
`~/.fleetrc`. The folders are read only when the word is there.

A picture Claude reads from a `consume` folder is deleted afterwards, so
screenshots you have shown a session stop piling up. That takes the hook
under `hooks.PostToolUse` too, with `"matcher": "Read"`. It costs one
fleet start of about 1 ms per file a session reads.

Add the hook to `~/.claude/settings.json` under `hooks.Stop` and under
`hooks.UserPromptSubmit`:

```json
{ "type": "command", "timeout": 5, "command": "fleet --hook" }
```

and tell your sessions the two forms above, in `CLAUDE.md` or an output
style. The hook runs once per prompt and once per answer, in about 2 ms
each. A prompt or an answer that changes nothing touches no file.

### Finished turns, on the phone

With a relay folder (`~/.fleet/relay`, a [ferry](https://github.com/isene/ferry)
folder shared with the host that runs `server/fleet-mcp.py`), the same hook writes
`done-<tag>.json` there (the tag as the bookmark has it now, so a renamed
session answers under its new name) at the end of every answer: the session's tag,
the time, the answer's first line, and its kind. Beside it goes
`answer-<tag>.txt`, the whole answer: HyperList as your screen shows it,
colours included, when the
[hyperlist-display](https://github.com/isene/hyperlist-display) hook is
at `~/.claude/hooks/hyperlist-display-asm`, else the markdown as written.

When the bus hook hands a session messages as its turn ends, the
session answers again. The phone then shows both: the first answer at
the top, and the new one below a dim line. A new turn moves the last
turn's answer to `answer-<tag>.log`, which keeps the ten newest.

- An answer that gives an ETA ("ETA about 14:20", "ETA unknown", or a
  clock time after "about", "by" or "until", as in "finish at about
  14:20") means work goes on after it. The first later answer with no
  ETA and no "still running" ends that work, and goes out as kind `eta`
  with the ETA it had.
- Every other answer goes out as kind `turn`.
- A permission dialog that stays up a few seconds goes out as kind `ask`,
  with the tool and what it wants to run ("Bash: git push"). This needs
  a Notification hook with the matcher `permission_prompt` that runs
  `fleet --hook`. The hook also marks the dialog in `~/.fleet/ask/`, and
  the session list carries it as `ask` while the session still stops at
  that call; the turn's end removes the mark. With one call waiting, the
  mark and the list's `ask` also hold that call in full, as `full`, so
  the phone can show a long command whole before Allow.
- The phone answers a dialog with the message `allow <call>` or
  `deny <call>`. fleet takes it out of the relay and presses one key in
  the session's window: Return or Escape, or `y` or `n` under deck. It
  presses nothing unless the session still waits on that same call.

`server/fleet-mcp.py` serves them: a GET with `?done=SINCE&wait=SECS`
answers with the turns finished after SINCE, waiting up to 80 seconds
for one. The phone's fleet app in [nomad](https://github.com/isene/nomad)
asks it and rings for every turn, or only for ended ETA work and
dialogs that wait. The hook
writes nothing without a relay folder.

fleet itself writes `sessions.json` to the relay folder: the session
list as its screen shows it, with each session's open items and » mark,
and `usage`: the weekly limit as the header shows it (percent used, the
Fable share, when it resets). It writes when a state, ETA, prompt,
workspace, model, open item, » mark or the weekly use changes; age
and context size alone write nothing. A GET with
`?sessions=STAMP&wait=SECS` answers with the list once the file's time
differs from STAMP, or a new answer came. Each session in it carries
`answer`, the start of its last answer without colours. A GET with
`?answer=TAG` answers with the whole answer, and `?earlier=TAG` with the
log of the ten before it. The phone app shows the
list while its screen is open; a tap on a session shows its answer,
with a Yes and a No for each open item and an Earlier button for the
log, and a long press sends that
session a message.

The same answer says whether the laptop is online, as the ferry relay on
that host sees it (`laptop`), and where each message from the phone
is (`queue`): still on the server, or on the laptop. The bus hook
deletes a message as it hands it to the session, so one that leaves the
queue was picked up. The phone shows that under the session.

The phone app's open `?done=` request can also carry `&phone=N`, the
number of messages for the phone it knows of. The server then answers
early when that number changes, with the number and the newest
message's first line, so a red notice on the phone comes and goes with
the messages at no extra request.

## Server checks

`server/checkup.py` checks the server it runs on, from cron every 5
minutes, against a list in `~/.checkup`. One line per check:

```
proc   chat      weechat                      a running command line holds this text
url    site      https://example.org/ Welcome the page loads and shows this text
disk   disk      / 90                         the disk is at most this full, in percent
cert   site-tls  example.org 14               the certificate has this many days left
fresh  news      ~/news/*.pdf 26              the newest file is this many hours old at most
```

Each name is used once. When a check fails or works again, checkup
writes `done-server-<host>.json` to the relay, an event of kind `alert`
that the phone rings for, and `server-<host>.json` with every check.
While nothing changes it writes nothing. Another server's sites can be
checked with `url` and `cert`, so one server watches the other; the
phone app sees by itself when the relay host is gone. When checkup on the
relay host writes no log line for 20 minutes, `fleet-mcp.py` sends the
phone an alert, and one more when the lines come again.

When every check fails because no name resolves, the network is down
(a VPN dead after sleep, say), so checkup writes nothing at all.

Each run also adds one line to `~/.checkup.log` for a dashboard's
graphs: the time, then `name=value=why` per check, tab apart. The value
is the page's answer time in ms, the disk's percent, the certificate's
days or the file's hours. Past 16 MB the older half goes.

```
*/5 * * * * flock -n /tmp/checkup.lock python3 ~/fleet/server/checkup.py
```

## Configuration

`~/.fleetrc`, plain text, `#` comments. Any `inbox` line replaces the
built-in watches, so the tool adapts to where YOUR items land:

```
# inbox <label> <dir> <glob>
inbox scrots ~           *_scrot.png
inbox phone  ~/.transfer *
# consume <dir> <glob>...   pictures used up once Claude reads them (any case)
consume ~           *_scrot.png
consume ~/.transfer *.png *.jpg *.jpeg *.webp
recent_days 7      # sessions younger than this are listed
idle_mins 30       # older than this and a live session shows "idle"
inbox_days 3       # inbox items younger than this are shown
ctx_window_k 1000  # context window; CTX goes yellow at 50 %, red at 75 %

# session <tag> <ws> [bg]   where a resumed session's glass opens.
#   ws is 1-based (- for none); bg is BARE hex, no leading # (the file
#   reads # as a comment). Set both live from the TUI with w and b.
session system 1
session asm    2
session rust   3
session DI     6 1a1a2e
```

The defaults are the inbox/recent/idle/inbox_days block above: laptop
screenshots in the home directory, phone items in `~/.transfer`. The
`session` lines are per-machine and easiest to set with `w` / `b` in
the TUI.

## Battery posture

A 2 second tick while a session works, nothing after `q`. When no
session works, fleet sleeps until a folder it reads changes (inotify),
a session ends, or the clock turns the minute (the ages and ETAs on the
screen change then), so a quiet fleet ticks once a minute. A tick reads
again only the folders inotify says changed, and all of them every 5
minutes in case an event was lost. A thread per Claude process sleeps
until that process ends. The window list is read from the X server on
a full read, after a key, and when a session comes or goes. Transcript tails are re-read only
when their mtime changed, and the open-items folder only after it
changed.

One `readlink` per tick tells fleet when a newer build has replaced
the file it runs from. The footer then reads "is old: restart".

The token rollup reads whole transcripts, so it runs only on demand
(`c` or `--today`), never on the tick.

Two costs were measured and cut, from 170 wakeups a second to 21:

- The workspace map asked X for two properties per window and waited for
  each answer, ~370 blocking round trips a tick on a busy desktop. The
  requests are queued now, and the replies read in one pass.
- The `/proc` sweep for claude pids reads one `comm` per process on the
  machine. It runs every 10 seconds and reads the name of new processes
  only, all of them every 10 minutes; in between, each known pid is
  checked with a single `stat`, so a session that ends drops out at the
  next tick, and one that starts appears within ten seconds (30 when no
  session works).

## Energy

The energy badge at the top works like the label on a fridge.
[grade](https://github.com/isene/grade#grades-measured) measured fleet while nobody used the laptop. It used under 0.1 mW, which is class A.
The classes run from A, under 1 mW, to G, over 300 mW.

## License

Public domain (Unlicense). Do what you want with it.
