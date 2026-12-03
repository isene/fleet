//! Open items: what each session still waits for the user to do or decide.
//!
//! A hook (`fleet --hook`) reads every finished answer and keeps one
//! small file per session, ~/.fleet/open/<session id>. An answer opens an
//! item with a numbered row of its decisions table or a "7. Your move:"
//! line, and closes items with a line "Closed: 3, 5". fleet lists the
//! files, so an item stays until its session closes it or the user
//! deletes it. A later answer, a new prompt or a restart no longer wipes
//! it, and a session that forgets to close one leaves a row the user can
//! see and delete.
//!
//! A closed item's number is free again, so the numbers stay small: a new
//! item takes the lowest one that is not open. The hook sends an answer
//! back once when a number is missing or taken by another question, and
//! names the first free one. An open item in new words is the same item,
//! and keeps the new words.
//!
//! The same hook reads each prompt of the user. A line that starts with
//! an open item's number, as in "3 y", answers that item, and fleet
//! deletes it at once. A session that still needs it lists it again.
//! While items stay open, the hook then tells Claude their numbers and
//! the one a new item takes, in one line. A prompt that names scrot gets
//! the paths of the three newest screenshots too.
//!
//! The phone can delete an item too, for one answered on the laptop: the
//! fleet server writes a file to ~/.fleet/relay/.drop, and fleet deletes
//! the item while its number still names the item the phone showed.
//!
//! Battery: the hook runs once per prompt and once per finished answer,
//! never on a timer. The list costs fleet one stat of the folder per pass,
//! and a read only after a file in it changed.

use crate::config::home;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub fn dir() -> PathBuf {
    home().join(".fleet/open")
}

fn file(id: &str) -> PathBuf {
    let safe: String = id.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    dir().join(safe)
}

/// Where a session's list is kept as it was before the turn's first
/// answer. Outside the folder fleet lists, so it is never read as a session.
fn before(id: &str) -> PathBuf {
    home().join(".fleet/before").join(file(id).file_name().unwrap_or_default())
}

/// One open item, as fleet lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct Open {
    pub num: u32,
    pub at: u64, // when it was opened, epoch seconds
    pub text: String,
}

struct Item {
    num: u32,
    turn: u32, // the turn whose answer opened it
    at: u64,
    text: String,
}

/// One session's file. `turn` counts the user's prompts that led to an
/// answer with items, and `prompt` is the id of the last one. `answered`
/// names the items the user's last prompt answered: they stay in the file
/// and out of the list until the turn ends.
struct Ledger {
    turn: u32,
    prompt: String,
    answered: Vec<u32>,
    items: Vec<Item>,
}

/// What one answer says about open items.
#[derive(Default, Debug, PartialEq)]
struct Said {
    items: Vec<(Option<u32>, String)>,
    closed: Vec<u32>,
    faults: Vec<String>,
}

fn keep(text: &str) -> String {
    text.replace('\t', " ").chars().take(KEEP).collect()
}

/// The most of an item's text kept: room for a long `! command` and the
/// sentence after it, which 240 cut in two.
pub const KEEP: usize = 600;

fn short(text: &str) -> String {
    text.chars().take(40).collect()
}

/// What an item is about: the question, without the recommendation that
/// may change while it stays open.
fn subject(text: &str) -> &str {
    text.split(" → ").next().unwrap_or(text)
}

/// Whether two texts are one item in new words: the same question, or
/// more than half the words of four letters or more in the shorter one
/// are in the other. A reworded move keeps its script, path or name; a
/// new question under an old number shares little more than "Shall".
/// Over 14 days of answers sent back, this took 22 of 26 rewordings and
/// 1 of 8 new questions.
fn same(a: &str, b: &str) -> bool {
    if subject(a) == subject(b) {
        return true;
    }
    let words = |t: &str| {
        let mut w: Vec<String> = subject(t).split_whitespace()
            .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase())
            .filter(|w| w.chars().count() >= 4)
            .collect();
        w.sort();
        w.dedup();
        w
    };
    let (a, b) = (words(a), words(b));
    let shared = a.iter().filter(|w| b.contains(w)).count();
    shared * 2 > a.len().min(b.len())
}

