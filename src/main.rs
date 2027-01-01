//! fleet — Claude Code mission control TUI.
//!
//! One screen for every session on the machine: who is working, who waits
//! for you, on which workspace, plus the inbox folders where handoffs land
//! (laptop scrots in ~, phone items in ~/.transfer; configurable).
//!
//! Battery posture: a 2 s tick while a session works. When none does,
//! fleet sleeps until a folder it reads changes (inotify), or 30 s pass.
//! A tick reads again only the folders inotify says changed (all of
//! them every 30 s), and transcript tails only on mtime change. The X
//! property sweep is queued and read in one round trip rather than two
//! per window, and the /proc sweep runs at most every 10 s and reads the
//! names of new processes only. No daemons, nothing runs after q.

mod config;
mod done;
mod inbox;
mod open;
mod procs;
mod rollup;
mod search;
mod sessions;
mod winmap;

use config::Config;
use crust::style;
use crust::{Crust, Input, Pane, Popup};
use sessions::{Cache, Session, State};
use std::process::{Command, Stdio};
use winmap::WinMap;

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// What a woken session is told to do. The bus hook hands a session its
/// mail on the next user prompt, so a message only ever gets read when
/// someone types into that session.
const WAKE_PROMPT: &str = "Check fleet messages";
/// Widest the SESSION column gets. It is as wide as the longest tag
/// shown; ten cut names like "corporate-int…" and left the tag
/// unreadable, which is the one thing a row is for.
const TAG_W: usize = 18;
/// Selection bar, darker than the rows it sits under, and the header bar,
/// light with black text the way pointer's top row reads.
const BAR_BG: u8 = 236;
const TOP_FG: u8 = 0;
const TOP_BG: u8 = 243;

#[derive(PartialEq, Clone, Copy)]
enum Focus {
    Sessions,
    Inbox,
}

fn fmt_age(s: u64) -> String {
    if s >= 86400 {
        format!("{}d{}h", s / 86400, (s % 86400) / 3600)
    } else if s >= 3600 {
        format!("{}h{}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m", s / 60)
    } else {
        format!("{}s", s)
    }
}

/// What the STATE column says, and whether it is a time already past. A
/// session with an open ETA that is not the user's shows that clock time
/// alone ("13:55"): at work, or waiting at its prompt for work of its own.
fn state_cell(state: State, eta: &str, now: &str) -> (String, bool) {
    let timed = matches!(state, State::Working | State::Waits) && eta.contains(':');
    match (timed, state) {
        (true, _) => (eta.to_string(), done::late(eta, now)),
        // "ETA unknown": work goes on, with no time to show.
        (false, State::Waits) => (State::Working.label().to_string(), false),
        _ => (state.label().to_string(), false),
    }
}

fn state_color(s: State) -> u8 {
    match s {
        State::Capped => 196,
        State::Working | State::Waits => 214, // amber: wait
        State::Yours => 46,   // green: your turn
        State::Idle => 69,    // alive but quiet: blue, never one of the greys
        State::Off => 60,
        State::Older => 240, // darker than off, but never the bar's 236
        State::Parked => 245, // grey, and lighter than older: set aside, not gone
    }
}

/// Truncate without padding: for a row's last column, so the line never
/// reaches pane width (a full-width row wraps and double-spaces the list).
fn clip_end(s: &str, max: usize) -> String {
    if visible_len(s) <= max {
        return s.to_string();
    }
    let mut t = take_cells(s, max.saturating_sub(1));
    t.push('…');
    t
}

/// The first `max` cells of `s`, never cutting a glyph in two.
///
/// Cells, not characters. A thumbs-up is one character and two cells,
/// and counting characters made a row a cell too long: it wrapped, and
/// left a stray block at the start of the line below.
fn take_cells(s: &str, max: usize) -> String {
    let mut walker = crust::WidthWalker::new();
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let add = walker.push(c);
        if w + add > max {
            break;
        }
        w += add;
        out.push(c);
    }
    out
}

/// Selection bar: a background that survives the full resets styled()
/// spans end in, re-armed after every reset the way crust's select_bar
/// re-arms reverse. Foreground colors stay.
fn bg_keep(s: &str, bg: u8) -> String {
    let arm = style::set_bg(bg);
    format!("{}{}{}",
            arm, s.replace(style::RESET, &format!("{}{}", style::RESET, arm)), style::reset_bg())
}

/// The selection bar run out to the right edge, so the whole row reads
/// as one block instead of stopping at the last letter.
fn bg_row(line: &str, cols: u16, bg: u8) -> String {
    let mut s = line.trim_end().to_string();
    pad(&mut s, cols as usize);
    bg_keep(&s, bg)
}

fn clip(s: &str, max: usize) -> String {
    let w = visible_len(s);
    if w <= max {
        let mut t = s.to_string();
        t.push_str(&" ".repeat(max - w));
        return t;
    }
    let mut t = take_cells(s, max.saturating_sub(1));
    t.push('…');
    let short = max.saturating_sub(visible_len(&t));
    t.push_str(&" ".repeat(short));
    t
}

