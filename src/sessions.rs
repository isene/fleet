//! Session discovery and state, read from ~/.claude/projects transcripts.
//!
//! Each session is one .jsonl file. Only its TAIL is read (last 64 KB),
//! and only when the file's mtime changed since the last refresh, so an
//! idle fleet does one stat per session per tick and no reads at all.

use crate::config::{home, Config};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const TAIL: u64 = 262144;

#[derive(Clone, Copy, PartialEq)]
pub enum State {
    Capped,  // refused by a usage limit; needs a model switch or credits
    Working, // Claude has the turn (or a tool is running)
    Yours,   // the answer is in; waiting for the user
    Idle,    // alive but nothing has happened for idle_mins
    Off,     // no claude process runs this session
    Older,   // bookmarked but beyond the recent window: curated history
    Parked,  // set aside by the user; sorts first, drops when work starts
    Waits,   // the answer is in, and its own background work runs to an ETA
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            State::Capped => "CAPPED",
            State::Working => "working",
            State::Yours => "YOURS",
            State::Idle => "idle",
            State::Off => "off",
            State::Older => "older",
            State::Parked => "parked",
            State::Waits => "waits",
        }
    }
    fn rank(self) -> u8 {
        match self {
            // Parked sits at the top on purpose: a short block that never
            // moves, so the eye learns to start below it.
            State::Parked => 0,
            State::Capped => 1,
            State::Yours => 2,
            State::Working | State::Waits => 3,
            State::Idle => 4,
            State::Off => 5,
            State::Older => 6,
        }
    }
}

/// A session at its prompt with an open ETA waits on its own background
/// work: the row shows the clock time, not YOURS or idle. Whether it also
/// asks the user something is told by the colour of that time, so a row
/// with a standing open item shows its time at once. An idle session
/// shows the time for six hours; "?" and a time older than that are
/// left-overs of work that ended unsaid.
fn waits(state: State, at_prompt: bool, eta: &str, age: u64) -> State {
    if eta.is_empty() || !at_prompt {
        return state;
    }
    match state {
        State::Yours => State::Waits,
        State::Idle if eta != "?" && age < 6 * 3600 => State::Waits,
        _ => state,
    }
}

#[allow(dead_code)] // id/cwd feed the coming message bus and jump features
pub struct Session {
    pub id: String,
    pub tag: String,
    pub cwd: String,
    pub path: PathBuf, // the transcript .jsonl

    pub state: State,
    pub tagged: bool, // tag comes from a CC-sessions bookmark
    pub age_secs: u64,
    pub model: String,
    pub prompt: String,
    pub pid: Option<u32>,
    pub ws: Option<u32>,
    pub ctx_k: Option<u64>,
    /// The transcript ends on a finished answer: Claude waits at its
    /// prompt. False during a turn and while a permission dialog is up,
    /// where a typed line could land on the wrong thing.
    pub at_prompt: bool,
    /// What the session still waits for the user to do or decide: its
    /// open items, each with its number. Kept by `open`, not read here.
    pub moves: Vec<crate::open::Open>,
    /// The clock time of its open ETA ("14:20", "?"), empty for none.
    pub eta: String,
    /// The permission dialog it waits on, as the hook marked it: the call
    /// asked about (empty when more than one waits) and what it runs.
    pub ask: Option<(String, String)>,
}

impl Session {
    /// The user has a move here: the row says YOURS, or it shows the time
    /// of work of its own and has an open item as well.
    pub fn yours(&self) -> bool {
        self.state == State::Yours || (self.state == State::Waits && !self.moves.is_empty())
    }
}

#[derive(Clone, Default)]
struct TailInfo {
    last: char, // 'u' user, 'a' assistant text, 't' assistant tool_use
    /// The newest assistant line stopped to call a tool, so the turn is
    /// still Claude's however that line looked.
    turn_open: bool,
    capped: bool, // newest line is a usage-limit refusal from the client
    headless: bool, // `claude -p`: entrypoint sdk-cli, no terminal, one prompt
    model: String,
    prompt: String,
    cwd: String,
    ctx_k: Option<u64>,
    /// The newest ETA said in the current turn, as "12:31".
    eta: String,
    /// The id of the newest tool call, when `last` is 't'.
    call: String,
    /// When the line that set `last` was written, in seconds since 1970.
    last_at: u64,
}

pub struct Cache {
    tails: HashMap<PathBuf, (SystemTime, TailInfo)>,
    /// The last full /proc sweep, and when it ran. Sweeping every pass
    /// costs one comm read per process on the machine, ~400 of them
    /// every two seconds, to notice a session that starts once an hour.
    procs: HashMap<String, u32>,
    procs_at: SystemTime,
    /// Each listed session's open items, read again only after the
    /// folder that holds them changed: one stat per pass, no reads.
    open: HashMap<String, Vec<crate::open::Open>>,
    open_at: SystemTime,
    /// Each listed session's open ETA, the same way: one stat per pass.
    eta: HashMap<String, String>,
    eta_at: SystemTime,
    /// Each session's waiting dialog, the same way.
    ask: HashMap<String, Option<(String, String)>>,
    ask_at: SystemTime,
    /// List the items the user has answered too, as `--moves` does.
    pub answered: bool,
    /// The folders that changed since the last scan; set by the loop.
    pub changed: crate::config::Changed,
    tags: Option<HashMap<String, String>>,
    projects: crate::config::DirCache<Vec<PathBuf>>,
    /// Each project folder's transcripts, with their times.
    files: crate::config::DirCache<Vec<(PathBuf, SystemTime)>>,
    /// When each Claude process started: read once for each pid.
    starts: HashMap<u32, Option<u64>>,
}

