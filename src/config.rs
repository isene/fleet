//! ~/.fleetrc — plain text, whitespace-separated, '#' comments.
//!
//!   inbox <label> <dir> <glob>     a folder to watch for arriving items
//!   consume <dir> <glob>...        a picture Claude reads from <dir> whose
//!                                  name matches a glob (any case) is deleted
//!                                  afterwards; a prompt naming scrot lists
//!                                  the newest of them. None by default
//!   recent_days N                  sessions younger than this are listed
//!   idle_mins N                    older than this and a session is "idle"
//!   inbox_days N                   inbox items younger than this are shown
//!   ctx_window_k N                 context window in k tokens (default 1000);
//!                                  CTX turns yellow at 50 % and red at 75 %
//!                                  of it, like the CC statusline
//!   autowake <tag>                 fleet asks this session to check its
//!                                  messages as soon as one lands (key a)
//!   dim off                        deck leaves its glass bright when a
//!                                  session goes idle (default: it dims to
//!                                  20% after idle_mins; key Ctrl-D)
//!   dim <tag> on|off               the same for one session (key D)
//!   parked <tag>                   a session to leave alone: listed, but
//!                                  not counted and sorted to the bottom
//!   session <tag> <ws> [bg]        where a resumed session's glass opens
//!                                  (ws is 1-based, or '-' for none; bg is
//!                                  the glass background as BARE hex, e.g.
//!                                  1a1a2e — no leading '#', which the file
//!                                  reads as a comment)
//!
//! Any `inbox` line in the file REPLACES the built-in watches, so other
//! users adapt fleet to their own drop points. The defaults encode this
//! machine's conventions: laptop screenshots land in ~ as *_scrot.png,
//! phone items (screenshots, files) land in ~/.transfer.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub struct Watch {
    pub label: String,
    pub dir: PathBuf,
    pub glob: String,
}

/// Where a resumed session's glass opens, and in what colour. Both
/// optional: a tag may set only a workspace, only a background, or both.
#[derive(Clone, Default)]
pub struct SessionPref {
    pub ws: Option<u32>,      // 0-based; None = wherever fleet is
    pub bg: Option<String>,   // glass background hex, e.g. "#1a1a2e"
    pub title: Option<String>, // window title, kept from Claude Code's own
}

pub struct Config {
    pub watches: Vec<Watch>,
    pub recent_days: u64,
    pub idle_mins: u64,
    pub inbox_days: u64,
    pub ctx_window_k: u64,
    pub session_prefs: HashMap<String, SessionPref>,
    /// Tags the user has told fleet to stop nagging about. Cleared the
    /// moment such a session starts working again.
    pub parked: HashSet<String>,
    /// Sessions fleet wakes by itself when a bus message lands for them.
    pub autowake: HashSet<String>,
    /// deck dims its glass when a turn ends: for all sessions, and for
    /// the ones set apart from that.
    pub dim: bool,
    pub dim_tags: HashMap<String, bool>,
    /// Folders whose pictures are used up once Claude reads them, each
    /// with its name patterns, lowercased.
    pub consume: Vec<(PathBuf, Vec<String>)>,
}

/// A 1-based workspace field from the config ('-' = none) to 0-based.
fn parse_ws(s: &str) -> Option<u32> {
    if s == "-" {
        None
    } else {
        s.parse::<u32>().ok().map(|n| n.saturating_sub(1))
    }
}

/// The folders inotify says changed since the last tick. None: read
/// every folder again (the first tick, every 30 s, events the kernel lost).
#[derive(Default)]
pub struct Changed(pub Option<HashSet<PathBuf>>);

impl Changed {
    pub fn has(&self, dir: &Path) -> bool {
        self.0.as_ref().is_none_or(|s| s.contains(dir))
    }
}

/// What each folder held when last read. A folder is read again only
/// after it changed.
pub struct DirCache<T>(HashMap<PathBuf, T>);

