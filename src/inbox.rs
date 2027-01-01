//! Inbox scan: items recently arrived in the watched drop points.
//!
//! One readdir per watch per refresh, mtime-filtered. Dotfiles and
//! directories are skipped so a `*` glob on a busy folder stays sane.

use crate::config::{glob_match, Config};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub struct Item {
    pub label: String,
    pub path: PathBuf,
    pub name: String,
    pub age_secs: u64,
}

#[derive(Clone)]
pub struct LogEntry {
    pub dest: String,
    /// Sender tag, from the message's trailing `-- <tag>` line. "?" when
    /// unsigned. Empty for delivered-log rows, whose sender is not kept.
    pub from: String,
    pub text: String,
    pub ts: u64,
    /// The mailbox file, for rows that still have one. Delivered traffic
    /// in the log popup has none: the file is gone by then.
    pub path: Option<PathBuf>,
}

/// The sender tag a message signs off with. Two conventions in the
/// wild: bus messages end `-- <tag>`, phone-relay ones `/<tag>` (often
/// `/asm (chasm session)`). Returns the bare tag, no sigil. None when
/// unsigned.
fn parse_sender(raw: &str) -> Option<String> {
    for line in raw.lines().rev() {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("-- ") {
            let tag = rest.split_whitespace().next().unwrap_or("");
            if !tag.is_empty() {
                return Some(tag.to_string());
            }
        }
        if let Some(rest) = l.strip_prefix('/') {
            // `/freewill` or `/asm (chasm session)` — the tag is the
            // first word, letters/digits/-/_ only (skip real paths).
            let tag: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            if !tag.is_empty() && tag.len() == rest.split_whitespace().next().unwrap_or("").len() {
                return Some(tag);
            }
        }
    }
    None
}

/// Messages sitting in the bus and relay mailboxes, not yet delivered.
/// Newest first. These rows live in the INBOX pane; delivered traffic
/// lives in the log popup.
/// A message the phone sent: the fleet server names it <time>-phone.msg.
pub fn from_phone(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with("-phone.msg"))
}

/// A message a program sent with a name that ends in -open.msg (kastrup,
/// for a view with "bus"). Like one from the phone, it opens its session
/// when the session is off.
pub fn opens(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with("-open.msg"))
}

/// The bus and relay folders and the inbox folders as last read, each
/// read again only after it changed.
#[derive(Default)]
pub struct Cache {
    roots: crate::config::DirCache<Vec<PathBuf>>,
    mail: crate::config::DirCache<Vec<LogEntry>>,
    /// By folder and pattern: two inbox lines may share a folder.
    items: std::collections::HashMap<(PathBuf, String), Vec<(PathBuf, SystemTime)>>,
}

pub fn pending() -> Vec<LogEntry> {
    pending_in(&mut Cache::default(), &Default::default())
}

pub fn pending_in(cache: &mut Cache, changed: &crate::config::Changed) -> Vec<LogEntry> {
    let mut out = Vec::new();
    for root in [crate::config::home().join(".fleet/bus"),
                 crate::config::home().join(".fleet/relay")] {
        let dirs = cache.roots.get(&root, changed, crate::config::subdirs).clone();
        for d in dirs {
            let dest = d.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            // Skip any dotdir (an old .stfolder from Syncthing, say).
            if dest.starts_with('.') {
                continue;
            }
            out.extend(cache.mail.get(&d, changed, |d| mailbox(d, &dest)).iter().cloned());
        }
    }
    out.sort_by(|a, b| b.ts.cmp(&a.ts));
    out
}

/// The messages in one mailbox folder.
fn mailbox(dir: &Path, dest: &str) -> Vec<LogEntry> {
    let now = SystemTime::now();
    let mut out = Vec::new();
    let files = match std::fs::read_dir(dir) {
        Ok(f) => f,
        Err(_) => return out,
    };
    for f in files.flatten() {
        let p = f.path();
        let name = f.file_name().to_string_lossy().to_string();
        // The bus stores one plain file per message, any name, no
        // extension (the receiving hook reads them all). Skip only
        // dotfiles (.stfolder) and subdirectories.
        if name.starts_with('.') {
            continue;
        }
        if f.file_type().map(|t| !t.is_file()).unwrap_or(true) {
            continue;
        }
        let ts = f
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or_else(|| {
                now.duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            });
        let raw = std::fs::read_to_string(&p).unwrap_or_default();
        let from = parse_sender(&raw).unwrap_or_else(|| "?".into());
        let text: String = raw
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(120)
            .collect();
        out.push(LogEntry { dest: dest.to_string(), from, text, ts, path: Some(p) });
    }
    out
}