fn main() {
    // The hook of every Claude session: first, and done before anything
    // is loaded, since it runs at each prompt and at the end of each answer.
    if std::env::args().nth(1).as_deref() == Some("--hook") {
        let mut input = String::new();
        let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut input);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut messages = false;
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&input) {
            // After a Read: a picture from a `consume` folder is used up.
            if v["hook_event_name"] == "PostToolUse" {
                if let Some(p) = v["tool_input"]["file_path"].as_str().map(std::path::Path::new) {
                    if Config::load().consumed(p) {
                        let _ = std::fs::remove_file(p);
                    }
                }
                return;
            }
            if v["hook_event_name"] == "Stop" {
                messages = done::answers_messages(&v);
                done::note(&v, now);
            } else if v["notification_type"] == "permission_prompt" {
                done::ask(&v, now);
            }
        }
        if let Some(out) = open::hook_with(&input, now, messages) {
            if out.contains("\"decision\":\"block\"") {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&input) {
                    done::sent_back(&v);
                }
            }
            println!("{}", out);
        }
        return;
    }
    if std::env::args().skip(1).any(|a| a == "-h" || a == "--help") {
        println!("fleet — Claude Code mission control (Fe2O3 suite)");
        println!();
        println!("Usage: fleet [--list | --today | --moves | --search WORDS | --wake TAG | --hook]");
        println!();
        println!("  --list     print sessions and inbox as text and exit");
        println!("  --today    print today's token rollup per session and exit");
        println!("  --moves    print what each session waits for you to do or decide and exit");
        println!("  --search WORDS print what any session said with all the words in it, newest first, and exit");
        println!("  --wake TAG type the check-messages prompt into that open session and exit");
        println!("  --hook     Claude Code hook: keep the session's list of open items");
        println!();
        println!("Sessions with state (working / YOURS / CAPPED / idle / off), workspace and");
        println!("context size, plus the inbox folders where handoffs land.");
        println!("Config: ~/.fleetrc (see README).");
        return;
    }
    if std::env::args().skip(1).any(|a| a == "-v" || a == "--version") {
        println!("fleet {}", VERSION);
        return;
    }

    let mut cfg = Config::load();
    let mut cache = Cache::new();

    if std::env::args().skip(1).any(|a| a == "--today") {
        let rows = rollup::today(&sessions::load_tags());
        let (mut out, mut inp) = (0u64, 0u64);
        for r in &rows {
            println!("{:<12} {:>7}k out  {:>6}k in  {:>4} turns",
                     r.tag, r.out_tokens / 1000, r.in_tokens / 1000, r.turns);
            out += r.out_tokens;
            inp += r.in_tokens;
        }
        println!("{:<12} {:>7}k out  {:>6}k in", "TOTAL", out / 1000, inp / 1000);
        return;
    }

    if std::env::args().skip(1).any(|a| a == "--moves") {
        cache.answered = true; // a session reads this to know what it must close
        let rows = move_rows(&sessions::scan(&cfg, &mut cache));
        if rows.is_empty() {
            println!("no open items");
        }
        for r in rows {
            println!("{}", r);
        }
        return;
    }

    if let Some(i) = std::env::args().position(|a| a == "--search") {
        let query = std::env::args().skip(i + 1).collect::<Vec<_>>().join(" ");
        if query.trim().is_empty() {
            println!("fleet --search WORDS: what any session said with all the words in it");
            return;
        }
        let hits = search::run(&query, 100);
        if hits.is_empty() {
            println!("no session said: {}", query.trim());
        }
        let names = hit_names(&hits, &sessions::scan(&cfg, &mut cache));
        for r in found_rows(&hits, &search::words(&query), &names, 200, now_secs()) {
            println!("{}", crust::strip_ansi(&r).trim_start());
        }
        return;
    }

    if std::env::args().skip(1).any(|a| a == "--list") {
        let wm = WinMap::connect();
        let map = wm.as_ref().map(|w| w.refresh()).unwrap_or_default();
        let scanned = sessions::scan(&cfg, &mut cache);
        let addrs: Vec<String> = scanned.iter()
            .filter(|s| s.tagged)
            .map(|s| s.tag.clone())
            .collect();
        for mut s in scanned {
            s.ws = s.pid.and_then(|p| sessions::window_ancestor(p, &map));
            println!(
                "{:<w$} {:<8} {:>6} ws={} ctx={} {:<8} {}",
                s.tag,
                s.state.label(),
                fmt_age(s.age_secs),
                s.ws.map(|w| (w + 1).to_string()).unwrap_or_else(|| "-".into()),
                s.ctx_k.map(|k| format!("{}k", k)).unwrap_or_else(|| "-".into()),
                s.model,
                s.prompt,
                w = TAG_W
            );
        }
        for i in inbox::scan(&cfg) {
            println!("inbox {:<8} {:>6} {}", i.label, fmt_age(i.age_secs), i.name);
        }
        // Messages still waiting on the bus, the same rows the TUI's
        // INBOX pane shows. Without these, --list looks empty while a
        // message from the phone sits undelivered.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let known: Vec<&str> = addrs.iter().map(String::as_str).collect();
        for l in inbox::pending() {
            let from = if l.from.is_empty() { "?".to_string() } else { l.from.clone() };
            let mark = sender_mark(&from, &known);
            println!("msg   #{}{} → #{}  {:>6}  {}", from, mark, l.dest,
                     fmt_age(now.saturating_sub(l.ts)), l.text);
        }
        return;
    }

    // Wake one open session from a script: type the check-messages
    // prompt into its window, the same as Enter on an inbox row.
    if let Some(i) = std::env::args().position(|a| a == "--wake") {
        let tag = std::env::args().nth(i + 1).unwrap_or_default();
        let Some(wm) = WinMap::connect() else {
            eprintln!("fleet: no X display");
            std::process::exit(1);
        };
        let windows = wm.pid_windows();
        let pid = sessions::scan(&cfg, &mut cache).into_iter()
            .find(|s| s.tag == tag)
            .and_then(|s| s.pid);
        if pid.is_some_and(procs::wakes_itself) {
            inbox::nudge(&tag);
            println!("{} asked to read its messages", tag);
            return;
        }
        let xid = pid.and_then(|pid| sessions::window_ancestor(pid, &windows));
        match xid {
            Some(x) if wm.type_line(x, WAKE_PROMPT) => {
                println!("{} asked to check its messages", tag);
                return;
            }
            Some(_) => eprintln!("fleet: could not type into {}", tag),
            None => eprintln!("fleet: {} has no open window", tag),
        }
        std::process::exit(1);
    }

    Crust::init();
    Crust::set_app_identity("fleet");
    let (mut cols, mut rows) = Crust::terminal_size();
    let wm = WinMap::connect();
    let mut focus = Focus::Sessions;
    let mut sel_s = 0usize;
    let mut sel_i = 0usize;
    // The selected session's transcript path. The list re-sorts on every
    // pass (state rank, then age), so a bare index drifts onto a different
    // session between redraws and Enter then jumps to the wrong one.
    let mut sel_path: Option<std::path::PathBuf> = None;
    let mut marked: Vec<std::path::PathBuf> = Vec::new();
    let mut marked_s: Vec<std::path::PathBuf> = Vec::new();
    let mut flash = String::new();
    let mut rates: (std::time::SystemTime, String, serde_json::Value) =
        (std::time::UNIX_EPOCH, String::new(), serde_json::Value::Null);
    // Files seen in relay/phone: new arrivals are laptop→phone sends,
    // logged here since no hook observes that direction. The baseline
    // pass logs nothing, or every restart would re-log leftovers.
    let mut phone_seen: Option<std::collections::HashSet<String>> = None;
    // When the phone's drop folder last changed, so it is read only then.
    let mut drops_at: Option<std::time::SystemTime> = None;
    // Sessions opened for a message from the phone, and when.
    let mut opened: std::collections::HashMap<String, std::time::Instant> = Default::default();
    let mut rollup_rows: Option<Vec<rollup::Row>> = None;
    let mut msg_to: Option<(String, String)> = None; // (bus address, shown tag)
    let mut msg_buf = String::new();
    // A session to prod, set by Enter on an inbox message:
    // (tag, not before, give up). One that had to be resumed needs a few
    // seconds of Claude Code start-up before it can take a prompt.
    let mut wake: Option<(String, std::time::Instant, std::time::Instant)> = None;
    // Auto-wake bookkeeping: messages already acted on, and when each
    // session was last woken by fleet itself.
    let mut auto_woken: std::collections::HashSet<std::path::PathBuf> = std::collections::HashSet::new();
    let mut auto_times: std::collections::HashMap<String, Vec<std::time::Instant>> = std::collections::HashMap::new();
    // Set once a newer build has replaced the file this fleet runs from.
    let mut old = false;
    // The session list as last sent to the phone, so an unchanged one is
    // not written again.
    let mut published = 0;
    // The popup that is open, if one is. The tick goes on under it.
    let mut over: Option<Over> = None;
    // Wakes the loop when a folder the tick reads changes, and says which.
    let mut watch = crust::Watch::new();
    let mut inbox_cache = inbox::Cache::default();
    let mut full_at: Option<std::time::Instant> = None;
    // The window list, read again only when it may have changed.
    let mut map: std::collections::HashMap<u32, u32> = Default::default();
    let mut map_pids: Vec<u32> = Vec::new();
    let mut keyed = true;
    // The Claude processes a thread waits on, to hear when each ends.
    let mut heard: std::collections::HashSet<u32> = Default::default();
    // A picture from the inbox, shown small at the right above it.
    let mut thumb = Thumb::default();

    loop {
        // The folders that changed since the last tick; only those are
        // read again. Read before the tick reads, so a change made while
        // it reads wakes the next wait. Every 5 minutes, without a watch,
        // or when the kernel lost events, every folder is read again.
        let changed = match watch.as_mut() {
            Some(w) if full_at.is_some_and(|t| t.elapsed().as_secs() < FULL_SECS) => w.changed(),
            Some(w) => { w.drain(); None }
            None => None,
        };
        let full = changed.is_none();
        if full {
            full_at = Some(std::time::Instant::now());
        }
        cache.changed = config::Changed(changed);
        // A new folder shows as a change in the folder above it.
        if let Some(w) = watch.as_mut() {
            let h = config::home();
            if [".claude/projects", ".fleet/bus", ".fleet/relay"].iter().any(|r| cache.changed.has(&h.join(r))) {
                watch_all(w, &cfg);
            }
        }
        old = old || rebuilt();
        let mut sess = sessions::scan(&cfg, &mut cache);
        // The window list costs the X server two replies per window, so it
        // is read on a full read, after a key, or when a session came or
        // went. Enter asks the X server again before it jumps.
        let mut pids: Vec<u32> = sess.iter().filter_map(|s| s.pid).collect();
        pids.sort_unstable();
        if full || keyed || pids != map_pids {
            map = wm.as_ref().map(|w| w.refresh()).unwrap_or_default();
            hear_exits(&pids, &mut heard, &done::eta_dir().join(".ended"));
            map_pids = pids;
        }
        for s in &mut sess {
            s.ws = s.pid.and_then(|p| sessions::window_ancestor(p, &map));
        }
        open::phone_drops(&sess, &mut drops_at);
        // Parking is for quiet sessions. One that has started working
        // again says so, and the flag goes with it. One the user has ended
        // drops it too, the same as a session stopped with `k`.
        if !cfg.parked.is_empty() {
            let drop: Vec<String> = cfg.parked.iter()
                .filter(|t| {
                    let mine = || sess.iter().filter(|s| &s.tag == *t);
                    mine().any(|s| s.state == State::Working)
                        || (mine().next().is_some()
                            && mine().all(|s| matches!(s.state, State::Off | State::Older)))
                })
                .cloned()
                .collect();
            if !drop.is_empty() {
                for t in drop {
                    cfg.parked.remove(&t);
                }
                config::write_parked(&cfg.parked);
            }
        }
        refresh_rates(&mut rates);
        done::publish(&sess, &cfg.autowake, &rates.2, now_secs(), &mut published);
        let items = inbox::scan_in(&cfg, &mut inbox_cache, &cache.changed);
        let pdir = config::home().join(".fleet/relay/phone");
        if phone_seen.is_none() || cache.changed.has(&pdir) {
        let names: Vec<String> = std::fs::read_dir(&pdir)
            .map(|it| {
                it.flatten()
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default();
        match &mut phone_seen {
            None => phone_seen = Some(names.into_iter().collect()),
            Some(seen) => {
                for n in names {
                    if seen.insert(n.clone()) {
                        if let Ok(t) = std::fs::read_to_string(pdir.join(&n)) {
                            log_append("phone", &t);
                        }
                    }
                }
            }
        }
        }
        let mut logs = inbox::pending_in(&mut inbox_cache, &cache.changed);
        // The phone's Allow or Deny on a permission dialog presses one key
        // in that session's window, and only while the same call still
        // waits there. The message is used up here either way, so the
        // session never reads it, and a late answer presses nothing.
        let relay = config::home().join(".fleet/relay");
        logs.retain(|e| {
            let Some(path) = e.path.as_deref() else { return true };
            if !path.starts_with(&relay) || !inbox::from_phone(path) {
                return true;
            }
            let Some((allow, call)) = dialog_answer(&e.text) else { return true };
            let _ = std::fs::remove_file(path);
            let s = sess.iter().find(|s| s.tag.eq_ignore_ascii_case(&e.dest));
            let waits = s.is_some_and(|s| s.ask.as_ref().is_some_and(|(c, _)| !c.is_empty() && c == call));
            // gluon's own sessions read keys in whatever pane has them.
            let pid = s.and_then(|s| s.pid).filter(|p| waits && !procs::wakes_itself(*p));
            let done = pid.zip(wm.as_ref()).is_some_and(|(pid, c)| {
                sessions::window_ancestor(pid, &c.pid_windows())
                    .is_some_and(|x| c.type_key(x, dialog_key(allow, procs::under_deck(pid))))
            });
            let word = if allow { "allowed" } else { "denied" };
            flash = if done {
                log_append(&e.dest, &format!("{} from the phone: {}", word, call));
                format!("{} {} from the phone", e.dest, word)
            } else {
                format!("{}: the phone's answer found no dialog waiting", e.dest)
            };
            false
        });
        // A message from the phone to a session that is off opens it, as
        // Enter would; the wake below hands it the message once Claude
        // waits at its prompt.
        for s in phone_opens(&logs, &sess, &relay, &mut opened, std::time::Instant::now()) {
            flash = format!("{} for a message from the phone", resurrect(wm.as_ref(), s, cfg.session_prefs.get(&s.tag)));
        }
        // Keep a flag as long as its file is still an inbox item or a
        // pending message; a delivered message drops its flag with it.
        marked.retain(|p| {
            items.iter().any(|i| &i.path == p)
                || logs.iter().any(|e| e.path.as_deref() == Some(p.as_path()))
        });
        // A flagged session that comes alive again is unflagged.
        marked_s.retain(|p| sess.iter().any(|s| {
            &s.path == p
                && matches!(s.state, State::Idle | State::Off | State::Older)
        }));
        // Follow the selected session to its new row. Gone (or nothing
        // selected yet) falls back to the index, clamped below.
        if let Some(p) = &sel_path {
            if let Some(i) = sess.iter().position(|s| &s.path == p) {
                sel_s = i;
            }
        }
        sel_s = sel_s.min(sess.len().saturating_sub(1));
        sel_i = sel_i.min((items.len() + logs.len()).saturating_sub(1));
        if items.is_empty() && logs.is_empty() && focus == Focus::Inbox {
            focus = Focus::Sessions;   // the last item vanished under us
        }

        // Auto-wake: a session marked with `a` is asked to check its
        // messages the moment one lands, with nobody pressing Enter. It
        // rides on the pending list this tick already built, so it adds
        // no polling. The guards: Claude must sit at its prompt (never
        // mid-turn, never on a permission dialog), the window must not
        // have the keyboard (you may be typing there), each message wakes
        // once, and a session gets at most 4 wakes in 30 minutes, so two
        // sessions cannot answer each other without end.
        //
        // A message from the phone wakes its session, marked or not, since
        // you wrote it away from the laptop: it skips the window check and
        // the 4 in 30 minutes, which stop sessions, not you. A file that
        // ends in -open.msg (kastrup) wakes its session marked or not too,
        // and skips the window check in a window fleet just opened for it.
        auto_woken.retain(|p| logs.iter().any(|e| e.path.as_deref() == Some(p.as_path())));
        if wake.is_none() {
            let now_i = std::time::Instant::now();
            let half_hour = std::time::Duration::from_secs(1800);
            for e in &logs {
                let Some(path) = &e.path else { continue };
                let phone = inbox::from_phone(path);
                let open = inbox::opens(path);
                if !(phone || open || cfg.autowake.contains(&e.dest)) || auto_woken.contains(path) {
                    continue;
                }
                let Some(s) = sess.iter().find(|s| s.tag.eq_ignore_ascii_case(&e.dest)) else { continue };
                let (Some(pid), Some(c)) = (s.pid, wm.as_ref()) else { continue };
                if !s.at_prompt || matches!(s.state, State::Working | State::Capped) {
                    continue;
                }
                let Some(xid) = sessions::window_ancestor(pid, &c.pid_windows()) else { continue };
                let fresh = open && opened.get(&e.dest).is_some_and(|t| now_i.duration_since(*t).as_secs() < 120);
                if !phone && !fresh && c.active_window() == Some(xid) {
                    continue;   // you are in that window; try again next tick
                }
                let times = auto_times.entry(e.dest.clone()).or_default();
                times.retain(|t| now_i.duration_since(*t) < half_hour);
                if !phone && times.len() >= 4 {
                    flash = format!("{} auto-wake paused: 4 in 30 min", e.dest);
                    auto_woken.insert(path.clone());
                    continue;
                }
                if !phone {
                    times.push(now_i);
                }
                auto_woken.insert(path.clone());
                // The session's own tag: the folder may spell it in another case.
                wake = Some((s.tag.clone(), now_i, now_i + std::time::Duration::from_secs(30)));
                break;
            }
        }

        // Type the prompt into a woken session once it has a window and
        // has had time to start. The X client list is only walked while a
        // wake is pending, so an idle fleet keeps doing nothing.
        if let Some((tag, not_before, give_up)) = wake.clone() {
            let now_i = std::time::Instant::now();
            if now_i >= not_before {
                // gluon reads its messages as they land; keys typed into
                // its window would go to whatever pane has them. A message
                // already waiting is reopened, which its watch sees.
                let pid = sess.iter().find(|s| s.tag == tag).and_then(|s| s.pid);
                let own = pid.is_some_and(procs::wakes_itself);
                let xid = pid.filter(|_| !own)
                    .and_then(|pid| wm.as_ref()
                        .and_then(|c| sessions::window_ancestor(pid, &c.pid_windows())));
                if own {
                    inbox::nudge(&tag);
                    flash = format!("{} asked to read its messages", tag);
                    wake = None;
                } else if let Some(x) = xid {
                    wm.as_ref().map(|c| c.type_line(x, WAKE_PROMPT));
                    flash = format!("{} asked to check its messages", tag);
                    wake = None;
                } else if now_i >= give_up {
                    flash = format!("{} never came up", tag);
                    wake = None;
                }
            }
        }

        let body = rows.saturating_sub(2) as usize;
        let inbox_h = (items.len() + logs.len() + 2).clamp(3, (body / 3).max(3));
        let sess_h = body.saturating_sub(inbox_h);

        // An open popup owns the screen: the panes under it are not
        // painted, and the open list paints itself only when it changed.
        if let Some(Over::Moves(m)) = &mut over {
            if !m.draw(&sess) {
                over = None;
                unpaint();
            }
        }
        if let Some(Over::Found(f)) = &mut over {
            f.draw();
        }
        if over.is_none() {
            draw_header(cols, &sess, &items, &rates.1);
            if let Some(rows_r) = &rollup_rows {
                draw_rollup(cols, 2, body as u16, rows_r);
            } else {
                draw_sessions(cols, 2, sess_h as u16, &sess,
                              focus == Focus::Sessions, sel_s, &marked_s,
                              cfg.ctx_window_k, &cfg.autowake);
                // The addresses the bus can actually deliver to: the tags of
                // bookmarked sessions. A message signed with anything else
                // carries a return address that leads nowhere.
                let addrs: Vec<&str> = sess.iter()
                    .filter(|s| s.tagged)
                    .map(|s| s.tag.as_str())
                    .collect();
                draw_inbox(cols, 2 + sess_h as u16, inbox_h as u16, &items,
                           focus == Focus::Inbox, sel_i, &marked, &logs, &addrs);
            }
            draw_footer(cols, rows, focus, &flash,
                        rollup_rows.is_some(), &msg_to, &msg_buf, old);
        }
        // A picture shows only while the inbox cursor is on it. Glass
        // draws a picture over everything, so it goes while a popup or
        // the rollup is up.
        let pick = (over.is_none() && rollup_rows.is_none() && focus == Focus::Inbox)
            .then(|| thumb_pick(&items, sel_i)).flatten();
        thumb.set(pick, cols, 1 + sess_h as u16);

        // A working session changes from second to second, and a wake
        // waits to be typed: look every 2 s. A quiet fleet sleeps until a
        // watched folder changes, a session ends, or the clock turns the
        // minute, when the ages and the ETAs on the screen change.
        let busy = watch.is_none() || wake.is_some()
            || sess.iter().any(|s| s.state == State::Working);
        let key = if busy {
            Input::without_wake(|| Input::getchr(Some(2)))
        } else {
            Input::getchr(Some(61 - now_secs() % 60))
        };
        let key = key.filter(|k| k != "WATCH");
        keyed = key.is_some();
        if key.is_some() {
            unpaint();
        }
        let k = key.as_deref();
        flash.clear();

        // An open popup takes every key. A resize closes it: its place
        // and size were worked out for the old screen.
        if let Some(o) = &mut over {
            let step = match k {
                None => Step::Stay,
                Some("RESIZE") => Step::Close,
                Some(k) => o.key(k, &sess),
            };
            match step {
                Step::Stay => {}
                Step::Close => over = None,
                Step::Jump(i) => {
                    over = None;
                    if let Some(s) = sess.get(i) {
                        sel_s = i;
                        sel_path = Some(s.path.clone());
                        focus = Focus::Sessions;
                        flash = enter_session(wm.as_ref(), s, cfg.session_prefs.get(&s.tag));
                    }
                }
                Step::Open(path) => {
                    over = None;
                    if let Some(i) = sess.iter().position(|s| s.path == path) {
                        let s = &sess[i];
                        sel_s = i;
                        sel_path = Some(s.path.clone());
                        focus = Focus::Sessions;
                        flash = enter_session(wm.as_ref(), s, cfg.session_prefs.get(&s.tag));
                    } else if let Some(mut s) = sessions::stray(&path, &sessions::load_tags()) {
                        // Not in the list, yet a claude may still sit on
                        // it. A second one on the same transcript is the
                        // duplicate session of 2026-09-21.
                        s.pid = sessions::pid_of(&s.id);
                        s.ws = s.pid.and_then(|p| sessions::window_ancestor(p, &map));
                        flash = enter_session(wm.as_ref(), &s, cfg.session_prefs.get(&s.tag));
                    }
                }
            }
            if k != Some("RESIZE") {
                continue;
            }
        }

        // Message-input mode captures every keystroke until Enter or Esc.
        if let Some((addr, tag)) = msg_to.clone() {
            match k {
                Some("ENTER") => {
                    if !msg_buf.trim().is_empty() {
                        flash = match send_msg(&addr, msg_buf.trim()) {
                            Ok(()) => format!("sent to {}", tag),
                            Err(e) => format!("send failed: {}", e),
                        };
                    }
                    msg_to = None;
                    msg_buf.clear();
                }
                Some("ESC") => {
                    msg_to = None;
                    msg_buf.clear();
                }
                Some("BACK") => {
                    msg_buf.pop();
                }
                Some(s) if s.chars().count() == 1 => msg_buf.push_str(s),
                _ => {}
            }
            continue;
        }

        if rollup_rows.is_some() {
            match k {
                Some("ESC") | Some("c") | Some("q") | Some("Q") => rollup_rows = None,
                _ => {}
            }
            continue;
        }


        match k {
            Some("q") | Some("Q") => break,
            Some("TAB") => {
                // No landing an empty inbox: the selection bar needs a row.
                if focus == Focus::Sessions && !(items.is_empty() && logs.is_empty()) {
                    focus = Focus::Inbox;
                } else {
                    focus = Focus::Sessions;
                }
            }
            Some("UP") => match focus {
                Focus::Sessions => sel_s = sel_s.saturating_sub(1),
                Focus::Inbox => sel_i = sel_i.saturating_sub(1),
            },
            Some("DOWN") => match focus {
                Focus::Sessions => {
                    if sel_s + 1 < sess.len() {
                        sel_s += 1;
                    }
                }
                Focus::Inbox => {
                    if sel_i + 1 < items.len() + logs.len() {
                        sel_i += 1;
                    }
                }
            },
            Some("ENTER") | Some("o") => match focus {
                Focus::Sessions => {
                    if let Some(s) = sess.get(sel_s) {
                        flash = enter_session(wm.as_ref(), s, cfg.session_prefs.get(&s.tag));
                    }
                }
                Focus::Inbox => {
                    if let Some(i) = items.get(sel_i) {
                        flash = open_file(&i.path, &i.name);
                    } else if let Some(e) = logs.get(sel_i - items.len()) {
                        // A message row: hand it to the session it is for.
                        // A live one is prodded now; one that is off or old
                        // is resumed first, then prodded when its window is
                        // up (the wake block at the top of the loop).
                        let dest = e.dest.clone();
                        let now_i = std::time::Instant::now();
                        let secs = std::time::Duration::from_secs;
                        match sess.iter().find(|s| s.tag == dest) {
                            // The phone is no session: the server hands it
                            // the file when its Claude app asks for messages.
                            _ if dest == "phone" => {
                                flash = "for the phone: it waits until the phone asks for its fleet messages".into();
                            }
                            Some(s) if s.ws.is_some() => {
                                wake = Some((dest, now_i, now_i + secs(30)));
                            }
                            Some(s) => {
                                flash = resurrect(wm.as_ref(), s, cfg.session_prefs.get(&s.tag));
                                wake = Some((dest, now_i + secs(8), now_i + secs(90)));
                            }
                            None => flash = format!("no session tagged {}", dest),
                        }
                    }
                }
            },
            Some("k") | Some("K") if focus == Focus::Sessions => {
                if let Some(s) = sess.get(sel_s) {
                    flash = match s.pid {
                        Some(pid) => {
                            let hard = k == Some("K");
                            let sig = if hard { libc::SIGKILL } else { libc::SIGTERM };
                            if unsafe { libc::kill(pid as i32, sig) } == 0 {
                                // A stopped session is off, and off is what
                                // the row should say. Parking is for a live
                                // one you are choosing to ignore.
                                if cfg.parked.remove(&s.tag) {
                                    config::write_parked(&cfg.parked);
                                }
                                format!("stopped {} (SIG{})", s.tag,
                                        if hard { "KILL" } else { "TERM" })
                            } else {
                                format!("kill {} failed", s.tag)
                            }
                        }
                        None => format!("{} is already off", s.tag),
                    };
                }
            }
            Some("d") if focus == Focus::Sessions => {
                if let Some(s) = sess.get(sel_s) {
                    if matches!(s.state, State::Idle | State::Off | State::Older) {
                        if let Some(pos) = marked_s.iter().position(|p| p == &s.path) {
                            marked_s.remove(pos);
                        } else {
                            marked_s.push(s.path.clone());
                        }
                        if sel_s + 1 < sess.len() {
                            sel_s += 1;
                        }
                    } else {
                        flash = "only idle or off sessions can be flagged".into();
                    }
                }
            }
            Some("e") if focus == Focus::Inbox => {
                // A pending message in the editor, with its To line on top:
                // a new tag there moves it, an empty message deletes it.
                if let Some(e) = sel_i.checked_sub(items.len()).and_then(|i| logs.get(i)) {
                    if let Some(path) = e.path.clone() {
                        let file = std::env::temp_dir().join(format!("fleet-msg-{}.txt", std::process::id()));
                        let whole = std::fs::read_to_string(&path).unwrap_or_default();
                        if !whole.is_empty() && std::fs::write(&file, inbox::edit_text(&e.dest, &whole)).is_ok() {
                            let editor = std::env::var("EDITOR").unwrap_or_else(|_| "scribe".into());
                            thumb.hide();
                            Crust::cleanup();
                            let _ = Command::new("sh").arg("-c").arg(format!("{editor} \"$1\"")).arg("sh").arg(&file).status();
                            Crust::init();
                            Crust::set_app_identity("fleet");
                            Crust::clear_screen();
                            (cols, rows) = Crust::terminal_size();
                            let edited = std::fs::read_to_string(&file).unwrap_or_default();
                            let _ = std::fs::remove_file(&file);
                            let (to, said) = inbox::save_edit(&path, &edited);
                            flash = match to {
                                Some(t) if !sess.iter().any(|s| s.tag == t) => format!("{said}, but no session has that tag"),
                                _ => said,
                            };
                        }
                    }
                }
            }
            Some("d") if focus == Focus::Inbox => {
                // Flag whichever row is under the cursor: an inbox file,
                // or a pending message below them. `<` then deletes it.
                let path = if sel_i < items.len() {
                    items.get(sel_i).map(|i| i.path.clone())
                } else {
                    logs.get(sel_i - items.len())
                        .and_then(|e| e.path.clone())
                };
                if let Some(p) = path {
                    if let Some(pos) = marked.iter().position(|m| m == &p) {
                        marked.remove(pos);
                    } else {
                        marked.push(p);
                    }
                    if sel_i + 1 < items.len() + logs.len() {
                        sel_i += 1; // flag-and-advance, pointer style
                    }
                }
            }
            Some("<") => {
                if marked.is_empty() && marked_s.is_empty() {
                    flash = "nothing flagged for deletion (press d to flag)".into();
                } else {
                    let mut nf = 0;
                    for p in &marked {
                        if std::fs::remove_file(p).is_ok() {
                            nf += 1;
                        }
                    }
                    let mut ns = 0;
                    for p in &marked_s {
                        if std::fs::remove_file(p).is_ok() {
                            ns += 1;
                        }
                        if let Some(id) = p.file_stem() {
                            open::forget(&id.to_string_lossy());
                            sessions::drop_bookmark(&id.to_string_lossy());
                        }
                        let side = p.with_extension(""); // subagent sidecar dir
                        if side.is_dir() {
                            let _ = std::fs::remove_dir_all(&side);
                        }
                    }
                    marked.clear();
                    marked_s.clear();
                    flash = format!("deleted {} file(s), {} session(s)", nf, ns);
                }
            }
            Some("m") if focus == Focus::Sessions => {
                if let Some(s) = sess.get(sel_s) {
                    // A bookmark tag is the stable address (it follows the
                    // session across id changes); a raw id is the fallback.
                    let addr = if s.tagged { s.tag.clone() } else { s.id.clone() };
                    msg_to = Some((addr, s.tag.clone()));
                    msg_buf.clear();
                }
            }
            Some("a") if focus == Focus::Sessions => {
                // Auto-wake on or off for this session. Only a bookmarked
                // session has a bus address to be woken for.
                if let Some(s) = sess.get(sel_s) {
                    let tag = s.tag.clone();
                    flash = if !s.tagged {
                        format!("{} has no bookmark, so no mailbox", tag)
                    } else if cfg.autowake.remove(&tag) {
                        format!("{} auto-wake off", tag)
                    } else {
                        cfg.autowake.insert(tag.clone());
                        format!("{} auto-wake on", tag)
                    };
                    config::write_autowake(&cfg.autowake);
                }
            }
            Some("D") if focus == Focus::Sessions => {
                // Dim on idle for this session: deck dims its glass to 20%
                // once the session is idle, so the busy ones stand out.
                // Pressed again it goes back to what Ctrl-D sets for all.
                if let Some(s) = sess.get(sel_s) {
                    let tag = s.tag.clone();
                    let on = !cfg.dim_tags.get(&tag).copied().unwrap_or(cfg.dim);
                    flash = if !s.tagged {
                        format!("{} has no bookmark, so only Ctrl-D sets it", tag)
                    } else {
                        if on == cfg.dim {
                            cfg.dim_tags.remove(&tag);
                        } else {
                            cfg.dim_tags.insert(tag.clone(), on);
                        }
                        config::write_dim(cfg.dim, &cfg.dim_tags);
                        format!("{} dims on idle: {}", tag, if on { "on" } else { "off" })
                    };
                }
            }
            Some("C-D") => {
                cfg.dim = !cfg.dim;
                config::write_dim(cfg.dim, &cfg.dim_tags);
                let apart = cfg.dim_tags.values().filter(|on| **on != cfg.dim).count();
                flash = format!("dim on idle {} for all sessions ({} set apart with D)",
                                if cfg.dim { "on" } else { "off" }, apart);
            }
            Some("p") if focus == Focus::Sessions => {
                // Park a session, or wake it from parking. A parked one
                // stays in the list, out of the counts and up at the top,
                // until it works again.
                if let Some(s) = sess.get(sel_s) {
                    let tag = s.tag.clone();
                    flash = if cfg.parked.remove(&tag) {
                        format!("{} is back in the list", tag)
                    } else {
                        cfg.parked.insert(tag.clone());
                        format!("{} parked", tag)
                    };
                    config::write_parked(&cfg.parked);
                }
            }
            Some("y") if focus == Focus::Sessions => {
                // Copy the session id, to hand another CC session so it
                // can read this one's transcript ("what happened in ...").
                if let Some(s) = sess.get(sel_s) {
                    crust::clipboard_copy(&s.id, "clipboard");
                    flash = format!("copied {} ({})", s.id, s.tag);
                }
            }
            Some("w") if focus == Focus::Sessions => {
                // Set the workspace this session's glass opens on. The
                // prompt is prefilled with the current value.
                if let Some(s) = sess.get(sel_s) {
                    let tag = s.tag.clone();
                    let mut pref =
                        cfg.session_prefs.get(&tag).cloned().unwrap_or_default();
                    let init = pref.ws.map(|w| (w + 1).to_string()).unwrap_or_default();
                    let mut p = Pane::new(1, rows, cols, 1, 231, 236);
                    let ans = p.ask_or_cancel(
                        &format!("workspace for {} (1-9, 0=10, - none): ", tag), &init);
                    if let Some(a) = ans {
                        let a = a.trim();
                        let ok = if a == "-" || a.is_empty() {
                            pref.ws = None;
                            true
                        } else if let Ok(n) = a.parse::<u32>() {
                            if n == 0 {
                                pref.ws = Some(9); // 0 = workspace 10
                                true
                            } else if (1..=10).contains(&n) {
                                pref.ws = Some(n - 1);
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        if ok {
                            config::write_session_pref(&tag, &pref);
                            cfg = Config::load();
                            flash = match pref.ws {
                                Some(w) => format!("{} opens on ws {}", tag, w + 1),
                                None => format!("{}: workspace cleared", tag),
                            };
                        } else {
                            flash = "workspace must be 1-10 (0=10, or -)".into();
                        }
                    }
                }
            }
            Some("f") if focus == Focus::Sessions => {
                // The folder the session starts in, read at its next start.
                if let Some(s) = sess.get(sel_s) {
                    let home = std::env::var("HOME").unwrap_or_default();
                    let now = sessions::bookmark_path(&s.id);
                    let init = match now.strip_prefix(&home) {
                        Some(rest) if !home.is_empty() => format!("~{}", rest),
                        _ => now,
                    };
                    let mut p = Pane::new(1, rows, cols, 1, 231, 236);
                    if let Some(dir) = p.ask_or_cancel(&format!(" start folder for {}: ", s.tag), &init) {
                        flash = set_folder(s, &dir);
                    }
                }
            }
            Some("t") if focus == Focus::Sessions => {
                // The window title, prefilled with what it carries now.
                // Empty goes back to #tag. A live window is renamed at once.
                if let Some(s) = sess.get(sel_s) {
                    let tag = s.tag.clone();
                    let mut pref = cfg.session_prefs.get(&tag).cloned().unwrap_or_default();
                    let init = session_title(s, Some(&pref)).unwrap_or_default();
                    let mut p = Pane::new(1, rows, cols, 1, 231, 236);
                    if let Some(a) = p.ask_or_cancel(&format!("title for {} (empty = #{}): ", tag, tag), &init) {
                        let a = a.trim().to_string();
                        pref.title = if a.is_empty() || a == format!("#{}", tag) { None } else { Some(a) };
                        config::write_session_pref(&tag, &pref);
                        cfg = Config::load();
                        let now = session_title(s, cfg.session_prefs.get(&tag));
                        if let (Some(wmc), Some(pid), Some(t)) = (wm.as_ref(), s.pid, &now) {
                            if let Some(xid) = sessions::window_ancestor(pid, &wmc.pid_windows()) {
                                wmc.set_title(xid, t);
                            }
                        }
                        flash = format!("{} titled {}", tag, now.unwrap_or_default());
                    }
                }
            }
            Some("b") if focus == Focus::Sessions => {
                // Pick this session's glass background with prism. prism
                // writes the hex to --out so its TUI keeps the terminal.
                if let Some(s) = sess.get(sel_s) {
                    let tag = s.tag.clone();
                    let out = std::env::temp_dir()
                        .join(format!("fleet-prism-{}", std::process::id()));
                    // Preload prism with the current colour so it shows
                    // what is already set.
                    let cur_bg = cfg.session_prefs.get(&tag).and_then(|pf| pf.bg.clone());
                    let mut args = vec![
                        "--pick".to_string(),
                        "--hex".to_string(),
                        format!("--out={}", out.display()),
                    ];
                    if let Some(b) = &cur_bg {
                        args.push(format!("#{}", b));
                    }
                    thumb.hide();
                    Crust::cleanup();
                    let _ = Command::new("prism").args(&args).status();
                    Crust::init();
                    Crust::set_app_identity("fleet");
                    Crust::clear_screen();
                    let (c, r) = Crust::terminal_size();
                    cols = c;
                    rows = r;
                    // prism writes "fg=#RRGGBB\nbg=#RRGGBB"; the picked
                    // colour is the fg slot.
                    let hex = std::fs::read_to_string(&out)
                        .ok()
                        .and_then(|s| {
                            s.lines()
                                .find_map(|l| l.strip_prefix("fg="))
                                .map(|h| h.trim().trim_start_matches('#').to_lowercase())
                        })
                        .filter(|s| s.len() == 6 && s.chars().all(|c| c.is_ascii_hexdigit()));
                    let _ = std::fs::remove_file(&out);
                    let mut pref =
                        cfg.session_prefs.get(&tag).cloned().unwrap_or_default();
                    match hex {
                        Some(h) => {
                            pref.bg = Some(h.clone());
                            config::write_session_pref(&tag, &pref);
                            cfg = Config::load();
                            flash = format!("{} bg set to #{}", tag, h);
                        }
                        None => flash = "no colour picked".into(),
                    }
                }
            }
            Some("+") => {
                // A new session in deck, under a tag of its own, in the
                // folder named. It opens on the workspace in front.
                let mut p = Pane::new(1, rows, cols, 1, 231, 236);
                if let Some(tag) = p.ask_or_cancel(" tag for the new session: ", "") {
                    let tag = tag.trim().trim_start_matches('#').to_string();
                    flash = match new_tag_problem(&tag, !sessions::tag_owners(&tag).is_empty()) {
                        Some(why) => why,
                        None => match p.ask_or_cancel(&format!(" folder for {}: ", tag), "~/") {
                            Some(dir) => new_session(&tag, &dir),
                            None => String::new(),
                        },
                    };
                }
            }
            Some("c") => {
                rollup_rows = Some(rollup::today(&sessions::load_tags()));
            }
            Some("?") | Some("h") => over = Some(help()),
            Some("M") => over = Some(show_log()),
            Some("v") => over = Some(Moves::open(&sess)),
            Some("/") => {
                // Search what every session has said. It reads every
                // transcript, so it runs here, on the key, and nowhere else.
                let mut p = Pane::new(1, rows, cols, 1, 231, 236);
                if let Some(q) = p.ask_or_cancel(" search what the sessions said: ", "") {
                    let q = q.trim();
                    if !q.is_empty() {
                        // The footer says what is going on while the
                        // files are read, and is itself again after.
                        flash = format!("reading every transcript for: {}", q);
                        draw_footer(cols, rows, focus, &flash,
                                    rollup_rows.is_some(), &msg_to, &msg_buf, old);
                        over = Some(Found::open(q, &sess));
                        flash.clear();
                    }
                }
                if over.is_some() {
                    // The panes are not painted under a popup, and the
                    // prompt wrote over the footer.
                    draw_footer(cols, rows, focus, &flash,
                                rollup_rows.is_some(), &msg_to, &msg_buf, old);
                }
            }
            Some("RESIZE") => {
                let (c, r) = Crust::terminal_size();
                cols = c;
                rows = r;
            }
            _ => {}
        }
        sel_path = sess.get(sel_s).map(|s| s.path.clone());
    }
    thumb.hide();
    Crust::cleanup();
}

/// A picture from the inbox, shown small at the right edge with its
/// bottom on the last row above the inbox. Made on the first picture,
/// so a fleet with none never asks the terminal what it can show.
#[derive(Default)]
struct Thumb {
    display: Option<glow::Display>,
    /// What is on screen: the picture, the screen width and the bottom
    /// row it was placed for.
    shown: Option<(std::path::PathBuf, u16, u16)>,
}

impl Thumb {
    /// Show `pick`, or take the picture away when it is None. Nothing is
    /// sent to the terminal while the picture and its place stay the same.
    fn set(&mut self, pick: Option<&std::path::Path>, cols: u16, bottom: u16) {
        let key = pick.map(|p| (p.to_path_buf(), cols, bottom));
        if key == self.shown {
            return;
        }
        self.hide();
        let Some(path) = pick else { return };
        self.shown = key;
        let d = self.display.get_or_insert_with(glow::Display::new);
        // Only kitty pictures stay put while the panes repaint under them.
        let max_rows = bottom.saturating_sub(1).min(10);
        if !d.keeps_pictures() || max_rows == 0 {
            return;
        }
        let file = path.to_string_lossy();
        if let Some((w, h)) = glow::fit_cells(&file, (cols / 4).clamp(12, 40), max_rows) {
            d.show(&file, cols.saturating_sub(w) + 1, bottom + 1 - h, w, h);
        }
    }

    fn hide(&mut self) {
        if self.shown.take().is_some() {
            if let Some(d) = &mut self.display {
                d.clear_all();
            }
        }
    }
}

/// The inbox item under the cursor, when it is a picture.
fn thumb_pick(items: &[inbox::Item], sel: usize) -> Option<&std::path::Path> {
    let picture = |i: &&inbox::Item| {
        i.path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            matches!(e.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp")
        })
    };
    items.get(sel).filter(picture).map(|i| i.path.as_path())
}

/// A pane's place on screen: x, y, width, height.
type Area = (u16, u16, u16, u16);

thread_local! {
    /// What each screen spot showed at its last paint, keyed by pane
    /// geometry, so a resize never matches an old entry.
    static PAINTED: std::cell::RefCell<std::collections::HashMap<Area, String>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// True when two panes share a cell.
fn overlaps(a: Area, b: Area) -> bool {
    a.0 < b.0 + b.2 && b.0 < a.0 + a.2 && a.1 < b.1 + b.3 && b.1 < a.1 + a.3
}

/// Note what a pane now shows, and forget every other pane that had some
/// of the same cells: what those remember is no longer on the screen.
///
/// The inbox grows and shrinks with its items, and the session list takes
/// the rows it leaves. A memory kept from the last time a pane had this
/// size said "unchanged" for lines the other pane had since painted over,
/// so an old inbox header stayed above the list until the sizes changed
/// again.
fn remember(map: &mut std::collections::HashMap<Area, String>, key: Area, text: &str) {
    map.retain(|k, _| *k == key || !overlaps(*k, key));
    map.insert(key, text.to_string());
}

/// Paint a pane only when its text differs from what that spot showed
/// last time. Most 2 s ticks change nothing, and every skipped paint also
/// spares glass and frame a redraw. Battery sweep, 2026-09-25.
fn paint(pane: &mut Pane, text: &str) {
    let key = (pane.x, pane.y, pane.w, pane.h);
    let old = PAINTED.with(|p| p.borrow().get(&key).cloned());
    match old {
        Some(o) if o == text => return,
        // Same shape: repaint only the lines that changed. A working
        // session moves its age every tick, and one changed number must
        // not cost the whole list.
        Some(o) if o.lines().count() == text.lines().count() => {
            for (i, (a, b)) in o.lines().zip(text.lines()).enumerate() {
                if a != b {
                    let mut row = Pane::new(pane.x, pane.y + i as u16, pane.w, 1, pane.fg, pane.bg);
                    row.set_text(b);
                    row.refresh();
                }
            }
        }
        _ => {
            pane.set_text(text);
            pane.refresh();
        }
    }
    PAINTED.with(|p| remember(&mut p.borrow_mut(), key, text));
}

/// Forget every paint, so the next tick draws the whole screen again.
fn unpaint() {
    PAINTED.with(|p| p.borrow_mut().clear());
}

fn draw_header(cols: u16, sess: &[Session], items: &[inbox::Item], rates: &str) {
    // Darker than the column-header bars (236), so the two read apart.
    let mut pane = Pane::new(1, 1, cols, 1, 255, 234);
    let yours = sess.iter().filter(|s| s.yours()).count();
    let working = sess.iter().filter(|s| matches!(s.state, State::Working | State::Waits) && !s.yours()).count();
    let mut line = format!(" {}  ", style::bold("fleet"));
    line.push_str(&style::styled(&format!("{} YOURS", yours), Some(state_color(State::Yours)), None, "b"));
    let moves: usize = sess.iter().map(|s| s.moves.len()).sum();
    if moves > 0 {
        line.push_str(&format!("  ·  {} open", moves));
    }
    line.push_str(&format!("  ·  {} working  ·  {} sessions", working, sess.len()));
    line.push_str(&format!("  ·  inbox {}", items.len()));
    if !rates.is_empty() {
        line.push_str(&format!("  ·  {}", rates));
    }
    pad(&mut line, cols as usize);
    paint(&mut pane, &line);
}

/// Usage percentages, statusline-style: "[4%/28%(51%) Fri 21:00]".
/// Read from the statusline's own OAuth usage cache; the running CC
/// sessions keep that file fresh, so fleet only stats it and re-reads
/// on mtime change. Never fetches anything itself. The weekly numbers
/// also go to the phone with the session list.
/// Watch every folder the tick reads: the transcripts, the bus and relay
/// folders, the inbox folders, the open items, ETAs and dialogs, and the
/// bookmarks. A folder made since the last tick is added on this one.
/// How often every folder is read again, for a change the watch missed.
const FULL_SECS: u64 = 300;

/// A thread for each Claude process sleeps until the process ends, then
/// writes a file in a watched folder, so the list shows it off at once.
/// It waits for the parent to reap the process, since fleet counts a
/// process as alive while /proc has it.
fn hear_exits(pids: &[u32], heard: &mut std::collections::HashSet<u32>, mark: &std::path::Path) {
    heard.retain(|p| pids.contains(p));
    for &pid in pids {
        if !heard.insert(pid) {
            continue;
        }
        let mark = mark.to_path_buf();
        #[cfg(target_os = "linux")]
        std::thread::spawn(move || {
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) } as libc::c_int;
            if fd < 0 {
                return;
            }
            let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            while unsafe { libc::poll(&mut p, 1, -1) } < 0
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {}
            unsafe { libc::close(fd) };
            for _ in 0..20 {
                if !procs::alive(pid) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let _ = std::fs::write(&mark, pid.to_string());
        });
    }
}

fn watch_all(w: &mut crust::Watch, cfg: &Config) {
    let h = config::home();
    let mut dirs = vec![done::ask_dir(), done::eta_dir(), open::dir(), h.join(".cc-sessions")];
    dirs.extend(cfg.watches.iter().map(|x| x.dir.clone()));
    for root in [h.join(".claude/projects"), h.join(".fleet/bus"), h.join(".fleet/relay")] {
        dirs.extend(config::subdirs(&root));
        dirs.push(root);
    }
    for d in dirs {
        w.add(&d);
    }
}

fn refresh_rates(cache: &mut (std::time::SystemTime, String, serde_json::Value)) {
    let path = "/tmp/claude-oauth-usage-cache.json";
    let mtime = match std::fs::metadata(path).and_then(|m| m.modified()) {
        Ok(t) => t,
        Err(_) => return,
    };
    if mtime == cache.0 {
        return;
    }
    cache.0 = mtime;
    (cache.1, cache.2) = build_rates(path).unwrap_or_default();
}

fn rate_color(p: u64) -> u8 {
    if p < 50 { 65 } else if p < 80 { 136 } else { 124 }
}

fn build_rates(path: &str) -> Option<(String, serde_json::Value)> {
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let (mut sess, mut week, mut fable, mut resets) = (None, None, None, None);
    for l in v["limits"].as_array()? {
        match l["kind"].as_str().unwrap_or("") {
            "session" => sess = l["percent"].as_u64(),
            "weekly_all" => {
                week = l["percent"].as_u64();
                resets = l["resets_at"].as_str().map(str::to_string);
            }
            "weekly_scoped" => {
                if l["scope"]["model"]["display_name"] == "Fable" {
                    fable = l["percent"].as_u64();
                }
            }
            _ => {}
        }
    }
    let resets = resets.as_deref().and_then(rollup::iso_to_epoch);
    let week_json = serde_json::json!({"week": week, "fable": fable, "resets": resets});
    let g = |s: &str| style::fg(s, 242);
    let mut out = g("[");
    if let Some(p) = sess {
        out += &style::fg(&format!("{}%", p), rate_color(p));
    }
    if let Some(p) = week {
        // The slash parts the 5-hour number from the weekly one, so it
        // goes only between the two. Before the first use in a 5-hour
        // window the usage file has no 5-hour number.
        if sess.is_some() {
            out += &g("/");
        }
        out += &style::fg(&format!("{}%", p), rate_color(p));
    }
    if let Some(p) = fable {
        out += &g("(");
        out += &style::fg(&format!("{}%", p), rate_color(p));
        out += &g(")");
    }
    if let Some(e) = resets {
        let d = Command::new("date")
            .args(["-d", &format!("@{}", e), "+%a %H:%M"])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        if !d.is_empty() {
            out += &style::fg(&format!(" {}", d), 240);
        }
    }
    out += &g("]");
    Some((out, week_json))
}

/// Full-width bold header bar on a dark background, for readability.
fn header_bar(text: &str, cols: u16) -> String {
    let mut s = text.to_string();
    pad(&mut s, cols as usize);
    format!("{}\n", style::styled(&s, Some(TOP_FG), Some(TOP_BG), ""))
}

/// Context size coloring, identical to the CC statusline's [NN%]: green
/// under 50 % of the window, yellow under 75 %, red 203 above. The window
/// is ~/.fleetrc ctx_window_k (default 1000).
fn ctx_color(k: u64, window_k: u64) -> u8 {
    let pct = k * 100 / window_k.max(1);
    if pct < 50 { 78 } else if pct < 75 { 220 } else { 203 }
}

fn draw_sessions(cols: u16, y: u16, h: u16, sess: &[Session], focused: bool,
                 sel: usize, marked: &[std::path::PathBuf], window_k: u64,
                 auto: &std::collections::HashSet<String>) {
    let mut pane = Pane::new(1, y, cols, h, 231, 0);
    let take = (h as usize).saturating_sub(1).min(sess.len());
    // Two spare cells keep the tags clear of the state.
    let tag_w = sess.iter().take(take).map(|s| visible_len(&s.tag)).max().unwrap_or(0).clamp(7, TAG_W) + 2;
    let hdr = format!(
        " {:<w$}  {:<7}  {:>6}  {:>2}  {:>5}  {:<9}  {}",
        "SESSION", "STATE", "AGE", "WS", "CTX", "MODEL", "LAST PROMPT", w = tag_w
    );
    let mut out = header_bar(&hdr, cols);
    // An ETA already past shows red: the work ran late, or its session
    // never said it ended.
    let now = local_stamp(now_secs());
    for (i, s) in sess.iter().take(take).enumerate() {
        let width = (cols as usize).saturating_sub(43 + tag_w);
        let (state, late) = state_cell(s.state, &s.eta, &now[11..]);
        // Colors follow the CC statusline: bookmark tags magenta 13,
        // model bold blue, context green/yellow/red, timestamps gray 242.
        let ctx = s.ctx_k.map(|k| format!("{}k", k)).unwrap_or_else(|| "·".into());
        let line = format!(
            " {} {}{}  {}  {:>2}  {}  {}  {}",
            // Bookmarked tags magenta like the statusline; unbookmarked
            // sessions show their directory name in light gray.
            style::fg(&clip(&s.tag, tag_w), if s.tagged { 13 } else { 250 }),
            // » marks a session fleet wakes by itself (the `a` key).
            if auto.contains(&s.tag) { style::fg("»", 208) } else { " ".into() },
            style::styled(&format!("{:<7}", state),
                          // A time in YOURS's green: work of its own
                          // runs, and an item waits for the user too.
                          Some(if late { 203 } else if s.yours() { state_color(State::Yours) } else { state_color(s.state) }), None,
                          if s.yours() { "b" } else { "" }),
            style::fg(&format!("{:>6}", fmt_age(s.age_secs)), 242),
            s.ws.map(|w| (w + 1).to_string()).unwrap_or_else(|| "·".into()),
            style::fg(&format!("{:>5}", ctx),
                      s.ctx_k.map(|k| ctx_color(k, window_k)).unwrap_or(242)),
            style::styled(&format!("{:<9}", clip(&s.model, 9)), Some(33), None, "b"),
            clip_end(&s.prompt, width.max(10))
        );
        // Delete-flagged: the whole row dark red, selection via the bar.
        let line = if marked.contains(&s.path) {
            let body = style::fg(crust::strip_ansi(&line).trim_end(), 88);
            if focused && i == sel {
                bg_row(&body, cols, BAR_BG)
            } else {
                body
            }
        } else if focused && i == sel {
            bg_row(&line, cols, BAR_BG)
        } else {
            line
        };
        out.push_str(&line);
        out.push('\n');
    }
    paint(&mut pane, out.trim_end_matches('\n'));
}

/// "?" after a sender that no reply can reach: neither a bookmarked
/// session's tag nor the phone, whose answers go through ~/.fleet/relay/phone/.
fn sender_mark(from: &str, addrs: &[&str]) -> &'static str {
    if from == "?" || from == "phone" || addrs.contains(&from) { "" } else { "?" }
}

fn draw_inbox(cols: u16, y: u16, h: u16, items: &[inbox::Item],
              focused: bool, sel: usize, marked: &[std::path::PathBuf],
              logs: &[inbox::LogEntry], addrs: &[&str]) {
    let mut pane = Pane::new(1, y, cols, h, 231, 0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let take = (h as usize).saturating_sub(1).min(items.len());
    let room = (h as usize).saturating_sub(1 + take);
    // Message routes, precomputed so column 1 can size to the widest.
    let routes: Vec<String> = logs
        .iter()
        .take(room)
        .map(|e| {
            // A sender that is not a deliverable address gets a "?", the
            // same mark as an unsigned message: a reply to it goes into a
            // directory the receiving hook never reads. #rust signing
            // itself "fe2o3" is how this showed up.
            let from = if e.from.is_empty() { "?".to_string() } else { e.from.clone() };
            let mark = sender_mark(&from, addrs);
            format!("#{}{} → #{}", from, mark, e.dest)
        })
        .collect();
    // One column-1 width shared by header, files and messages, so every
    // AGE and text column lines up. Clamped so a long route can't push
    // the text off the pane.
    let c1 = std::iter::once("INBOX".len())
        .chain(items.iter().take(take).map(|i| visible_len(&i.label).min(8)))
        .chain(routes.iter().map(|r| visible_len(r)))
        .max()
        .unwrap_or(8)
        .clamp(8, 30);
    let txt_w = (cols as usize).saturating_sub(c1 + 11).max(10);
    let hdr = format!(" {:<c1$}  {:>6}  {}", "INBOX", "AGE", "FILE", c1 = c1);
    let mut out = header_bar(&hdr, cols);
    if items.is_empty() && logs.is_empty() {
        out.push_str(&style::dim("  nothing waiting"));
    }
    for (i, it) in items.iter().take(take).enumerate() {
        let label = format!("{:<c1$}", clip(&it.label, c1), c1 = c1);
        let line = format!(
            " {}  {}  {}",
            style::fg(&label, 13),
            style::fg(&format!("{:>6}", fmt_age(it.age_secs)), 242),
            clip_end(&it.name, txt_w)
        );
        // Delete-flagged (pointer style): the whole row dark red;
        // selection still shows via the bar.
        let line = if marked.contains(&it.path) {
            let body = style::fg(crust::strip_ansi(&line).trim_end(), 88);
            if focused && i == sel {
                bg_row(&body, cols, BAR_BG)
            } else {
                body
            }
        } else if focused && i == sel {
            bg_row(&line, cols, BAR_BG)
        } else {
            line
        };
        out.push_str(&line);
        out.push('\n');
    }
    // Pending bus messages (awaiting delivery), dim, below the items.
    for (n, e) in logs.iter().take(room).enumerate() {
        // "#<from> → #<dest>   <age>   <text>" — the row reads from → to.
        let route = format!("{:<c1$}", clip(&routes[n], c1), c1 = c1);
        let line = format!(
            " {}  {:>6}  {}",
            route,
            fmt_age(now.saturating_sub(e.ts)),
            clip_end(&e.text, txt_w),
        );
        let flagged = e
            .path
            .as_deref()
            .map(|p| marked.iter().any(|m| m.as_path() == p))
            .unwrap_or(false);
        let row = if flagged {
            style::fg(crust::strip_ansi(&line).trim_end(), 88)
        } else {
            style::fg(&line, 245)
        };
        if focused && sel == take + n {
            out.push_str(&bg_row(&row, cols, BAR_BG));
        } else {
            out.push_str(&row);
        }
        out.push('\n');
    }
    paint(&mut pane, out.trim_end_matches('\n'));
}

/// Go to a session: raise its window and switch to its workspace, or
/// resume it in a new glass when it has no window.
fn enter_session(wm: Option<&WinMap>, s: &Session, pref: Option<&config::SessionPref>) -> String {
    // Same workspace: injecting tile's hotkey would TOGGLE to the
    // previous workspace, so don't.
    let cur = wm.and_then(|w| w.current_desktop());
    // Raise this session's own tab first: it may be one of several
    // full-screen glasses stacked on the workspace, so switching there
    // is not enough.
    if let (Some(wmc), Some(pid)) = (wm, s.pid) {
        let pw = wmc.pid_windows();
        if let Some(xid) = sessions::window_ancestor(pid, &pw) {
            wmc.activate(xid);
        }
    }
    // The list's workspace may be minutes old: ask the X server now.
    let ws = match (wm, s.pid) {
        (Some(w), Some(pid)) => sessions::window_ancestor(pid, &w.refresh()),
        _ => s.ws,
    };
    match ws {
        Some(w) if Some(w) == cur => format!("→ {} raised", s.tag),
        Some(w) => jump(wm, &s.tag, w),
        None => resurrect(wm, s, pref),
    }
}

/// Switch to the session's workspace. Without an X connection, name the
/// workspace instead.
fn jump(wm: Option<&WinMap>, tag: &str, ws: u32) -> String {
    match wm {
        Some(c) => {
            c.switch_desktop(ws);
            format!("→ {} on ws {}", tag, ws + 1)
        }
        None => format!("{} is on workspace {} (Mod4+{})", tag, ws + 1, (ws + 1) % 10),
    }
}

/// PATH lookup: glass's -e does a raw execve, no PATH search, and a
/// failed exec silently falls back to bare. Hand it absolute paths.
fn which(cmd: &str) -> Option<String> {
    for dir in std::env::var("PATH").ok()?.split(':') {
        let p = std::path::Path::new(dir).join(cmd);
        if p.is_file() {
            return Some(p.to_string_lossy().to_string());
        }
    }
    None
}

/// Enter on an inbox file: open it in the program the desktop names for
/// that kind of file.
///
/// A terminal program (an editor for text, a reader for a PDF) gets a
/// glass of its own. Handed to xdg-open it started unseen on fleet's own
/// terminal and took every other key from fleet, until fleet was closed.
/// Everything else goes to xdg-open, in a session of its own (setsid), so
/// whatever it starts has no terminal to read keys from.
fn open_file(path: &std::path::Path, name: &str) -> String {
    let mut c = Command::new("setsid");
    match terminal_handler(path) {
        Some(exec) => {
            c.args(["glass", "-e", "/bin/sh", "-c", &format!("exec {}", exec), "sh"]).arg(path);
        }
        None => {
            c.arg("xdg-open").arg(path);
        }
    }
    match c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
        Ok(_) => format!("opened {}", name),
        Err(e) => format!("could not open {}: {}", name, e),
    }
}

/// The command line of the program that opens `path`, when that program
/// runs in a terminal (Terminal=true in its menu entry); the file is "$1"
/// in it. None for a window program, and when nothing is set for the file.
/// Two short xdg-mime runs, on Enter only.
fn terminal_handler(path: &std::path::Path) -> Option<String> {
    let ask = |args: &[&std::ffi::OsStr]| -> Option<String> {
        let out = Command::new("xdg-mime").args(args).stderr(Stdio::null()).output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (out.status.success() && !text.is_empty()).then_some(text)
    };
    let kind = ask(&["query".as_ref(), "filetype".as_ref(), path.as_os_str()])?;
    let entry = ask(&["query".as_ref(), "default".as_ref(), kind.as_ref()])?;
    let own = std::env::var("XDG_DATA_HOME")
        .unwrap_or_else(|_| format!("{}/.local/share", std::env::var("HOME").unwrap_or_default()));
    let text = [
        format!("{}/applications", own),
        "/usr/local/share/applications".to_string(),
        "/usr/share/applications".to_string(),
    ]
    .iter()
    .find_map(|dir| std::fs::read_to_string(format!("{}/{}", dir, entry)).ok())?;
    terminal_exec(&text)
}

/// The Exec line of a menu entry that says Terminal=true, with the file
/// as "$1" and the other % codes taken out.
fn terminal_exec(entry: &str) -> Option<String> {
    let value = |key: &str| {
        entry.lines().find_map(|l| l.trim().strip_prefix(key)).map(|v| v.trim().to_string())
    };
    if !value("Terminal=")?.eq_ignore_ascii_case("true") {
        return None;
    }
    let exec = value("Exec=")?;
    let mut out = String::new();
    let mut file = false;
    let mut chars = exec.chars();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('f' | 'F' | 'u' | 'U') => {
                out.push_str("\"$1\"");
                file = true;
            }
            Some('%') => out.push('%'),
            _ => {}
        }
    }
    if !file {
        out.push_str(" \"$1\"");
    }
    Some(out)
}

