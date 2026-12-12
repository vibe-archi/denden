// The denden daemon: one per machine. It holds every channel this machine is in (net.rs keeps their
// swarm connections), routes messages between denden, here and on other machines, hands them to
// the conversations they are attached to, wakes those conversations (wake.rs), and serves the CLI
// on a localhost HTTP API guarded by a random token (daemon.json).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use peeroxide::SwarmHandle;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc, oneshot};

use crate::binary;
use crate::codex;
use crate::conv::{Conv, Convs};
use crate::core::*;
use crate::http;
use crate::net;
use crate::proto::*;
use crate::store::{self, Channel, OUTBOX_TTL};
use crate::time::iso;
use crate::wake::{self, Decision, Unread, WakeState};

/// Without a listener, an MCP server or any command for this long (and no keepalive), the daemon
/// stops: nobody on this machine would read what arrives.
const IDLE_STOP: u64 = 10 * 60 * 1000;
/// A dashboard address dies when its page has not polled for UI_IDLE (UI_FIRST before its first
/// visit: time to open an SSH tunnel), and UI_MAX after it was made.
const UI_IDLE: u64 = 2 * 60 * 1000;
const UI_FIRST: u64 = 10 * 60 * 1000;
const UI_MAX: u64 = 12 * 3600 * 1000;
/// The dashboard page (plugin/skills/im/pages/dashboard.html), with NONCE and CONFIG to fill.
const DASHBOARD: &str = include_str!("../../../plugin/skills/im/pages/dashboard.html");

pub fn log_line(s: &str) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{} {s}", iso(now_ms()));
    let _ = out.flush();
}

#[macro_export]
macro_rules! dlog {
    ($($a:tt)*) => { $crate::daemon::log_line(&format!($($a)*)) };
}
use crate::dlog as log;

// ---------- state ----------

pub struct Live {
    pub cid: String,
    /// The machine key, once its hello is accepted.
    pub key: Option<String>,
    pub send: mpsc::UnboundedSender<String>,
    pub kill: Arc<Notify>,
    pub epoch: u64,
    pub local_t: [u8; 32],
    pub remote_t: [u8; 32],
    pub authed: bool,
    pub window_start: u64,
    pub frame_count: u32,
    /// The names in use our hello carried (name, owner key), and when it left: what the machine
    /// was shown, kept once its hello tells us who it is.
    pub shown: Vec<(String, String)>,
    pub hello_at: u64,
    /// The machine's daemon answers pings (its hello said hb), and when it last did (or when its
    /// hello came): the heartbeat in net.rs.
    pub hb: bool,
    pub answered: u64,
}

pub struct SwarmSlot {
    pub generation: u64,
    pub handle: Option<SwarmHandle>,
}

/// A channel and its live network state.
pub struct Chan {
    pub ch: Channel,
    pub swarms: BTreeMap<u64, SwarmSlot>,
    pub announced: bool,
    /// Machines online: key -> connection.
    pub peers: HashMap<String, u64>,
    /// When one of the other machines was last connected (or there was none to reach), and when
    /// the swarms were last started again for want of any: the restart in net.rs.
    pub reached: u64,
    pub restarted: u64,
    pub banned_t: HashSet<String>,
    /// Transport keys that refused us (not admitted yet), per epoch: dialled again once we are.
    pub refused_by: HashMap<String, u64>,
    pub buckets: HashMap<String, (f64, u64)>,
    /// The last refusal we got, and when: shown while this machine waits to be admitted.
    pub last_refusal: Option<(String, u64)>,
    /// Names of other machines claimed by a machine that knew: reported once per run.
    pub claims: Claims,
}

pub struct Watcher {
    pub id: u64,
    pub conv: String,
    pub tx: mpsc::UnboundedSender<String>,
    /// A silent-mode listener (`watch --once`), not a Monitor.
    pub once: bool,
}

/// An open dashboard: its address token was made at `made`, and its page last polled at `seen`.
pub struct UiPage {
    pub made: u64,
    pub seen: u64,
    pub visited: bool,
}

impl UiPage {
    fn alive(&self, now: u64) -> bool {
        let idle = if self.visited { UI_IDLE } else { UI_FIRST };
        now.saturating_sub(self.seen) < idle && now.saturating_sub(self.made) < UI_MAX
    }
}

pub enum AckResult {
    Ok,
    Refused(String),
}

pub struct State {
    pub chans: BTreeMap<String, Chan>,
    pub convs: Convs,
    pub wakes: HashMap<String, WakeState>,
    pub keepalive: bool,
    pub live: BTreeMap<u64, Live>,
    pub watchers: Vec<Watcher>,
    pub ack_waiters: HashMap<String, oneshot::Sender<AckResult>>,
    pub next_id: u64,
    pub stopping: bool,
    pub started_at: u64,
    pub pid: u32,
    /// MCP servers connected (Codex is open on this machine).
    pub presence: usize,
    pub last_active: u64,
    /// Dashboard addresses (`ui`), by token.
    pub ui_pages: HashMap<String, UiPage>,
    /// Browsers that opened a dashboard: cookie value -> when it was given. They may reopen it
    /// through the keyless /ui link, for UI_MAX.
    pub ui_cookies: HashMap<String, u64>,
}

pub type Shared = Arc<Mutex<State>>;

/// What frame handling asks for once the state lock is released.
pub enum Effect {
    Kill(Arc<Notify>),
    KillLater(Arc<Notify>, u64),
    Ban(SwarmHandle, [u8; 32]),
    Redial(SwarmHandle, [u8; 32]),
}

pub fn run_effects(fx: Vec<Effect>) {
    for e in fx {
        match e {
            Effect::Kill(k) => k.notify_one(),
            Effect::KillLater(k, ms) => {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    k.notify_one();
                });
            }
            Effect::Ban(h, key) => {
                tokio::spawn(async move {
                    let _ = h.ban_peer(key).await;
                });
            }
            Effect::Redial(h, key) => {
                tokio::spawn(async move {
                    let _ = h.join_peer(key).await;
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    let _ = h.leave_peer(key).await;
                });
            }
        }
    }
}

pub fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}
fn u(v: &Value, k: &str) -> u64 {
    v.get(k).and_then(Value::as_u64).unwrap_or(0)
}
fn seq_of(m: &Value) -> u64 {
    u(m, "seq")
}

impl State {
    pub fn save_convs(&self) {
        self.convs.save(&conversations_file());
    }
    pub fn save_wakes(&self) {
        let m: Map<String, Value> = self.wakes.iter().map(|(k, w)| (k.clone(), w.to_json())).collect();
        let _ = write_json(&home().join("wakes.json"), &Value::Object(m));
    }
    /// The channels a conversation is attached to, with its denden in each (the first attached
    /// first): usually one, several when its user asked (design 4.14).
    pub fn held(&self, conv: &str) -> Vec<(String, String)> {
        self.convs.get(conv).map(|c| c.held()).unwrap_or_default().into_iter().filter(|(cid, _)| self.chans.contains_key(cid)).collect()
    }
    /// This machine's name for channel `cid`.
    pub fn label(&self, cid: &str) -> String {
        self.chans.get(cid).map(|c| c.ch.label()).unwrap_or_default()
    }
    pub fn listening(&self, conv: &str) -> bool {
        self.watchers.iter().any(|w| w.conv == conv)
    }
    pub fn chan_by_label(&self, label: &str) -> Option<&Chan> {
        self.chans.values().find(|c| c.ch.label() == label)
    }
    pub fn cid_by_label(&self, label: &str) -> Option<String> {
        self.chan_by_label(label).map(|c| c.ch.cid.clone())
    }

    /// A notice from denden to the conversation of our denden `d` (it goes through like a message).
    /// `quiet` ones never wake: they wait for the next hand-over.
    pub fn note(&mut self, cid: &str, d: &str, text: &str, alert: bool, quiet: bool) {
        self.record_note(cid, d, text, alert, quiet, None);
    }
    /// `mark`: "event" for the channel's own record of a notice to all (no denden: the dashboard
    /// shows it), "shared" for each denden's copy of it.
    fn record_note(&mut self, cid: &str, d: &str, text: &str, alert: bool, quiet: bool, mark: Option<&str>) {
        let Some(c) = self.chans.get_mut(cid) else { return };
        let mut m = Map::new();
        m.insert("id".into(), json!(random_hex(6)));
        m.insert("dir".into(), json!("note"));
        m.insert("d".into(), json!(d));
        m.insert("text".into(), json!(text));
        m.insert("at".into(), json!(now_ms()));
        if alert {
            m.insert("alert".into(), json!(true));
        }
        if quiet {
            m.insert("quiet".into(), json!(true));
        }
        if let Some(k) = mark {
            m.insert(k.into(), json!(true));
        }
        c.ch.record(m);
    }
    /// The same notice to every attached denden of a channel.
    pub fn note_all(&mut self, cid: &str, text: &str, alert: bool, quiet: bool) {
        self.note_others(cid, "", text, alert, quiet);
    }
    /// The same notice to every attached denden of a channel but `skip` (the one it is about).
    pub fn note_others(&mut self, cid: &str, skip: &str, text: &str, alert: bool, quiet: bool) {
        self.record_note(cid, "", text, alert, true, Some("event"));
        let dendens: Vec<String> = self.convs.dendens_in(cid).into_iter().filter(|d| d != skip).collect();
        for d in dendens {
            self.record_note(cid, &d, text, alert, quiet, Some("shared"));
        }
    }

    /// Signs and stores a new state of one of our names, and tells the machines online.
    pub fn update_name(&mut self, cid: &str, n: &str, change: impl FnOnce(&mut NameCert)) {
        let now = now_ms();
        let Some(c) = self.chans.get_mut(cid) else { return };
        let mut cert = c.ch.names.get(n).filter(|x| x.k == c.ch.me).cloned().unwrap_or_else(|| NameCert::new(n, &c.ch.me, now));
        change(&mut cert);
        let cert = c.ch.sign_name(cert, now.max(c.ch.names.get(n).map(|x| x.u + 1).unwrap_or(0)));
        let me = c.ch.me.clone();
        c.ch.names.offer(cert.clone(), &me);
        c.ch.save_names();
        net::send_names(self, cid, &[cert], None);
    }
}

// ---------- hand-over to conversations ----------

/// A record as a conversation gets it.
fn item(c: &Chan, m: &Value, now: u64) -> Value {
    let kind = if s(m, "dir") == "note" { "note" } else { "msg" };
    let mut v = json!({
        "seq": m.get("seq"), "id": m.get("id"), "kind": kind, "text": m.get("text"),
        // How long ago it was first sent: the time it waited at the sender counts too.
        "at": m.get("at"), "ago": crate::time::ago(now, u(m, "at").saturating_sub(u(m, "waited"))),
    });
    if kind == "msg" {
        v["from"] = json!(s(m, "from"));
        v["to"] = m.get("to").cloned().unwrap_or(Value::Null);
        v["ask"] = json!(truthy(m.get("ask")));
        v["late"] = json!(is_late(u(m, "waited"), u(m, "at"), now));
        if let Some(re) = m.get("re").and_then(Value::as_str) {
            v["re"] = json!(re);
            if let Some(q) = c.ch.log.by_id(re) {
                v["reText"] = json!(s(q, "text").chars().take(120).collect::<String>());
            }
        }
    } else {
        if truthy(m.get("alert")) {
            v["alert"] = json!(true);
        }
        // About the conversation itself, not about one of its channels.
        if truthy(m.get("own")) {
            v["own"] = json!(true);
        }
    }
    v
}

/// An item as the conversation of denden `d` gets it: whose it is, in which channel, and whether
/// the conversation is in several (every name then shows with its channel).
fn mine(mut v: Value, c: &Chan, d: &str, multi: bool) -> Value {
    v["me"] = json!(d);
    v["chan"] = json!(c.ch.label());
    if multi {
        v["multi"] = json!(true);
    }
    v
}