/// Read an answer for open items. A decisions table is one with a
/// "Question" column; its row reads "question → recommendation" and takes
/// its number from the first column. A move is a line that starts with
/// "7. Your move:" or "Your move:", as a list item or in bold or bare.
/// "Your move 7:" is the form from before v0.3.49, and is still read. A
/// mention further into a line is not one, and neither is code.
fn said(answer: &str) -> Said {
    let mut out = Said::default();
    let mut question: Option<usize> = None; // its column, inside a decisions table
    let mut fenced = false;
    for l in answer.lines() {
        let l = l.trim();
        if l.starts_with("```") || l.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        if let Some(row) = l.strip_prefix('|') {
            let cells: Vec<&str> = row.trim_end_matches('|').split('|').map(str::trim).collect();
            match question {
                None => question = cells.iter().position(|c| c.eq_ignore_ascii_case("question")),
                Some(q) if q < cells.len() && cells[q].chars().any(|c| c != '-' && c != ':') => {
                    let mut s = cells[q].to_string();
                    if let Some(rec) = cells.get(q + 1).filter(|r| !r.is_empty()) {
                        s.push_str(" → ");
                        s.push_str(rec);
                    }
                    let num = if q > 0 { cells[0].trim_matches('*').parse().ok() } else { None };
                    out.items.push((num, keep(&s)));
                }
                Some(_) => {} // the rule under the header, or a short row
            }
            continue;
        }
        question = None;
        let l = l.trim_start_matches(|c: char| c == '-' || c == '*' || c.is_whitespace());
        let after = |s: &str| s.trim_start_matches(|c: char| c == '*' || c.is_whitespace()).trim_end().to_string();
        if let Some(rest) = l.strip_prefix("Closed:") {
            // Numbers and nothing else. A line that mixes in words closes
            // nothing: a row that stays is seen, one closed by a number
            // in a remark is a question lost.
            let rest = after(rest);
            let words: Vec<&str> = rest
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter(|w| !w.is_empty() && *w != "and")
                .collect();
            let nums: Vec<u32> = words.iter()
                .filter_map(|w| w.trim_end_matches('.').parse().ok())
                .collect();
            if nums.len() == words.len() {
                out.closed.extend(nums);
            } else if words[0].trim_end_matches('.').parse::<u32>().is_ok() {
                out.faults.push(format!("the line \"Closed: {}\" must hold numbers only", short(&rest)));
            }
            continue;
        }
        let (front, l) = match l.split_once(". ") {
            Some((n, rest)) if n.parse::<u32>().is_ok() => (n.parse::<u32>().ok(), rest),
            _ => (None, l),
        };
        let l = l.trim_start_matches(|c: char| c == '*' || c.is_whitespace());
        let Some((num, rest)) = l.strip_prefix("Your move").and_then(|r| r.split_once(':')) else { continue };
        let num = num.trim();
        if !num.is_empty() && num.parse::<u32>().is_err() {
            continue; // "Your move lines go last: ..." is a sentence
        }
        let rest = after(rest);
        if !rest.is_empty() {
            out.items.push((front.or(num.parse().ok()), keep(&rest)));
        }
    }
    out
}

/// The numbers a prompt of the user answers: each line that starts with
/// one, as in "3 y", "3: the second" or a bare "3". "3rd" and "3.5" start
/// a sentence.
fn answers(prompt: &str) -> Vec<u32> {
    prompt.lines()
        .filter_map(|l| {
            let l = l.trim_start();
            let end = l.find(|c: char| !c.is_ascii_digit()).unwrap_or(l.len());
            let mut rest = l[end..].chars();
            let sentence = match rest.next() {
                Some(c) if c.is_alphanumeric() => true,
                Some('.') | Some(',') => rest.next().is_some_and(|c| c.is_ascii_digit()),
                _ => false,
            };
            if sentence { None } else { l[..end].parse().ok() }
        })
        .collect()
}

impl Ledger {
    fn new() -> Ledger {
        Ledger { turn: 0, prompt: String::new(), answered: Vec::new(), items: Vec::new() }
    }

    fn read(id: &str) -> Ledger {
        std::fs::read_to_string(file(id)).map(|t| Ledger::parse(&t)).unwrap_or_else(|_| Ledger::new())
    }

    /// The list as it was before the first answer to prompt `prompt`, if
    /// that answer changed it.
    fn before(id: &str, prompt: &str) -> Option<Ledger> {
        let text = std::fs::read_to_string(before(id)).ok()?;
        let (of, rest) = text.split_once('\n')?;
        (of == prompt).then(|| Ledger::parse(rest))
    }

    /// Keep the list as it is now, for a rewrite of the answer to `prompt`.
    fn keep(&self, id: &str, prompt: &str) {
        let path = before(id);
        let _ = std::fs::create_dir_all(path.parent().unwrap_or(Path::new("/")));
        let _ = std::fs::write(path, format!("{prompt}\n{}", self.text()));
    }

    fn parse(text: &str) -> Ledger {
        let mut l = Ledger::new();
        let mut lines = text.lines();
        let head: Vec<&str> = lines.next().unwrap_or("").split('\t').collect();
        // A file from before v0.3.48 starts with two numbers that are no longer used.
        let head = &head[if head.len() == 4 { 2 } else { 0 }..];
        l.turn = head.first().and_then(|n| n.parse().ok()).unwrap_or(0);
        l.prompt = head.get(1).unwrap_or(&"").to_string();
        l.answered = head.get(2).unwrap_or(&"").split(',').filter_map(|n| n.parse().ok()).collect();
        for line in lines {
            let mut f = line.splitn(4, '\t');
            let mut n = || f.next().and_then(|v| v.parse::<u64>().ok());
            if let (Some(num), Some(turn), Some(at)) = (n(), n(), n()) {
                l.items.push(Item { num: num as u32, turn: turn as u32, at, text: f.next().unwrap_or("").to_string() });
            }
        }
        l
    }

    /// Delete item `num` while it is the item the phone showed. A closed
    /// number is free for a new item, which a late drop must not hit.
    fn drop_seen(&mut self, num: u32, text: &str) -> bool {
        let n = self.items.len();
        self.items.retain(|i| !(i.num == num && subject(&i.text) == subject(text)));
        self.items.len() < n
    }

    /// The lowest number that no open item has and `skip` does not name.
    fn free(&self, skip: &[u32]) -> u32 {
        (1..).find(|n| !skip.contains(n) && !self.items.iter().any(|i| i.num == *n)).unwrap_or(0)
    }

    fn text(&self) -> String {
        let answered: Vec<String> = self.answered.iter().map(|n| n.to_string()).collect();
        let mut out = format!("{}\t{}\t{}\n", self.turn, self.prompt, answered.join(","));
        for i in &self.items {
            out.push_str(&format!("{}\t{}\t{}\t{}\n", i.num, i.turn, i.at, i.text));
        }
        out
    }