/// A session with no window on this display: resume it in a fresh glass.
/// Tagged sessions go through `c <tag>` (CC-sessions: path + auto-follow);
/// untagged ones get a plain resume in their own working directory.
fn resurrect(wm: Option<&WinMap>, s: &Session, pref: Option<&config::SessionPref>) -> String {
    // A running claude means the session is already open, even when no
    // window carries its pid: a window whose _NET_WM_PID reads 0 leaves
    // the row with no workspace, and Enter then looked like "resume it".
    // Resuming puts a SECOND claude on the same transcript, which is the
    // duplicate session seen on 2026-09-21. Say where it is instead.
    if let Some(pid) = s.pid {
        return format!("{} already runs (pid {}) with no window fleet can see", s.tag, pid);
    }
    // Through setsid: the new glass gets its own session and process
    // group, so quitting fleet (or closing the terminal fleet runs in)
    // no longer takes the resumed session down with it.
    let mut c = Command::new("setsid");
    c.arg("glass");
    // Resume by name only while the name belongs to this session alone.
    // `c <tag>` opens the first bookmark carrying the tag, so a name
    // left on a second, usually long-dead session opens that one and it
    // reads as fleet opening the session twice. The row's own id is the
    // thing you pressed, so fall back to it.
    let owns_tag = s.tagged && sessions::tag_owners(&s.tag) == [s.id.clone()];
    // A session on a gateway model (cck: Kimi through OpenRouter) carries
    // a provider/model name. Resume it through cck, which sets the same
    // endpoint and model again; c or claude would bring it back on the
    // default Claude model.
    let gateway = s.model.contains('/');
    // deck, when it is installed, shows the session in panes and paints
    // the session's colour in its answer pane, so glass keeps its usual
    // background and deck names the window.
    let name = if owns_tag { s.tag.as_str() } else { s.id.as_str() };
    let cck = if gateway { which("cck") } else { None };
    if let Some(args) = deck_command(which("deck"), cck, gateway, name) {
        c.arg("-e").args(args);
    } else {
        // Per-session background: glass reads GLASS_BG and overrides .glassrc.
        if let Some(bg) = pref.and_then(|p| p.bg.as_ref()) {
            c.env("GLASS_BG", bg);
        }
        // The window title: the one set with t, or #tag. A small sh names
        // the window before Claude Code starts, and Claude Code is told to
        // leave the name alone.
        let title = session_title(s, pref);
        if let Some(t) = &title {
            c.env("FLEET_TITLE", style::title_seq(t));
            c.env("CLAUDE_CODE_DISABLE_TERMINAL_TITLE", "1");
            c.args(["-e", "/bin/sh", "-c", "printf %s \"$FLEET_TITLE\"; exec \"$@\"", "sh"]);
        }
        let flag = |c: &mut Command| if title.is_none() { c.arg("-e"); };
        if owns_tag {
            let resumer = if gateway { "cck" } else { "c" };
            let Some(bin) = which(resumer) else {
                return format!("session resumer '{}' not in PATH", resumer);
            };
            flag(&mut c);
            c.args([&bin, &s.tag]);
        } else {
            let resumer = if gateway { "cck" } else { "claude" };
            let Some(bin) = which(resumer) else {
                return format!("'{}' not in PATH", resumer);
            };
            flag(&mut c);
            c.args([&bin, "--resume", &s.id]);
            if !s.cwd.is_empty() {
                c.current_dir(&s.cwd);
            }
        }
    }
    // stdin too: a child that inherits fleet's pty keeps it open for its
    // whole life, and glass only ends when the pty hangs up. With an
    // inherited stdin, quitting fleet left its glass black until every
    // session resumed from it had ended.
    match c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
        Ok(child) => {
            // Open on the tag's configured workspace. tile places the
            // glass there and switches only once it is on screen, so the
            // empty workspace never shows. setsid execs glass in place,
            // so the child's pid is the pid on glass's window.
            if let (Some(ws), Some(w)) = (pref.and_then(|p| p.ws), wm) {
                w.open_on(ws, child.id());
            }
            format!("resuming {} in a new glass", s.tag)
        }
        Err(e) => format!("glass failed: {}", e),
    }
}