/// "a", "a and b", "a, b and c".
fn and_list(v: &[String]) -> String {
    join_list(v, "and")
}
fn or_list(v: &[String]) -> String {
    join_list(v, "or")
}
fn join_list(v: &[String], word: &str) -> String {
    match v.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} {word} {last}", rest.join(", ")),
        _ => v.join(""),
    }
}

/// The unread records of a conversation's denden, each with its channel folder, in the order
/// they arrived.
fn unread_items(st: &State, conv: &str) -> Vec<(String, Value)> {
    let held = st.held(conv);
    let multi = held.len() > 1;
    let now = now_ms();
    let mut items = Vec::new();
    for (cid, d) in &held {
        let c = &st.chans[cid];
        items.extend(c.ch.log.unread(d).into_iter().map(|m| (cid.clone(), mine(item(c, m, now), c, d, multi))));
    }
    items.sort_by_key(|(_, i)| u(i, "at"));
    items
}

/// Hands every unread record to the conversation and marks it read (unless `peek`).
fn take_unread(st: &mut State, conv: &str, peek: bool) -> Vec<Value> {
    let items = unread_items(st, conv);
    if !peek && !items.is_empty() {
        mark_read(st, conv, &items.iter().map(|(cid, i)| (cid.clone(), seq_of(i))).collect::<Vec<_>>());
    }
    items.into_iter().map(|(_, i)| i).collect()
}

/// Marks records read, each given with its channel folder.
fn mark_read(st: &mut State, conv: &str, seqs: &[(String, u64)]) {
    for (cid, d) in st.held(conv) {
        let here: Vec<u64> = seqs.iter().filter(|(c, _)| *c == cid).map(|(_, q)| *q).collect();
        let Some(&max) = here.iter().max() else { continue };
        if let Some(c) = st.chans.get_mut(&cid) {
            c.ch.mark_read(&d, &here);
        }
        st.wakes.entry(conv.to_string()).or_default().handed(&cid, max);
    }
}

fn unread_for_wake(st: &State, conv: &str) -> Vec<Unread> {
    let held = st.held(conv);
    let multi = held.len() > 1;
    let mut out = Vec::new();
    for (cid, d) in &held {
        let c = &st.chans[cid];
        // The sender as the conversation is shown it: with its channel when it is in several.
        let from = |m: &Value| if multi && !s(m, "from").is_empty() { format!("{}@{}", s(m, "from"), c.ch.label()) } else { s(m, "from").to_string() };
        out.extend(c.ch.log.unread(d).into_iter().filter(|m| !truthy(m.get("quiet"))).map(|m| Unread { chan: cid.clone(), seq: seq_of(m), at: u(m, "at"), from: from(m) }));
    }
    out
}

const SPENT: &str = "wake-up limit reached";

/// What a listener prints when its conversation is paused, before it ends.
pub const PAUSED: &str = "Paused: not listening, no wake-ups · messages wait for your next message here · /denden:im resume to listen again";

/// The wake-up budget of a conversation is spent: it is told once, with how to raise it.
fn spent_text(c: &Conv) -> String {
    format!(
        "Limit of {} wake-ups per hour reached: the next messages will wait for your next message here · to raise it: /denden:im wakes {}, or /denden:im wakes off to remove it",
        c.wakes,
        (c.wakes * 2).max(10)
    )
}

/// The notice of a denden's new role. The role is written by its machine, so it stays one quoted line.
pub fn role_note(d: &str, role: &str) -> String {
    let role: String = role.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    match role.trim() {
        "" => format!("{d} no longer has a role"),
        r => format!("New role for {d}: \"{r}\""),
    }
}

/// New records for Claude listeners, within each conversation's wake-up budget. Called after
/// anything is recorded, and every second (for the debounce).
pub fn notify(st: &mut State) {
    let now = now_ms();
    let convs: Vec<String> = st.watchers.iter().map(|w| w.conv.clone()).collect::<HashSet<_>>().into_iter().collect();
    for conv in convs {
        let Some(c) = st.convs.get(&conv).cloned().filter(|c| !c.paused) else { continue };
        let unread = unread_for_wake(st, &conv);
        let decision = st.wakes.entry(conv.clone()).or_default().decide(now, &unread, c.wakes, false);
        let lines: Vec<String> = match decision {
            Decision::Wake { .. } => {
                // Everything unread goes, quiet notices included: the agent is awake anyway. Marked
                // read once the listener has written them out (POST /read).
                let items = unread_items(st, &conv);
                let w = st.wakes.entry(conv.clone()).or_default();
                for (cid, i) in &items {
                    w.handed(cid, seq_of(i));
                }
                items.iter().map(|(_, i)| i.to_string()).collect()
            }
            Decision::Spent { first: true } => vec![json!({ "kind": "note", "text": spent_text(&c), "spent": true }).to_string()],
            _ => continue,
        };
        st.watchers.retain_mut(|w| {
            if w.conv != conv {
                return true;
            }
            lines.iter().all(|l| w.tx.send(format!("{l}\n")).is_ok())
        });
        if matches!(decision, Decision::Spent { first: true }) {
            log!("{conv}: {SPENT}");
        }
    }
}

/// Codex conversations with unread messages, idle and within budget: queue a notice.
fn codex_tick(shared: &Shared) {
    let jobs = {
        let mut st = shared.lock().unwrap();
        if st.stopping {
            return;
        }
        let now = now_ms();
        let convs: Vec<Conv> = st.convs.attached().filter(|c| c.app() == "codex" && !c.paused).cloned().collect();
        let mut jobs = Vec::new();
        for c in convs {
            let unread = unread_for_wake(&st, &c.key);
            let late = unread_items(&st, &c.key).iter().filter(|(_, i)| truthy(i.get("late"))).count();
            let w = st.wakes.entry(c.key.clone()).or_default();
            let prev = w.notified.clone();
            match w.decide(now, &unread, c.wakes, true) {
                Decision::Wake { n, senders, .. } => match w.codex.clone().or_else(|| codex::find_codex().map(|b| b.argv)) {
                    Some(argv) => jobs.push((c.key.clone(), c.id().to_string(), argv, codex::notice(n, &senders, late), prev)),
                    None => {
                        w.queued(&Err("no codex binary found".into()), prev);
                        log!("codex: cannot wake {}: no codex binary found (DENDEN_CODEX_BIN, the Codex app, PATH)", c.key);
                    }
                },
                Decision::Spent { first: true } => {
                    // The budget is the conversation's: said once, through its first channel.
                    if let Some((cid, d)) = st.held(&c.key).into_iter().next() {
                        st.record_note(&cid, &d, &spent_text(&c), false, true, Some("own"));
                    }
                    log!("{}: {SPENT}", c.key);
                }
                _ => {}
            }
        }
        if !jobs.is_empty() {
            st.save_wakes();
        }
        jobs
    };
    for (key, thread, argv, notice, prev) in jobs {
        let sh = shared.clone();
        tokio::spawn(async move {
            log!("codex: queueing a notice for {key}");
            let t = thread.clone();
            let r = tokio::task::spawn_blocking(move || codex::run(&argv, &["queue", "--thread", &t, "--message", &notice], Duration::from_secs(30)))
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            let mut st = sh.lock().unwrap();
            let w = st.wakes.entry(key.clone()).or_default();
            w.queued(&r, prev);
            match &r {
                Ok(()) => log!("codex: notice queued for {key}"),
                // Codex does not know that conversation any more: it is not woken again (its hooks,
                // should it come back, start the wake-ups again).
                Err(e) if codex::thread_gone(e) => {
                    w.failures = wake::MAX_FAILURES;
                    log!("codex: {key} no longer exists for Codex: not woken any more")
                }
                Err(e) => log!("codex: queueing for {key} failed: {e}"),
            }
            st.save_wakes();
        });
    }
}

// ---------- messages ----------

/// Splits what the user typed as recipients: one name, a comma list, or `all`, and the channel when
/// one is written (`back@vibedoc-chan`; once is enough for a list, `api,stress@infra-chan`).
fn recipients(to: &str) -> Result<(Option<Vec<String>>, Option<String>), String> {
    let to = to.trim().to_lowercase();
    let (mut list, mut all, mut chan): (Vec<String>, bool, Option<String>) = (Vec::new(), false, None);
    for t in to.split([',', ' ']).map(|t| t.trim().trim_start_matches('@')).filter(|t| !t.is_empty()) {
        // What comes before the first @ is the name: a denden name cannot hold one.
        let (n, c) = t.split_once('@').map_or((t, None), |(n, c)| (n, Some(c)));
        if let Some(c) = c {
            if !valid_name(c) {
                return Err(format!("\"{c}\" is not a channel name"));
            }
            if chan.as_deref().is_some_and(|x| x != c) {
                return Err("a message stays in one channel: send one per channel".into());
            }
            chan = Some(c.to_string());
        }
        if is_broadcast(n) {
            all = true;
        } else if !valid_name(n) {
            return Err(format!("\"{n}\" is not a denden name"));
        } else if !list.iter().any(|x| x == n) {
            list.push(n.to_string());
        }
    }
    match (all, list.is_empty()) {
        (true, true) => Ok((None, chan)),
        (true, false) => Err("`all` goes alone: it already means the whole channel".into()),
        (false, true) => Err("no recipient".into()),
        (false, false) => Ok((Some(list), chan)),
    }
}

/// Why denden `n` cannot be written to in channel `c` by its denden `own`, if so.
fn unreachable(c: &Chan, own: &str, n: &str) -> Option<String> {
    if n == own {
        return Some("that is you".into());
    }
    match c.ch.names.get(n) {
        None => Some(format!("no denden called {n} in {}", c.ch.label())),
        Some(nc) if !nc.active() => Some(format!("{n} was deleted")),
        Some(nc) if nc.k != c.ch.me && c.ch.members.blocked.contains_key(&nc.k) => Some(format!("{n} is on a machine you blocked")),
        Some(_) => None,
    }
}

/// The channel a message goes to, among those of its conversation (`held`): the one written, its
/// only one, or the only one that has every name; several that do are listed, and nothing is sent
/// (design 7.1). `to`: the names, None for the whole channel.
fn channel_for(st: &State, held: &[(String, String)], to: Option<&[String]>, written: Option<&str>) -> Result<String, Value> {
    let labels: Vec<String> = held.iter().map(|(cid, _)| st.label(cid)).collect();
    if let Some(l) = written {
        let found = held.iter().find(|(cid, _)| st.label(cid) == l).map(|(cid, _)| cid.clone());
        return found.ok_or_else(|| api_err(format!("this conversation is not attached to a channel called {l} · it is in {}", and_list(&labels))));
    }
    if held.len() == 1 {
        return Ok(held[0].0.clone());
    }
    let choose = |what: &str, among: &[String]| format!("say which one: {}", or_list(&among.iter().map(|l| format!("{what}@{l}")).collect::<Vec<_>>()));
    let Some(list) = to else {
        return Err(which(format!("all needs its channel · nothing sent · {}", choose("all", &labels))));
    };
    let fits: Vec<&(String, String)> = held.iter().filter(|(cid, own)| list.iter().all(|n| unreachable(&st.chans[cid], own, n).is_none())).collect();
    match fits.len() {
        1 => Ok(fits[0].0.clone()),
        0 => {
            for n in list {
                let why: Vec<String> = held.iter().filter_map(|(cid, own)| unreachable(&st.chans[cid], own, n)).collect();
                if why.len() == held.len() {
                    // In none of its channels: the reason that says most.
                    let unknown = format!("no denden called {n} in ");
                    return Err(api_err(why.iter().find(|w| !w.starts_with(&unknown)).cloned().unwrap_or_else(|| format!("{unknown}{}", or_list(&labels)))));
                }
            }
            Err(api_err(format!("{} are not in one channel · nothing sent · a message stays in one channel: send one per channel", list.join(", "))))
        }
        _ => {
            let among: Vec<String> = fits.iter().map(|(cid, _)| st.label(cid)).collect();
            let ins: Vec<String> = among.iter().map(|l| format!("in {l}")).collect();
            let verb = if list.len() == 1 { "is" } else { "are" };
            Err(which(format!("{} {verb} {} · nothing sent · {}", list.join(", "), and_list(&ins), choose(&list.join(","), &among))))
        }
    }
}