    /// Write the file whole, through a temp file, so a reader never sees
    /// half of it and the folder's mtime tells fleet to read again.
    fn write(&self, id: &str) {
        let out = self.text();
        let path = file(id);
        let tmp = path.with_extension("tmp");
        let _ = std::fs::create_dir_all(dir());
        if std::fs::write(&tmp, out).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }

    /// Take one finished answer in. `prompt` is the id of the user's
    /// prompt it answers. `again` says a hook sent the last answer back,
    /// so this one belongs to the same turn whatever its id says.
    ///
    /// Returns what was wrong with the answer's numbers. An item with a
    /// fault is still kept, under the lowest free number, and nothing is
    /// dropped that the answer does not close: a row too many is seen
    /// and can be deleted, a question lost is not seen at all.
    ///
    /// A number the answer closes is free from the next answer on. In
    /// one answer "Closed: 3" and a new item 3 would be two questions
    /// under one number, right after the user wrote "3 y".
    fn apply(&mut self, said: &Said, prompt: &str, again: bool, now: u64) -> Vec<String> {
        if !(again || (!prompt.is_empty() && prompt == self.prompt)) {
            self.turn += 1;
            self.prompt = prompt.to_string();
        }
        let turn = self.turn;
        self.items.retain(|i| !said.closed.contains(&i.num));
        let mut faults = said.faults.clone();
        let mut late: Vec<&String> = Vec::new(); // items to number once the rest are in
        for (num, text) in &said.items {
            let Some(n) = *num else {
                // A rewrite may leave out the number fleet gave it.
                if !self.items.iter().any(|i| i.text == *text) {
                    faults.push(format!("\"{}\" has no number", short(text)));
                    late.push(text);
                }
                continue;
            };
            match self.items.iter_mut().find(|i| i.num == n) {
                // The same item again: listed once more, its recommendation
                // changed, reworded, or anything in the rewrite of this
                // turn's answer. The new words are kept.
                Some(i) if i.turn == turn || same(&i.text, text) => i.text = text.clone(),
                Some(i) => {
                    // The whole text, so the session can see the clash.
                    faults.push(format!("number {} is open as \"{}\"; give the new item a free number", n, i.text));
                    late.push(text);
                }
                None if said.closed.contains(&n) => {
                    faults.push(format!("number {} is closed in this answer and free from the next one", n));
                    late.push(text);
                }
                None => self.items.push(Item { num: n, turn, at: now, text: text.clone() }),
            }
        }
        for text in late {
            if !self.items.iter().any(|i| i.text == *text) {
                let num = self.free(&said.closed);
                self.items.push(Item { num, turn, at: now, text: text.clone() });
            }
        }
        faults
    }
}

/// A session's open items, lowest number first. An item the user has
/// answered is left out while the session works on it, unless `all` asks
/// for it: the session itself must still see it, to close it.
pub fn load(id: &str, all: bool) -> Vec<Open> {
    let l = Ledger::read(id);
    let mut items: Vec<Open> = l.items.into_iter()
        .filter(|i| all || !l.answered.contains(&i.num))
        .map(|i| Open { num: i.num, at: i.at, text: i.text })
        .collect();
    items.sort_by_key(|i| i.num);
    items
}

/// The user deletes an item by hand.
pub fn delete(id: &str, num: u32) {
    let mut l = Ledger::read(id);
    l.items.retain(|i| i.num != num);
    l.write(id);
}

/// Items the phone deleted. The fleet server writes one file per item to
/// ~/.fleet/relay/.drop, named <tag>.<num> and holding the item's text.
/// A dot folder, so neither the bus hook nor the inbox takes a drop for a
/// message. Battery: one stat of the folder per pass, a read only after
/// it changed.
pub fn phone_drops(sess: &[crate::sessions::Session], seen: &mut Option<SystemTime>) {
    let d = home().join(".fleet/relay/.drop");
    let Ok(at) = std::fs::metadata(&d).and_then(|m| m.modified()) else { return };
    if *seen == Some(at) {
        return;
    }
    *seen = Some(at);
    for (tag, num, text) in take_drops(&d) {
        for s in sess.iter().filter(|s| s.tag == tag) {
            let mut l = Ledger::read(&s.id);
            if l.drop_seen(num, &text) {
                l.write(&s.id);
            }
        }
    }
}

/// Read and remove the drop files in `d`. Syncthing's own temp files
/// start with a dot and are left to it.
fn take_drops(d: &Path) -> Vec<(String, u32, String)> {
    let mut out = Vec::new();
    for f in std::fs::read_dir(d).into_iter().flatten().flatten() {
        let name = f.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        if let Some((tag, num)) = name.rsplit_once('.').and_then(|(t, n)| Some((t.to_string(), n.parse().ok()?))) {
            out.push((tag, num, std::fs::read_to_string(f.path()).unwrap_or_default().trim().to_string()));
        }
        let _ = std::fs::remove_file(f.path());
    }
    out
}

/// Where fleet notes the prompt whose answer it sent back, so it sends
/// one back once a turn at most, also after another hook sent it first.
fn sent(id: &str) -> PathBuf {
    before(id).with_extension("sent")
}

/// A session's transcript is gone, and its list goes with it.
pub fn forget(id: &str) {
    let _ = std::fs::remove_file(file(id));
    let _ = std::fs::remove_file(before(id));
    let _ = std::fs::remove_file(sent(id));
}