impl Cache {
    pub fn new() -> Cache {
        Cache {
            tails: HashMap::new(),
            procs: HashMap::new(),
            procs_at: SystemTime::UNIX_EPOCH,
            open: HashMap::new(),
            open_at: SystemTime::UNIX_EPOCH,
            eta: HashMap::new(),
            eta_at: SystemTime::UNIX_EPOCH,
            ask: HashMap::new(),
            ask_at: SystemTime::UNIX_EPOCH,
            answered: false,
            changed: Default::default(),
            tags: None,
            projects: Default::default(),
            files: Default::default(),
            starts: HashMap::new(),
        }
    }
}

/// How stale the process map may get. A session that starts is noticed
/// within this; one that dies is noticed at once, since the cheap check
/// below stats each known pid every pass.
const PROC_SWEEP_SECS: u64 = 10;

pub fn scan(cfg: &Config, cache: &mut Cache) -> Vec<Session> {
    let now = SystemTime::now();
    let clock = crate::local_stamp(crate::now_secs());
    if cache.tags.is_none() || cache.changed.has(&home().join(".cc-sessions")) {
        cache.tags = Some(load_tags());
    }
    let tags = cache.tags.clone().unwrap_or_default();
    let procs = {
        let stale = now.duration_since(cache.procs_at)
            .map(|d| d.as_secs() >= PROC_SWEEP_SECS)
            .unwrap_or(true);
        if stale {
            cache.procs = claude_procs();
            cache.procs_at = now;
        } else {
            // Between sweeps, only drop the ones that have gone: one
            // stat per known session, not one read per process alive.
            cache.procs.retain(|_, pid| crate::procs::alive(*pid));
        }
        cache.procs.clone()
    };
    let open_at = std::fs::metadata(crate::open::dir())
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let answered = cache.answered;
    if open_at != cache.open_at {
        cache.open.clear();
        cache.open_at = open_at;
    }
    let eta_at = std::fs::metadata(crate::done::eta_dir())
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH);
    if eta_at != cache.eta_at {
        cache.eta.clear();
        cache.eta_at = eta_at;
    }
    let ask_at = std::fs::metadata(crate::done::ask_dir())
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH);
    if ask_at != cache.ask_at {
        cache.ask.clear();
        cache.ask_at = ask_at;
    }
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let projects = home().join(".claude/projects");
    // A folder is listed and its transcripts stat'ed again only after it
    // changed; the ages below come from the times kept.
    let dirs = cache.projects.get(&projects, &cache.changed, crate::config::subdirs).clone();
    for d in dirs {
        let files = cache.files.get(&d, &cache.changed, transcripts).clone();
        for (path, mtime) in files {
            let age = whole_age(now, mtime);
            let id = path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            // Beyond the recent window only BOOKMARKED sessions stay,
            // listed as "older": the curated list without the uncurated
            // old strays.
            seen.insert(id.clone());
            let recent = age <= cfg.recent_days * 86400;
            if !recent && !tags.contains_key(&id) {
                continue;
            }
            let mut info = cached_tail(cache, &path, mtime);
            let pid = procs.get(&id).copied();
            // A turn cut off mid-call (Claude or the laptop stopped) ends the
            // log on a tool call or its result. A Claude started after that
            // line was resumed and waits at its prompt.
            if let Some(p) = pid.filter(|_| info.last != 'a' && info.last_at > 0) {
                let start = *cache.starts.entry(p).or_insert_with(|| crate::procs::started(p));
                if resumed(info.last_at, start) {
                    info.last = 'a';
                    info.turn_open = false;
                }
            }
            if hidden(info.headless, tags.contains_key(&id), pid.is_some()) {
                continue;
            }
            let state = if !recent {
                State::Older
            } else if pid.is_none() {
                State::Off
            } else if info.capped {
                State::Capped
            } else if age > cfg.idle_mins * 60 {
                State::Idle
            } else if info.last == 'a' && !info.turn_open {
                State::Yours
            } else {
                // A session that LOOKS working may in fact wait on the
                // user: sudo below it waits for the fingerprint, and a
                // pending tool call with no child process for a while is
                // a permission dialog. Both are YOURS.
                // Only a pending tool call runs commands; while Claude
                // writes, its process tree is not walked.
                let kids = if info.last == 't' { pid.map(descendants).unwrap_or_default() } else { Vec::new() };
                if kids.iter().any(|c| c == "sudo") {
                    State::Yours
                } else if kids.is_empty() && info.last == 't' && age > 10 {
                    State::Yours
                } else {
                    State::Working
                }
            };
            let moves = cache.open.entry(id.clone())
                .or_insert_with(|| crate::open::load(&id, answered))
                .clone();
            let eta = cache.eta.entry(id.clone())
                .or_insert_with(|| crate::done::eta(&id))
                .clone();
            let tagged = tags.contains_key(&id);
            let tag = tags.get(&id).cloned().unwrap_or_else(|| {
                Path::new(&info.cwd)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| "?".into())
            });
            // Set aside by the user: out of both counts, and gathered at
            // the top where it stays put. Work beats parking, so a session
            // that starts again shows what it is doing and loses the flag.
            // A session that has ended is off, parked or not.
            let state = if cfg.parked.contains(&tag)
                && !matches!(state, State::Working | State::Capped
                                  | State::Off | State::Older) {
                State::Parked
            } else {
                state
            };
            // While the turn runs, the newest ETA said in it; once the
            // turn has ended, the one its last answer gave, from the hook.
            let at_prompt = info.last == 'a' && !info.turn_open;
            let eta = if !at_prompt && matches!(state, State::Working | State::Yours) {
                running_eta(&info.eta, eta, &clock[11..])
            } else {
                eta
            };
            let state = waits(state, at_prompt, &eta, age);
            // The hook's mark, while the session still stops at that call.
            let ask = if state == State::Yours && info.last == 't' {
                cache.ask.entry(id.clone()).or_insert_with(|| crate::done::ask_mark(&id)).clone()
                    .filter(|(c, _)| c.is_empty() || *c == info.call)
            } else {
                None
            };
            out.push(Session {
                id,
                tag,
                tagged,
                path: path.clone(),
                cwd: info.cwd.clone(),
                state,
                age_secs: age,
                model: info.model.clone(),
                prompt: info.prompt.clone(),
                pid,
                ws: None,
                ctx_k: info.ctx_k,
                at_prompt: info.last == 'a' && !info.turn_open,
                moves,
                eta,
                ask,
            });
        }
    }
    // A session started under a tag and not yet given a prompt has a
    // bookmark and no transcript. It is listed all the same, so its tag
    // is seen to be taken and Enter opens it.
    for (id, tag) in tags.iter().filter(|(id, _)| !seen.contains(*id)) {
        let pid = procs.get(id).copied();
        out.push(Session {
            id: id.clone(),
            tag: tag.clone(),
            tagged: true,
            // No file is there; the name carries the id, which < needs
            // to drop the bookmark.
            path: projects.join("new").join(format!("{id}.jsonl")),
            cwd: bookmark_path(id),
            state: if pid.is_some() { State::Yours } else { State::Off },
            age_secs: 0,
            model: String::new(),
            prompt: "(new, no prompt yet)".into(),
            pid,
            ws: None,
            ctx_k: None,
            at_prompt: pid.is_some(),
            moves: Vec::new(),
            eta: String::new(),
            ask: None,
        });
    }
    order(&mut out);
    out
}