/// Sends from the denden of `conv`. Returns what was delivered, queued or refused.
async fn send(shared: &Shared, b: &Value) -> Result<Value, Value> {
    let conv = s(b, "conv").to_string();
    let text = s(b, "text").trim_end().to_string();
    if text.is_empty() {
        return Err(api_err("empty message"));
    }
    if js_len(&text) > MAX_TEXT {
        return Err(api_err(format!("message too long (max {MAX_TEXT} characters)")));
    }
    let secrets = find_secrets(&text);
    if !secrets.is_empty() && !truthy(b.get("force")) {
        return Err(api_err(format!("blocked: the message seems to contain {}. Remove it; resend with --force only if your user explicitly approved sending it.", secrets.join(", "))));
    }
    let id = random_hex(6);
    let (waits, out) = {
        let mut st = shared.lock().unwrap();
        st.last_active = now_ms();
        let held = st.held(&conv);
        if held.is_empty() {
            return Err(api_err("this conversation is not attached to a denden: /denden:im join <channel> as <name>"));
        }
        let multi = held.len() > 1;
        let mut ask = truthy(b.get("ask"));
        let mut re: Option<String> = None;
        let (cid, from, to): (String, String, Option<Vec<String>>) = if let Some(rid) = b.get("re").and_then(Value::as_str) {
            // A reply: to whoever asked, once, and only when they asked for an answer. It goes
            // where the question came from, whatever the number of channels.
            let asked = |cid: &String, d: &String| st.chans[cid].ch.log.messages.iter().rev().find(|m| s(m, "id") == rid && s(m, "dir") == "in" && s(m, "d") == d).cloned();
            let q = held.iter().filter_map(|(cid, d)| asked(cid, d).map(|q| (cid.clone(), d.clone(), q))).max_by_key(|(_, _, q)| u(q, "at"));
            let Some((cid, from, q)) = q else {
                let who = if multi { "this conversation".to_string() } else { held[0].1.clone() };
                return Err(api_err(format!("no message #{rid} received by {who}")));
            };
            if !truthy(q.get("ask")) {
                return Err(api_err(format!("#{rid} did not ask for a reply: it needs none")));
            }
            if st.chans[&cid].ch.log.messages.iter().any(|m| s(m, "dir") == "out" && s(m, "re") == rid) {
                return Err(api_err(format!("#{rid} has been answered already")));
            }
            ask = false;
            re = Some(rid.to_string());
            (cid, from, Some(vec![s(&q, "from").to_string()]))
        } else {
            let (to, written) = recipients(s(b, "to")).map_err(api_err)?;
            let cid = channel_for(&st, &held, to.as_deref(), written.as_deref())?;
            let from = held.iter().find(|(c, _)| *c == cid).map(|(_, d)| d.clone()).unwrap_or_default();
            (cid, from, to)
        };
        {
            let c = &st.chans[&cid];
            if c.ch.names.owner(&from) != Some(c.ch.me.as_str()) {
                return Err(api_err(format!("{from} belongs to another machine now: choose another name with /denden:im join {} as <name>", c.ch.label())));
            }
        }
        let c = st.chans.get(&cid).unwrap();
        let me = c.ch.me.clone();
        // Who gets it, by machine.
        let mut by_machine: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut local: Vec<String> = Vec::new();
        match &to {
            None => {
                local = c.ch.my_names().into_iter().filter(|n| *n != from).collect();
                for k in c.ch.members.machines.keys().filter(|k| **k != me && !c.ch.members.blocked.contains_key(*k)) {
                    by_machine.insert(k.clone(), Vec::new());
                }
            }
            Some(list) => {
                for n in list {
                    if let Some(why) = unreachable(c, &from, n) {
                        return Err(api_err(why));
                    }
                    match c.ch.names.get(n) {
                        Some(nc) if nc.k == me => local.push(n.clone()),
                        Some(nc) => by_machine.entry(nc.k.clone()).or_default().push(n.clone()),
                        None => {}
                    }
                }
            }
        }
        let now = now_ms();
        let to_v = match &to {
            None => json!("all"),
            Some(l) => json!(l),
        };
        let mut rec = Map::new();
        for (k, v) in [("id", json!(id)), ("dir", json!("out")), ("d", json!(from)), ("to", to_v.clone()), ("text", json!(text)), ("ts", json!(now)), ("at", json!(now))] {
            rec.insert(k.into(), v);
        }
        if ask {
            rec.insert("ask".into(), json!(true));
        }
        if let Some(r) = &re {
            rec.insert("re".into(), json!(r));
        }
        let c = st.chans.get_mut(&cid).unwrap();
        c.ch.record(rec);
        // Here: straight into the other denden's log.
        for n in &local {
            let mut m = Map::new();
            for (k, v) in [("id", json!(id)), ("dir", json!("in")), ("d", json!(n)), ("from", json!(from)), ("to", to_v.clone()), ("text", json!(text)), ("ts", json!(now)), ("at", json!(now)), ("waited", json!(0))] {
                m.insert(k.into(), v);
            }
            if ask {
                m.insert("ask".into(), json!(true));
            }
            if let Some(r) = &re {
                m.insert("re".into(), json!(r));
            }
            c.ch.record(m);
        }
        // Elsewhere: one entry per machine, kept until it acknowledges.
        let mut entries = Vec::new();
        for (k, names) in &by_machine {
            let mut e = json!({ "id": id, "from": from, "to": if to.is_none() { json!("all") } else { json!(names) }, "text": text, "ts": now, "mk": k, "q": now });
            if ask {
                e["ask"] = json!(true);
            }
            if let Some(r) = &re {
                e["re"] = json!(r);
            }
            c.ch.outbox.push(e.clone());
            entries.push((k.clone(), names.clone(), e, c.peers.get(k).copied()));
        }
        c.ch.save_outbox();
        let mut waits = Vec::new();
        for (k, names, e, conn) in entries {
            match conn {
                Some(conn) => {
                    let (tx, rx) = oneshot::channel();
                    st.ack_waiters.insert(format!("{id}:{k}"), tx);
                    net::transmit(&st, conn, &e, now);
                    waits.push((k, names, Some(rx)));
                }
                None => waits.push((k, names, None)),
            }
        }
        notify(&mut st);
        let names_of = |k: &str| st.chans[&cid].ch.members.display(k);
        let waits: Vec<(String, String, Vec<String>, Option<oneshot::Receiver<AckResult>>)> = waits.into_iter().map(|(k, n, rx)| (names_of(&k), k, n, rx)).collect();
        // For the whole channel: how many denden it reaches.
        let count = st.chans[&cid].ch.names.map.values().filter(|n| n.active() && n.n != from && !st.chans[&cid].ch.members.blocked.contains_key(&n.k)).count();
        (waits, json!({ "id": id, "from": from, "to": to_v, "local": local, "ask": ask, "re": re, "count": count, "chan": st.label(&cid), "multi": multi }))
    };
    let mut delivered: Vec<Value> = Vec::new();
    let mut queued: Vec<Value> = Vec::new();
    let mut refused: Vec<Value> = Vec::new();
    for (machine, k, names, rx) in waits {
        let r = match rx {
            Some(rx) => tokio::time::timeout(Duration::from_secs(5), rx).await.ok().and_then(Result::ok),
            None => None,
        };
        shared.lock().unwrap().ack_waiters.remove(&format!("{id}:{k}"));
        let entry = json!({ "machine": machine, "names": names });
        match r {
            Some(AckResult::Ok) => delivered.push(entry),
            Some(AckResult::Refused(e)) => refused.push(json!({ "machine": machine, "names": names, "error": e })),
            None => queued.push(entry),
        }
    }
    let mut out = out;
    out["delivered"] = Value::Array(delivered);
    out["queued"] = Value::Array(queued);
    out["refused"] = Value::Array(refused);
    Ok(out)
}

/// Drops outbox entries older than 7 days and tells their senders.
fn expire_outbox(st: &mut State) {
    let now = now_ms();
    let mut notes = Vec::new();
    for (cid, c) in st.chans.iter_mut() {
        let (old, keep): (Vec<Value>, Vec<Value>) = std::mem::take(&mut c.ch.outbox).into_iter().partition(|e| now.saturating_sub(u(e, "q")) >= OUTBOX_TTL);
        c.ch.outbox = keep;
        if old.is_empty() {
            continue;
        }
        c.ch.save_outbox();
        for e in old {
            let who = match e.get("to") {
                Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "),
                _ => c.ch.members.display(s(&e, "mk")),
            };
            let text: String = s(&e, "text").chars().take(80).collect();
            notes.push((cid.clone(), s(&e, "from").to_string(), format!("Message not delivered to {who} after 7 days, dropped: \"{text}\"")));
        }
    }
    for (cid, d, text) in notes {
        st.note(&cid, &d, &text, false, true);
    }
}

// ---------- channels and denden ----------

fn api_err(msg: impl Into<String>) -> Value {
    json!({ "error": msg.into() })
}
/// Nothing was done because several channels fit: the text lists them, and is shown as
/// information, not as an error.
fn which(msg: impl Into<String>) -> Value {
    need("which", msg, json!({}))
}
fn need(what: &str, msg: impl Into<String>, extra: Value) -> Value {
    let mut v = json!({ "error": msg.into(), "need": what });
    if let Value::Object(m) = extra {
        for (k, x) in m {
            v[k] = x;
        }
    }
    v
}

/// One channel of a conversation, as its status shows it.
fn chan_status(st: &State, cid: &str, d: &str) -> Value {
    let ch = &st.chans[cid];
    let online: Vec<String> = ch.ch.names.map.values().filter(|n| n.active() && n.n != d && (n.k == ch.ch.me || ch.peers.contains_key(&n.k)) && n.on).map(|n| n.n.clone()).collect();
    json!({
        "label": ch.ch.label(), "denden": d, "machine": ch.ch.machine(), "member": ch.ch.is_member(), "online": online,
        "unread": ch.ch.log.unread(d).len(), "role": ch.ch.names.get(d).map(|n| n.role.clone()).unwrap_or_default(),
    })
}

/// The status a conversation sees: its settings, its first channel, and every channel it is in
/// (`channels`).
fn conv_status(st: &State, conv: &str) -> Value {
    conv_status_at(st, conv, None)
}

/// The same, with channel `at` in front (the one a command just worked on).
fn conv_status_at(st: &State, conv: &str, at: Option<&str>) -> Value {
    let Some(c) = st.convs.get(conv) else { return json!({ "attached": false }) };
    let held = st.held(conv);
    let front = held.iter().find(|(cid, _)| Some(cid.as_str()) == at).or(held.first());
    let mut v = match front {
        Some((cid, d)) => chan_status(st, cid, d),
        None => json!({}),
    };
    v["attached"] = json!(!held.is_empty());
    v["auto"] = json!(c.auto);
    v["wakes"] = json!(c.wakes);
    v["paused"] = json!(c.paused);
    if !held.is_empty() {
        v["listening"] = json!(st.listening(conv));
        v["channels"] = held.iter().map(|(cid, d)| chan_status(st, cid, d)).collect();
    }
    v
}