/// Open and close each message waiting for `tag`, changing nothing. A
/// session that reads its own messages (deck under gluon) watches its
/// mailbox for a file closed after writing, so this asks it to read them.
pub fn nudge(tag: &str) -> usize {
    let home = crate::config::home();
    [".fleet/bus", ".fleet/relay"].iter().map(|r| nudge_tag(&home.join(r), tag)).sum()
}

/// Nudge every folder under `root` named `tag` in any case: the phone
/// wrote relay/brix for the session tagged "Brix" (1 Jan 2027).
fn nudge_tag(root: &Path, tag: &str) -> usize {
    let Ok(dirs) = std::fs::read_dir(root) else { return 0 };
    dirs.flatten()
        .filter(|d| d.file_name().to_string_lossy().eq_ignore_ascii_case(tag))
        .map(|d| nudge_in(&d.path()))
        .sum()
}

fn nudge_in(dir: &Path) -> usize {
    let Ok(files) = std::fs::read_dir(dir) else { return 0 };
    files
        .flatten()
        .filter(|f| !f.file_name().to_string_lossy().starts_with('.'))
        .filter(|f| f.file_type().is_ok_and(|t| t.is_file()))
        .filter(|f| std::fs::OpenOptions::new().append(true).open(f.path()).is_ok())
        .count()
}

/// Tail of ~/.fleet/log: the delivered bus traffic, newest first.
/// The hook appends deliveries; fleet appends phone-bound sends it sees.
pub fn log_tail(n: usize) -> Vec<LogEntry> {
    let path = crate::config::home().join(".fleet/log");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    text.lines()
        .rev()
        .take(n)
        .filter_map(|l| {
            let mut f = l.splitn(3, '\t');
            let ts: u64 = f.next()?.parse().ok()?;
            let dest = f.next()?.to_string();
            let text = f.next()?.to_string();
            Some(LogEntry { dest, from: String::new(), text, ts, path: None })
        })
        .collect()
}

pub fn scan(cfg: &Config) -> Vec<Item> {
    scan_in(cfg, &mut Cache::default(), &Default::default())
}

pub fn scan_in(cfg: &Config, cache: &mut Cache, changed: &crate::config::Changed) -> Vec<Item> {
    let now = SystemTime::now();
    let max_age = cfg.inbox_days * 86400;
    let mut out = Vec::new();
    for w in &cfg.watches {
        let key = (w.dir.clone(), w.glob.clone());
        if changed.has(&w.dir) || !cache.items.contains_key(&key) {
            cache.items.insert(key.clone(), matching(&w.dir, &w.glob));
        }
        for (path, mtime) in &cache.items[&key] {
            let age = now.duration_since(*mtime).map(|d| d.as_secs()).unwrap_or(u64::MAX);
            if age <= max_age {
                out.push(Item {
                    label: w.label.clone(),
                    path: path.clone(),
                    name: path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                    age_secs: age,
                });
            }
        }
    }
    out.sort_by_key(|i| i.age_secs);
    out
}

/// The files in `dir` whose names match `glob`, with their times. A dot
/// file only when the pattern starts with a dot.
fn matching(dir: &Path, glob: &str) -> Vec<(PathBuf, SystemTime)> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries.flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            !(name.starts_with('.') && !glob.starts_with('.')) && glob_match(glob, &name)
        })
        .filter_map(|e| {
            let md = e.metadata().ok().filter(|m| m.is_file())?;
            Some((e.path(), md.modified().unwrap_or(SystemTime::UNIX_EPOCH)))
        })
        .collect()
}

/// What e opens for a pending message: who it goes to, then the message.
pub fn edit_text(dest: &str, text: &str) -> String {
    format!("To: {dest}\n\n{}\n", text.trim())
}