/// The transcripts in a project folder, with their times.
fn transcripts(dir: &Path) -> Vec<(PathBuf, SystemTime)> {
    let Ok(files) = std::fs::read_dir(dir) else { return Vec::new() };
    files.flatten()
        .filter(|f| f.path().extension().is_some_and(|e| e == "jsonl"))
        .filter_map(|f| {
            let md = f.metadata().ok().filter(|m| m.is_file())?;
            Some((f.path(), md.modified().unwrap_or(SystemTime::UNIX_EPOCH)))
        })
        .collect()
}

/// The list's order: by state, then the newest first. A working session
/// writes its transcript every few seconds, so two of them swapped rows
/// on each refresh; they go by name instead. Equal ones go by name too.
pub(crate) fn order(list: &mut [Session]) {
    let age = |s: &Session| if s.state == State::Working { 0 } else { s.age_secs };
    list.sort_by(|a, b| {
        (a.state.rank(), age(a)).cmp(&(b.state.rank(), age(b)))
            .then_with(|| a.tag.cmp(&b.tag))
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// Seconds since `mtime`, from whole seconds of both clock times. Two
/// sessions that changed 0.5 s apart then stay the same age apart on
/// every refresh, where rounding the gap made them trade rows.
fn whole_age(now: SystemTime, mtime: SystemTime) -> u64 {
    let secs = |t: SystemTime| t.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    secs(now).saturating_sub(secs(mtime))
}

/// The folder a bookmark names for its session.
pub fn bookmark_path(id: &str) -> String {
    std::fs::read_to_string(home().join(".cc-sessions/bookmarks.json")).ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["sessions"][id]["path"].as_str().map(str::to_string))
        .unwrap_or_default()
}

/// The tags a bookmark gives its session, joined by commas; empty without one.
/// A rename changes the bookmark at once, while CC_RESUME_TAGS keeps the name
/// the session started with.
pub fn bookmark_tags(id: &str) -> String {
    bookmark_tags_in(&home().join(".cc-sessions/bookmarks.json"), id)
}

fn bookmark_tags_in(path: &Path, id: &str) -> String {
    std::fs::read_to_string(path).ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| {
            v["sessions"][id]["tags"].as_array()
                .map(|a| a.iter().filter_map(|t| t.as_str()).collect::<Vec<_>>().join(","))
        })
        .unwrap_or_default()
}

fn cached_tail(cache: &mut Cache, path: &Path, mtime: SystemTime) -> TailInfo {
    if let Some((t, info)) = cache.tails.get(path) {
        if *t == mtime {
            return info.clone();
        }
    }
    let info = read_tail(path).unwrap_or_default();
    cache.tails.insert(path.to_path_buf(), (mtime, info.clone()));
    info
}

fn read_tail(path: &Path) -> Option<TailInfo> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(TAIL);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = String::new();
    f.read_to_string(&mut buf).ok()?;
    let mut lines: Vec<&str> = buf.lines().collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0); // the first line is almost surely cut mid-record
    }
    let mut info = TailInfo::default();
    // Headless (`claude -p`) vs interactive is per record, and an
    // interactive session that spawns `claude -p` children logs a few
    // sdk-cli lines of its own. So "headless" means every entrypoint
    // seen is sdk-cli and not one is cli, decided after the whole tail.
    let mut saw_sdk = false;
    let mut saw_cli = false;
    let mut local = false;
    for line in lines.iter().rev() {
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let typ = v["type"].as_str().unwrap_or("");
        if info.cwd.is_empty() {
            if let Some(c) = v["cwd"].as_str() {
                info.cwd = c.to_string();
            }
        }
        match v["entrypoint"].as_str() {
            Some("sdk-cli") => saw_sdk = true,
            Some("cli") => saw_cli = true,
            _ => {}
        }
        // An idle compaction writes the summary, a pile of attachments and
        // this note after the last answer: often more than the tail holds.
        // The session still waits at its prompt.
        if typ == "system" && info.last == '\0'
            && v["content"].as_str().is_some_and(|c| c.starts_with("Compacted while idle"))
        {
            info.last = 'a';
        }
        if typ == "assistant" {
            let msg = &v["message"];
            if info.last == '\0' {
                let tools = msg["content"]
                    .as_array()
                    .map(|a| a.iter().any(|b| b["type"] == "tool_use"))
                    .unwrap_or(false);
                info.last = if tools { 't' } else { 'a' };
                info.last_at = v["timestamp"].as_str().and_then(crate::rollup::iso_to_epoch).unwrap_or(0);
                if let Some(id) = msg["content"].as_array()
                    .and_then(|a| a.iter().rev().find(|b| b["type"] == "tool_use"))
                    .and_then(|b| b["id"].as_str())
                {
                    info.call = id.to_string();
                }
                // Claude writes a text or thinking block of its own
                // before the tool call it leads to, each as its own
                // line. Both carry stop_reason "tool_use": the turn
                // goes on. Reading only the content marked such a line
                // 'a' and the row said YOURS while the model was still
                // working, for as long as the next block took.
                info.turn_open = msg["stop_reason"].as_str() == Some("tool_use");
                // A client-written refusal ("<synthetic>") ends the
                // transcript when a usage limit blocks the model. The
                // session then waits for /model or for credits, which
                // nothing else in the row would show.
                if msg["model"].as_str().map(|m| m.starts_with('<')).unwrap_or(false) {
                    let txt = msg["content"]
                        .as_array()
                        .and_then(|a| a.iter().find(|b| b["type"] == "text"))
                        .and_then(|b| b["text"].as_str())
                        .unwrap_or("")
                        .to_lowercase();
                    info.capped = txt.contains("usage credits")
                        || txt.contains("usage limit")
                        || txt.contains("limit reached");
                }
            }
            // Still inside the current turn: the prompt is not reached.
            if info.prompt.is_empty() && info.eta.is_empty() {
                if let Some(e) = msg["content"].as_array().and_then(|a| a.iter().rev()
                    .filter_map(|b| b["text"].as_str())
                    .find_map(crate::done::eta_in))
                {
                    info.eta = e;
                }
            }
            if info.model.is_empty() {
                if let Some(m) = msg["model"].as_str() {
                    // "<synthetic>" is a line the client wrote itself (a
                    // usage-limit refusal, an interrupt notice). No model
                    // served it, so keep looking for the one that did.
                    if !m.starts_with('<') {
                        info.model = short_model(m);
                    }
                }
            }
            if info.ctx_k.is_none() {
                let u = &msg["usage"];
                // Same basis as the CC statusline's percentage: the
                // prompt side of the window, output tokens excluded.
                let total = ["input_tokens", "cache_read_input_tokens",
                             "cache_creation_input_tokens"]
                    .iter()
                    .filter_map(|k| u[*k].as_u64())
                    .sum::<u64>();
                if total > 0 {
                    info.ctx_k = Some(total / 1000);
                }
            }
        } else if typ == "system" && info.model.is_empty() && picked_model(&v).is_some() {
            // /model after the last answer: the pick is the model in use,
            // though no answer carries its name yet.
            info.model = short_model(picked_model(&v).unwrap_or_default());
            local |= info.last == '\0';
        } else if typ == "system" && info.last == '\0'
            && v["subtype"].as_str() == Some("local_command")
        {
            // A command the client ran itself (/model, /effort): its
            // lines follow the last answer, and no turn starts.
            local = true;
        } else if typ == "user" && local && info.last == '\0' && local_command(&v) {
        } else if typ == "user" {
            if info.last == '\0' {
                info.last = 'u';
                info.last_at = v["timestamp"].as_str().and_then(crate::rollup::iso_to_epoch).unwrap_or(0);
            }
            if info.prompt.is_empty() {
                if let Some(p) = user_text(&v["message"]["content"]) {
                    info.prompt = p;
                }
            }
        }
        if info.last != '\0' && !info.model.is_empty() && !info.prompt.is_empty()
            && !info.cwd.is_empty() && info.ctx_k.is_some()
        {
            break;
        }
    }
    info.headless = saw_sdk && !saw_cli;
    Some(info)
}