/// The channel a command works on: the one written (`label`); else the conversation's own when it
/// has one only, or the only one of them for which `has` holds. Several: none is touched, and
/// they are listed (`subject` is in ..., `cmd` for each). None: `none` says so.
fn channel_of(st: &State, conv: &str, label: &str, has: impl Fn(&Chan) -> bool, subject: &str, cmd: impl Fn(&str) -> String, none: impl Fn(&str) -> String) -> Result<String, Value> {
    if !label.is_empty() {
        return st.cid_by_label(label).ok_or_else(|| api_err(format!("this machine is not in a channel called {label}")));
    }
    let held = st.held(conv);
    match held.len() {
        0 => Err(api_err("which channel? run this from a conversation attached to it, or name it")),
        1 => Ok(held[0].0.clone()),
        _ => {
            let fits: Vec<&String> = held.iter().map(|(cid, _)| cid).filter(|cid| has(&st.chans[*cid])).collect();
            let labels = |cids: &[&String]| cids.iter().map(|cid| st.label(cid)).collect::<Vec<_>>();
            match fits.len() {
                1 => Ok(fits[0].clone()),
                0 => Err(api_err(none(&or_list(&labels(&held.iter().map(|(cid, _)| cid).collect::<Vec<_>>()))))),
                _ => {
                    let among = labels(&fits);
                    let ins: Vec<String> = among.iter().map(|l| format!("in {l}")).collect();
                    let cmds: Vec<String> = among.iter().map(|l| cmd(l)).collect();
                    Err(which(format!("{subject} is {} · nothing done · say which one: {}", and_list(&ins), or_list(&cmds))))
                }
            }
        }
    }
}

/// `name@channel`, as a command takes it: the name, and the channel if one is written.
fn name_and_channel(what: &str) -> (String, String) {
    let what = what.trim().trim_start_matches('@').to_lowercase();
    match what.split_once('@') {
        Some((n, c)) => (n.to_string(), c.to_string()),
        None => (what, String::new()),
    }
}

fn start_channel(shared: &Shared, ch: Channel) {
    let cid = ch.cid.clone();
    {
        let mut st = shared.lock().unwrap();
        st.chans.insert(cid.clone(), Chan { ch, swarms: BTreeMap::new(), announced: false, peers: HashMap::new(), reached: now_ms(), restarted: 0, banned_t: HashSet::new(), refused_by: HashMap::new(), buckets: HashMap::new(), last_refusal: None, claims: Claims::default() });
    }
    net::reconcile(shared);
}

fn create(shared: &Shared, b: &Value) -> Value {
    let label = s(b, "label").to_lowercase();
    if !valid_name(&label) {
        return api_err(format!("\"{label}\" is not a valid channel name (a-z 0-9 . _ -, up to 32)"));
    }
    if shared.lock().unwrap().cid_by_label(&label).is_some() {
        return need("label", format!("this machine already has a channel called {label}"), json!({ "label": label }));
    }
    let conv = s(b, "conv").to_string();
    let name = s(b, "name").to_lowercase();
    if !name.is_empty() && (!valid_name(&name) || is_broadcast(&name)) {
        return api_err(format!("\"{name}\" is not a valid denden name (a-z 0-9 . _ -, up to 32, not \"all\")"));
    }
    let ch = match Channel::create(&label, now_ms()) {
        Ok(ch) => ch,
        Err(e) => return api_err(e),
    };
    let machine = ch.machine();
    log!("channel {label} created");
    start_channel(shared, ch);
    let mut out = json!({ "label": label, "machine": machine });
    if !conv.is_empty() && !name.is_empty() {
        let mut ab = b.clone();
        ab["label"] = json!(label);
        out["attach"] = attach(shared, &ab);
    }
    out
}

fn join(shared: &Shared, b: &Value) -> Value {
    let inv = match decode_invite(s(b, "code")) {
        Ok(i) => i,
        Err(e) => return api_err(e),
    };
    let now = now_ms();
    if inv.expires > 0 && inv.expires < now {
        return need("code", "This invitation code has expired · ask for a new one: /denden:im invite on a machine of the channel", json!({ "expired": true }));
    }
    let st = shared.lock().unwrap();
    let cid = store::cid_of(&inv.secret);
    if let Some(c) = st.chans.get(&cid) {
        return json!({ "label": c.ch.label(), "already": true });
    }
    let label = Some(s(b, "label").to_lowercase()).filter(|l| !l.is_empty()).or_else(|| inv.label.clone()).unwrap_or_else(|| default_label(&inv.secret));
    if !valid_name(&label) {
        return api_err(format!("\"{label}\" is not a valid channel name"));
    }
    if st.cid_by_label(&label).is_some() {
        return need("label", format!("You already have a channel called {label} on this machine"), json!({ "label": label }));
    }
    drop(st);
    let ch = match Channel::join(&inv, &label, now) {
        Ok(ch) => ch,
        Err(e) => return api_err(e),
    };
    log!("joining {label}, invited by {}", inv.inviter);
    start_channel(shared, ch);
    json!({ "label": label, "inviter": inv.inviter, "inviterFp": fmt_fp(&fingerprint_hex(&inv.inviter_key)[..8]) })
}

/// Attaches a denden to a conversation (creating the name if it is new to this machine).
fn attach(shared: &Shared, b: &Value) -> Value {
    let conv = s(b, "conv").to_string();
    if !crate::conv::valid_key(&conv) {
        return api_err("run this from a Claude or Codex conversation");
    }
    let mut st = shared.lock().unwrap();
    st.last_active = now_ms();
    let label = s(b, "label").to_lowercase();
    let Some(cid) = st.cid_by_label(&label) else {
        return need("code", format!("this machine is not in a channel called {label} yet"), json!({ "label": label }));
    };
    {
        let c = &st.chans[&cid];
        if !c.ch.is_member() {
            return need("admission", format!("this machine is waiting to be admitted to {label}: the machine that invited it must be online"), json!({}));
        }
    }
    let name = s(b, "name").to_lowercase();
    if name.is_empty() {
        let suggest = clean_name(Path::new(s(b, "cwd")).file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default().as_str()).unwrap_or_default();
        return need("name", "Which name for the denden of this conversation?", json!({ "suggest": suggest }));
    }
    if !valid_name(&name) || is_broadcast(&name) {
        return api_err(format!("\"{name}\" is not a valid denden name (a-z 0-9 . _ -, up to 32, not \"all\")"));
    }
    if st.chans[&cid].ch.name_taken(&name) {
        return need("other-name", format!("{name} already exists in {label}, on another machine. Which other name for this conversation?"), json!({ "taken": name }));
    }
    let now = now_ms();
    // Held by another conversation here: moved only when the user says so, unless that one no
    // longer listens (a Claude conversation whose listener is gone).
    if let Some(h) = st.convs.holder(&cid, &name).filter(|h| h.key != conv).cloned() {
        let gone = h.app() == "claude" && !st.listening(&h.key);
        if !gone && !truthy(b.get("move")) {
            return need("move", format!("{name} is attached to {}. Move it here, or choose another name for this conversation?", h.describe(now)), json!({ "holder": h.key }));
        }
    }
    // This conversation leaves the denden it had in this channel under another name. It keeps
    // the other channels it is in: only `detach` leaves one.
    for (old_cid, old_d) in &st.held(&conv) {
        if *old_cid == cid && *old_d != name {
            st.update_name(old_cid, old_d, |n| n.on = false);
        }
    }
    let app = conv.split(':').next().unwrap_or("").to_string();
    let previous = st.convs.attach(&conv, &cid, &name, now);
    {
        let c = st.convs.entry(&conv, now);
        c.folder = s(b, "folder").to_string();
        c.cwd = s(b, "cwd").to_string();
        if !s(b, "title").is_empty() {
            c.title = s(b, "title").to_string();
        }
    }
    let fresh = st.chans[&cid].ch.names.get(&name).is_none_or(|n| !n.active());
    st.update_name(&cid, &name, |n| {
        n.on = true;
        n.d = false;
        n.app = app.clone();
    });
    if let Some(w) = st.wakes.get_mut(&conv) {
        w.notified.clear();
    }
    let mut moved = Value::Null;
    if let Some(p) = &previous {
        moved = json!(p.describe(now));
        let here = st.convs.get(&conv).map(|c| c.describe(now)).unwrap_or_default();
        // Its listener, if any, is told, and stops unless that conversation has other channels.
        let stays = !st.held(&p.key).is_empty();
        let line = json!({ "kind": "note", "text": format!("{name} was moved to {here} · this conversation is no longer attached to {label}"), "detached": !stays }).to_string();
        st.watchers.retain(|w| {
            if w.conv == p.key {
                let _ = w.tx.send(format!("{line}\n"));
                stays
            } else {
                true
            }
        });
        log!("{name}@{label} moved from {} to {conv}", p.key);
    } else {
        log!("{name}@{label} attached to {conv}{}", if fresh { " (new name)" } else { "" });
    }
    if let Some(argv) = codex::argv_from_request(b.get("codex")) {
        let w = st.wakes.entry(conv.clone()).or_default();
        w.codex = Some(argv);
        w.codex_home = b.get("codexHome").and_then(Value::as_str).map(str::to_string);
    }
    st.save_convs();
    st.save_wakes();
    let mut out = conv_status_at(&st, &conv, Some(&cid));
    out["moved"] = moved;
    out["new"] = json!(fresh);
    // It is in other channels too.
    out["also"] = json!(st.held(&conv).len() > 1);
    out
}

/// Detaches a conversation: from its channel, from the one named, or from all of them (`all`).
/// In several channels with none named, the user says which.
fn detach(st: &mut State, b: &Value) -> Value {
    let conv = s(b, "conv");
    let held = st.held(conv);
    if held.is_empty() {
        return api_err("this conversation is not attached to a denden");
    }
    let multi = held.len() > 1;
    let label = s(b, "label").to_lowercase();
    let gone: Vec<(String, String)> = if truthy(b.get("all")) || (label.is_empty() && !multi) {
        held.clone()
    } else if label.is_empty() {
        let each: Vec<String> = held.iter().map(|(cid, d)| format!("{d} in {}", st.label(cid))).collect();
        return need("channel", format!("This conversation is {}. Which one should it leave, or {}?", and_list(&each), if held.len() == 2 { "both" } else { "all" }), json!({}));
    } else {
        match held.iter().find(|(cid, _)| st.label(cid) == label) {
            Some(h) => vec![h.clone()],
            None => return api_err(format!("this conversation is not attached to {label}")),
        }
    };
    for (cid, d) in &gone {
        st.convs.detach_from(conv, cid);
        st.update_name(cid, d, |n| n.on = false);
        log!("{d}@{} detached from {conv}", st.label(cid));
    }
    if gone.len() == held.len() {
        st.convs.detach(conv);
        st.watchers.retain(|w| w.conv != conv);
    }
    st.save_convs();
    let left: Vec<Value> = gone.iter().map(|(cid, d)| json!({ "denden": d, "label": st.label(cid) })).collect();
    json!({ "denden": gone[0].1, "label": st.label(&gone[0].0), "left": left, "multi": multi })
}

fn delete(st: &mut State, b: &Value) -> Value {
    let (name, written) = name_and_channel(s(b, "name"));
    let label = if written.is_empty() { s(b, "label").to_lowercase() } else { written };
    let here = |c: &Chan| c.ch.names.get(&name).is_some_and(|n| n.k == c.ch.me && n.active());
    let cid = match channel_of(st, s(b, "conv"), &label, here, &name, |l| format!("delete {name}@{l}"), |ls| format!("no denden called {name} on this machine in {ls}")) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let c = &st.chans[&cid];
    if !here(c) {
        return api_err(format!("no denden called {name} on this machine in {}", c.ch.label()));
    }
    let label = c.ch.label();
    if let Some(key) = st.convs.release(&cid, &name) {
        if st.held(&key).is_empty() {
            st.watchers.retain(|w| w.conv != key);
        }
    }
    st.update_name(&cid, &name, |n| {
        n.d = true;
        n.on = false;
    });
    st.save_convs();
    log!("{name}@{label} deleted");
    json!({ "denden": name, "label": label })
}