/// A message edited with e, written back: in the mailbox its To line
/// names, or deleted when nothing is left of it. Returns the new address
/// (None when nothing was written) and what happened, for the flash line.
pub fn save_edit(path: &Path, edited: &str) -> (Option<String>, String) {
    let (head, body) = edited.split_once('\n').unwrap_or((edited, ""));
    let to = head.strip_prefix("To:").map(|t| t.trim().trim_start_matches('#'))
        .filter(|t| !t.is_empty() && !t.contains('/') && !t.starts_with('.'));
    let (Some(to), Some(root), Some(name)) = (to, path.parent().and_then(Path::parent), path.file_name()) else {
        return (None, "the first line must be To: <tag>, so the message is unchanged".into());
    };
    if !path.exists() {
        return (None, "the message was delivered while you edited it".into());
    }
    let body = body.trim();
    if body.is_empty() {
        let _ = std::fs::remove_file(path);
        return (None, "message deleted".into());
    }
    // Written beside the mailboxes and moved in whole, so a hook never
    // reads half of it; a name with a dot is no mailbox to fleet or the hook.
    let tmp = root.join(".edit.tmp");
    let new = root.join(to).join(name);
    let moved = std::fs::create_dir_all(root.join(to)).is_ok()
        && std::fs::write(&tmp, format!("{body}\n")).is_ok()
        && std::fs::rename(&tmp, &new).is_ok();
    if !moved {
        return (None, format!("could not write the message to {to}"));
    }
    if new != path {
        let _ = std::fs::remove_file(path);
    }
    (Some(to.to_string()), format!("message to {to} saved"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_edited_message_moves_to_the_mailbox_on_its_to_line() {
        let (_lock, home) = crate::config::test_home("edit-message");
        let bus = home.join(".fleet/bus");
        std::fs::create_dir_all(bus.join("pip")).unwrap();
        let old = bus.join("pip/20261205-a.txt");
        std::fs::write(&old, "Fix the rail.\n-- CHasm\n").unwrap();
        let text = super::edit_text("pip", "Fix the rail.\n-- CHasm\n");
        assert_eq!(text, "To: pip\n\nFix the rail.\n-- CHasm\n");
        let moved = text.replace("To: pip", "To: #dAI").replace("rail", "rails");
        assert_eq!(super::save_edit(&old, &moved).0.as_deref(), Some("dAI"));
        assert!(!old.exists());
        let new = bus.join("dAI/20261205-a.txt");
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "Fix the rails.\n-- CHasm\n");
        // No To line: nothing changes. An empty message is deleted.
        assert_eq!(super::save_edit(&new, "Fix it").0, None);
        assert!(new.exists());
        assert_eq!(super::save_edit(&new, "To: dAI\n\n  \n").0, None);
        assert!(!new.exists());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_mailbox_is_read_again_only_after_it_changed() {
        use crate::config::Changed;
        let (_lock, home) = crate::config::test_home("mailbox-cache");
        let bus = home.join(".fleet/bus/x");
        std::fs::create_dir_all(&bus).unwrap();
        std::fs::write(bus.join("a"), "one -- y").unwrap();
        let mut cache = super::Cache::default();
        assert_eq!(super::pending_in(&mut cache, &Changed(None)).len(), 1);
        std::fs::write(bus.join("b"), "two -- y").unwrap();
        // Nothing reported: the folder is not read, the old list stays.
        assert_eq!(super::pending_in(&mut cache, &Changed(Some(Default::default()))).len(), 1);
        assert_eq!(super::pending_in(&mut cache, &Changed(Some([bus.clone()].into()))).len(), 2);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_nudge_finds_the_folder_of_its_tag_in_any_case() {
        let root = std::env::temp_dir().join(format!("fleet-nudge-case-{}", std::process::id()));
        for d in ["brix", "other"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
            std::fs::write(root.join(d).join("m"), "hi").unwrap();
        }
        let n = super::nudge_tag(&root, "Brix");
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn a_phone_message_is_known_by_its_name() {
        assert!(super::from_phone(std::path::Path::new("/r/ci/1761270000-phone.msg")));
        assert!(!super::from_phone(std::path::Path::new("/b/ci/1761270000-fe2o3")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_nudge_fires_the_watch_and_keeps_the_message() {
        let dir = std::env::temp_dir().join(format!("fleet-nudge-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let msg = dir.join("note");
        std::fs::write(&msg, "hi -- fe2o3").unwrap();
        let before = std::fs::metadata(&msg).unwrap().modified().unwrap();
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK) };
        let p = std::ffi::CString::new(dir.to_str().unwrap()).unwrap();
        unsafe { libc::inotify_add_watch(fd, p.as_ptr(), libc::IN_CLOSE_WRITE) };
        assert_eq!(super::nudge_in(&dir), 1);
        let mut buf = [0u8; 256];
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        unsafe { libc::close(fd) };
        let after = std::fs::metadata(&msg).unwrap().modified().unwrap();
        let text = std::fs::read_to_string(&msg).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(n > 0, "no IN_CLOSE_WRITE");
        assert_eq!(text, "hi -- fe2o3");
        assert_eq!(after, before);
    }
}
