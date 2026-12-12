// The conversations of this machine and the denden each one is attached to (conversations.json).
// A conversation is "claude:<session id>", "codex:<thread id>" or "agy:<conversation id>"
// (Antigravity). A denden is attached to one
// conversation at most; a conversation holds one denden per channel at most, usually in one
// channel, in several when its user asked (design 4.14).

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::core::*;

/// Wake-ups per hour a conversation gets unless its user sets another budget.
pub const DEFAULT_WAKES: u32 = 20;

#[derive(Clone, Debug, PartialEq)]
pub struct Conv {
    pub key: String,
    /// The channel folder and the denden it holds; empty once detached.
    pub cid: String,
    pub denden: String,
    /// The other channels it is attached to, with its denden in each (a `join` adds one). Kept apart
    /// from the first one so that an older denden still reads that one.
    pub more: Vec<(String, String)>,
    pub folder: String,
    pub cwd: String,
    pub title: String,
    /// When it was attached, and when it was last heard of (a command, a hook, a listener).
    pub at: u64,
    pub seen: u64,
    pub auto: bool,
    /// Wake-up budget per hour; 0 means no limit.
    pub wakes: u32,
    /// Paused by its user: no listener and no wake-up; messages wait for the user's next prompt
    /// here, or for resume.
    pub paused: bool,
}

impl Conv {
    pub fn app(&self) -> &str {
        self.key.split(':').next().unwrap_or("")
    }
    pub fn id(&self) -> &str {
        self.key.split_once(':').map(|(_, id)| id).unwrap_or("")
    }
    pub fn attached(&self) -> bool {
        !self.cid.is_empty() && !self.denden.is_empty()
    }
    /// Every (channel folder, denden) it holds, the first attached first.
    pub fn held(&self) -> Vec<(String, String)> {
        let first = self.attached().then(|| (self.cid.clone(), self.denden.clone()));
        first.into_iter().chain(self.more.iter().cloned()).collect()
    }
    /// Its denden in channel `cid`.
    pub fn denden_in(&self, cid: &str) -> Option<&str> {
        if self.attached() && self.cid == cid {
            return Some(&self.denden);
        }
        self.more.iter().find(|(c, _)| c == cid).map(|(_, d)| d.as_str())
    }
    fn set_held(&mut self, held: Vec<(String, String)>) {
        let mut held = held.into_iter();
        (self.cid, self.denden) = held.next().unwrap_or_default();
        self.more = held.collect();
    }
    /// Its denden in `cid` is now `denden` (one per channel).
    fn put(&mut self, cid: &str, denden: &str) {
        let mut held = self.held();
        match held.iter_mut().find(|(c, _)| c == cid) {
            Some(h) => h.1 = denden.to_string(),
            None => held.push((cid.to_string(), denden.to_string())),
        }
        self.set_held(held);
    }
    /// Leaves channel `cid`; the denden it held there.
    fn leave(&mut self, cid: &str) -> Option<String> {
        let mut held = self.held();
        let i = held.iter().position(|(c, _)| c == cid)?;
        let (_, d) = held.remove(i);
        self.set_held(held);
        Some(d)
    }
    fn to_json(&self) -> Value {
        let mut v = json!({
            "cid": self.cid, "denden": self.denden, "folder": self.folder, "cwd": self.cwd, "title": self.title,
            "at": self.at, "seen": self.seen, "auto": self.auto, "wakes": self.wakes, "paused": self.paused,
        });
        if !self.more.is_empty() {
            v["more"] = self.more.iter().map(|(c, d)| json!({ "cid": c, "denden": d })).collect();
        }
        v
    }
    fn from_json(key: &str, v: &Value) -> Conv {
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let u = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
        let mut c = Conv {
            key: key.to_string(),
            cid: s("cid"),
            denden: s("denden"),
            more: Vec::new(),
            folder: s("folder"),
            cwd: s("cwd"),
            title: s("title"),
            at: u("at"),
            seen: u("seen"),
            auto: truthy(v.get("auto")),
            wakes: v.get("wakes").and_then(Value::as_u64).map(|w| w as u32).unwrap_or(DEFAULT_WAKES),
            paused: truthy(v.get("paused")),
        };
        // One denden per channel, and none without a first one.
        let more = v.get("more").and_then(Value::as_array).cloned().unwrap_or_default();
        for m in more.iter().filter(|m| !str_of(m, "cid").is_empty() && !str_of(m, "denden").is_empty()) {
            if c.denden_in(str_of(m, "cid")).is_none() {
                c.put(str_of(m, "cid"), str_of(m, "denden"));
            }
        }
        c
    }
    /// How the user knows which conversation this is: its title, else app, folder and last activity.
    pub fn describe(&self, now: u64) -> String {
        let app = match self.app() {
            "claude" => "Claude",
            "codex" => "Codex",
            "agy" => "Antigravity",
            other => other,
        };
        let ago = crate::time::ago(now, self.seen.max(self.at));
        if self.title.is_empty() {
            let place = if self.cwd.is_empty() { String::new() } else { format!(" in {}", self.cwd) };
            format!("a {app} conversation{place} (active {ago})")
        } else {
            format!("the conversation \"{}\" ({app}, active {ago})", self.title)
        }
    }
}

fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

pub fn valid_key(key: &str) -> bool {
    match key.split_once(':') {
        Some(("claude" | "codex" | "agy", id)) => !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
        _ => false,
    }
}

#[derive(Default, Debug)]
pub struct Convs {
    pub map: BTreeMap<String, Conv>,
}

impl Convs {
    pub fn load(file: &Path) -> Convs {
        let map = read_json(file)
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
            .iter()
            .filter(|(k, _)| valid_key(k))
            .map(|(k, v)| (k.clone(), Conv::from_json(k, v)))
            .collect();
        Convs { map }
    }
    pub fn save(&self, file: &Path) {
        let m: Map<String, Value> = self.map.iter().map(|(k, c)| (k.clone(), c.to_json())).collect();
        let _ = write_json(file, &Value::Object(m));
    }
    /// The conversation `denden` of channel `cid` is attached to.
    pub fn holder(&self, cid: &str, denden: &str) -> Option<&Conv> {
        self.map.values().find(|c| c.denden_in(cid) == Some(denden))
    }
    pub fn get(&self, key: &str) -> Option<&Conv> {
        self.map.get(key)
    }
    /// The record of `key`, made on first use.
    pub fn entry(&mut self, key: &str, now: u64) -> &mut Conv {
        self.map.entry(key.to_string()).or_insert_with(|| Conv {
            key: key.to_string(),
            cid: String::new(),
            denden: String::new(),
            more: Vec::new(),
            folder: String::new(),
            cwd: String::new(),
            title: String::new(),
            at: now,
            seen: now,
            auto: false,
            wakes: DEFAULT_WAKES,
            paused: false,
        })
    }
    /// Attaches `denden` of `cid` to `key`, taking it from whichever conversation held it (which
    /// keeps its other channels). `key` keeps the other channels it is in, and has one denden in
    /// `cid`. Returns the conversation the denden was taken from, if any.
    pub fn attach(&mut self, key: &str, cid: &str, denden: &str, now: u64) -> Option<Conv> {
        let previous = self.holder(cid, denden).filter(|c| c.key != key).cloned();
        if let Some(p) = &previous {
            if let Some(c) = self.map.get_mut(&p.key) {
                c.leave(cid);
            }
        }
        let c = self.entry(key, now);
        c.put(cid, denden);
        c.at = now;
        c.seen = now;
        // A conversation that (re)attaches listens again.
        c.paused = false;
        previous
    }
    /// Detaches `key` from every channel; what it held.
    pub fn detach(&mut self, key: &str) -> Vec<(String, String)> {
        let Some(c) = self.map.get_mut(key) else { return Vec::new() };
        let was = c.held();
        c.set_held(Vec::new());
        was
    }
    /// Detaches `key` from channel `cid`; the denden it held there.
    pub fn detach_from(&mut self, key: &str, cid: &str) -> Option<String> {
        self.map.get_mut(key)?.leave(cid)
    }
    /// Detaches whichever conversation holds `denden` of `cid` (from that channel only).
    pub fn release(&mut self, cid: &str, denden: &str) -> Option<String> {
        let key = self.holder(cid, denden)?.key.clone();
        self.detach_from(&key, cid);
        Some(key)
    }
    pub fn attached(&self) -> impl Iterator<Item = &Conv> {
        self.map.values().filter(|c| c.attached())
    }
    /// The denden of channel `cid` attached to a conversation here.
    pub fn dendens_in(&self, cid: &str) -> Vec<String> {
        self.map.values().filter_map(|c| c.denden_in(cid).map(str::to_string)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paused_is_kept_and_attaching_resumes() {
        let mut convs = Convs::default();
        convs.attach("claude:a", "c1", "alice", 1);
        convs.entry("claude:a", 2).paused = true;
        let file = std::env::temp_dir().join(format!("denden-convs-{}.json", std::process::id()));
        convs.save(&file);
        let back = Convs::load(&file);
        let _ = std::fs::remove_file(&file);
        assert!(back.get("claude:a").unwrap().paused);
        let mut back = back;
        back.attach("claude:a", "c1", "alice", 3);
        assert!(!back.get("claude:a").unwrap().paused);
    }

    #[test]
    fn one_holder_per_denden() {
        let mut convs = Convs::default();
        assert_eq!(convs.attach("claude:a", "c1", "alice", 1), None);
        let prev = convs.attach("claude:b", "c1", "alice", 2).unwrap();
        assert_eq!(prev.key, "claude:a");
        assert_eq!(convs.holder("c1", "alice").unwrap().key, "claude:b");
        assert!(!convs.get("claude:a").unwrap().attached());
        // Taking another denden moves the conversation off its previous one.
        convs.attach("claude:b", "c1", "bob", 3);
        assert!(convs.holder("c1", "alice").is_none());
        assert_eq!(convs.release("c1", "bob").as_deref(), Some("claude:b"));
        assert_eq!(convs.attached().count(), 0);
    }

    #[test]
    fn several_channels_one_denden_in_each() {
        let mut convs = Convs::default();
        convs.attach("claude:a", "c1", "coord", 1);
        convs.attach("claude:a", "c2", "ops", 2);
        assert_eq!(convs.get("claude:a").unwrap().held(), vec![("c1".to_string(), "coord".to_string()), ("c2".to_string(), "ops".to_string())]);
        assert_eq!(convs.holder("c2", "ops").unwrap().key, "claude:a");
        // Another name in a channel it is already in replaces its denden there.
        convs.attach("claude:a", "c2", "ops2", 3);
        assert_eq!(convs.get("claude:a").unwrap().denden_in("c2"), Some("ops2"));
        assert!(convs.holder("c2", "ops").is_none());
        // Kept on disk, and an older denden still finds the first one in cid and denden.
        let file = std::env::temp_dir().join(format!("denden-convs-more-{}.json", std::process::id()));
        convs.save(&file);
        let raw = read_json(&file).unwrap();
        assert_eq!(raw["claude:a"]["cid"], "c1");
        assert_eq!(raw["claude:a"]["denden"], "coord");
        let mut back = Convs::load(&file);
        let _ = std::fs::remove_file(&file);
        assert_eq!(back.get("claude:a").unwrap().held().len(), 2);
        // A denden taken by another conversation leaves the first one its other channels.
        let prev = back.attach("claude:b", "c1", "coord", 4).unwrap();
        assert_eq!(prev.key, "claude:a");
        assert_eq!(back.get("claude:a").unwrap().held(), vec![("c2".to_string(), "ops2".to_string())]);
        assert_eq!(back.get("claude:a").unwrap().cid, "c2", "the next one becomes the first");
        // Only a detach leaves a channel: joining another one keeps the ones it is in.
        back.attach("claude:a", "c1", "front", 5);
        assert_eq!(back.detach_from("claude:a", "c2").as_deref(), Some("ops2"));
        assert_eq!(back.get("claude:a").unwrap().held(), vec![("c1".to_string(), "front".to_string())]);
        back.attach("claude:a", "c3", "solo", 6);
        assert_eq!(back.get("claude:a").unwrap().held(), vec![("c1".to_string(), "front".to_string()), ("c3".to_string(), "solo".to_string())]);
        assert_eq!(back.dendens_in("c3"), vec!["solo".to_string()]);
        assert_eq!(back.detach("claude:a").len(), 2);
        assert!(!back.get("claude:a").unwrap().attached());
    }

    #[test]
    fn keys() {
        assert!(valid_key("claude:5d2e9648-b196-4765-bf7d-d4651a5207c2"));
        assert!(valid_key("codex:019a2b3c-4d5e-7f80-9a1b-2c3d4e5f6a7b"));
        assert!(valid_key("agy:a8482367-1503-464b-b696-c9a9d7bad351"));
        assert!(!valid_key("claude:"));
        assert!(!valid_key("other:abc"));
        assert!(!valid_key("claude:a b"));
    }
}