/// Whether a Claude that started at `start` came after the log's last line,
/// written at `last_at`: then it was resumed, and no turn runs.
fn resumed(last_at: u64, start: Option<u64>) -> bool {
    start.is_some_and(|s| s > last_at)
}

/// The lines a local command leaves in the transcript: the note to the
/// model, and the command itself.
fn local_command(v: &Value) -> bool {
    v["isMeta"].as_bool() == Some(true)
        || v["message"]["content"].as_str()
            .is_some_and(|c| c.starts_with("<command-name>") || c.starts_with("<local-command"))
}

/// A real user prompt: string content, or a text block in the array.
/// Tool results are also type "user" but carry no text block.
fn user_text(content: &Value) -> Option<String> {
    let text = if let Some(s) = content.as_str() {
        s.to_string()
    } else {
        content
            .as_array()?
            .iter()
            .find(|b| b["type"] == "text")?["text"]
            .as_str()?
            .to_string()
    };
    let clean = text.replace('\n', " ");
    let clean = clean.trim();
    if not_the_user(clean) {
        return None;
    }
    Some(clean.chars().take(240).collect())
}

/// The ETA of a running turn: the newest it said, else the mark the turn
/// before left, while that is not past. A turn that ran an hour past the
/// last ETA it said within the tail showed the earlier turn's ETA in red.
fn running_eta(said: &str, mark: String, now: &str) -> String {
    if !said.is_empty() {
        said.to_string()
    } else if crate::done::late(&mark, now) {
        String::new()
    } else {
        mark
    }
}