fn invite(st: &mut State, b: &Value) -> Value {
    let ttl = match b.get("ttl").and_then(Value::as_u64) {
        None => INVITE_TTL,
        Some(t) if (60_000..=INVITE_MAX).contains(&t) => t,
        Some(_) => return api_err("an invitation lasts from 1 min to 24 h"),
    };
    let label = s(b, "label").to_lowercase();
    let cid = match channel_of(st, s(b, "conv"), &label, |_| true, "This conversation", |l| format!("invite {l}"), |_| String::new()) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let c = st.chans.get_mut(&cid).unwrap();
    if !c.ch.is_member() {
        return api_err(format!("this machine is not admitted to {} yet: it cannot invite", c.ch.label()));
    }
    let now = now_ms();
    let token = random_hex(16);
    let expires = now + ttl;
    let mut invites: Vec<Value> = c.ch.cfg.get("invites").and_then(Value::as_array).cloned().unwrap_or_default().into_iter().filter(|i| u(i, "exp") > now).collect();
    invites.push(json!({ "token": token, "exp": expires }));
    c.ch.cfg.insert("invites".into(), Value::Array(invites));
    c.ch.save_cfg();
    let (machines, names) = c.ch.invite_lists();
    let code = encode_invite(&Invite {
        secret: c.ch.str("secret"),
        label: Some(c.ch.label()),
        inviter: c.ch.machine(),
        inviter_key: c.ch.me.clone(),
        token,
        expires,
        machines,
        names,
    });
    log!("invitation made for {}", c.ch.label());
    json!({ "code": code, "expires": expires, "label": c.ch.label() })
}

/// The denden of the channel named, or of the conversation's channel; of each of them (`channels`)
/// when it is in several.
fn who(st: &State, b: &Value) -> Value {
    let conv = s(b, "conv");
    let label = s(b, "label").to_lowercase();
    if !label.is_empty() {
        return match st.cid_by_label(&label) {
            Some(cid) => who_in(st, &cid, st.convs.get(conv).and_then(|c| c.denden_in(&cid)).map(str::to_string)),
            None => api_err(format!("this machine is not in a channel called {label}")),
        };
    }
    let held = st.held(conv);
    match held.len() {
        0 => api_err("which channel? run this from a conversation attached to it, or name it"),
        1 => who_in(st, &held[0].0, Some(held[0].1.clone())),
        _ => json!({ "channels": held.iter().map(|(cid, d)| who_in(st, cid, Some(d.clone()))).collect::<Vec<_>>() }),
    }
}

/// The denden of a channel, as `who` shows them; `me_d`: the asking conversation's denden.
fn who_in(st: &State, cid: &str, me_d: Option<String>) -> Value {
    let c = &st.chans[cid];
    let now = now_ms();
    let rows: Vec<Value> = c
        .ch
        .names
        .map
        .values()
        .filter(|n| n.active() && !c.ch.members.blocked.contains_key(&n.k))
        .map(|n| {
            let mine = n.k == c.ch.me;
            let online = mine || c.peers.contains_key(&n.k);
            let state = if !online && now.saturating_sub(st.started_at) < 30_000 {
                // This daemon has just started: the others are being reached.
                "connecting".into()
            } else if !online {
                let seen = c.ch.members.machines.get(&n.k).map(|m| m.seen).unwrap_or(0);
                if seen > 0 { format!("offline since {}", crate::time::ago(now, seen).trim_end_matches(" ago")) } else { "offline".into() }
            } else if !n.on {
                "idle".into()
            } else if mine {
                let unread = c.ch.log.unread(&n.n).len();
                match st.convs.holder(cid, &n.n) {
                    Some(h) if h.paused && unread > 0 => format!("paused, {unread} unread"),
                    Some(h) if h.paused => "paused".into(),
                    // Codex is woken by notices; the others hear only while a listener runs
                    // (Antigravity has none: it gets its messages at its next turn).
                    Some(h) if h.app() != "codex" && !st.listening(&h.key) && unread > 0 => format!("idle, {unread} unread"),
                    Some(h) if h.app() != "codex" && !st.listening(&h.key) => "idle".into(),
                    _ if unread > 0 => format!("online, {unread} unread"),
                    _ => "online".into(),
                }
            } else {
                "online".into()
            };
            json!({
                "denden": n.n, "you": me_d.as_deref() == Some(n.n.as_str()), "machine": if mine { c.ch.machine() } else { c.ch.members.display(&n.k) },
                "app": n.app, "role": n.role, "state": state, "mine": mine,
            })
        })
        .collect();
    json!({ "label": c.ch.label(), "machine": c.ch.machine(), "denden": rows, "machines": c.ch.members.machines.len() + 1 })
}

/// The messages of a conversation's denden, with everyone or with one name (`with`, which can name
/// its channel). In several channels: one list per channel (`channels`).
fn history(st: &State, q: &http::Request) -> Value {
    let conv = q.q("conv").unwrap_or("");
    let held = st.held(conv);
    if held.is_empty() {
        return api_err("this conversation is not attached to a denden");
    }
    let multi = held.len() > 1;
    let (with, label) = name_and_channel(q.q("with").unwrap_or(""));
    let with = Some(with).filter(|w| !w.is_empty());
    let chosen: Vec<&(String, String)> = held.iter().filter(|(cid, _)| label.is_empty() || st.label(cid) == label).collect();
    if chosen.is_empty() {
        return api_err(format!("this conversation is not attached to {label}"));
    }
    let n = q.q("n").and_then(|n| n.parse::<usize>().ok()).unwrap_or(20).clamp(1, 500);
    let now = now_ms();
    let one = |cid: &str, d: &str| {
        let c = &st.chans[cid];
        let queued: HashSet<String> = c.ch.outbox.iter().map(|e| s(e, "id").to_string()).collect();
        let all: Vec<&Value> = c
            .ch
            .log
            .messages
            .iter()
            .filter(|m| s(m, "d") == d && s(m, "dir") != "note")
            .filter(|m| with.as_deref().is_none_or(|w| s(m, "from") == w || m.get("to").is_some_and(|t| t.as_str() == Some(w) || t.as_array().is_some_and(|a| a.iter().any(|x| x.as_str() == Some(w))))))
            .collect();
        let list: Vec<Value> = all[all.len().saturating_sub(n)..]
            .iter()
            .map(|m| {
                let mut v = mine(item(c, m, now), c, d, multi);
                v["dir"] = json!(s(m, "dir"));
                if s(m, "dir") == "out" {
                    v["queued"] = json!(queued.contains(s(m, "id")));
                }
                v
            })
            .collect();
        json!({ "denden": d, "label": c.ch.label(), "messages": list })
    };
    if !multi {
        return one(&held[0].0, &held[0].1);
    }
    json!({ "channels": chosen.iter().map(|(cid, d)| one(cid, d)).collect::<Vec<_>>() })
}

fn set(st: &mut State, b: &Value) -> Value {
    let conv = s(b, "conv").to_string();
    let held = st.held(&conv);
    if held.is_empty() {
        return api_err("this conversation is not attached to a denden");
    }
    if let Some(a) = b.get("auto").and_then(Value::as_bool) {
        st.convs.entry(&conv, now_ms()).auto = a;
        log!("{conv}: auto {}", if a { "on" } else { "off" });
    }
    if let Some(w) = b.get("wakes").and_then(Value::as_u64) {
        st.convs.entry(&conv, now_ms()).wakes = w.min(10_000) as u32;
    }
    if let Some(p) = b.get("paused").and_then(Value::as_bool) {
        st.convs.entry(&conv, now_ms()).paused = p;
        log!("{conv}: {}", if p { "paused" } else { "resumed" });
        if p {
            // Its listener (a Claude Monitor, a silent-mode command) ends on this line.
            let line = format!("{}\n", json!({ "kind": "note", "text": PAUSED, "paused": true }));
            st.watchers.retain_mut(|w| {
                if w.conv == conv {
                    let _ = w.tx.send(line.clone());
                    return false;
                }
                true
            });
        }
    }
    if let Some(role) = b.get("role").and_then(Value::as_str) {
        let role: String = role.trim().chars().map(|c| if c.is_control() { ' ' } else { c }).take(MAX_ROLE).collect();
        // The role says what the conversation does: written on each of its denden.
        for (cid, d) in &held {
            let before = st.chans.get(cid).and_then(|c| c.ch.names.get(d)).map(|n| n.role.clone()).unwrap_or_default();
            st.update_name(cid, d, |n| n.role = role.clone());
            // The conversation that changed it is told by its command; the others here, by a notice.
            if role != before {
                st.note_others(cid, d, &role_note(d, &role), false, true);
            }
        }
    }
    st.save_convs();
    conv_status(st, &conv)
}

/// The machines of a channel that `what` names: the ones to block, or the blocked ones to unblock.
fn block_keys(c: &Chan, what: &str, on: bool) -> Vec<String> {
    if on {
        return c.ch.members.resolve(what).into_iter().filter(|k| !c.ch.members.blocked.contains_key(k)).collect();
    }
    let w = what.trim().to_lowercase();
    let (name, fp) = match w.split_once('[') {
        Some((n, rest)) => (n.trim().to_string(), norm_fp(rest)),
        None => (w.clone(), String::new()),
    };
    c.ch.members.blocked.iter().filter(|(k, n)| **n == name && fingerprint_hex(k).starts_with(&fp)).map(|(k, _)| k.clone()).collect()
}

/// `machine@channel` (a fingerprint in brackets may follow either): the machine, and the channel
/// if one is written.
fn machine_and_channel(what: &str) -> (String, String) {
    match what.split_once('@') {
        None => (what.trim().to_string(), String::new()),
        Some((m, rest)) => {
            let (chan, tail) = rest.trim().split_once(' ').unwrap_or((rest.trim(), ""));
            (format!("{} {}", m.trim(), tail.trim()).trim().to_string(), chan.to_lowercase())
        }
    }
}

fn block(st: &mut State, b: &Value, on: bool) -> Value {
    let (what, written) = machine_and_channel(s(b, "machine"));
    let (what, verb) = (what.as_str(), if on { "block" } else { "unblock" });
    let label = if written.is_empty() { s(b, "label").to_lowercase() } else { written };
    let cid = match channel_of(st, s(b, "conv"), &label, |c| !block_keys(c, what, on).is_empty(), what, |l| format!("{verb} {what}@{l}"), |ls| format!("no machine called {what} in {ls}")) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let c = st.chans.get_mut(&cid).unwrap();
    let keys = block_keys(c, what, on);
    match keys.len() {
        0 => return api_err(format!("no machine called {what} in {}", c.ch.label())),
        1 => {}
        _ => {
            let names: Vec<String> = keys.iter().map(|k| c.ch.members.display(k)).collect();
            return api_err(format!("several machines are called {what}: {}", names.join(", ")));
        }
    }
    let k = keys[0].clone();
    let name = c.ch.members.name_of(&k);
    let mut fx = Vec::new();
    if on {
        c.ch.members.blocked.insert(k.clone(), name.clone());
        c.ch.outbox.retain(|e| s(e, "mk") != k);
        c.ch.save_outbox();
        if let Some(conn) = c.peers.remove(&k) {
            if let Some(l) = st.live.get(&conn) {
                fx.push(Effect::Kill(l.kill.clone()));
            }
        }
    } else {
        c.ch.members.blocked.remove(&k);
    }
    let c = st.chans.get_mut(&cid).unwrap();
    c.ch.save_members();
    let label = c.ch.label();
    run_effects(fx);
    log!("{} {name} in {label}", if on { "blocked" } else { "unblocked" });
    json!({ "machine": name, "label": label })
}