/// The sessions to open because the phone, or a program with an -open.msg
/// file, wrote to them while they were off: the newest session under each
/// such tag, when none under it runs.
/// A tag opens once in two minutes, since a new Claude takes a few seconds
/// to show as running, and a second glass would resume it twice.
fn phone_opens<'a>(
    logs: &[inbox::LogEntry],
    sess: &'a [Session],
    relay: &std::path::Path,
    opened: &mut std::collections::HashMap<String, std::time::Instant>,
    now: std::time::Instant,
) -> Vec<&'a Session> {
    let mut out = Vec::new();
    for e in logs {
        let Some(path) = e.path.as_deref() else { continue };
        if !(path.starts_with(relay) && inbox::from_phone(path) || inbox::opens(path)) {
            continue;
        }
        if opened.get(&e.dest).is_some_and(|t| now.duration_since(*t).as_secs() < 120) {
            continue;
        }
        let mine = || sess.iter().filter(|s| s.tag.eq_ignore_ascii_case(&e.dest));
        if mine().any(|s| s.pid.is_some()) {
            continue;
        }
        let Some(s) = mine().min_by_key(|s| s.age_secs) else { continue };
        opened.insert(e.dest.clone(), now);
        out.push(s);
    }
    out
}

/// Why `tag` cannot name a new session, or None when it can.
fn new_tag_problem(tag: &str, taken: bool) -> Option<String> {
    if tag.is_empty() {
        Some(String::new())
    } else if tag.contains(char::is_whitespace) {
        Some("a tag is one word".into())
    } else if taken {
        Some(format!("a session has the tag {} already", tag))
    } else {
        None
    }
}