impl<T> Default for DirCache<T> {
    fn default() -> Self {
        DirCache(HashMap::new())
    }
}

impl<T> DirCache<T> {
    pub fn get(&mut self, dir: &Path, changed: &Changed, read: impl FnOnce(&Path) -> T) -> &T {
        if changed.has(dir) || !self.0.contains_key(dir) {
            let v = read(dir);
            self.0.insert(dir.to_path_buf(), v);
        }
        &self.0[dir]
    }
}

/// The folders in `dir`, dot folders and links to folders too.
pub fn subdirs(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|it| it.flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir() || (t.is_symlink() && e.path().is_dir())))
            .map(|e| e.path())
            .collect())
        .unwrap_or_default()
}

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into()))
}

fn expand(p: &str) -> PathBuf {
    if p == "~" {
        home()
    } else if let Some(rest) = p.strip_prefix("~/") {
        home().join(rest)
    } else {
        PathBuf::from(p)
    }
}

impl Config {
    pub fn load() -> Config {
        let mut cfg = Config {
            watches: Vec::new(),
            recent_days: 7,
            idle_mins: 30,
            inbox_days: 3,
            ctx_window_k: 1000,
            session_prefs: HashMap::new(),
            parked: HashSet::new(),
            autowake: HashSet::new(),
            dim: true,
            dim_tags: HashMap::new(),
            consume: Vec::new(),
        };
        let mut have_inbox = false;
        if let Ok(text) = std::fs::read_to_string(home().join(".fleetrc")) {
            for line in text.lines() {
                // `title <tag> <text>`: read before the comment cut, since
                // a title may well hold a '#' ("#rust").
                if let Some(rest) = line.strip_prefix("title ") {
                    if let Some((tag, t)) = rest.trim().split_once(char::is_whitespace) {
                        cfg.session_prefs.entry(tag.to_string()).or_default().title = Some(t.trim().to_string());
                    }
                    continue;
                }
                let line = line.split('#').next().unwrap_or("");
                let f: Vec<&str> = line.split_whitespace().collect();
                match f.as_slice() {
                    ["inbox", label, dir, glob] => {
                        have_inbox = true;
                        cfg.watches.push(Watch {
                            label: label.to_string(),
                            dir: expand(dir),
                            glob: glob.to_string(),
                        });
                    }
                    ["consume", dir, globs @ ..] if !globs.is_empty() => {
                        cfg.consume.push((expand(dir), globs.iter().map(|g| g.to_lowercase()).collect()));
                    }
                    ["recent_days", n] => cfg.recent_days = n.parse().unwrap_or(cfg.recent_days),
                    ["idle_mins", n] => cfg.idle_mins = n.parse().unwrap_or(cfg.idle_mins),
                    ["ctx_window_k", n] => cfg.ctx_window_k = n.parse().unwrap_or(cfg.ctx_window_k),
                    ["inbox_days", n] => cfg.inbox_days = n.parse().unwrap_or(cfg.inbox_days),
                    ["parked", tag] => {
                        cfg.parked.insert(tag.to_string());
                    }
                    ["autowake", tag] => {
                        cfg.autowake.insert(tag.to_string());
                    }
                    ["dim", v] => cfg.dim = *v != "off",
                    ["dim", tag, v] => {
                        cfg.dim_tags.insert(tag.to_string(), *v != "off");
                    }
                    ["session", tag, ws] => {
                        cfg.session_prefs.entry(tag.to_string()).or_default().ws = parse_ws(ws);
                    }
                    ["session", tag, ws, bg] => {
                        let p = cfg.session_prefs.entry(tag.to_string()).or_default();
                        p.ws = parse_ws(ws);
                        p.bg = Some(bg.trim_start_matches('#').to_string());
                    }
                    _ => {}
                }
            }
        }
        if !have_inbox {
            cfg.watches.push(Watch {
                label: "scrots".into(),
                dir: home(),
                glob: "*_scrot.png".into(),
            });
            cfg.watches.push(Watch {
                label: "phone".into(),
                dir: home().join(".transfer"),
                glob: "*".into(),
            });
        }
        cfg
    }
}