/// Text in a user entry that the user did not type.
pub fn not_the_user(clean: &str) -> bool {
    if clean.starts_with('<') {
        return true; // system-reminder / command wrapper, not the user
    }
    // Hook feedback and interrupts are typed as user entries but are not
    // the user's prompt; skip them so an earlier real prompt surfaces.
    ["Stop hook feedback:", "[Request interrupted", "Caveat:",
     "Base directory for this skill:", "# ",
     "This session is being continued from"]
        .iter()
        .any(|noise| clean.starts_with(noise))
}

/// A session the list leaves out, old and with no bookmark, read from
/// its transcript: enough to name it and to resume it. Whether a claude
/// still runs on it is for the caller to ask, with `pid_of`.
pub fn stray(path: &Path, tags: &HashMap<String, String>) -> Option<Session> {
    let info = read_tail(path)?;
    let id = path.file_stem()?.to_string_lossy().to_string();
    let age_secs = std::fs::metadata(path).and_then(|m| m.modified()).ok()
        .and_then(|m| SystemTime::now().duration_since(m).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let tagged = tags.contains_key(&id);
    let tag = tags.get(&id).cloned().unwrap_or_else(|| {
        Path::new(&info.cwd)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "?".into())
    });
    Some(Session {
        id, tag, tagged,
        path: path.to_path_buf(),
        cwd: info.cwd,
        state: State::Off,
        age_secs,
        model: info.model,
        prompt: info.prompt,
        pid: None,
        ws: None,
        ctx_k: info.ctx_k,
        at_prompt: false,
        moves: Vec::new(),
        eta: String::new(),
        ask: None,
    })
}

/// The claude that runs this session, if one does. A sweep of every process, so
/// for one question at a time, never for a list.
pub fn pid_of(id: &str) -> Option<u32> {
    claude_procs().get(id).copied()
}

/// The model id of a "/model <id>" line the client ran itself.
fn picked_model(v: &Value) -> Option<&str> {
    let run = &v["commandRun"];
    (run["command"].as_str() == Some("model"))
        .then(|| run["args"].as_str())
        .flatten()
        .filter(|m| m.starts_with("claude-"))
}

/// "claude-fable-5-1[1m]" → "Fable 5.1", "claude-haiku-4-5-20251001" → "Haiku 4.5".
fn short_model(m: &str) -> String {
    let m = m.strip_prefix("claude-").unwrap_or(m);
    let m = m.split('[').next().unwrap_or(m);
    let mut parts = m.split('-');
    let mut name = String::new();
    let mut chars = parts.next().unwrap_or(m).chars();
    if let Some(c) = chars.next() {
        name.extend(c.to_uppercase());
        name.push_str(chars.as_str());
    }
    let ver: Vec<&str> = parts
        .take_while(|p| p.len() <= 2 && p.bytes().all(|b| b.is_ascii_digit()))
        .collect();
    if !ver.is_empty() {
        name.push(' ');
        name.push_str(&ver.join("."));
    }
    name
}

/// {session-uuid → pid} for every running claude. `--resume <uuid>` names
/// its session. A plain `claude` or `claude -c` (cck in a directory) does
/// not, so it is matched to the newest transcript of the project it runs
/// in, which is the one `-c` continues or a new session just wrote.
/// A headless run (`claude -p` from a script) is not a session anyone
/// sits in; twenty of them bury the real list. deck runs `claude -p` too,
/// so a session with a bookmark tag or a running process stays listed.
fn hidden(headless: bool, tagged: bool, running: bool) -> bool {
    headless && !tagged && !running
}