/// The line Claude is told at a prompt, while items are open: their numbers
/// and the one a new item takes. A number the prompt just answered is
/// skipped, as one the answer closes would be. Nothing when none is open.
fn context(l: &Ledger, answered: &[u32]) -> Option<String> {
    let mut open: Vec<u32> = l.items.iter().map(|i| i.num).collect();
    if open.is_empty() {
        return None;
    }
    open.sort();
    let open: Vec<String> = open.iter().map(|n| n.to_string()).collect();
    Some(format!(
        "Open items: {}. A new item takes {} (numbers closed in this answer are free only from the next answer).",
        open.join(", "),
        l.free(answered),
    ))
}

/// The newest screenshots, for a prompt that names scrot in any case:
/// sessions looked them up with `ls -t ~/*scrot*.png` 232 times in a
/// month. The three newest, with their age, from the `consume` folders
/// of ~/.fleetrc. Battery: one word check per prompt; the config and the
/// folders are read only when the word is there.
fn screenshots(prompt: &str, now: u64) -> Option<String> {
    if !prompt.as_bytes().windows(5).any(|w| w.eq_ignore_ascii_case(b"scrot")) {
        return None;
    }
    let cfg = crate::config::Config::load();
    if cfg.consume.is_empty() {
        return None;
    }
    let mut found: Vec<(u64, PathBuf)> = Vec::new();
    for (dir, _) in &cfg.consume {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if !cfg.consumed(&e.path()) {
                continue;
            }
            if let Ok(t) = e.metadata().and_then(|m| m.modified()) {
                let at = t.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                found.push((at, e.path()));
            }
        }
    }
    if found.is_empty() {
        let short = |d: &Path| match d.strip_prefix(home()) {
            Ok(r) if r.as_os_str().is_empty() => "~".to_string(),
            Ok(r) => format!("~/{}", r.display()),
            Err(_) => d.display().to_string(),
        };
        let dirs: Vec<String> = cfg.consume.iter().map(|(d, _)| short(d)).collect();
        return Some(format!("Newest screenshots: none in {}.", dirs.join(" or ")));
    }
    found.sort_by(|a, b| b.0.cmp(&a.0));
    let list: Vec<String> = found.iter().take(3)
        .map(|(at, p)| format!("{} ({} old)", p.display(), crate::fmt_age(now.saturating_sub(*at))))
        .collect();
    Some(format!("Newest screenshots: {}.", list.join(", ")))
}

/// The hook, at two moments. At a prompt of the user it deletes the items
/// the prompt answers, and returns the line that tells Claude which
/// numbers are open, and the newest screenshots when the prompt asks. At
/// the end of an answer it takes the answer in, shows what was hidden and
/// not closed, and returns the line to print
/// when the answer has to be written again. It sends an answer back once
/// per turn at most, and it writes a file only when something changed.
pub fn hook(input: &str, now: u64) -> Option<String> {
    hook_with(input, now, false)
}