/// Point a session's bookmark at `dir` (~ is home). Claude Code finds a
/// session by its id from any folder, so the transcript stays where it is.
fn set_folder(s: &Session, dir: &str) -> String {
    let dir = dir.trim().trim_end_matches('/');
    let dir = match dir.strip_prefix('~') {
        Some(rest) => format!("{}{}", std::env::var("HOME").unwrap_or_default(), rest),
        None => dir.to_string(),
    };
    if !std::path::Path::new(&dir).is_dir() {
        return format!("no folder {}", dir);
    }
    if !sessions::set_folder(&s.id, &dir) {
        return format!("{} has no tag yet; a tagged session keeps its folder", s.tag);
    }
    let when = if s.pid.is_some() { ", from its next start" } else { "" };
    format!("{} starts in {}{}", s.tag, dir, when)
}

/// Start a new session in deck under `tag`, in `dir` (~ is home). deck
/// writes the bookmark, so the session carries the tag from its first turn.
fn new_session(tag: &str, dir: &str) -> String {
    let dir = dir.trim();
    let dir = match dir.strip_prefix('~') {
        Some(rest) => format!("{}{}", std::env::var("HOME").unwrap_or_default(), rest),
        None => dir.to_string(),
    };
    if !std::path::Path::new(&dir).is_dir() {
        return format!("no folder {}", dir);
    }
    let Some(deck) = which("deck") else { return "deck is not installed".into() };
    // setsid and no inherited stdin, as in resurrect: the glass outlives fleet.
    let spawned = Command::new("setsid")
        .args(["glass", "-e", &deck, "--new", tag])
        .current_dir(&dir)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .spawn();
    match spawned {
        Ok(_) => format!("new session {} in {}", tag, dir),
        Err(e) => format!("glass failed: {}", e),
    }
}