impl Config {
    /// Whether `path` is a file straight in a `consume` folder whose name
    /// matches one of its globs, in any case. A dot file only when the
    /// glob starts with a dot.
    pub fn consumed(&self, path: &Path) -> bool {
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else { return false };
        let name = name.to_string_lossy().to_lowercase();
        self.consume.iter().any(|(d, globs)| {
            d == dir && globs.iter().any(|g| !(name.starts_with('.') && !g.starts_with('.')) && glob_match(g, &name))
        })
    }
}

/// Update-or-insert the `session <tag> ...` and `title <tag> ...` lines
/// in ~/.fleetrc, keeping every other line. A part left empty removes
/// its line.
/// Atomic (temp + rename) so a reload never sees a half-written file.
pub fn write_session_pref(tag: &str, pref: &SessionPref) {
    let path = home().join(".fleetrc");
    let mut lines: Vec<String> = std::fs::read_to_string(&path)
        .map(|t| t.lines().map(String::from).collect())
        .unwrap_or_default();
    lines.retain(|l| {
        let f: Vec<&str> = l.split('#').next().unwrap_or("").split_whitespace().collect();
        let titled = l.strip_prefix("title ").is_some_and(|r| r.split_whitespace().next() == Some(tag));
        !(f.len() >= 2 && f[0] == "session" && f[1] == tag) && !titled
    });
    if let Some(t) = pref.title.as_ref().filter(|t| !t.is_empty()) {
        lines.push(format!("title {} {}", tag, t));
    }
    if pref.ws.is_some() || pref.bg.is_some() {
        let ws = pref.ws.map(|w| (w + 1).to_string()).unwrap_or_else(|| "-".into());
        let mut line = format!("session {} {}", tag, ws);
        if let Some(bg) = &pref.bg {
            line.push(' ');
            line.push_str(bg.trim_start_matches('#'));
        }
        lines.push(line);
    }
    let tmp = path.with_extension("fleetrc.tmp");
    let body = lines.join("\n") + "\n";
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Rewrite every `parked` line in ~/.fleetrc, keeping the rest. Called
/// when the user parks a session and when a parked one starts working,
/// so it is a handful of writes a day rather than one per tick.
pub fn write_parked(parked: &HashSet<String>) {
    write_tags("parked", parked);
}

/// The same for `autowake` lines, written when `a` toggles a session.
pub fn write_autowake(tags: &HashSet<String>) {
    write_tags("autowake", tags);
}

/// The `dim` lines, written when `i` or `I` changes one: `dim off` while
/// no session dims by default, then each session set apart.
pub fn write_dim(all: bool, tags: &HashMap<String, bool>) {
    let mut lines: Vec<String> = tags.iter()
        .map(|(t, on)| format!("dim {} {}", t, if *on { "on" } else { "off" }))
        .collect();
    lines.sort();
    if !all {
        lines.insert(0, "dim off".into());
    }
    write_lines("dim", lines);
}

fn write_tags(key: &str, tags: &HashSet<String>) {
    let mut tags: Vec<&String> = tags.iter().collect();
    tags.sort();
    write_lines(key, tags.iter().map(|t| format!("{} {}", key, t)).collect());
}

/// Swap every `key` line in ~/.fleetrc for `new`, keeping the rest.
fn write_lines(key: &str, new: Vec<String>) {
    let path = home().join(".fleetrc");
    let mut lines: Vec<String> = std::fs::read_to_string(&path)
        .map(|t| t.lines().map(String::from).collect())
        .unwrap_or_default();
    lines.retain(|l| {
        let f: Vec<&str> = l.split('#').next().unwrap_or("").split_whitespace().collect();
        !(f.len() >= 2 && f[0] == key)
    });
    lines.extend(new);
    let tmp = path.with_extension("fleetrc.tmp");
    let body = lines.join("\n") + "\n";
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Minimal glob: '*' matches any run, '?' one char. Case-sensitive.
pub fn glob_match(pat: &str, name: &str) -> bool {
    fn rec(p: &[u8], n: &[u8]) -> bool {
        match (p.first(), n.first()) {
            (None, None) => true,
            (Some(b'*'), _) => rec(&p[1..], n) || (!n.is_empty() && rec(p, &n[1..])),
            (Some(b'?'), Some(_)) => rec(&p[1..], &n[1..]),
            (Some(a), Some(b)) if a == b => rec(&p[1..], &n[1..]),
            _ => false,
        }
    }
    rec(pat.as_bytes(), name.as_bytes())
}

/// Tests share one process and one $HOME. A test that reads or writes
/// under it takes this first: it locks the others out and points $HOME at
/// an empty folder of its own, so no test touches the real one.
#[cfg(test)]
pub fn test_home(name: &str) -> (std::sync::MutexGuard<'static, ()>, PathBuf) {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("fleet-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("HOME", &dir);
    (guard, dir)
}

#[cfg(test)]
mod title_tests {
    use super::*;

    #[test]
    fn a_title_with_a_hash_survives_a_write_and_a_load() {
        let (_lock, dir) = test_home("title");
        std::fs::write(dir.join(".fleetrc"), "session rust 3 280800\nparked x\n").unwrap();
        let mut p = Config::load().session_prefs.remove("rust").unwrap();
        p.title = Some("#rust work".into());
        write_session_pref("rust", &p);
        let back = Config::load().session_prefs.remove("rust").unwrap();
        assert_eq!(back.title.as_deref(), Some("#rust work"));
        assert_eq!((back.ws, back.bg.as_deref()), (Some(2), Some("280800")));
        p.title = None;
        write_session_pref("rust", &p);
        let text = std::fs::read_to_string(dir.join(".fleetrc")).unwrap();
        assert!(!text.contains("title"), "{text}");
        assert!(text.contains("parked x"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod dim_tests {
    use super::*;

    #[test]
    fn the_dim_lines_survive_a_write_and_a_load() {
        let (_lock, dir) = test_home("dim");
        std::fs::write(dir.join(".fleetrc"), "parked x\ndim old on\n").unwrap();
        assert!(Config::load().dim, "a session dims unless told not to");
        let tags: HashMap<String, bool> = [("ci".to_string(), true), ("pf".to_string(), false)].into();
        write_dim(false, &tags);
        let text = std::fs::read_to_string(dir.join(".fleetrc")).unwrap();
        assert_eq!(text, "parked x\ndim off\ndim ci on\ndim pf off\n");
        let c = Config::load();
        assert_eq!((c.dim, c.dim_tags), (false, tags));
        // Back on for all, with nobody set apart: no dim line is left.
        write_dim(true, &HashMap::new());
        assert_eq!(std::fs::read_to_string(dir.join(".fleetrc")).unwrap(), "parked x\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_in_a_consume_folder_is_used_up_and_nothing_else() {
        let (_lock, home) = test_home("consume");
        let read = |p: &str| Config::load().consumed(&home.join(p));
        assert!(!read("a_scrot.png"), "no consume line, nothing is used up");
        std::fs::write(home.join(".fleetrc"), "consume ~ *_scrot.png\nconsume ~/.transfer *.png *.jpg\n").unwrap();
        assert!(read("a_scrot.png"));
        assert!(read(".transfer/Screenshot_1.JPG"), "any case");
        assert!(!read(".transfer/book.pdf"));
        assert!(!read("photo.png"), "only scrot's own files in ~");
        assert!(!read("Pics/a_scrot.png"), "only straight in the folder");
        assert!(!read(".transfer/.hidden.png"));
        let _ = std::fs::remove_dir_all(home);
    }
}