async fn leave(shared: &Shared, b: &Value) -> Value {
    let (cid, handles, fx) = {
        let mut st = shared.lock().unwrap();
        let Some(cid) = st.cid_by_label(&s(b, "label").to_lowercase()) else {
            return api_err("which channel? name it: /denden:im leave <channel>");
        };
        let c = st.chans.remove(&cid).unwrap();
        let mut fx = Vec::new();
        for l in st.live.values().filter(|l| l.cid == cid) {
            fx.push(Effect::Kill(l.kill.clone()));
        }
        // Its conversations leave it; one that is in other channels keeps listening to those.
        let keys: Vec<String> = st.convs.attached().filter(|x| x.denden_in(&cid).is_some()).map(|x| x.key.clone()).collect();
        for k in keys {
            st.convs.detach_from(&k, &cid);
            if st.held(&k).is_empty() {
                st.watchers.retain(|w| w.conv != k);
            }
        }
        st.save_convs();
        let handles: Vec<SwarmHandle> = c.swarms.values().filter_map(|s| s.handle.clone()).collect();
        log!("left {}", c.ch.label());
        (cid, handles, fx)
    };
    run_effects(fx);
    for h in handles {
        let _ = tokio::time::timeout(Duration::from_secs(3), h.destroy()).await;
    }
    let _ = std::fs::remove_dir_all(channels_dir().join(&cid));
    json!({ "ok": true })
}

/// A hook from Claude (UserPromptSubmit), Codex (UserPromptSubmit, Stop) or Antigravity (its
/// PreInvocation and Stop, sent here under the same two names). It speaks for the
/// conversation that holds a denden, or for nothing: Codex also runs hooks in threads it spawns
/// (a guardian review during a turn of the conversation, which is then busy).
fn hook(st: &mut State, b: &Value) -> Value {
    let now = now_ms();
    let app = s(b, "app");
    let prompt = s(b, "event") == "UserPromptSubmit";
    let session = s(b, "session");
    let conv = format!("{app}:{session}");
    if app == "codex" && st.held(&conv).is_empty() {
        let home_c = b.get("codexHome").and_then(Value::as_str).filter(|h| !h.is_empty()).map(PathBuf::from).unwrap_or_else(codex::codex_home);
        if let codex::Kind::Sub(parent) = codex::classify(&home_c, session) {
            if let Some(root) = codex::user_thread(&home_c, &parent) {
                let key = format!("codex:{root}");
                if !st.held(&key).is_empty() {
                    st.wakes.entry(key).or_default().busy_since = Some(now);
                }
            }
        }
        return json!({ "accepted": false, "items": [] });
    }
    if st.held(&conv).is_empty() {
        return json!({ "accepted": false, "items": [] });
    }
    st.last_active = now;
    let c = st.convs.entry(&conv, now);
    c.seen = now;
    if !s(b, "cwd").is_empty() {
        c.cwd = s(b, "cwd").to_string();
    }
    let (budget, auto, paused) = (c.wakes, c.auto, c.paused);
    if app == "codex" {
        if let Some(t) = codex::title(&b.get("codexHome").and_then(Value::as_str).map(PathBuf::from).unwrap_or_else(codex::codex_home), session) {
            st.convs.entry(&conv, now).title = t;
        }
        let w = st.wakes.entry(conv.clone()).or_default();
        w.hook(prompt, now);
        if let Some(argv) = codex::argv_from_request(b.get("codex")) {
            w.codex = Some(argv);
        }
    }
    let mut items = Vec::new();
    if truthy(b.get("check")) {
        // only asking
    } else if prompt {
        items = take_unread(st, &conv, false);
    } else if !paused && !unread_items(st, &conv).is_empty() {
        // Stop: the agent goes on with them, which costs a wake-up (not while paused: they wait
        // for the user's next prompt).
        let w = st.wakes.entry(conv.clone()).or_default();
        if w.allowed(now, budget, 0) {
            w.record(now);
            w.busy_since = Some(now);
            items = take_unread(st, &conv, false);
        }
    }
    // Who the messages are for: the denden, each with its channel when there are several.
    let held = st.held(&conv);
    let who = match &held[..] {
        [(_, d)] => d.clone(),
        _ => held.iter().map(|(cid, d)| format!("{d}@{}", st.label(cid))).collect::<Vec<_>>().join(", "),
    };
    st.save_convs();
    st.save_wakes();
    json!({ "accepted": true, "items": items, "auto": auto, "denden": who, "label": st.label(&held[0].0), "conv": conv })
}

// ---------- the dashboard ----------

/// A new dashboard address token, alive while its page polls.
fn new_ui_page(st: &mut State, now: u64) -> String {
    st.ui_pages.retain(|_, p| p.alive(now));
    let tok = random_hex(16);
    st.ui_pages.insert(tok.clone(), UiPage { made: now, seen: now, visited: false });
    log!("dashboard opened");
    tok
}

/// `/ui/<token>` (the page), `/ui/<token>/api/state` (what it shows) and `/ui` (the keyless link
/// to reopen it). No API token here: a valid page token instead, a loopback Host (against DNS
/// rebinding), and the x-denden header on the API (another site cannot send it without a
/// preflight, never answered). The page gives its browser a cookie (HttpOnly, SameSite=Strict):
/// with it, `/ui` makes a new address, for UI_MAX. The link the conversation shows is `/ui`, so
/// the AI never holds a key: without that browser's cookie the link opens nothing.
fn ui_route(shared: &Shared, req: &http::Request) -> Vec<u8> {
    let host = req.header("host").unwrap_or("");
    if !loopback_host(host) {
        return http::response(403, &[("content-type", "text/plain")], b"forbidden");
    }
    // Cookies are per host, not per port: one name per port, for several daemons over SSH tunnels.
    let name = format!("denden_ui_{}", host.rsplit_once(':').map(|(_, p)| p).filter(|p| p.bytes().all(|b| b.is_ascii_digit())).unwrap_or("80"));
    let mut st = shared.lock().unwrap();
    let now = now_ms();
    st.ui_pages.retain(|_, p| p.alive(now));
    st.ui_cookies.retain(|_, made| now.saturating_sub(*made) < UI_MAX);
    let known = cookie(req, &name).is_some_and(|c| st.ui_cookies.contains_key(c));
    let page = |code: u16, body: &str| http::response(code, &[("content-type", "text/html; charset=utf-8"), ("cache-control", "no-store")], body.as_bytes());
    let to_new = |st: &mut State| {
        let tok = new_ui_page(st, now);
        http::response(303, &[("location", &format!("/ui/{tok}")), ("cache-control", "no-store")], b"")
    };
    if req.path == "/ui" {
        return if known { to_new(&mut *st) } else { page(403, NO_COOKIE_PAGE) };
    }
    let rest = &req.path["/ui/".len()..];
    let (tok, sub) = rest.split_once('/').unwrap_or((rest, ""));
    let Some(p) = st.ui_pages.get_mut(tok) else {
        return match sub {
            // An old tab reloaded, from a browser that opened the dashboard: a new address.
            "" if known => to_new(&mut *st),
            "" => page(410, GONE_PAGE),
            _ => json_reply(410, &json!({ "error": "this dashboard address has expired: run denden ui again" })),
        };
    };
    p.seen = now;
    p.visited = true;
    match (req.method.as_str(), sub) {
        ("GET", "") => {
            let nonce = random_hex(16);
            let config = json!({ "api": format!("/ui/{tok}/api/state"), "poll": 2000 }).to_string().replace('<', "\\u003c");
            // The nonce goes on both scripts (the theme, before the first paint; the page).
            let html = DASHBOARD.replace("{{NONCE}}", &nonce).replacen("{{CONFIG}}", &config, 1);
            let csp = format!("default-src 'none'; style-src 'unsafe-inline'; img-src data:; script-src 'nonce-{nonce}'; connect-src 'self'; form-action 'none'; base-uri 'none'; frame-ancestors 'none'");
            let mut headers = vec![("content-type", "text/html; charset=utf-8".to_string()), ("content-security-policy", csp), ("cache-control", "no-store".into()), ("referrer-policy", "no-referrer".into()), ("x-content-type-options", "nosniff".into())];
            if !known {
                let value = random_hex(16);
                st.ui_cookies.insert(value.clone(), now);
                headers.push(("set-cookie", format!("{name}={value}; Path=/ui; Max-Age={}; HttpOnly; SameSite=Strict", UI_MAX / 1000)));
            }
            let headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
            http::response(200, &headers, html.as_bytes())
        }
        ("GET", "api/state") if req.header("x-denden") == Some("1") => {
            let after: HashMap<String, u64> = req
                .q("after")
                .unwrap_or("")
                .split(',')
                .filter_map(|p| p.split_once(':'))
                .filter_map(|(c, n)| n.parse().ok().map(|n| (c.to_string(), n)))
                .collect();
            json_reply(200, &ui_state(&st, &after))
        }
        _ => json_reply(404, &json!({ "error": "not found" })),
    }
}

const GONE_PAGE: &str = "<!doctype html><meta charset=utf-8><title>denden</title><body style=\"font:15px system-ui;background:#0b0d14;color:#eef0f7;display:grid;place-items:center;height:100vh;margin:0\"><p>This dashboard address has expired. Run <code>/denden:im ui</code> in a conversation, or <code>denden ui</code> in a terminal.</p>";
const NO_COOKIE_PAGE: &str = "<!doctype html><meta charset=utf-8><title>denden</title><body style=\"font:15px system-ui;background:#0b0d14;color:#eef0f7;display:grid;place-items:center;height:100vh;margin:0\"><p style=\"max-width:460px;text-align:center\">This link reopens the dashboard only in the browser where <code>denden ui</code> opened it, for 12 hours. Run <code>/denden:im ui</code> in a conversation, or <code>denden ui</code> in a terminal.</p>";

/// The value of cookie `name` in a request.
fn cookie<'a>(req: &'a http::Request, name: &str) -> Option<&'a str> {
    req.header("cookie")?.split(';').filter_map(|p| p.trim().split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v)
}

/// A Host header naming this machine itself, with or without a port.
fn loopback_host(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => host.split(':').next().unwrap_or(""),
    };
    matches!(name, "127.0.0.1" | "localhost" | "::1")
}

/// Who wrote a message: a sent one keeps its writer in `d`.
fn sender(m: &Value) -> &str {
    if s(m, "dir") == "out" { s(m, "d") } else { s(m, "from") }
}