fn claude_procs() -> HashMap<String, u32> {
    let mut out = HashMap::new();
    for (pid, args) in crate::procs::claude_pids() {
        if let Some(id) = named_session(&args) {
            out.insert(id.to_string(), pid);
        } else if let Some(id) = newest_transcript_for(pid) {
            out.entry(id).or_insert(pid);
        }
    }
    out
}

/// The session a claude command line names: `--resume <uuid>`, or
/// `--session-id <uuid>` (deck starts a new session that way, before
/// any transcript exists).
fn named_session(args: &[String]) -> Option<&str> {
    args.windows(2)
        .rev()
        .find(|w| matches!(w[0].as_str(), "--resume" | "--session-id"))
        .map(|w| w[1].as_str())
}

/// The newest transcript in the project directory of a claude process.
/// Claude Code names the project dir after the cwd with every
/// non-alphanumeric character turned into '-'.
fn newest_transcript_for(pid: u32) -> Option<String> {
    let cwd = crate::procs::cwd(pid)?;
    let name: String = cwd
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let dir = home().join(".claude/projects").join(name);
    let mut best: Option<(SystemTime, String)> = None;
    for f in std::fs::read_dir(dir).ok()?.flatten() {
        let p = f.path();
        if p.extension().map(|e| e != "jsonl").unwrap_or(true) {
            continue;
        }
        let Ok(m) = f.metadata().and_then(|m| m.modified()) else { continue };
        let Some(id) = p.file_stem().map(|s| s.to_string_lossy().to_string()) else { continue };
        if best.as_ref().map(|(t, _)| m > *t).unwrap_or(true) {
            best = Some((m, id));
        }
    }
    best.map(|(_, id)| id)
}

/// pid → nearest ancestor (self included) present in the window map.
/// claude runs inside bare inside glass; glass owns the X window.
pub fn window_ancestor(pid: u32, winmap: &HashMap<u32, u32>) -> Option<u32> {
    let mut cur = pid;
    for _ in 0..10 {
        if let Some(ws) = winmap.get(&cur) {
            if *ws != u32::MAX {
                return Some(*ws);
            }
        }
        cur = parent(cur)?;
        if cur <= 1 {
            return None;
        }
    }
    None
}

/// A process's parent, read once: it stays the same while both live.
fn parent(pid: u32) -> Option<u32> {
    thread_local!(static KNOWN: std::cell::RefCell<HashMap<u32, Option<u32>>> = Default::default());
    KNOWN.with(|k| {
        let mut k = k.borrow_mut();
        if k.len() > 4096 {
            k.clear();
        }
        *k.entry(pid).or_insert_with(|| crate::procs::ppid(pid))
    })
}

/// comm names of every descendant process, all threads' children walked.
/// Only called for the handful of live working sessions per tick.
fn descendants(pid: u32) -> Vec<String> {
    let mut out = Vec::new();
    let mut queue = vec![pid];
    let mut steps = 0;
    while let Some(p) = queue.pop() {
        steps += 1;
        if steps > 64 {
            break;
        }
        for (cp, comm) in crate::procs::children(p) {
            out.push(comm);
            queue.push(cp);
        }
    }
    out
}

/// Every session id whose bookmark carries this tag, in any position.
///
/// `c <tag>` resumes the FIRST bookmark holding the tag, so a name that
/// sits on two sessions opens whichever one the file lists first. That
/// is not always the row you pressed, and the second window looks like
/// fleet opening the same session twice. Fleet checks this before it
/// resumes by name.
pub fn tag_owners(tag: &str) -> Vec<String> {
    let mut out = Vec::new();
    let path = home().join(".cc-sessions/bookmarks.json");
    let Ok(text) = std::fs::read_to_string(path) else { return out };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return out };
    if let Some(map) = v["sessions"].as_object() {
        for (id, entry) in map {
            let hit = entry["tags"].as_array()
                .map(|a| a.iter().any(|t| t.as_str() == Some(tag)))
                .unwrap_or(false);
            if hit {
                out.push(id.clone());
            }
        }
    }
    out
}

/// Drop a deleted session's bookmark, so its tags are free for a new one.
pub fn drop_bookmark(id: &str) {
    drop_bookmark_in(&home().join(".cc-sessions/bookmarks.json"), id);
}