/// The command that opens a session in deck, or None to open it the old
/// way. A gateway session starts deck through cck, which sets the
/// gateway's endpoint, key and model for the Claude that deck runs.
fn deck_command(deck: Option<String>, cck: Option<String>, gateway: bool, name: &str) -> Option<Vec<String>> {
    let deck = deck?;
    if !gateway {
        return Some(vec![deck, name.into()]);
    }
    Some(vec![cck?, "deck".into(), name.into()])
}

/// The title a session's window carries: the one set with t, else #tag
/// for a tagged session, else none (Claude Code names it).
fn session_title(s: &Session, pref: Option<&config::SessionPref>) -> Option<String> {
    pref.and_then(|p| p.title.clone())
        .filter(|t| !t.is_empty())
        .or_else(|| s.tagged.then(|| format!("#{}", s.tag)))
}

/// The full bus traffic log in a scrollable popup, newest first.
fn show_log() -> Over {
    let logs = inbox::log_tail(500);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut t = String::new();
    if logs.is_empty() {
        t.push_str(" no bus traffic logged yet");
    }
    for e in &logs {
        t.push_str(&format!(" {:>6}  → {}: {}\n",
                            fmt_age(now.saturating_sub(e.ts)), e.dest, e.text));
    }
    let (cols, rows) = Crust::terminal_size();
    let w = cols.saturating_sub(8).clamp(40, 110);
    let h = ((logs.len().max(1) + 2) as u16).clamp(5, rows.saturating_sub(4));
    Over::text(w, h, t.trim_end_matches('\n'))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// One row per open item, as plain text.
fn move_rows(sess: &[Session]) -> Vec<String> {
    let w = sess.iter()
        .filter(|s| !s.moves.is_empty())
        .map(|s| s.tag.chars().count())
        .max()
        .unwrap_or(0);
    let now = now_secs();
    sess.iter()
        .flat_map(|s| s.moves.iter().map(move |m| {
            format!("{:<w$} {:>6} {:>3}  {}", s.tag, fmt_age(now.saturating_sub(m.at)), m.num, m.text, w = w)
        }))
        .collect()
}

/// The rows of the open-items popup, and for each row the session (by
/// its place in `sess`) and the number of the item it belongs to.
fn move_lines(sess: &[Session], w: usize) -> (Vec<String>, Vec<(usize, u32)>) {
    let tag_w = sess.iter()
        .filter(|s| !s.moves.is_empty())
        .map(|s| s.tag.chars().count())
        .max()
        .unwrap_or(0);
    // The tag, the age, the number and the gaps: where the text starts.
    let indent = tag_w + 13;
    let room = w.saturating_sub(4 + indent);
    let now = now_secs();
    let mut rows = Vec::new();
    let mut owner = Vec::new();
    for (i, s) in sess.iter().enumerate() {
        // The tag wears the colour it has in the session list.
        let tag = style::styled(&format!("{:<tag_w$}", s.tag),
                                Some(if s.tagged { 13 } else { 250 }), None, "");
        for m in &s.moves {
            for (n, line) in hang(&m.text, indent, room).iter().enumerate() {
                rows.push(if n == 0 {
                    format!(" {} {:>6} {:>3}  {}", tag, fmt_age(now.saturating_sub(m.at)), m.num, line)
                } else {
                    format!(" {}", line)
                });
                owner.push((i, m.num));
            }
        }
    }
    (rows, owner)
}

/// A popup that stays open over the tick. The main loop goes on
/// scanning and waking sessions under it. Until v0.3.47 a popup waited
/// for a key with no time limit, and fleet did nothing until it closed.
enum Over {
    /// Text to read: the help, the bus log.
    Text(Popup),
    /// The open items.
    Moves(Moves),
    /// What a search found.
    Found(Found),
}

/// What a key did to an open popup.
enum Step {
    Stay,
    Close,
    /// Close, and go to the session at this place in the list.
    Jump(usize),
    /// Close, and go to the session with this transcript, listed or not.
    Open(std::path::PathBuf),
}

impl Over {
    fn text(w: u16, h: u16, t: &str) -> Over {
        let mut pop = Popup::centered(w, h, 231, 236);
        pop.show(t);
        Over::Text(pop)
    }

    fn key(&mut self, k: &str, sess: &[Session]) -> Step {
        let pop = match self {
            Over::Moves(m) => return m.key(k, sess),
            Over::Found(f) => return f.key(k),
            Over::Text(pop) => pop,
        };
        match k {
            "ESC" | "q" | "ENTER" => return Step::Close,
            "UP" | "k" => { pop.pane.lineup(); }
            "DOWN" | "j" => { pop.pane.linedown(); }
            "PgDOWN" | " " => { pop.pane.pagedown(); }
            "PgUP" | "b" => { pop.pane.pageup(); }
            "HOME" | "g" => { pop.pane.top(); }
            "END" | "G" => { pop.pane.bottom(); }
            _ => {}
        }
        Step::Stay
    }
}

/// What every session waits for the user to do or decide, in a popup:
/// its open items, each with the number the user answers by. Up/Down
/// move the bar, Enter goes to the session under it, and d deletes the
/// item under it, for one its session never closed.
struct Moves {
    pop: Popup,
    w: usize,
    /// The row under the bar.
    at: usize,
    /// The item that row belongs to, by session id and number. The list
    /// is built again every tick, and the bar has to stay on its item.
    on: Option<(String, u32)>,
    /// For each row, its session (by its place in the list) and number.
    owner: Vec<(usize, u32)>,
    shown: String,
}

/// Where the bar goes when the list was built again: it stays on its
/// item, and when that item is gone it keeps its row.
fn follow(at: usize, on: Option<&(String, u32)>, keys: &[(String, u32)]) -> usize {
    let at = at.min(keys.len().saturating_sub(1));
    match on {
        Some(o) if keys.get(at) != Some(o) => keys.iter().position(|k| k == o).unwrap_or(at),
        _ => at,
    }
}

impl Moves {
    fn open(sess: &[Session]) -> Over {
        let (cols, lines) = Crust::terminal_size();
        let w = cols.saturating_sub(8).clamp(40, 110);
        let n = move_lines(sess, w as usize).0.len();
        if n == 0 {
            return Over::text(w, 5, " no open items");
        }
        let h = ((n + 2) as u16).clamp(5, lines.saturating_sub(4));
        let mut pop = Popup::centered(w, h, 231, 236);
        pop.pane.wrap = false;
        pop.pane.border_refresh();
        Over::Moves(Moves {
            pop, w: w as usize, at: 0, on: None, owner: Vec::new(), shown: String::new(),
        })
    }

    /// Draw the list from what the scan holds now: no file is read, and
    /// nothing is painted while the rows stay the same. False when no
    /// item is left.
    fn draw(&mut self, sess: &[Session]) -> bool {
        let (rows, owner) = move_lines(sess, self.w);
        if rows.is_empty() {
            return false;
        }
        let keys: Vec<(String, u32)> = owner.iter()
            .map(|(i, n)| (sess[*i].id.clone(), *n))
            .collect();
        self.at = follow(self.at, self.on.as_ref(), &keys);
        self.on = Some(keys[self.at].clone());
        self.owner = owner;
        // Scroll only as far as it takes to keep the bar on screen.
        let page = (self.pop.pane.h as usize).max(1);
        if self.at < self.pop.pane.ix {
            self.pop.pane.ix = self.at;
        } else if self.at >= self.pop.pane.ix + page {
            self.pop.pane.ix = self.at + 1 - page;
        }
        let text = rows.iter().enumerate()
            .map(|(i, r)| if i == self.at { bar_row(r, self.w, 231, 236) } else { r.clone() })
            .collect::<Vec<_>>()
            .join("\n");
        if text != self.shown {
            self.pop.pane.set_text(&text);
            self.pop.pane.refresh();
            self.shown = text;
        }
        true
    }

    fn key(&mut self, k: &str, sess: &[Session]) -> Step {
        let last = self.owner.len().saturating_sub(1);
        let page = (self.pop.pane.h as usize).max(1);
        let at = self.at;
        match k {
            "ESC" | "q" => return Step::Close,
            "ENTER" => return self.owner.get(at).map_or(Step::Close, |o| Step::Jump(o.0)),
            "UP" | "k" => self.at = at.saturating_sub(1),
            "DOWN" | "j" => self.at = (at + 1).min(last),
            "PgUP" => self.at = at.saturating_sub(page),
            "PgDOWN" | " " => self.at = (at + page).min(last),
            "HOME" | "g" => self.at = 0,
            "END" | "G" => self.at = last,
            "d" => {
                if let Some(&(i, num)) = self.owner.get(at) {
                    open::delete(&sess[i].id, num);
                    // Land on the first row of what moves up into its place.
                    self.at = self.owner.iter().position(|o| *o == (i, num)).unwrap_or(at);
                }
            }
            _ => return Step::Stay,
        }
        // The bar was moved by hand: it belongs to the row it is on now.
        self.on = None;
        Step::Stay
    }
}

/// How many messages a search lists.
const FOUND_MAX: usize = 300;

/// The name each found message goes by: the tag of its session, and
/// whether that tag is a bookmark. A session the list leaves out is
/// named from its transcript.
fn hit_names(hits: &[search::Hit], sess: &[Session]) -> std::collections::HashMap<String, (String, bool)> {
    let tags = sessions::load_tags();
    let mut names = std::collections::HashMap::new();
    for h in hits {
        if names.contains_key(&h.id) {
            continue;
        }
        let name = match sess.iter().find(|s| s.id == h.id) {
            Some(s) => (s.tag.clone(), s.tagged),
            None => sessions::stray(&h.path, &tags)
                .map(|s| (s.tag, s.tagged))
                .unwrap_or_else(|| ("?".into(), false)),
        };
        names.insert(h.id.clone(), name);
    }
    names
}

/// One row per found message: the session, how long ago, who said it,
/// and the line around the first word found.
fn found_rows(hits: &[search::Hit], words: &[String],
              names: &std::collections::HashMap<String, (String, bool)>,
              w: usize, now: u64) -> Vec<String> {
    let name = |h: &search::Hit| names.get(&h.id).cloned().unwrap_or_else(|| ("?".into(), false));
    let tag_w = hits.iter().map(|h| name(h).0.chars().count()).max().unwrap_or(0);
    // The tag, the age, who, and the gaps: where the line starts.
    let room = w.saturating_sub(4 + tag_w + 17);
    hits.iter().map(|h| {
        let (tag, tagged) = name(h);
        let tag = style::styled(&format!("{:<tag_w$}", tag), Some(if tagged { 13 } else { 250 }), None, "");
        let who = style::styled(if h.user { "you   " } else { "Claude" }, Some(244), None, "");
        format!(" {} {:>6} {}  {}", tag, fmt_age(now.saturating_sub(h.at)), who,
                search::marked(&search::snippet(&h.text, words, room), words))
    }).collect()
}

/// Seconds since 1970 as the date and time here: "2026-09-19 19:53".
fn local_stamp(at: u64) -> String {
    // `as _`: the C type for a time differs between the three builds.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&(at as _), &mut tm) };
    format!("{:04}-{:02}-{:02} {:02}:{:02}",
            tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min)
}

/// What a search found, in a popup: one row per message, newest first.
/// Up/Down move the bar, Space shows the whole message, and Enter goes
/// to the session that said it. Nothing is read while it is open: the
/// search ran once, when it was asked for.
struct Found {
    pop: Popup,
    w: u16,
    h: u16,
    words: Vec<String>,
    head: String,
    hits: Vec<search::Hit>,
    names: std::collections::HashMap<String, (String, bool)>,
    rows: Vec<String>,
    /// The row under the bar, and the first row on screen.
    at: usize,
    top: usize,
    /// The whole message under the bar, while it is being read.
    reading: Option<Popup>,
    dirty: bool,
}

impl Found {
    fn open(query: &str, sess: &[Session]) -> Over {
        let hits = search::run(query, FOUND_MAX);
        let (cols, lines) = Crust::terminal_size();
        let w = cols.saturating_sub(8).clamp(40, 140);
        if hits.is_empty() {
            return Over::text(w.min(70), 5, &format!(" no session said: {}", query));
        }
        let words = search::words(query);
        let names = hit_names(&hits, sess);
        let rows = found_rows(&hits, &words, &names, w as usize, now_secs());
        let count = if hits.len() == FOUND_MAX {
            format!("the newest {} places", FOUND_MAX)
        } else if hits.len() == 1 {
            "1 place".to_string()
        } else {
            format!("{} places", hits.len())
        };
        let head = style::styled(
            &format!(" {} with \"{}\" · Space reads it · Enter goes to its session", count, query),
            Some(244), None, "");
        // As tall as the screen allows, few rows or many: a message
        // read from the list opens in the same box.
        let h = lines.saturating_sub(4).max(5);
        let mut pop = Popup::centered(w, h, 231, 236);
        pop.pane.wrap = false;
        pop.pane.border_refresh();
        Over::Found(Found {
            pop, w, h, words, head, hits, names, rows,
            at: 0, top: 0, reading: None, dirty: true,
        })
    }

    /// Paint the list, when a key changed it.
    fn draw(&mut self) {
        if !self.dirty || self.reading.is_some() {
            return;
        }
        // The first row is the heading, and it stays put.
        let page = (self.h as usize).saturating_sub(1).max(1);
        if self.at < self.top {
            self.top = self.at;
        } else if self.at >= self.top + page {
            self.top = self.at + 1 - page;
        }
        let mut text = self.head.clone();
        for (i, r) in self.rows.iter().enumerate().skip(self.top).take(page) {
            text.push('\n');
            if i == self.at {
                text.push_str(&bar_row(r, self.w as usize, 231, 236));
            } else {
                text.push_str(r);
            }
        }
        self.pop.pane.ix = 0;
        self.pop.pane.set_text(&text);
        self.pop.pane.refresh();
        self.dirty = false;
    }

    /// The whole message under the bar, over the list.
    fn read(&mut self) {
        let Some(h) = self.hits.get(self.at) else { return };
        let tag = self.names.get(&h.id).map(|n| n.0.as_str()).unwrap_or("?");
        let head = style::styled(
            &format!(" {} · {} · {} · Enter goes to its session",
                     tag, local_stamp(h.at), if h.user { "you" } else { "Claude" }),
            Some(244), None, "");
        // Wrapped here, so a line that runs on keeps its place: the
        // pane would start the rest at the border.
        let width = (self.w as usize).saturating_sub(2);
        let mut body: Vec<String> = Vec::new();
        for line in h.text.lines() {
            let text = line.trim_start();
            let lead = 1 + (line.len() - text.len()).min(width / 2);
            let mut rows = hang(text, lead, width.saturating_sub(lead));
            rows[0].insert_str(0, &" ".repeat(lead));
            body.extend(rows.iter().map(|r| search::marked(r, &self.words)));
        }
        // The size of the list, so nothing of it shows around the
        // message and nothing of the message is left when it closes.
        let mut pop = Popup::centered(self.w, self.h, 231, 236);
        pop.pane.wrap = false;
        pop.show(&format!("{}\n\n{}", head, body.join("\n")));
        self.reading = Some(pop);
    }

    fn key(&mut self, k: &str) -> Step {
        let Some(path) = self.hits.get(self.at).map(|h| h.path.clone()) else { return Step::Close };
        if let Some(r) = &mut self.reading {
            match k {
                "ENTER" => return Step::Open(path),
                "ESC" | "q" | "LEFT" | "h" => {
                    // The message was painted over the list, so the
                    // list has every row to paint again.
                    self.reading = None;
                    self.pop.pane.invalidate();
                    self.pop.pane.border_refresh();
                    self.dirty = true;
                }
                "UP" | "k" => { r.pane.lineup(); }
                "DOWN" | "j" => { r.pane.linedown(); }
                "PgDOWN" | " " => { r.pane.pagedown(); }
                "PgUP" | "b" => { r.pane.pageup(); }
                "HOME" | "g" => { r.pane.top(); }
                "END" | "G" => { r.pane.bottom(); }
                _ => {}
            }
            return Step::Stay;
        }
        let last = self.hits.len().saturating_sub(1);
        let page = (self.h as usize).saturating_sub(1).max(1);
        let at = self.at;
        match k {
            "ESC" | "q" => return Step::Close,
            "ENTER" => return Step::Open(path),
            "UP" | "k" => self.at = at.saturating_sub(1),
            "DOWN" | "j" => self.at = (at + 1).min(last),
            "PgUP" => self.at = at.saturating_sub(page),
            "PgDOWN" => self.at = (at + page).min(last),
            "HOME" | "g" => self.at = 0,
            "END" | "G" => self.at = last,
            " " | "RIGHT" | "l" => self.read(),
            _ => return Step::Stay,
        }
        self.dirty = true;
        Step::Stay
    }
}

/// One popup row as the selection bar: the popup's colours swapped and
/// armed again after every reset inside the row, so a coloured tag keeps
/// its colour and the bar stays one tone to the right edge.
fn bar_row(line: &str, width: usize, fg: u8, bg: u8) -> String {
    let bar = format!("{}{}", style::set_bg(fg), style::set_fg(bg));
    let body = clip(line, width).replace(style::RESET, &format!("{}{}", style::RESET, bar));
    format!("{bar}{body}{}", style::RESET)
}

/// Text broken at spaces into lines of at most `width` cells. Every line
/// after the first starts with `indent` spaces, so a wrapped line stays
/// in the column the first one started in.
fn hang(text: &str, indent: usize, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    let mut used = 0; // cells of text on the line being filled
    for word in text.split_whitespace() {
        let n = visible_len(word);
        if used > 0 && used + 1 + n > width {
            lines.push(" ".repeat(indent));
            used = 0;
        }
        let cur = lines.last_mut().unwrap();
        if used > 0 {
            cur.push(' ');
            used += 1;
        }
        cur.push_str(word);
        used += n;
    }
    lines
}

/// The phone's answer to a permission dialog: "allow <call>" or "deny
/// <call>", which the relay server signs "/phone". True for allow.
fn dialog_answer(text: &str) -> Option<(bool, &str)> {
    let w: Vec<&str> = text.split_whitespace().collect();
    let allow = match w.first() {
        Some(&"allow") => true,
        Some(&"deny") => false,
        _ => return None,
    };
    let call = *w.get(1)?;
    let id = call.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    (id && w[2..].iter().all(|s| *s == "/phone") && w.len() <= 3).then_some((allow, call))
}

/// The key that answers a dialog. deck asks "y" or "n"; Claude Code's
/// first choice is Yes, so Return allows and Escape denies.
fn dialog_key(allow: bool, deck: bool) -> u32 {
    match (deck, allow) {
        (true, true) => 'y' as u32,
        (true, false) => 'n' as u32,
        (false, true) => 0xff0d,
        (false, false) => 0xff1b,
    }
}

/// Append one line to the bus log. Fleet logs only phone-bound sends it
/// observes; deliveries are logged by the receiving hook, so each
/// message lands in the log exactly once.
fn log_append(dest: &str, text: &str) {
    let line: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect();
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = config::home().join(".fleet/log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        use std::io::Write;
        let _ = writeln!(f, "{}\t{}\t{}", ts, dest, line);
    }
}

/// Type a line into a session's terminal and press Enter, as the user
/// would. Addressed at the window, so nothing has to be focused and the
/// keys can never land in fleet itself. glass masks the synthetic bit off
/// its event type (`and eax, 0x7F`), so it takes these as real presses.

fn send_msg(addr: &str, text: &str) -> std::io::Result<()> {
    let dir = config::home().join(".fleet/bus").join(addr);
    std::fs::create_dir_all(&dir)?;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    std::fs::write(dir.join(format!("{}-fleet.msg", ts)), format!("{}\n", text))
}

fn draw_rollup(cols: u16, y: u16, h: u16, rows: &[rollup::Row]) {
    let mut pane = Pane::new(1, y, cols, h, 231, 0);
    let hdr = format!(" {:<12}  {:>9}  {:>9}  {:>6}", "TODAY", "OUT", "IN", "TURNS");
    let mut out = format!("{}\n", style::styled(&hdr, Some(250), None, "b"));
    let (mut o, mut i) = (0u64, 0u64);
    for r in rows {
        o += r.out_tokens;
        i += r.in_tokens;
    }
    for r in rows.iter().take((h as usize).saturating_sub(3)) {
        out.push_str(&format!(
            " {:<12}  {:>8}k  {:>8}k  {:>6}\n",
            clip(&r.tag, 12), r.out_tokens / 1000, r.in_tokens / 1000, r.turns
        ));
    }
    out.push_str(&style::styled(
        &format!(" {:<12}  {:>8}k  {:>8}k", "TOTAL", o / 1000, i / 1000),
        Some(250), None, "b"));
    paint(&mut pane, &out);
}

/// The help in a popup: ESC / q / ENTER closes.
fn help() -> Over {
    let hdr = |s: &str| style::styled(s, Some(208), None, "b");
    let key = |s: &str| style::styled(&format!("  {:<10}", s), Some(46), None, "");
    let mut t = String::new();
    t.push_str(&format!(" {}\n", hdr("SESSIONS")));
    t.push_str(&format!("{}jump to it, or resume it in a new glass\n", key("Enter")));
    t.push_str(&format!("{}start a new session in deck (tag, folder)\n", key("+")));
    t.push_str(&format!("{}send a message on the bus\n", key("m")));
    t.push_str(&format!("{}park it: listed, uncounted, up top\n", key("p")));
    t.push_str(&format!("{}auto-wake: check messages by itself (»)\n", key("a")));
    t.push_str(&format!("{}dim its glass once idle, on or off\n", key("D")));
    t.push_str(&format!("{}copy its session id to the clipboard\n", key("y")));
    t.push_str(&format!("{}set the workspace it opens on\n", key("w")));
    t.push_str(&format!("{}pick its colour: deck's pane, else glass (prism)\n", key("b")));
    t.push_str(&format!("{}set the folder it starts in\n", key("f")));
    t.push_str(&format!("{}set its window title (default #tag)\n", key("t")));
    t.push_str(&format!("{}stop the session: off (K forces)\n", key("k")));
    t.push_str(&format!("{}flag an idle/off session for deletion\n", key("d")));
    t.push_str(&format!(" {}\n", hdr("INBOX")));
    t.push_str(&format!("{}open a file; wake a msg's session\n", key("o / Enter")));
    t.push_str(&format!("{}on a msg row: edit it; its To line moves it\n", key("e")));
    t.push_str(&format!("{}flag the item for deletion\n", key("d")));
    t.push_str(&format!("{}on a msg row: clear that message\n", key("<")));
    t.push_str(&format!(" {}\n", hdr("GLOBAL")));
    t.push_str(&format!("{}switch sessions / inbox\n", key("TAB")));
    t.push_str(&format!("{}select\n", key("↑ ↓")));
    t.push_str(&format!("{}delete everything flagged\n", key("<")));
    t.push_str(&format!("{}message log popup (all bus traffic)\n", key("M")));
    t.push_str(&format!("{}dim on idle for all sessions, on or off\n", key("C-D")));
    t.push_str(&format!("{}today's token rollup (Esc back)\n", key("c")));
    t.push_str(&format!("{}open items; Enter jumps to one, d deletes it\n", key("v")));
    t.push_str(&format!("{}search what every session has said\n", key("/")));
    t.push_str(&format!("{}this help (Esc / q / Enter closes)\n", key("?")));
    t.push_str(&format!("{}quit", key("q")));
    // As wide as the longest line and as tall as the list, so no line
    // wraps and nothing scrolls on a screen that has the room.
    let (cols, rows) = Crust::terminal_size();
    let longest = t.lines().map(visible_len).max().unwrap_or(0);
    let w = ((longest + 4) as u16).min(cols.saturating_sub(4));
    let h = (t.lines().count() as u16).min(rows.saturating_sub(4));
    Over::text(w, h, &t)
}

/// True once the file this fleet was started from is gone, which is
/// what a new build leaves behind. The kernel then marks the link
/// " (deleted)". A fleet that keeps running shows what the old code
/// knew, so the footer has to say it.
fn rebuilt() -> bool {
    std::fs::read_link("/proc/self/exe")
        .map(|p| p.to_string_lossy().ends_with(" (deleted)"))
        .unwrap_or(false)
}

fn version_tag(old: bool) -> String {
    if old {
        style::styled(&format!("fleet v{} is old: restart ", VERSION), Some(208), None, "b")
    } else {
        format!("fleet v{} ", VERSION)
    }
}

fn draw_footer(cols: u16, rows: u16, focus: Focus,
               flash: &str, in_rollup: bool, msg_to: &Option<(String, String)>,
               msg_buf: &str, old: bool) {
    let mut pane = Pane::new(1, rows, cols, 1, 244, 236);
    let left = if let Some((_, tag)) = msg_to {
        format!(" msg → {}: {}_  (Enter send · Esc cancel)", tag, msg_buf)
    } else if !flash.is_empty() {
        style::fg(flash, 46)
    } else if in_rollup {
        " Esc back".to_string()
    } else {
        match focus {
            Focus::Sessions => " q quit · TAB inbox · ↑↓ · Enter jump/resume · + new · m message · p park · k stop · d flag · < purge · c today · v open · / search · ? help".to_string(),
            Focus::Inbox => " q quit · TAB sessions · ↑↓ · Enter open/wake · e edit msg · d flag file/msg · < delete flagged · M log · / search · ? help".to_string(),
        }
    };
    let right = version_tag(old);
    let mut line = left;
    let pad_n = (cols as usize).saturating_sub(visible_len(&line) + visible_len(&right));
    line.push_str(&" ".repeat(pad_n));
    line.push_str(&right);
    paint(&mut pane, &line);
}

/// How wide this is on screen, in cells, with any colour codes taken
/// out. crust is the one authority on that, and it is what glass draws
/// by, so a row measured here ends exactly where the terminal puts it.
fn visible_len(s: &str) -> usize {
    crust::display_width(s)
}

fn pad(s: &mut String, target: usize) {
    let n = visible_len(s);
    if n < target {
        s.push_str(&" ".repeat(target - n));
    }
}

#[cfg(test)]
mod paint_tests {
    use super::*;

    #[test]
    fn the_thumbnail_is_the_picture_under_the_cursor() {
        let item = |name: &str| inbox::Item {
            label: "home".into(), path: format!("/tmp/{name}").into(), name: name.into(), age_secs: 0,
        };
        let items = [item("notes.txt"), item("a_scrot.png"), item("old.JPG")];
        let name = |p: Option<&std::path::Path>| p.map(|p| p.file_name().unwrap().to_string_lossy().to_string());
        assert_eq!(name(thumb_pick(&items, 1)).as_deref(), Some("a_scrot.png"));
        assert_eq!(name(thumb_pick(&items, 2)).as_deref(), Some("old.JPG"));
        assert_eq!(thumb_pick(&items, 0), None);
        assert_eq!(thumb_pick(&items, 3), None);
    }

    /// The inbox gains an item: it gets a row taller and the session list
    /// a row shorter. Neither pane may keep what it showed at its old
    /// size, since the other now paints on some of those rows.
    #[test]
    fn a_pane_painted_over_is_forgotten() {
        let mut map = std::collections::HashMap::new();
        let (list_2, inbox_2) = ((1, 2, 80, 50), (1, 52, 80, 4));
        let (list_3, inbox_3) = ((1, 2, 80, 49), (1, 51, 80, 5));
        let (header, footer) = ((1, 1, 80, 1), (1, 56, 80, 1));
        for (area, text) in [(header, "h"), (list_2, "a"), (inbox_2, "b"), (footer, "f")] {
            remember(&mut map, area, text);
        }
        remember(&mut map, list_3, "c");
        remember(&mut map, inbox_3, "d");
        assert!(!map.contains_key(&list_2), "the taller list was painted over");
        assert!(!map.contains_key(&inbox_2), "the shorter inbox was painted over");
        // Panes that share no row keep their memory: no repaint for them.
        assert_eq!(map.get(&header).map(String::as_str), Some("h"));
        assert_eq!(map.get(&footer).map(String::as_str), Some("f"));
        assert_eq!(map.len(), 4);
        // The same pane painted again only replaces its own entry.
        remember(&mut map, inbox_3, "e");
        assert_eq!(map.get(&inbox_3).map(String::as_str), Some("e"));
        assert_eq!(map.len(), 4);
    }
}

#[cfg(test)]
mod dialog_tests {
    use super::*;

    #[test]
    fn the_slash_goes_only_between_two_numbers() {
        let dir = std::env::temp_dir().join(format!("fleet-rates-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("usage.json");
        let shown = |json: &str| {
            std::fs::write(&f, json).unwrap();
            crust::strip_ansi(&build_rates(f.to_str().unwrap()).unwrap().0)
        };
        let week = r#"{"kind":"weekly_all","percent":82}"#;
        assert_eq!(shown(&format!(r#"{{"limits":[{week}]}}"#)), "[82%]");
        let both = format!(r#"{{"limits":[{{"kind":"session","percent":4}},{week}]}}"#);
        assert_eq!(shown(&both), "[4%/82%]");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_that_ends_is_heard_at_once() {
        let dir = std::env::temp_dir().join(format!("fleet-exit-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mark = dir.join(".ended");
        let mut child = std::process::Command::new("sleep").arg("0.2").spawn().unwrap();
        let pid = child.id();
        let mut heard = std::collections::HashSet::new();
        hear_exits(&[pid], &mut heard, &mark);
        hear_exits(&[pid], &mut heard, &mark);
        assert_eq!(heard.len(), 1, "one thread per process");
        assert!(!mark.exists(), "nothing before it ends");
        let _ = child.wait();
        let seen = (0..100).any(|_| mark.exists() || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            false
        });
        assert!(seen);
        assert_eq!(std::fs::read_to_string(&mark).unwrap(), pid.to_string());
        hear_exits(&[], &mut heard, &mark);
        assert!(heard.is_empty(), "an ended process is forgotten");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_plain_answer_from_the_phone_counts() {
        assert_eq!(dialog_answer("allow toolu_01Ab-c /phone"), Some((true, "toolu_01Ab-c")));
        assert_eq!(dialog_answer("deny toolu_9"), Some((false, "toolu_9")));
        // Anything more is a message for the session, not an answer.
        assert_eq!(dialog_answer("allow toolu_9 and push"), None);
        assert_eq!(dialog_answer("allow toolu_9; rm -rf ~ /phone"), None);
        assert_eq!(dialog_answer("allow"), None);
        assert_eq!(dialog_answer("Allow toolu_9"), None);
        assert_eq!(dialog_answer("please allow toolu_9"), None);
    }

    #[test]
    fn deck_takes_letters_and_claude_code_takes_return_or_escape() {
        assert_eq!(dialog_key(true, true), 0x79);
        assert_eq!(dialog_key(false, true), 0x6e);
        assert_eq!(dialog_key(true, false), 0xff0d);
        assert_eq!(dialog_key(false, false), 0xff1b);
    }

    #[test]
    fn a_new_session_needs_one_free_word_for_a_tag() {
        assert_eq!(new_tag_problem("", false).as_deref(), Some(""));
        assert_eq!(new_tag_problem("two words", false).as_deref(), Some("a tag is one word"));
        assert_eq!(new_tag_problem("ci", true).as_deref(), Some("a session has the tag ci already"));
        assert_eq!(new_tag_problem("ci", false), None);
    }

    #[test]
    fn a_gateway_session_opens_in_deck_through_cck() {
        let v = |a: &[&str]| Some(a.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        let some = |x: &str| Some(x.to_string());
        assert_eq!(deck_command(some("deck"), None, false, "fe2o3"), v(&["deck", "fe2o3"]));
        assert_eq!(deck_command(some("deck"), some("cck"), true, "fw-kimi"), v(&["cck", "deck", "fw-kimi"]));
        assert_eq!(deck_command(some("deck"), None, true, "fw-kimi"), None);
        assert_eq!(deck_command(None, some("cck"), true, "fw-kimi"), None);
    }
}

#[cfg(test)]
mod open_tests {
    use super::*;

    #[test]
    fn only_a_terminal_program_gets_a_glass() {
        let entry = |terminal: &str, exec: &str| {
            format!("[Desktop Entry]\nName=X\nExec={}\nTerminal={}\n", exec, terminal)
        };
        assert_eq!(terminal_exec(&entry("true", "scribe %f")).as_deref(), Some("scribe \"$1\""));
        assert_eq!(terminal_exec(&entry("true", "vim")).as_deref(), Some("vim \"$1\""));
        assert_eq!(
            terminal_exec(&entry("true", "reader --name %c %U")).as_deref(),
            Some("reader --name  \"$1\"")
        );
        assert_eq!(terminal_exec(&entry("false", "viewer %f")), None);
        assert_eq!(terminal_exec("[Desktop Entry]\nExec=viewer %f\n"), None);
    }
}

#[cfg(test)]
mod width_tests {
    use super::*;

    #[test]
    fn no_key_read_waits_without_a_time_limit() {
        // A popup that waits for a key with no limit stops the tick: the
        // list goes stale and no session is woken until it closes
        // (v0.3.46). crust's own viewer and menu wait that way too.
        let src = include_str!("main.rs");
        for bad in [["getchr(", "None)"].concat(), [".vi", "ew("].concat(), [".mod", "al("].concat()] {
            assert!(!src.contains(&bad), "{} waits without a time limit", bad);
        }
    }

    #[test]
    fn the_bar_stays_on_its_item_when_the_list_changes() {
        let k = |s: &str, n: u32| (s.to_string(), n);
        // Item a2 takes two rows.
        let keys = vec![k("a", 1), k("a", 2), k("a", 2), k("b", 7)];
        // Nothing changed: the bar keeps its row, also the second of an item.
        assert_eq!(follow(2, Some(&k("a", 2)), &keys), 2);
        // A row above went away: the bar follows its item up.
        assert_eq!(follow(3, Some(&k("b", 7)), &keys[1..]), 2);
        // Its item went away: it keeps the row, or the last one left.
        assert_eq!(follow(1, Some(&k("x", 9)), &keys), 1);
        assert_eq!(follow(9, Some(&k("x", 9)), &keys), 3);
        // Moved by hand: there is no item to follow.
        assert_eq!(follow(3, None, &keys), 3);
    }

    #[test]
    fn an_old_fleet_says_so_in_the_footer() {
        // The test binary is still on disk, so it is not old.
        assert!(!rebuilt());
        assert!(!version_tag(false).contains("restart"));
        let tag = version_tag(true);
        assert!(tag.contains("is old: restart"), "{}", tag);
        assert_eq!(visible_len(&tag), visible_len(&version_tag(false)) + 16);
    }

    #[test]
    fn a_two_cell_emoji_counts_as_two() {
        assert_eq!(visible_len("ok"), 2);
        assert_eq!(visible_len("👍"), 2, "one character, two cells");
        // The row that wrapped: a column padded to ten cells has to end
        // at ten, whatever it holds.
        assert_eq!(visible_len(&clip("👍", 10)), 10);
        assert_eq!(visible_len(&clip("hello", 10)), 10);
    }

    #[test]
    fn a_wrapped_move_stays_in_its_column() {
        let lines = hang("answer the rows above by number today", 4, 12);
        assert_eq!(lines, vec!["answer the", "    rows above", "    by number", "    today"]);
    }

    fn session(tag: &str, items: &[(u32, &str)]) -> Session {
        Session {
            id: tag.into(), tag: tag.into(), cwd: String::new(), path: Default::default(),
            state: State::Yours, tagged: true, age_secs: 0, model: String::new(),
            prompt: String::new(), pid: None, ws: None, ctx_k: None, at_prompt: true,
            moves: items.iter()
                .map(|(n, t)| open::Open { num: *n, at: now_secs(), text: t.to_string() })
                .collect(),
            eta: String::new(), ask: None,
        }
    }

    #[test]
    fn the_phone_is_a_sender_a_reply_can_reach() {
        assert_eq!(sender_mark("phone", &["fe2o3"]), "");
        assert_eq!(sender_mark("fe2o3", &["fe2o3"]), "");
        assert_eq!(sender_mark("rust", &["fe2o3"]), "?");
        assert_eq!(sender_mark("?", &[]), "");
    }

    #[test]
    fn a_phone_message_opens_the_newest_session_of_its_tag_once() {
        let relay = std::path::PathBuf::from("/h/.fleet/relay");
        let msg = |tag: &str, file: &str, dir: &std::path::Path| inbox::LogEntry {
            dest: tag.into(), from: "?".into(), text: "hi".into(), ts: 0, path: Some(dir.join(tag).join(file)),
        };
        let mut old = session("pf", &[]);
        old.age_secs = 900;
        let mut new = session("pf", &[]);
        new.id = "new".into();
        new.age_secs = 60;
        let mut runs = session("asm", &[]);
        runs.pid = Some(42);
        let sess = vec![old, new, runs];
        let logs = vec![
            msg("pf", "1-phone.msg", &relay),
            msg("pf", "2-phone.msg", &relay),
            msg("asm", "3-phone.msg", &relay),
            // From another session on the laptop, not the phone.
            msg("pf", "4-system.msg", &std::path::PathBuf::from("/h/.fleet/bus")),
        ];
        let mut opened = Default::default();
        let t = std::time::Instant::now();
        let ids = |v: Vec<&Session>| v.iter().map(|s| s.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(phone_opens(&logs, &sess, &relay, &mut opened, t)), vec!["new"]);
        // The next tick, before Claude shows as running: no second glass.
        assert!(phone_opens(&logs, &sess, &relay, &mut opened, t + std::time::Duration::from_secs(2)).is_empty());
        // A laptop message to an off session opens nothing.
        let bus = vec![logs[3].clone()];
        assert!(phone_opens(&bus, &sess, &relay, &mut Default::default(), t).is_empty());
        // kastrup's -open.msg in the bus opens it.
        let open = vec![msg("pf", "5-kastrup-9-open.msg", &std::path::PathBuf::from("/h/.fleet/bus"))];
        assert_eq!(ids(phone_opens(&open, &sess, &relay, &mut Default::default(), t)), vec!["new"]);
        // A folder named by the tag in another case: the phone wrote relay/brix
        // for the session tagged "Brix" (1 Jan 2027).
        let lower = vec![msg("PF", "6-phone.msg", &relay)];
        assert_eq!(ids(phone_opens(&lower, &sess, &relay, &mut Default::default(), t)), vec!["new"]);
    }

    #[test]
    fn every_row_of_the_open_list_knows_its_item() {
        let long = "word ".repeat(30);
        let sess = vec![session("quiet", &[]), session("pf", &[(3, "short"), (12, &long)])];
        let (rows, owner) = move_lines(&sess, 60);
        assert_eq!(rows.len(), owner.len());
        assert_eq!(owner[0], (1, 3));
        assert!(owner.len() > 2 && owner[1..].iter().all(|o| *o == (1, 12)),
                "each wrapped line still belongs to item 12");
        // A wrapped line starts in the column the text started in.
        let col = |r: &str| visible_len(&r[..r.find("word").unwrap()]);
        assert_eq!(col(&rows[1]), col(&rows[2]));
        assert!(rows.iter().all(|r| visible_len(r) <= 60 - 2));
    }

    #[test]
    fn the_bar_runs_to_the_edge_and_keeps_the_tag_colour() {
        let sess = vec![session("pf", &[(3, "short")])];
        let row = &move_lines(&sess, 60).0[0];
        let bar = bar_row(row, 60, 231, 236);
        assert_eq!(visible_len(&bar), 60);
        // The tag's own reset would end the bar: it is armed again there.
        let arm = format!("{}{}", style::set_bg(231), style::set_fg(236));
        assert!(bar.contains(&format!("{}{}", style::RESET, arm)));
    }

    #[test]
    fn a_cut_never_lands_inside_a_glyph() {
        let long = "👍👍👍👍";
        let cut = clip_end(long, 5);
        assert!(visible_len(&cut) <= 5, "cut to five cells, not five characters");
        assert!(cut.ends_with('…'));
        assert_eq!(clip_end("short", 10), "short", "what fits is left alone");
    }

    #[test]
    fn colour_codes_are_not_counted() {
        let painted = style::fg("abc", 208);
        assert_eq!(visible_len(&painted), 3);
    }
}

#[cfg(test)]
mod found_tests {
    use super::*;

    #[test]
    fn a_found_row_names_the_session_the_age_and_who() {
        let hit = |id: &str, at: u64, user: bool, text: &str| search::Hit {
            path: std::path::PathBuf::from(format!("/t/{}.jsonl", id)),
            id: id.into(), at, user, text: text.into(),
        };
        let hits = [
            hit("a", 1000, true, "Could we make a game called Kart?"),
            hit("b", 460, false, &format!("{} the kart game is there {}", "word ".repeat(40), "tail ".repeat(40))),
            hit("gone", 100, true, "a kart from a session with no name"),
        ];
        let mut names = std::collections::HashMap::new();
        names.insert("a".to_string(), ("funkey".to_string(), true));
        names.insert("b".to_string(), ("fe2o3".to_string(), false));
        let rows = found_rows(&hits, &search::words("kart"), &names, 80, 1060);
        let plain: Vec<String> = rows.iter().map(|r| crust::strip_ansi(r)).collect();
        assert_eq!(plain[0], " funkey     1m you     Could we make a game called Kart?");
        assert!(plain[1].starts_with(" fe2o3     10m Claude  …"), "{}", plain[1]);
        assert!(plain[1].contains("the kart game is there"), "{}", plain[1]);
        assert!(plain[2].starts_with(" ?         16m you     a kart"), "{}", plain[2]);
        for (p, r) in plain.iter().zip(&rows) {
            assert!(visible_len(p) <= 76, "a row fits inside the popup: {}", p);
            assert!(r.contains(&style::styled("kart", Some(226), None, "b"))
                    || r.contains(&style::styled("Kart", Some(226), None, "b")), "{:?}", r);
        }
    }

    #[test]
    fn a_time_reads_as_a_date_and_a_clock() {
        let s = local_stamp(1790848800);
        assert_eq!(s.len(), 16, "{s}");
        assert!(s.starts_with("2026-10-01 "), "{s}");
    }

    #[test]
    fn the_state_column_shows_an_open_eta_as_its_clock_time() {
        let cell = |st, eta| state_cell(st, eta, "13:50");
        assert_eq!(cell(State::Waits, "13:55"), ("13:55".into(), false));
        assert_eq!(cell(State::Working, "13:45"), ("13:45".into(), true));
        assert_eq!(cell(State::Waits, "?"), ("working".into(), false));
        assert_eq!(cell(State::Working, ""), ("working".into(), false));
        assert_eq!(cell(State::Yours, "13:55"), ("YOURS".into(), false));
        assert_eq!(cell(State::Idle, "13:55"), ("idle".into(), false));
    }
}