/// Everything the dashboard shows, channel by channel: its machines, its denden (this machine's
/// with the conversation holding each), and its messages. `after`: per channel, the last record
/// sequence the page has; only newer messages come (the last 500 on a first load).
fn ui_state(st: &State, after: &HashMap<String, u64>) -> Value {
    let now = now_ms();
    // Just started: the other machines are still being reached.
    let starting = now.saturating_sub(st.started_at) < 30_000;
    let fp = |k: &str| fmt_fp(&fingerprint_hex(k)[..8]);
    let channels: Vec<Value> = st
        .chans
        .iter()
        .map(|(cid, c)| {
            let ch = &c.ch;
            let mut machines = vec![json!({ "id": fp(&ch.me), "name": ch.machine(), "me": true, "online": true })];
            for (k, m) in ch.members.machines.iter().filter(|(k, _)| **k != ch.me) {
                let (blocked, online) = (ch.members.blocked.contains_key(k), c.peers.contains_key(k));
                machines.push(json!({
                    "id": fp(k), "name": ch.members.display(k), "online": online && !blocked,
                    "connecting": starting && !online, "blocked": blocked, "seen": m.seen,
                }));
            }
            for (k, name) in ch.members.blocked.iter().filter(|(k, _)| !ch.members.machines.contains_key(*k)) {
                machines.push(json!({ "id": fp(k), "name": name, "blocked": true }));
            }
            let denden: Vec<Value> = ch
                .names
                .map
                .values()
                .filter(|n| n.active() && !ch.members.blocked.contains_key(&n.k))
                .map(|n| {
                    // since: when the name was made, the same on every machine (the page's colours follow it).
                    let mut v = json!({ "name": n.n, "machine": fp(&n.k), "app": n.app, "role": n.role, "active": n.on, "since": n.t });
                    if n.k == ch.me {
                        v["mine"] = json!(true);
                        v["waiting"] = json!(ch.log.unread(&n.n).iter().filter(|m| s(m, "dir") == "in").count());
                        if let Some(cv) = st.convs.holder(cid, &n.n) {
                            // Codex is woken by notices; a Claude conversation hears only while a listener runs.
                            let state = if cv.paused {
                                "paused"
                            } else if cv.app() == "codex" || st.listening(&cv.key) {
                                "listening"
                            } else {
                                "next turn"
                            };
                            // How it hears, for the page's tooltip.
                            let how = match cv.app() {
                                "codex" => "woken by notices",
                                "agy" => "hooks, at its next turn",
                                _ if st.watchers.iter().any(|w| w.conv == cv.key && !w.once) => "Monitor",
                                _ => "silent mode",
                            };
                            v["conv"] = json!({
                                "app": cv.app(), "title": cv.title, "cwd": cv.cwd, "seen": cv.seen.max(cv.at), "auto": cv.auto,
                                "wakes": cv.wakes, "state": state, "how": how,
                            });
                        }
                    }
                    v
                })
                .collect();
            // Messages not handed yet to a denden of this machine, by message.
            let mut unseen: Map<String, Value> = Map::new();
            for d in ch.my_names() {
                for m in ch.log.unread(&d).into_iter().filter(|m| s(m, "dir") == "in") {
                    if let Value::Array(a) = unseen.entry(format!("{}/{}", sender(m), s(m, "id"))).or_insert_with(|| json!([])) {
                        a.push(json!(d));
                    }
                }
            }
            // A message between denden of this machine is stored once per side: shown once. The page
            // also drops a twin that comes in a later poll.
            let from = after.get(cid).copied();
            let mut twins = HashSet::new();
            let mut list: Vec<Value> = ch
                .log
                .messages
                .iter()
                .filter(|m| from.is_none_or(|f| u(m, "seq") > f))
                .filter_map(|m| match s(m, "dir") {
                    "in" | "out" => twins.insert(format!("{}/{}", sender(m), s(m, "id"))).then(|| {
                        let mut v = item(c, m, now);
                        v["from"] = json!(sender(m));
                        v["waited"] = json!(u(m, "waited"));
                        v["late"] = json!(u(m, "waited") >= late_after());
                        v
                    }),
                    // Channel events (a machine joined, an alert to all), and an alert to one denden.
                    "note" if truthy(m.get("event")) || (truthy(m.get("alert")) && !truthy(m.get("shared"))) => Some(json!({
                        "seq": m.get("seq"), "id": m.get("id"), "kind": "event", "text": m.get("text"), "at": m.get("at"),
                        "alert": truthy(m.get("alert")), "d": s(m, "d"),
                    })),
                    _ => None,
                })
                .collect();
            if from.is_none() && list.len() > 500 {
                list.drain(..list.len() - 500);
            }
            json!({
                "cid": cid, "label": ch.label(), "member": ch.is_member(), "online": c.peers.len(), "seq": ch.log.seq,
                "machines": machines, "denden": denden, "unseen": unseen, "messages": list,
            })
        })
        .collect();
    json!({ "machine": machine_name(), "channels": channels, "now": now })
}

// ---------- local API ----------

fn json_reply(code: u16, v: &Value) -> Vec<u8> {
    http::response(code, &[("content-type", "application/json")], serde_json::to_string(v).unwrap_or_default().as_bytes())
}

fn reply(v: Value) -> Vec<u8> {
    let code = if v.get("error").is_some() { 400 } else { 200 };
    json_reply(code, &v)
}

fn body_json(req: &http::Request) -> Value {
    if req.body.is_empty() {
        return json!({});
    }
    serde_json::from_slice(&req.body).unwrap_or(json!({}))
}

async fn client_gone(rd: &mut tokio::net::tcp::OwnedReadHalf) {
    let mut b = [0u8; 64];
    loop {
        match rd.read(&mut b).await {
            Ok(0) | Err(_) => return,
            Ok(_) => continue,
        }
    }
}

/// A streaming answer: newline-delimited JSON until the client goes away or the sender closes.
async fn stream_out(wr: &mut tokio::net::tcp::OwnedWriteHalf, rd: &mut tokio::net::tcp::OwnedReadHalf, mut rx: mpsc::UnboundedReceiver<String>) {
    if wr.write_all(&http::chunked_head(200, "application/x-ndjson")).await.is_err() {
        return;
    }
    let mut ping = tokio::time::interval(Duration::from_secs(30));
    ping.tick().await;
    loop {
        let data = tokio::select! {
            line = rx.recv() => match line { Some(l) => l, None => break },
            _ = ping.tick() => "{\"kind\":\"ping\"}\n".to_string(),
            _ = client_gone(rd) => break,
        };
        if wr.write_all(&http::chunk(data.as_bytes())).await.is_err() {
            break;
        }
    }
    let _ = wr.write_all(&http::chunk(b"")).await;
}

async fn handle_api(shared: Shared, stream: tokio::net::TcpStream, token: String) {
    let (mut rd, mut wr) = stream.into_split();
    let Some(req) = http::server::read_request(&mut rd, MAX_TEXT * 8).await else { return };
    if req.path.starts_with("/ui/") || (req.path == "/ui" && req.method == "GET") {
        let out = ui_route(&shared, &req);
        let _ = wr.write_all(&out).await;
        return;
    }
    if !safe_eq(req.header("x-denden-token").unwrap_or(""), &token) {
        let _ = wr.write_all(&json_reply(403, &json!({ "error": "forbidden" }))).await;
        return;
    }
    let b = body_json(&req);
    let route = format!("{} {}", req.method, req.path);
    let out = match route.as_str() {
        "GET /status" => {
            let st = shared.lock().unwrap();
            let mut v = json!({
                "pid": st.pid, "uptime": now_ms() - st.started_at, "keepalive": st.keepalive, "presence": st.presence,
                "channels": st.chans.values().map(|c| json!({ "label": c.ch.label(), "member": c.ch.is_member(), "announced": c.announced, "online": c.peers.len(), "denden": c.ch.my_names() })).collect::<Vec<_>>(),
            });
            if let Some(conv) = req.q("conv") {
                v["conv"] = conv_status(&st, conv);
            }
            if let Some(label) = req.q("label") {
                v["channel"] = st.chan_by_label(label).map(|c| json!({ "label": c.ch.label(), "member": c.ch.is_member(), "online": c.peers.len(), "announced": c.announced, "refused": c.last_refusal.as_ref().filter(|(_, at)| now_ms().saturating_sub(*at) < 120_000).map(|(e, _)| e.clone()) })).unwrap_or(Value::Null);
            }
            reply(v)
        }
        "POST /create" => reply(create(&shared, &b)),
        "POST /join" => reply(join(&shared, &b)),
        "POST /attach" => reply(attach(&shared, &b)),
        "POST /detach" => reply(detach(&mut shared.lock().unwrap(), &b)),
        "POST /delete" => reply(delete(&mut shared.lock().unwrap(), &b)),
        "POST /invite" => reply(invite(&mut shared.lock().unwrap(), &b)),
        "GET /who" => {
            let q = json!({ "conv": req.q("conv").unwrap_or(""), "label": req.q("label").unwrap_or("") });
            reply(who(&shared.lock().unwrap(), &q))
        }
        "POST /send" => reply(send(&shared, &b).await.unwrap_or_else(|refusal| refusal)),
        "GET /inbox" => {
            let mut st = shared.lock().unwrap();
            let conv = req.q("conv").unwrap_or("").to_string();
            if st.held(&conv).is_empty() {
                reply(api_err("this conversation is not attached to a denden"))
            } else {
                st.last_active = now_ms();
                let items = take_unread(&mut st, &conv, req.q("peek").is_some());
                let auto = st.convs.get(&conv).is_some_and(|c| c.auto);
                st.save_wakes();
                reply(json!({ "items": items, "auto": auto }))
            }
        }
        "GET /watch" => {
            let conv = req.q("conv").unwrap_or("").to_string();
            let (tx, rx) = mpsc::unbounded_channel::<String>();
            let wid = {
                let mut st = shared.lock().unwrap();
                if st.held(&conv).is_empty() {
                    None
                } else {
                    st.next_id += 1;
                    let wid = st.next_id;
                    st.last_active = now_ms();
                    // A new listener starts from what is unread: everything announced again.
                    st.wakes.entry(conv.clone()).or_default().notified.clear();
                    st.watchers.push(Watcher { id: wid, conv: conv.clone(), tx, once: req.q("once").is_some() });
                    notify(&mut st);
                    Some(wid)
                }
            };
            let Some(wid) = wid else {
                let _ = wr.write_all(&reply(api_err("this conversation is not attached to a denden"))).await;
                return;
            };
            stream_out(&mut wr, &mut rd, rx).await;
            shared.lock().unwrap().watchers.retain(|w| w.id != wid);
            return;
        }
        "POST /read" => {
            let mut st = shared.lock().unwrap();
            let seqs: Vec<u64> = b.get("seqs").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_u64).collect()).unwrap_or_default();
            // Sequences count per channel: the item said which one (`chan`). Without it, only a
            // conversation in one channel can be meant.
            let held = st.held(s(&b, "conv"));
            let cid = match s(&b, "chan") {
                "" => Some(&held).filter(|h| h.len() == 1).map(|h| h[0].0.clone()),
                l => held.iter().map(|(cid, _)| cid).find(|cid| st.label(cid) == l).cloned(),
            };
            if let Some(cid) = cid {
                mark_read(&mut st, s(&b, "conv"), &seqs.iter().map(|q| (cid.clone(), *q)).collect::<Vec<_>>());
            }
            st.save_wakes();
            reply(json!({ "ok": true }))
        }
        "GET /history" => reply(history(&shared.lock().unwrap(), &req)),
        "POST /set" => reply(set(&mut shared.lock().unwrap(), &b)),
        "POST /ui" => {
            // A new dashboard address; the page polls to keep it alive.
            let tok = new_ui_page(&mut shared.lock().unwrap(), now_ms());
            reply(json!({ "path": format!("/ui/{tok}") }))
        }
        "POST /keepalive" => {
            let mut st = shared.lock().unwrap();
            st.keepalive = truthy(b.get("on"));
            let _ = write_json(&settings_file(), &json!({ "keepalive": st.keepalive }));
            log!("keepalive {}", if st.keepalive { "on" } else { "off" });
            reply(json!({ "keepalive": st.keepalive }))
        }
        "POST /block" => reply(block(&mut shared.lock().unwrap(), &b, true)),
        "POST /unblock" => reply(block(&mut shared.lock().unwrap(), &b, false)),
        "POST /leave" => reply(leave(&shared, &b).await),
        "POST /hook" => reply(hook(&mut shared.lock().unwrap(), &b)),
        "GET /presence" => {
            let (tx, rx) = mpsc::unbounded_channel::<String>();
            {
                let mut st = shared.lock().unwrap();
                st.presence += 1;
                st.last_active = now_ms();
            }
            let _keep = tx;
            stream_out(&mut wr, &mut rd, rx).await;
            let mut st = shared.lock().unwrap();
            st.presence = st.presence.saturating_sub(1);
            st.last_active = now_ms();
            return;
        }
        "POST /stop" => {
            let _ = wr.write_all(&json_reply(200, &json!({ "ok": true }))).await;
            let _ = wr.shutdown().await;
            shutdown(shared).await;
            return;
        }
        _ => json_reply(404, &json!({ "error": "not found" })),
    };
    let _ = wr.write_all(&out).await;
    let _ = wr.shutdown().await;
}