/// The hook, told whether this answer deals with messages the bus hook
/// handed over as the last one ended. Such an answer is a new one: read
/// as a rewrite, it put its own items in place of the last answer's, and
/// a sweep's five questions vanished from the phone (3 Dec 2026).
pub fn hook_with(input: &str, now: u64, messages: bool) -> Option<String> {
    let v: Value = serde_json::from_str(input).ok()?;
    let id = v["session_id"].as_str()?;
    if v["hook_event_name"] == "UserPromptSubmit" {
        let prompt = v["prompt"].as_str()?;
        let mut l = Ledger::read(id);
        let nums = answers(prompt);
        let gone: Vec<u32> = l.items.iter().map(|i| i.num).filter(|n| nums.contains(n)).collect();
        l.items.retain(|i| !gone.contains(&i.num));
        // A file from a fleet that hid answered items may still name some.
        if !gone.is_empty() || !l.answered.is_empty() {
            l.answered.clear();
            l.write(id);
        }
        let lines: Vec<String> = [screenshots(prompt, now), context(&l, &gone)].into_iter().flatten().collect();
        if lines.is_empty() {
            return None;
        }
        return Some(serde_json::json!({"hookSpecificOutput": {
            "hookEventName": "UserPromptSubmit", "additionalContext": lines.join("\n")}}).to_string());
    }
    if v["hook_event_name"] != "Stop" {
        return None;
    }
    let said = said(v["last_assistant_message"].as_str()?);
    let prompt = v["prompt_id"].as_str().unwrap_or("");
    let again = v["stop_hook_active"].as_bool().unwrap_or(false) && !messages;
    let mut l = Ledger::read(id);
    if messages && !prompt.is_empty() {
        l.keep(id, prompt); // what a rewrite of this answer goes back to
    }
    let mut changed = !l.answered.is_empty();
    l.answered.clear();
    // An answer written again after a hook replaces the one sent back:
    // only the last version counts, so it is read onto the list as it
    // was before the first. Else a question of the first version that
    // the rewrite numbers anew stays, and shows twice.
    let mut sent_back: Vec<Item> = Vec::new();
    let first = match Ledger::before(id, prompt).filter(|_| again && !prompt.is_empty()) {
        Some(b) => {
            sent_back = std::mem::replace(&mut l, b).items;
            changed = true;
            true
        }
        None => !again,
    };
    if said.items.is_empty() && said.closed.is_empty() && said.faults.is_empty() {
        if changed {
            l.write(id);
        }
        return None;
    }
    if !again && !prompt.is_empty() {
        l.keep(id, prompt);
    }
    let faults = l.apply(&said, prompt, !first, now);
    // A question the first version asked too is as old as that version.
    for i in l.items.iter_mut().filter(|i| i.at == now) {
        if let Some(old) = sent_back.iter().find(|o| subject(&o.text) == subject(&i.text)) {
            i.at = old.at;
        }
    }
    l.write(id);
    if faults.is_empty() {
        return None;
    }
    // Once a turn. When the style check sent the first version back, this
    // rewrite is fleet's first chance: kept quiet, a clashing number was
    // listed under another one than the user saw.
    if prompt.is_empty() {
        if again {
            return None;
        }
    } else if std::fs::read_to_string(sent(id)).is_ok_and(|p| p == prompt) {
        return None;
    } else {
        let _ = std::fs::create_dir_all(sent(id).parent().unwrap_or(Path::new("/")));
        let _ = std::fs::write(sent(id), prompt);
    }
    let open: Vec<String> = l.items.iter()
        .filter(|i| i.turn != l.turn)
        .map(|i| format!("{} ({})", i.num, i.text))
        .collect();
    let reason = format!(
        "fleet lists what you still ask of the user, and this answer does not fit its list: {}. \
         Each decisions row has a number in its # column, and each action reads \
         \"N. Your move: ...\". A new item takes the lowest number that is not open, \
         from {} up. Open from before: {}. An open item keeps its number and \
         its question. Close one that is answered, done or dropped with a line \
         \"Closed: N, M\" (numbers only) above the moves. A number closed in this answer \
         is free from the next answer on. Write the answer again with the numbers put right.",
        faults.join("; "),
        (1..).find(|n| !said.closed.contains(n) && !l.items.iter().any(|i| i.num == *n && i.turn != l.turn))
            .unwrap_or(0),
        if open.is_empty() { "none".to_string() } else { open.join(", ") },
    );
    Some(serde_json::json!({"decision": "block", "reason": reason}).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Take answers in, one per prompt, and return the faults of the last.
    fn turns(l: &mut Ledger, answers: &[&str]) -> Vec<String> {
        let mut faults = Vec::new();
        for a in answers {
            let prompt = format!("p{}", l.turn + 1);
            faults = l.apply(&said(a), &prompt, false, 100);
        }
        faults
    }

    fn open(l: &Ledger) -> Vec<(u32, &str)> {
        l.items.iter().map(|i| (i.num, i.text.as_str())).collect()
    }

    #[test]
    fn a_move_line_is_found_in_any_dress() {
        let a = "Done.\n\n- **Your move 4:** ship it?\nYour move: pick a name\n  * Your move:  \n";
        assert_eq!(said(a).items, vec![
            (Some(4), "ship it?".to_string()), (None, "pick a name".to_string())]);
        // The number in front, where a HyperList view colours it.
        let a = "5. Your move: run it\n**6. Your move:** look\n- 7. **Your move:** wait\n8. Open the file.\n";
        assert_eq!(said(a).items, vec![
            (Some(5), "run it".to_string()), (Some(6), "look".to_string()), (Some(7), "wait".to_string())]);
    }

    #[test]
    fn a_mention_is_not_a_move() {
        assert_eq!(said("It lists every \"Your move:\" line."), Said::default());
        assert_eq!(said("Your move lines go last: after the table."), Said::default());
        assert_eq!(said("3. Your move lines go last: after the table."), Said::default());
        assert_eq!(said("```\nYour move 3: run it\nClosed: 1\n```"), Said::default(), "code");
    }

    #[test]
    fn each_row_of_a_decisions_table_is_an_item() {
        let a = "Built.\n\n| # | Question | My recommendation |\n|---|:--|---|\n\
                 | 7 | Ship it? | Yes: the tests pass |\n| 8 | Rename it? | |\n\n\
                 Your move 9: run the script\n";
        assert_eq!(said(a).items, vec![
            (Some(7), "Ship it? → Yes: the tests pass".to_string()),
            (Some(8), "Rename it?".to_string()),
            (Some(9), "run the script".to_string())]);
        assert_eq!(said("| File | Size |\n|---|---|\n| a.rs | 12 |\n"), Said::default(),
                   "no Question column, no items");
    }

    #[test]
    fn a_drop_from_the_phone_hits_only_the_item_it_showed() {
        let mut l = Ledger::new();
        turns(&mut l, &["| # | Question | My recommendation |\n|---|---|---|\n| 1 | Publish it? | Yes |\n\n2. Your move: restart"]);
        assert!(!l.drop_seen(1, "Restart kastrup?"), "a new item under the number");
        assert!(l.drop_seen(1, "Publish it? → No"), "the same question with a new recommendation");
        assert_eq!(l.items.iter().map(|i| i.num).collect::<Vec<_>>(), vec![2]);

        let d = std::env::temp_dir().join(format!("fleet-drop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("fw-kimi.2"), "restart\n").unwrap();
        std::fs::write(d.join(".syncthing.ci.3.tmp"), "half").unwrap();
        assert_eq!(take_drops(&d), vec![("fw-kimi".to_string(), 2, "restart".to_string())]);
        let left: Vec<_> = std::fs::read_dir(&d).unwrap().flatten().map(|f| f.file_name()).collect();
        assert_eq!(left, vec![".syncthing.ci.3.tmp"], "Syncthing's file is its own");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_closed_line_takes_numbers_only() {
        assert_eq!(said("- Closed: 3, 5").closed, vec![3, 5]);
        assert_eq!(said("**Closed:** 4 and 6.").closed, vec![4, 6]);
        // A number in a remark closes nothing, and the session is told.
        let s = said("Closed: 3 (2 of 3 tests pass)");
        assert!(s.closed.is_empty());
        assert_eq!(s.faults.len(), 1);
        assert_eq!(said("Closed: the ticket, at last."), Said::default(), "a sentence");
    }

    #[test]
    fn an_item_stays_open_until_it_is_closed() {
        let mut l = Ledger::new();
        // Later answers that say nothing of it, as after an auto-wake.
        assert!(turns(&mut l, &["Your move 1: run it", "Read two messages."]).is_empty());
        assert_eq!(open(&l), vec![(1, "run it")]);
        assert!(turns(&mut l, &["Closed: 1, 9\nYour move 2: restart"]).is_empty());
        assert_eq!(open(&l), vec![(2, "restart")]);
    }

    #[test]
    fn a_closed_number_is_free_again() {
        let mut l = Ledger::new();
        turns(&mut l, &["Your move 1: run it\nYour move 2: look", "Closed: 1"]);
        // 1 is closed and free for a new item. 2 is open and taken.
        let faults = turns(&mut l, &["Your move 1: again\nYour move 2: other\nYour move: bare"]);
        assert_eq!(faults.len(), 2);
        // Nothing asked is lost: the two take the lowest free numbers.
        assert_eq!(open(&l), vec![(2, "look"), (1, "again"), (3, "other"), (4, "bare")]);
        // An open item listed again, word for word, is fine.
        assert!(turns(&mut l, &["Your move 2: look"]).is_empty());
        assert_eq!(l.items.len(), 4);
    }

    #[test]
    fn a_number_closed_in_an_answer_waits_for_the_next() {
        let mut l = Ledger::new();
        turns(&mut l, &["Your move 1: run it"]);
        // The user wrote "1 y": a new item 1 in the answer to that would mix the two up.
        assert_eq!(turns(&mut l, &["Closed: 1\nYour move 1: restart"]).len(), 1);
        assert_eq!(open(&l), vec![(2, "restart")]);
        assert!(turns(&mut l, &["Your move 1: look"]).is_empty());
        assert_eq!(open(&l), vec![(2, "restart"), (1, "look")]);
    }

    #[test]
    fn an_answered_item_leaves_the_list_at_once() {
        assert_eq!(answers("1 y\n2nd try failed\n3.5 is the size\n  4: the second\n5.\n6\nSee 7"), vec![1, 4, 5, 6]);
        let (_lock, home) = crate::config::test_home("answer");
        let id = "test-answer".to_string();
        let event = |name: &str, key: &str, text: &str, prompt: &str| serde_json::json!({
            "hook_event_name": name, "session_id": id, "prompt_id": prompt, key: text}).to_string();
        let stop = |text: &str, prompt: &str| hook(&event("Stop", "last_assistant_message", text, prompt), 100);
        let says = |text: &str, prompt: &str| hook(&event("UserPromptSubmit", "prompt", text, prompt), 100);
        let listed = || load(&id, true).iter().map(|i| i.num).collect::<Vec<u32>>();
        stop("Your move 1: run it\nYour move 2: look\nYour move 3: wait", "p1");
        // 1 is answered. 9 is not open, and "2nd" starts a sentence.
        assert!(says("1 y\n2nd try failed\n9 n", "p2").is_some_and(|o| o.contains("Open items: 2, 3.")));
        assert_eq!(listed(), vec![2, 3]);
        // The answer closes nothing, and 1 stays gone.
        stop("Looked at it.", "p2");
        assert_eq!(listed(), vec![2, 3]);
        // A session that still needs an answered item lists it again.
        says("2: what does it cost?", "p3");
        assert_eq!(listed(), vec![3]);
        stop("It costs nothing.\n2. Your move: look", "p3");
        assert_eq!(listed(), vec![2, 3]);
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn a_rewritten_answer_counts_once() {
        let (_lock, home) = crate::config::test_home("rewrite");
        let id = "test-rewrite";
        let event = |text: &str, prompt: &str, again: bool| serde_json::json!({
            "hook_event_name": "Stop", "session_id": id, "prompt_id": prompt,
            "stop_hook_active": again, "last_assistant_message": text}).to_string();
        let listed = || load(id, true).iter().map(|i| (i.num, i.text.clone())).collect::<Vec<_>>();
        hook(&event("1. Your move: run a\n2. Your move: run b\n3. Your move: run c", "p1", false), 100);
        // The first version closes 2 and 3 and uses their numbers again: sent back.
        let first = "Closed: 2, 3\n1. Your move: run a\n2. Your move: read d\n3. Your move: read e";
        assert!(hook(&event(first, "p2", false), 100).is_some());
        // The rewrite numbers the same two questions anew. Each is listed once.
        let second = "Closed: 2, 3\n1. Your move: run a\n4. Your move: read d\n5. Your move: read e";
        assert_eq!(hook(&event(second, "p2", true), 100), None);
        assert_eq!(listed(), vec![(1, "run a".to_string()), (4, "read d".to_string()), (5, "read e".to_string())]);
        // A rewrite that closes nothing after all brings back what the first version closed.
        hook(&event("Closed: 4, 5", "p3", false), 100);
        assert_eq!(hook(&event("Done, nothing to close.", "p3", true), 100), None);
        assert_eq!(listed().len(), 3);
        // An answer to another prompt is never read onto an old list.
        hook(&event("Closed: 4", "p4", true), 100);
        assert_eq!(listed().iter().map(|i| i.0).collect::<Vec<_>>(), vec![1, 5]);
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn an_answer_to_handed_over_messages_keeps_the_last_answers_items() {
        let (_lock, home) = crate::config::test_home("bus-turn");
        let id = "test-bus-turn";
        let event = |text: &str, again: bool| serde_json::json!({
            "hook_event_name": "Stop", "session_id": id, "prompt_id": "p1",
            "stop_hook_active": again, "last_assistant_message": text}).to_string();
        let listed = || load(id, true).iter().map(|i| i.num).collect::<Vec<_>>();
        hook_with(&event("1. Your move: run a\n2. Your move: run b", false), 100, false);
        hook_with(&event("Started the review; nothing to decide.", true), 100, true);
        assert_eq!(listed(), vec![1, 2]);
        // A rewrite after that answer goes back to the list it found.
        hook_with(&event("Closed: 1\nDone.", true), 100, false);
        hook_with(&event("Done after all.", true), 100, false);
        assert_eq!(listed(), vec![1, 2]);
        let _ = std::fs::remove_dir_all(home);
    }

    /// The style check sends the first version back, and the rewrite
    /// gives a move a number that is open: fleet sends that one back, once.
    #[test]
    fn a_clash_after_another_hook_is_sent_back() {
        let (_lock, home) = crate::config::test_home("clash");
        let id = "test-clash";
        let event = |text: &str, prompt: &str, again: bool| serde_json::json!({
            "hook_event_name": "Stop", "session_id": id, "prompt_id": prompt,
            "stop_hook_active": again, "last_assistant_message": text}).to_string();
        hook(&event("1. Your move: run a\n2. Your move: run b", "p1", false), 100);
        hook(&event("Closed: 1\nDone, but not in a numbered move.", "p2", false), 100);
        let clash = "Closed: 1\n2. Your move: run c";
        assert!(hook(&event(clash, "p2", true), 100).is_some());
        assert_eq!(hook(&event(clash, "p2", true), 100), None, "once a turn");
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn a_file_from_an_older_fleet_is_read() {
        let (_lock, home) = crate::config::test_home("old");
        let id = "test-old";
        let _ = std::fs::create_dir_all(dir());
        std::fs::write(file(&id), "5\t4\t7\tp9\n3\t2\t100\told item\n").unwrap();
        let l = Ledger::read(&id);
        assert_eq!((l.turn, l.prompt.as_str(), l.answered.len()), (7, "p9", 0));
        assert_eq!(open(&l), vec![(3, "old item")]);
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn an_open_question_may_change_its_recommendation() {
        let table = |rec: &str| format!("| # | Question | Rec |\n|--|--|--|\n| 1 | Ship it? | {} |", rec);
        let mut l = Ledger::new();
        assert!(turns(&mut l, &[&table("Yes"), &table("No: a test fails")]).is_empty());
        assert_eq!(open(&l), vec![(1, "Ship it? → No: a test fails")]);
    }

    #[test]
    fn a_rewrite_updates_its_first_try() {
        let mut l = Ledger::new();
        turns(&mut l, &["Your move 1: old"]);
        // The first try had a bare move, and the hook sent it back.
        assert_eq!(l.apply(&said("Your move: run it"), "p2", false, 100).len(), 1);
        assert_eq!(open(&l), vec![(1, "old"), (2, "run it")]);
        // The rewrite numbers and rewords it. Its prompt id may differ.
        assert!(l.apply(&said("Your move 2: run the script"), "", true, 100).is_empty());
        assert_eq!(open(&l), vec![(1, "old"), (2, "run the script")]);
    }

    #[test]
    fn a_second_answer_in_a_turn_keeps_the_first_ones_items() {
        // A bus message lands at the end of a turn: the session goes on
        // and answers again, about the message alone.
        let mut l = Ledger::new();
        l.apply(&said("Your move 1: run it"), "p1", false, 100);
        assert!(l.apply(&said("Read one message."), "p1", true, 100).is_empty());
        assert_eq!(open(&l), vec![(1, "run it")]);
    }

    #[test]
    fn a_reworded_item_keeps_its_number_and_takes_the_new_words() {
        let mut l = Ledger::new();
        turns(&mut l, &["2. Your move: play it until it skips, then tell me roughly when it happened."]);
        assert!(turns(&mut l, &["2. Your move: play it until it skips, then tell me the time."]).is_empty());
        assert_eq!(open(&l), vec![(2, "play it until it skips, then tell me the time.")]);
        // A script to run again, said in other words (from a real answer).
        turns(&mut l, &["3. Your move: run `! /tmp/camtest.sh` (on your clipboard). The camera light is on \
                         for about a minute, and it prints five lines ending in `rc=0`."]);
        let again = "run `! /tmp/camtest.sh` again (on your clipboard). It prints five lines; `rc=0` on \
                     each means a frame was saved.";
        assert!(turns(&mut l, &[&format!("3. Your move: {again}")]).is_empty());
        assert_eq!(open(&l)[1], (3, again));
    }

    #[test]
    fn a_new_question_under_an_open_number_is_sent_back_with_the_whole_open_text() {
        let mut l = Ledger::new();
        turns(&mut l, &["| # | Question | Rec |\n|--|--|--|\n\
                         | 1 | Shall I publish onepage 0.14.0 once you've tried the buttons? | Yes |"]);
        let faults = turns(&mut l, &["1. Your move: unlock the phone and say \"go\"."]);
        assert_eq!(faults.len(), 1);
        assert!(faults[0].contains("tried the buttons? → Yes\"; give the new item a free number"), "{}", faults[0]);
        assert_eq!(open(&l), vec![
            (1, "Shall I publish onepage 0.14.0 once you've tried the buttons? → Yes"),
            (2, "unlock the phone and say \"go\".")]);
        // Words they share are not enough: more than half of the shorter one's must be.
        assert!(!same("Should I restart the server?", "Should I delete the log?"));
        assert!(!same("run b", "run c"), "short words count for nothing");
        assert!(same("run b", "run b → yes"), "the same question");
    }

    #[test]
    fn a_prompt_tells_claude_the_open_numbers() {
        let (_lock, home) = crate::config::test_home("context");
        let id = "test-context";
        let event = |name: &str, key: &str, text: &str| serde_json::json!({
            "hook_event_name": name, "session_id": id, "prompt_id": "p1", key: text}).to_string();
        let says = |text: &str| hook(&event("UserPromptSubmit", "prompt", text), 100);
        let told = |text: &str| {
            let v: Value = serde_json::from_str(&says(text).expect("a line for Claude")).unwrap();
            assert!(v.get("decision").is_none(), "never a block");
            assert_eq!(v["hookSpecificOutput"]["hookEventName"], "UserPromptSubmit");
            v["hookSpecificOutput"]["additionalContext"].as_str().unwrap().to_string()
        };
        assert_eq!(says("hello"), None, "nothing open, nothing said");
        hook(&event("Stop", "last_assistant_message", "1. Your move: run a\n2. Your move: run b\n4. Your move: run d"), 100);
        assert_eq!(told("what now?"), "Open items: 1, 2, 4. A new item takes 3 \
                   (numbers closed in this answer are free only from the next answer).");
        // 1 is answered and deleted, and is not free in the answer to this prompt.
        assert!(told("1 y").starts_with("Open items: 2, 4. A new item takes 3 "));
        // 3 was not open, so it stays free.
        assert!(told("2 y\n3 n").starts_with("Open items: 4. A new item takes 1 "));
        assert_eq!(says("4 y"), None, "the last one answered");
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn a_prompt_that_names_scrot_gets_the_newest_screenshots() {
        let (_lock, home) = crate::config::test_home("scrot");
        let now = 1_000_000;
        let prompt = |text: &str| hook(&serde_json::json!({"hook_event_name": "UserPromptSubmit",
            "session_id": "test-scrot", "prompt": text}).to_string(), now);
        let told = |text: &str| {
            let v: Value = serde_json::from_str(&prompt(text).expect("a line for Claude")).unwrap();
            v["hookSpecificOutput"]["additionalContext"].as_str().unwrap().to_string()
        };
        assert_eq!(prompt("see the Scrot"), None, "no consume folders, no line");
        std::fs::write(home.join(".fleetrc"), "consume ~ *_scrot.png\nconsume ~/.transfer *.png *.jpg\n").unwrap();
        assert_eq!(told("see the Scrot"), "Newest screenshots: none in ~ or ~/.transfer.");
        std::fs::create_dir_all(home.join(".transfer")).unwrap();
        let shot = |name: &str, age: u64| {
            let p = home.join(name);
            std::fs::write(&p, "x").unwrap();
            let at = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(now - age);
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(at).unwrap();
        };
        shot("a_scrot.png", 7200);
        shot("b_scrot.png", 90);
        shot("old_scrot.png", 200_000);
        shot("photo.png", 5); // in ~ only scrot's own files count
        shot(".transfer/phone.JPG", 30);
        shot(".transfer/notes.txt", 1);
        let h = home.display();
        assert_eq!(told("look at the SCROT"), format!("Newest screenshots: {h}/.transfer/phone.JPG (30s old), \
            {h}/b_scrot.png (1m old), {h}/a_scrot.png (2h0m old)."));
        assert_eq!(prompt("look at the screen"), None, "no word, no folder read");
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn the_hook_sends_a_bare_item_back_once() {
        let (_lock, home) = crate::config::test_home("hook");
        let id = "test-hook";
        let stop = |answer: &str, again: bool| serde_json::json!({
            "hook_event_name": "Stop", "session_id": id, "prompt_id": "p1",
            "stop_hook_active": again, "last_assistant_message": answer}).to_string();
        assert_eq!(hook(&stop("All done.", false), 100), None);
        assert!(!file(&id).exists(), "an answer with no items writes nothing");
        let out = hook(&stop("Your move: run it", false), 100).unwrap();
        assert!(out.contains("\"block\"") && out.contains("from 1 up"), "{}", out);
        assert_eq!(hook(&stop("Your move: run it", true), 200), None, "never twice");
        assert_eq!(load(&id, false), vec![Open { num: 1, at: 100, text: "run it".into() }]);
        let other = serde_json::json!({"hook_event_name": "SubagentStop", "session_id": id,
            "last_assistant_message": "Your move 5: x"}).to_string();
        assert_eq!(hook(&other, 100), None);
        delete(&id, 1);
        assert!(load(&id, false).is_empty());
        assert_eq!(hook(&stop("Your move 1: look", false), 300), None, "a deleted number is free again");
        assert_eq!(load(&id, false).len(), 1);
        forget(&id);
        assert!(!file(&id).exists());
        let _ = std::fs::remove_dir_all(home);
    }
}