fn drop_bookmark_in(path: &Path, id: &str) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let Ok(mut v) = serde_json::from_str::<Value>(&text) else { return };
    if v["sessions"].as_object_mut().and_then(|m| m.remove(id)).is_none() {
        return;
    }
    // A new file renamed over the old, so a reader never sees half of it.
    let tmp = path.with_extension("json.tmp");
    if let Ok(t) = serde_json::to_string_pretty(&v) {
        if std::fs::write(&tmp, t + "\n").is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

/// Set the folder a bookmarked session starts in. False when the
/// session has no bookmark.
pub fn set_folder(id: &str, dir: &str) -> bool {
    set_folder_in(&home().join(".cc-sessions/bookmarks.json"), id, dir)
}

fn set_folder_in(path: &Path, id: &str, dir: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else { return false };
    let Ok(mut v) = serde_json::from_str::<Value>(&text) else { return false };
    if !v["sessions"][id].is_object() {
        return false;
    }
    v["sessions"][id]["path"] = Value::String(dir.to_string());
    let tmp = path.with_extension("json.tmp");
    let Ok(t) = serde_json::to_string_pretty(&v) else { return false };
    std::fs::write(&tmp, t + "\n").is_ok() && std::fs::rename(&tmp, path).is_ok()
}

pub fn load_tags() -> HashMap<String, String> {
    let mut out = HashMap::new();
    let path = home().join(".cc-sessions/bookmarks.json");
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return out,
    };
    let v: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return out,
    };
    if let Some(map) = v["sessions"].as_object() {
        for (id, entry) in map {
            if let Some(tag) = entry["tags"].as_array().and_then(|t| t.first()) {
                if let Some(s) = tag.as_str() {
                    out.insert(id.clone(), s.to_string());
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_close_in_time_keep_their_rows() {
        use std::time::Duration;
        let at = |ms: u64| SystemTime::UNIX_EPOCH + Duration::from_millis(ms);
        // Changed 0.5 s apart: the same gap at every refresh. Rounding
        // the gap gave 0 at 110.5 and 1 at 110.9, and the rows traded.
        for now in [110_500, 110_900, 111_200] {
            assert_eq!(whole_age(at(now), at(100_800)), whole_age(at(now), at(101_300)) + 1);
        }
        let one = |tag: &str, state, age_secs| Session {
            id: tag.into(), tag: tag.into(), cwd: String::new(), path: Default::default(),
            state, tagged: true, age_secs, model: String::new(), prompt: String::new(),
            pid: None, ws: None, ctx_k: None, at_prompt: false, moves: Vec::new(),
            eta: String::new(), ask: None,
        };
        let tags = |l: &[Session]| l.iter().map(|s| s.tag.clone()).collect::<Vec<_>>();
        // Two working sessions keep their order whichever wrote last.
        for (a, b) in [(1, 3), (3, 1)] {
            let mut l = vec![one("web", State::Working, a), one("deck", State::Working, b), one("old", State::Yours, 9)];
            order(&mut l);
            assert_eq!(tags(&l), ["old", "deck", "web"]);
        }
        // Waiting ones go newest first, and equal ones by name.
        let mut l = vec![one("b", State::Yours, 5), one("c", State::Yours, 2), one("a", State::Yours, 5)];
        order(&mut l);
        assert_eq!(tags(&l), ["c", "a", "b"]);
    }

    #[test]
    fn a_deck_session_is_not_hidden_as_a_script_run() {
        assert!(hidden(true, false, false));
        assert!(!hidden(true, true, false));
        assert!(!hidden(true, false, true));
        assert!(!hidden(false, false, false));
    }

    #[test]
    fn a_model_change_after_an_answer_leaves_the_session_at_its_prompt() {
        let done = text("done", "end_turn");
        let note = r#"{"type":"user","isMeta":true,"message":{"content":"<local-command-caveat>ran directly</local-command-caveat>"}}"#;
        let cmd = r#"{"type":"user","message":{"content":"<command-name>/model</command-name>"}}"#;
        let out = r#"{"type":"system","subtype":"local_command","content":"<local-command-stdout>Set model</local-command-stdout>"}"#;
        assert!(at_prompt("model", &[PROMPT, &done, note, cmd, out]));
        // A skill started with a slash has no local_command line: a turn runs.
        assert!(!at_prompt("skill", &[PROMPT, &done, cmd]));
    }

    #[test]
    fn a_running_turn_drops_a_past_eta_of_the_turn_before() {
        assert_eq!(running_eta("", "14:45".into(), "15:40"), "");
        assert_eq!(running_eta("", "16:05".into(), "15:40"), "16:05");
        assert_eq!(running_eta("18:00", "14:45".into(), "15:40"), "18:00");
        assert_eq!(running_eta("", "?".into(), "15:40"), "?");
    }

    const PROMPT: &str = r#"{"type":"user","cwd":"/x","entrypoint":"cli","message":{"content":"do it"}}"#;

    fn text(t: &str, stop: &str) -> String {
        serde_json::json!({"type": "assistant", "message": {
            "model": "claude-opus-5-5", "stop_reason": stop,
            "usage": {"input_tokens": 1000},
            "content": [{"type": "text", "text": t}]}})
        .to_string()
    }

    const TOOL: &str = r#"{"type":"assistant","message":{"model":"claude-opus-5-5","stop_reason":"tool_use","content":[{"type":"tool_use","name":"Bash"}]}}"#;
    const RESULT: &str = r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"ok"}]}}"#;

    /// Whether the transcript ends on a finished answer.
    fn at_prompt(name: &str, lines: &[&str]) -> bool {
        let path = std::env::temp_dir()
            .join(format!("fleet-test-{}-{}.jsonl", std::process::id(), name));
        std::fs::write(&path, lines.join("\n")).unwrap();
        let info = read_tail(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        info.last == 'a' && !info.turn_open
    }

    #[test]
    fn a_claude_started_after_a_cut_off_turn_waits_at_its_prompt() {
        let tool = r#"{"type":"assistant","timestamp":"2026-12-10T21:52:17.304Z","message":{"model":"claude-opus-5-5","stop_reason":"tool_use","content":[{"type":"tool_use","name":"Bash"}]}}"#;
        let result = r#"{"type":"user","timestamp":"2026-12-10T21:58:22.000Z","message":{"content":[{"type":"tool_result","content":"ok"}]}}"#;
        let path = std::env::temp_dir().join(format!("fleet-test-{}-cut.jsonl", std::process::id()));
        std::fs::write(&path, [PROMPT, tool, result].join("\n")).unwrap();
        let info = read_tail(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(info.last, 'u');
        let at = crate::rollup::iso_to_epoch("2026-12-10T21:58:22Z").unwrap();
        assert_eq!(info.last_at, at);
        assert!(resumed(info.last_at, Some(at + 34)), "started after the result: resumed");
        assert!(!resumed(info.last_at, Some(at - 3600)), "started before: the turn runs");
        assert!(!resumed(info.last_at, None));
    }

    #[test]
    fn a_model_picked_after_the_last_answer_is_the_model_shown() {
        let done = text("done", "end_turn");
        let out = r#"{"type":"system","subtype":"local_command","commandRun":{"command":"model","args":"claude-fable-5-2"}}"#;
        let path = std::env::temp_dir().join(format!("fleet-test-{}-picked.jsonl", std::process::id()));
        std::fs::write(&path, [PROMPT, &done, out].join("\n")).unwrap();
        let info = read_tail(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(info.model, "Fable 5.2");
        assert!(info.last == 'a' && !info.turn_open);
    }

    #[test]
    fn a_new_folder_is_written_to_the_bookmark_only() {
        let path = std::env::temp_dir().join(format!("fleet-test-{}-folder.json", std::process::id()));
        std::fs::write(&path, r#"{"sessions":{"a":{"path":"/x","tags":["fw"]}},"version":2}"#).unwrap();
        assert!(set_folder_in(&path, "a", "/new"));
        assert!(!set_folder_in(&path, "b", "/new"), "no bookmark, nothing to set");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(v["sessions"]["a"]["path"], "/new");
        assert_eq!(v["sessions"]["a"]["tags"][0], "fw");
        assert!(v["sessions"].get("b").is_none());
    }

    #[test]
    fn a_renamed_session_files_its_answer_under_the_new_tag() {
        let path = std::env::temp_dir().join(format!("fleet-test-{}-tags.json", std::process::id()));
        std::fs::write(&path, r#"{"sessions":{"a":{"path":"/x","tags":["web","old"]}},"version":2}"#).unwrap();
        let (a, b) = (bookmark_tags_in(&path, "a"), bookmark_tags_in(&path, "b"));
        let _ = std::fs::remove_file(&path);
        assert_eq!(a, "web,old");
        assert_eq!(b, "", "no bookmark, no tags");
    }

    #[test]
    fn a_deleted_session_frees_its_tag() {
        let path = std::env::temp_dir().join(format!("fleet-test-{}-bookmarks.json", std::process::id()));
        std::fs::write(&path, r#"{"sessions":{"a":{"path":"/x","tags":["fw"]},"b":{"path":"/y","tags":["sys"]}},"version":2}"#).unwrap();
        drop_bookmark_in(&path, "a");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(v["sessions"].get("a").is_none());
        assert_eq!(v["sessions"]["b"]["tags"][0], "sys");
        assert_eq!(v["version"], 2);
    }

    #[test]
    fn a_finished_answer_waits_at_the_prompt() {
        let a = text("Built.", "end_turn");
        assert!(at_prompt("open", &[PROMPT, TOOL, RESULT, &a]));
        assert!(!at_prompt("closed", &[PROMPT, &a, PROMPT]), "a new prompt has the turn");
    }

    #[test]
    fn a_note_before_a_tool_call_is_not_an_answer() {
        let note = text("One moment.", "tool_use");
        // Claude still has the turn: the note is the newest line.
        assert!(!at_prompt("note", &[PROMPT, &note]));
    }

    #[test]
    fn an_idle_compaction_leaves_the_session_at_its_prompt() {
        let summary = r#"{"type":"user","isCompactSummary":true,"message":{"content":"This session is being continued"}}"#;
        let idle = r#"{"type":"system","subtype":"informational","content":"Compacted while idle, before the prompt cache expired"}"#;
        assert!(at_prompt("idle", &[summary, idle]));
        assert!(!at_prompt("summary", &[PROMPT, summary]), "a compaction inside a turn");
    }

    #[test]
    fn a_session_waiting_on_its_own_work_is_not_the_users() {
        use State::*;
        let w = |state, at_prompt, eta, age| waits(state, at_prompt, eta, age) == Waits;
        assert!(w(Yours, true, "13:55", 60));
        assert!(w(Yours, true, "?", 60));
        assert!(!w(Yours, true, "", 60));
        assert!(!w(Yours, false, "13:55", 60), "a permission dialog is YOURS");
        assert!(w(Idle, true, "13:55", 2400));
        assert!(!w(Idle, true, "?", 2400));
        assert!(!w(Idle, true, "13:55", 7 * 3600), "a left-over");
        assert!(!w(Working, true, "13:55", 60));
        assert!(!w(Parked, true, "13:55", 60));
    }

    #[test]
    fn a_session_is_named_by_resume_or_session_id() {
        let args = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert_eq!(named_session(&args("claude --resume abc")), Some("abc"));
        assert_eq!(named_session(&args("claude -p --session-id def --verbose")), Some("def"));
        assert_eq!(named_session(&args("claude -c")), None);
    }
}