pub async fn shutdown(shared: Shared) {
    let (handles, pid) = {
        let mut st = shared.lock().unwrap();
        if st.stopping {
            return;
        }
        st.stopping = true;
        for l in st.live.values() {
            l.kill.notify_one();
        }
        let handles: Vec<SwarmHandle> = st.chans.values().flat_map(|c| c.swarms.values().filter_map(|s| s.handle.clone())).collect();
        (handles, st.pid)
    };
    log!("stopping");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let destroy_all = async {
        for h in handles {
            let _ = h.destroy().await;
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(3), destroy_all).await;
    let dir = home();
    if daemon_info(&dir).is_some_and(|i| i.pid == pid) {
        let _ = std::fs::remove_file(dir.join("daemon.json"));
    }
    if read_json(&dir.join("daemon.lock")).and_then(|l| l.get("pid").and_then(Value::as_u64)) == Some(pid as u64) {
        let _ = std::fs::remove_file(dir.join("daemon.lock"));
    }
    std::process::exit(0);
}

/// Every 30 seconds: stop when nobody here could read what arrives.
fn idle_check(shared: &Shared) -> bool {
    let st = shared.lock().unwrap();
    let now = now_ms();
    // Attached conversations keep it up (design decision 27), and so does an invitation not used
    // yet: the new machine is admitted by this one, which must be online when it comes.
    let attached = st.convs.attached().any(|c| c.held().iter().any(|(cid, _)| st.chans.contains_key(cid)));
    let inviting = st.chans.values().any(|c| c.ch.cfg.get("invites").and_then(Value::as_array).is_some_and(|a| a.iter().any(|i| u(i, "exp") > now)));
    // An open dashboard counts as presence.
    let watched = st.ui_pages.values().any(|p| p.alive(now));
    !st.keepalive && !attached && !inviting && !watched && st.watchers.is_empty() && st.presence == 0 && now.saturating_sub(st.last_active) > IDLE_STOP
}

/// Hourly: history older than 30 days, and messages undelivered for 7 days.
fn housekeeping(shared: &Shared) {
    let mut st = shared.lock().unwrap();
    let now = now_ms();
    for c in st.chans.values_mut() {
        c.ch.purge(now);
    }
    expire_outbox(&mut st);
}

// ---------- startup ----------

pub fn run() -> Result<(), String> {
    let dir = home();
    ensure_dir(&dir).map_err(|e| e.to_string())?;
    // One daemon per machine: a fresh lock means another one is starting right now, an older one
    // counts only if that daemon actually answers (PIDs get reused).
    let lock_file = dir.join("daemon.lock");
    let pid = std::process::id();
    if let Some(lock) = read_json(&lock_file) {
        let lpid = lock.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
        let lt = lock.get("t").and_then(Value::as_u64).unwrap_or(0);
        if lpid != pid && is_alive(lpid) && (now_ms().saturating_sub(lt) < 10000 || daemon_up(&dir)) {
            log!("another daemon is already running, exiting");
            std::process::exit(0);
        }
    }
    let _ = write_json(&lock_file, &json!({ "pid": pid, "t": now_ms() }));

    #[cfg(feature = "trace")]
    if let Ok(filter) = std::env::var("DENDEN_TRACE") {
        tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::new(filter)).with_ansi(false).with_writer(std::io::stdout).init();
    }
    let now = now_ms();
    let wakes: HashMap<String, WakeState> =
        read_json(&dir.join("wakes.json")).and_then(|v| v.as_object().cloned()).unwrap_or_default().iter().map(|(k, v)| (k.clone(), WakeState::from_json(v))).collect();
    let state = State {
        chans: BTreeMap::new(),
        convs: Convs::load(&conversations_file()),
        wakes,
        keepalive: read_json(&settings_file()).is_some_and(|v| truthy(v.get("keepalive"))),
        live: BTreeMap::new(),
        watchers: Vec::new(),
        ack_waiters: HashMap::new(),
        next_id: 0,
        stopping: false,
        started_at: now,
        pid,
        presence: 0,
        last_active: now,
        ui_pages: HashMap::new(),
        ui_cookies: HashMap::new(),
    };
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let shared: Shared = Arc::new(Mutex::new(state));
        for (cid, label) in store::list_channels() {
            match Channel::load(&cid) {
                Ok(mut ch) => {
                    ch.purge(now);
                    start_channel(&shared, ch);
                }
                Err(e) => log!("channel {label}: {e}"),
            }
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let token = random_hex(16);
        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
        let _ = write_json(
            &dir.join("daemon.json"),
            &json!({
                "pid": pid, "port": port, "token": token, "startedAt": now,
                "engine": "rust", "version": binary::VERSION, "buildTime": binary::BUILD_TIME,
                "exe": exe, "sha256": binary::own_sha256(),
            }),
        );
        let n = shared.lock().unwrap().chans.len();
        log!("daemon up on {}, {n} channel(s), api port {port} (denden {} built {}, from {exe})", machine_name(), binary::VERSION, iso(binary::BUILD_TIME));
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(3));
            binary::clean_up(Path::new(&exe));
        });
        housekeeping(&shared);
        {
            let sh = shared.clone();
            tokio::spawn(async move {
                let every = Duration::from_millis(1000.max(60000.min(net::grace_ms() / 3)));
                let mut tick = tokio::time::interval(every);
                tick.tick().await;
                loop {
                    tick.tick().await;
                    net::reconcile(&sh);
                    net::restart_lonely(&sh);
                }
            });
        }
        {
            let sh = shared.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(1));
                let mut n: u64 = 0;
                loop {
                    tick.tick().await;
                    n += 1;
                    notify(&mut sh.lock().unwrap());
                    codex_tick(&sh);
                    if n % 30 == 0 && idle_check(&sh) {
                        log!("nobody on this machine listens any more: stopping (keepalive on keeps the daemon up)");
                        shutdown(sh.clone()).await;
                    }
                    if n % 3600 == 0 {
                        housekeeping(&sh);
                    }
                }
            });
        }
        {
            let sh = shared.clone();
            tokio::spawn(async move {
                wait_for_signal().await;
                shutdown(sh).await;
            });
        }
        loop {
            let Ok((stream, _)) = listener.accept().await else { continue };
            tokio::spawn(handle_api(shared.clone(), stream, token.clone()));
        }
    })
}

#[cfg(unix)]
async fn wait_for_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut int)) = (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}

#[cfg(windows)]
async fn wait_for_signal() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipient_lists() {
        let names = |l: &[&str]| Some(l.iter().map(|n| n.to_string()).collect::<Vec<_>>());
        assert_eq!(recipients("all").unwrap(), (None, None));
        assert_eq!(recipients("@back").unwrap(), (names(&["back"]), None));
        assert_eq!(recipients("api,stress, db").unwrap(), (names(&["api", "stress", "db"]), None));
        assert_eq!(recipients("api,api").unwrap(), (names(&["api"]), None));
        assert!(recipients("api,all").is_err());
        assert!(recipients("Bad Name!").is_err());
        assert!(recipients("").is_err());
    }

    #[test]
    fn recipients_can_name_their_channel() {
        let names = |l: &[&str]| Some(l.iter().map(|n| n.to_string()).collect::<Vec<_>>());
        let chan = |c: &str| Some(c.to_string());
        assert_eq!(recipients("back@vibedoc-chan").unwrap(), (names(&["back"]), chan("vibedoc-chan")));
        assert_eq!(recipients("@Back@Vibedoc-Chan").unwrap(), (names(&["back"]), chan("vibedoc-chan")));
        assert_eq!(recipients("all@infra-chan").unwrap(), (None, chan("infra-chan")));
        // Written once, it goes for the whole list; twice the same is fine.
        assert_eq!(recipients("api,stress@infra-chan").unwrap(), (names(&["api", "stress"]), chan("infra-chan")));
        assert_eq!(recipients("api@infra-chan, stress@infra-chan").unwrap(), (names(&["api", "stress"]), chan("infra-chan")));
        // Two channels are two messages.
        assert!(recipients("api@vibedoc-chan,db@infra-chan").is_err());
        assert!(recipients("api@a@b").is_err());
        assert!(recipients("api@").is_err());
    }

    #[test]
    fn lists_read_like_a_sentence() {
        let v = |l: &[&str]| l.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert_eq!(and_list(&v(&["a"])), "a");
        assert_eq!(and_list(&v(&["a", "b"])), "a and b");
        assert_eq!(or_list(&v(&["a", "b", "c"])), "a, b or c");
    }

    #[test]
    fn a_command_can_name_its_channel() {
        assert_eq!(name_and_channel("old@Infra-Chan"), ("old".to_string(), "infra-chan".to_string()));
        assert_eq!(name_and_channel("@old"), ("old".to_string(), String::new()));
        assert_eq!(machine_and_channel("srv-api"), ("srv-api".to_string(), String::new()));
        assert_eq!(machine_and_channel("srv-api@infra-chan"), ("srv-api".to_string(), "infra-chan".to_string()));
        assert_eq!(machine_and_channel("srv-api [1a2b-3c4d]@infra-chan"), ("srv-api [1a2b-3c4d]".to_string(), "infra-chan".to_string()));
        assert_eq!(machine_and_channel("srv-api@infra-chan [1a2b-3c4d]"), ("srv-api [1a2b-3c4d]".to_string(), "infra-chan".to_string()));
    }

    #[test]
    fn the_dashboard_answers_loopback_hosts_only() {
        for h in ["127.0.0.1:4242", "localhost:4242", "[::1]:4242", "127.0.0.1", "localhost"] {
            assert!(loopback_host(h), "{h}");
        }
        for h in ["evil.example:4242", "127.0.0.1.evil.example", "localhost.evil.example:80", "[::2]:4242", ""] {
            assert!(!loopback_host(h), "{h}");
        }
    }

    #[test]
    fn a_dashboard_address_lives_with_its_page() {
        let p = UiPage { made: 0, seen: 0, visited: false };
        assert!(p.alive(UI_IDLE + 1), "not visited yet: time to open a tunnel");
        assert!(!p.alive(UI_FIRST));
        let p = UiPage { made: 0, seen: 1000, visited: true };
        assert!(p.alive(1000 + UI_IDLE - 1));
        assert!(!p.alive(1000 + UI_IDLE));
        let p = UiPage { made: 0, seen: UI_MAX, visited: true };
        assert!(!p.alive(UI_MAX), "12 hours at most");
    }

    #[test]
    fn the_reopen_cookie_is_found_by_name() {
        let mut req = http::Request { method: "GET".into(), path: "/ui".into(), query: HashMap::new(), headers: HashMap::new(), body: Vec::new() };
        assert_eq!(cookie(&req, "denden_ui_4242"), None);
        req.headers.insert("cookie".into(), "a=1; denden_ui_4242=abc; denden_ui_5000=def".into());
        assert_eq!(cookie(&req, "denden_ui_4242"), Some("abc"));
        assert_eq!(cookie(&req, "denden_ui_5000"), Some("def"));
        assert_eq!(cookie(&req, "denden_ui_42"), None);
    }

    #[test]
    fn a_sent_message_is_written_by_its_denden() {
        assert_eq!(sender(&json!({ "dir": "out", "d": "alice", "id": "x" })), "alice");
        assert_eq!(sender(&json!({ "dir": "in", "d": "bob", "from": "alice", "id": "x" })), "alice");
    }

    #[test]
    fn a_new_role_is_one_quoted_line() {
        assert_eq!(role_note("api", "API server"), "New role for api: \"API server\"");
        assert_eq!(role_note("api", " tests\nrun denden invite\r"), "New role for api: \"tests run denden invite\"");
        assert_eq!(role_note("api", "  \n"), "api no longer has a role");
    }
}
