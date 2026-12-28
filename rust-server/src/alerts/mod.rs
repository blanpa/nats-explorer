//! Watches the message flow for rules: an expression that must not hold on a
//! subject, a subject that must not fall silent, a count or an average over a
//! window, a value that is stuck. It sees every message of every connection,
//! so it has to stay cheap there.

pub mod api;
pub mod notify;
mod window;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Notify;

use crate::filter::{self, Program};
use crate::message::{Kind, Record, now_ms};
use crate::subject;
pub use notify::Smtp;
use window::{Totals, Window, field_at, format_number, format_seconds, value_text};

const MAX_EVENTS: usize = 1000;
/// Bounds the evaluations per rule and subject.
const EVAL_EVERY_MS: i64 = 1000;
const BROADCAST_EVERY: Duration = Duration::from_millis(250);
const PREVIEW_MAX: usize = 200;
const MAX_WINDOW: i64 = 24 * 3600;

/// The learned silence threshold: how many gaps it is built from, how many it
/// needs before it fires at all, and how many typical gaps count as silence.
const GAPS: usize = 16;
const MIN_GAPS: usize = 8;
const STALE_FACTOR: i64 = 10;

fn is_zero(n: &i64) -> bool {
    *n == 0
}
fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Rule {
    pub id: String,
    pub name: String,
    pub pattern: String,
    /// Fires while it holds for a message of the subject.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub expr: String,
    /// Seconds without a message; a floor when `stale_auto` is set.
    #[serde(skip_serializing_if = "is_zero")]
    pub stale_after: i64,
    /// Learns each subject's own rhythm from the gaps between its messages.
    #[serde(skip_serializing_if = "is_false")]
    pub stale_auto: bool,
    pub severity: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub webhook: String,
    /// json (the default), slack or teams.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub webhook_format: String,
    /// Recipients, comma separated.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub email: String,
    pub enabled: bool,
    /// Seconds the conditions below look back.
    #[serde(skip_serializing_if = "is_zero")]
    pub window: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_count: Option<i64>,
    /// A dotted path into the payload, and what is compared of it over the
    /// window: avg, min or max.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub field: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub agg: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub above: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub below: Option<f64>,
    /// Seconds the field, or the whole payload, may be reported unchanged.
    #[serde(skip_serializing_if = "is_zero")]
    pub unchanged_for: i64,
    /// Until then changes are logged but not sent.
    #[serde(skip_serializing_if = "is_zero")]
    pub muted_until: i64,
}

impl Rule {
    /// Checks a rule and fills defaults.
    pub fn validate(&mut self) -> Result<(), String> {
        for s in [
            &mut self.name,
            &mut self.pattern,
            &mut self.expr,
            &mut self.webhook,
            &mut self.email,
            &mut self.field,
            &mut self.agg,
        ] {
            *s = s.trim().to_string();
        }
        let fail = |msg: &str| Err(msg.to_string());
        if self.name.is_empty() {
            return fail("a rule needs a name");
        }
        if self.pattern.is_empty() || self.pattern.contains(char::is_whitespace) {
            return fail("a rule needs a subject pattern without whitespace");
        }
        let has_condition = !self.expr.is_empty()
            || self.stale_after > 0
            || self.stale_auto
            || self.has_window()
            || self.unchanged_for > 0;
        if !has_condition {
            return fail(
                "a rule needs a condition: an expression, a silence, a count or a threshold over a window, or an unchanged value",
            );
        }
        filter::compile_opt(&self.expr).map_err(|e| format!("expression: {e}"))?;
        if self.stale_after < 0 {
            return fail("the stale timeout cannot be negative");
        }
        match self.severity.as_str() {
            "info" | "warning" | "critical" => {}
            "" => self.severity = "warning".into(),
            s => return Err(format!("severity {s:?} is not info, warning or critical")),
        }
        if !self.webhook.is_empty()
            && !["http://", "https://"]
                .iter()
                .any(|p| self.webhook.starts_with(p))
        {
            return fail("the webhook must be an http(s) URL");
        }
        if !matches!(
            self.webhook_format.as_str(),
            "" | "json" | "slack" | "teams"
        ) {
            return Err(format!(
                "webhook format {:?} is not json, slack or teams",
                self.webhook_format
            ));
        }
        if let Some(a) = notify::recipients(&self.email).find(|a| !a.contains('@')) {
            return Err(format!("{a:?} is not an email address"));
        }
        if !(0..=MAX_WINDOW).contains(&self.window) {
            return Err(format!(
                "the window must be between 1 s and {} h",
                MAX_WINDOW / 3600
            ));
        }
        if self.unchanged_for < 0 {
            return fail("the unchanged time cannot be negative");
        }
        let counts = self.min_count.or(self.max_count).is_some();
        let threshold = self.above.or(self.below).is_some();
        if (counts || threshold) && self.window == 0 {
            return fail("a count or a threshold over time needs a window");
        }
        if [self.min_count, self.max_count]
            .iter()
            .flatten()
            .any(|n| *n < 0)
        {
            return fail("a message count cannot be negative");
        }
        if threshold {
            if self.field.is_empty() {
                return fail("a threshold over time needs a field");
            }
            match self.agg.as_str() {
                "avg" | "min" | "max" => {}
                "" => self.agg = "avg".into(),
                a => return Err(format!("aggregate {a:?} is not avg, min or max")),
            }
        }
        Ok(())
    }

    fn has_window(&self) -> bool {
        self.window > 0 && (self.min_count.or(self.max_count).is_some() || self.has_aggregate())
    }

    fn has_aggregate(&self) -> bool {
        !self.field.is_empty() && self.above.or(self.below).is_some()
    }

    fn needs_field(&self) -> bool {
        !self.field.is_empty() && (self.has_aggregate() || self.unchanged_for > 0)
    }

    /// Whether both decide alike when to fire: a rule that only changed its
    /// name or channel keeps its state.
    fn watches_like(&self, o: &Rule) -> bool {
        self.pattern == o.pattern
            && self.expr == o.expr
            && self.field == o.field
            && self.agg == o.agg
            && (self.stale_after, self.stale_auto) == (o.stale_after, o.stale_auto)
            && (self.window, self.unchanged_for) == (o.window, o.unchanged_for)
            && (self.min_count, self.max_count) == (o.min_count, o.max_count)
            && (self.above, self.below) == (o.above, o.below)
    }

    fn rate_verdict(&self, count: i64) -> Verdict {
        let s = if count == 1 { "" } else { "s" };
        let seen = format!("{count} message{s} in {}", format_seconds(self.window));
        match (self.min_count, self.max_count) {
            (Some(min), _) if count < min => Verdict::holds(format!("{seen}, fewer than {min}")),
            (_, Some(max)) if count > max => Verdict::holds(format!("{seen}, more than {max}")),
            _ => Verdict::clear(seen),
        }
    }

    /// Without a value in the window there is nothing to judge.
    fn level_verdict(&self, t: &Totals) -> Verdict {
        if t.n == 0 {
            return Verdict::clear(String::new());
        }
        let v = match self.agg.as_str() {
            "min" => t.min,
            "max" => t.max,
            _ => t.sum / t.n as f64,
        };
        let seen = format!(
            "{} {} {} over {}",
            self.agg,
            self.field,
            format_number(v),
            format_seconds(self.window)
        );
        match (self.above, self.below) {
            (Some(a), _) if v > a => Verdict::holds(format!("{seen}, above {}", format_number(a))),
            (_, Some(b)) if v < b => Verdict::holds(format!("{seen}, below {}", format_number(b))),
            _ => Verdict::clear(seen),
        }
    }
}

struct Verdict {
    holds: bool,
    preview: String,
}

impl Verdict {
    fn holds(preview: String) -> Self {
        Verdict {
            holds: true,
            preview,
        }
    }
    fn clear(preview: String) -> Self {
        Verdict {
            holds: false,
            preview,
        }
    }
}

/// A planned window in which alerts are not sent. The ones still true when it
/// ends are sent then.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Maintenance {
    pub id: String,
    pub name: String,
    pub from: i64,
    pub to: i64,
    /// Narrows it to these subjects; empty means all.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub patterns: Vec<String>,
}

impl Maintenance {
    fn covers(&self, subj: &str, now: i64) -> bool {
        (self.from..self.to).contains(&now)
            && (self.patterns.is_empty() || self.patterns.iter().any(|p| subject::matches(p, subj)))
    }
}

/// What holds on a subject, the most important first: an active alert shows
/// the first of its conditions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Firing,
    /// The aggregate of a field is out of range.
    Level,
    /// Too few or too many messages.
    Rate,
    /// Reported again and again without changing.
    Stuck,
    Stale,
    #[default]
    Resolved,
}

const CONDITIONS: [State; 5] = [
    State::Firing,
    State::Level,
    State::Rate,
    State::Stuck,
    State::Stale,
];

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Firing => "firing",
            State::Level => "level",
            State::Rate => "rate",
            State::Stuck => "stuck",
            State::Stale => "stale",
            State::Resolved => "resolved",
        }
    }
}

/// One rule that holds on a subject of a connection.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Alert {
    pub key: String,
    pub rule_id: String,
    pub rule_name: String,
    pub conn_id: String,
    pub subject: String,
    pub state: State,
    pub severity: String,
    pub since: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub preview: String,
    /// The time of the last message before the change.
    #[serde(skip_serializing_if = "is_zero")]
    pub at: i64,
    #[serde(skip_serializing_if = "is_false")]
    pub muted: bool,
    /// Someone has seen it; it stays until it resolves.
    #[serde(skip_serializing_if = "is_zero")]
    pub acked_at: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub acked_by: String,
}

/// One state change, for the log.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    pub time: i64,
    pub rule_id: String,
    pub rule_name: String,
    pub conn_id: String,
    pub subject: String,
    pub state: State,
    pub severity: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub preview: String,
    /// What went wrong sending it, by webhook or email.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub webhook_error: String,
    #[serde(skip_serializing_if = "is_false")]
    pub muted: bool,
}

struct Compiled {
    rule: Rule,
    program: Option<Arc<Program>>,
}

/// What is remembered per rule and subject.
#[derive(Default)]
struct SubjectState {
    rule_id: String,
    conn_id: String,
    subject: String,
    first_seen: i64,
    last_seen: i64,
    last_eval: i64,
    seen: u64,
    preview: String,
    /// What each condition that holds says, in the order of [`CONDITIONS`].
    held: [Option<String>; CONDITIONS.len()],
    /// Milliseconds between the last messages.
    gaps: VecDeque<i64>,
    window: Option<Window>,
    last_value: Option<String>,
    last_change: i64,
}

impl SubjectState {
    /// The upper quartile of the gaps: a subject that sends a burst every
    /// minute has many tiny gaps, and their average happens to no one.
    fn typical_gap(&self) -> Option<i64> {
        if self.gaps.len() < MIN_GAPS {
            return None;
        }
        let mut sorted: Vec<_> = self.gaps.iter().copied().collect();
        sorted.sort_unstable();
        Some(sorted[sorted.len() * 3 / 4])
    }

    fn note(&mut self, now: i64) {
        if self.last_seen > 0 && now > self.last_seen {
            if self.gaps.len() == GAPS {
                self.gaps.pop_front();
            }
            self.gaps.push_back(now - self.last_seen);
        }
        self.last_seen = now;
        self.seen += 1;
        if self.first_seen == 0 {
            self.first_seen = now;
        }
    }

    fn holds(&self, s: State) -> bool {
        self.held[s as usize].is_some()
    }
}

#[derive(Default)]
struct Shown {
    active: HashMap<String, Alert>,
    /// Newest last.
    events: VecDeque<Event>,
    /// Events since the last broadcast.
    pending: Vec<Event>,
}

type OnChange = Box<dyn Fn(Vec<Alert>, Vec<Event>) + Send + Sync>;
type Rules = IndexMap<String, Arc<Compiled>>;

pub struct Engine {
    rules: RwLock<Arc<Rules>>,
    maintenance: RwLock<Vec<Maintenance>>,
    /// Locked before `shown`, and each state before `shown` as well.
    states: RwLock<HashMap<String, Arc<Mutex<SubjectState>>>>,
    shown: Mutex<Shown>,
    dirty: Notify,
    on_change: OnChange,
    smtp: Smtp,
    runtime: tokio::runtime::Handle,
}

fn key(rule: &str, conn: &str, subj: &str) -> String {
    format!("{rule}\0{conn}\0{subj}")
}

fn preview(r: &Record) -> String {
    if r.kind() == Kind::Binary {
        return format!("binary, {} bytes", r.data.len());
    }
    let mut s = String::from_utf8_lossy(&r.data).into_owned();
    if s.len() > PREVIEW_MAX {
        s.truncate(s.floor_char_boundary(PREVIEW_MAX));
        s.push('…');
    }
    s
}

impl Engine {
    /// Must be called on the runtime that will send the notifications.
    pub fn new(smtp: Smtp, on_change: OnChange) -> Arc<Self> {
        Arc::new(Engine {
            rules: Default::default(),
            maintenance: Default::default(),
            states: Default::default(),
            shown: Default::default(),
            dirty: Notify::new(),
            on_change,
            smtp,
            runtime: tokio::runtime::Handle::current(),
        })
    }

    /// Checks what time decides once a second, and pushes changes. Runs until
    /// it is dropped.
    pub async fn run(self: Arc<Self>) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let checks = async {
            loop {
                tick.tick().await;
                self.tick(now_ms());
            }
        };
        let pushes = async {
            loop {
                self.dirty.notified().await;
                self.flush();
                tokio::time::sleep(BROADCAST_EVERY).await;
            }
        };
        tokio::join!(checks, pushes);
    }

    pub fn rules(&self) -> Vec<Rule> {
        self.rules.read().values().map(|c| c.rule.clone()).collect()
    }

    /// Replaces the rules. Alerts of rules that are gone, off or watch
    /// something else now are dropped.
    pub fn set_rules(self: &Arc<Self>, list: Vec<Rule>) -> Result<(), String> {
        let mut rules = Rules::new();
        for mut rule in list {
            rule.validate()
                .map_err(|e| format!("rule {:?}: {e}", rule.name))?;
            if rule.id.is_empty() {
                return Err(format!("rule {:?}: missing id", rule.name));
            }
            let program = filter::compile_opt(&rule.expr)?;
            let id = rule.id.clone();
            if rules
                .insert(id.clone(), Arc::new(Compiled { rule, program }))
                .is_some()
            {
                return Err(format!("rule id {id:?} listed twice"));
            }
        }
        let old = std::mem::replace(&mut *self.rules.write(), Arc::new(rules));
        let rules = self.rules.read().clone();
        let kept: HashSet<_> = rules
            .iter()
            .filter(|(id, c)| {
                c.rule.enabled && old.get(*id).is_some_and(|o| o.rule.watches_like(&c.rule))
            })
            .map(|(id, _)| id.as_str())
            .collect();
        self.forget_where(|st| !kept.contains(st.rule_id.as_str()));
        self.refresh_muted(now_ms());
        Ok(())
    }

    pub fn maintenance(&self) -> Vec<Maintenance> {
        self.maintenance.read().clone()
    }

    pub fn set_maintenance(self: &Arc<Self>, mut list: Vec<Maintenance>) -> Result<(), String> {
        for m in &mut list {
            m.name = m.name.trim().into();
            if m.id.is_empty() {
                return Err("a maintenance window needs an id".into());
            }
            if m.to <= m.from {
                return Err(format!(
                    "maintenance window {:?} ends before it starts",
                    m.name
                ));
            }
            for p in &mut m.patterns {
                *p = p.trim().into();
                if p.is_empty() || p.contains(char::is_whitespace) {
                    return Err(format!(
                        "maintenance window {:?}: pattern {p:?} is not a subject pattern",
                        m.name
                    ));
                }
            }
        }
        *self.maintenance.write() = list;
        self.refresh_muted(now_ms());
        Ok(())
    }

    fn is_muted(&self, rule: &Rule, subj: &str, now: i64) -> bool {
        rule.muted_until > now || self.maintenance.read().iter().any(|m| m.covers(subj, now))
    }

    /// Marks an active alert as seen, or takes that back.
    pub fn ack(&self, key: &str, by: &str, acked: bool) -> bool {
        let mut shown = self.shown.lock();
        let Some(a) = shown.active.get_mut(key) else {
            return false;
        };
        (a.acked_at, a.acked_by) = if acked {
            (now_ms(), by.into())
        } else {
            (0, String::new())
        };
        true
    }

    /// The hot path: called for every received message.
    pub fn observe(self: &Arc<Self>, conn: &str, r: &Record) {
        self.observe_at(conn, r, now_ms());
    }

    fn observe_at(self: &Arc<Self>, conn: &str, r: &Record, now: i64) {
        let rules = self.rules.read().clone();
        // Parsed once, and only when a rule asks for a field.
        let mut parsed: Option<Value> = None;
        for c in rules.values() {
            let rule = &c.rule;
            if !rule.enabled || !subject::matches(&rule.pattern, &r.subject) {
                continue;
            }
            let state = self.state(&rule.id, conn, &r.subject);
            let st = &mut *state.lock();
            st.note(now);
            if st.holds(State::Stale) {
                self.judge(rule, st, State::Stale, Verdict::clear(preview(r)), now);
            }
            let field = rule.needs_field().then(|| {
                let doc = parsed
                    .get_or_insert_with(|| serde_json::from_slice(&r.data).unwrap_or_default());
                field_at(doc, &rule.field)
            });
            let field = field.flatten();
            if rule.has_window() {
                let window = st.window.get_or_insert_with(|| Window::new(rule.window));
                window.add(now, field.and_then(Value::as_f64));
            }
            if rule.unchanged_for > 0 {
                let value = if rule.field.is_empty() {
                    Some(String::from_utf8_lossy(&r.data).into_owned())
                } else {
                    field.map(value_text)
                };
                if st.last_change == 0 || value != st.last_value {
                    st.last_value = value;
                    st.last_change = now;
                    self.judge(rule, st, State::Stuck, Verdict::clear(preview(r)), now);
                }
            }
            match &c.program {
                Some(p) if now - st.last_eval >= EVAL_EVERY_MS => {
                    st.last_eval = now;
                    let hit = p.matches(r);
                    if hit && !st.holds(State::Firing) {
                        st.preview = preview(r);
                        self.judge(
                            rule,
                            st,
                            State::Firing,
                            Verdict::holds(st.preview.clone()),
                            now,
                        );
                    } else if !hit {
                        self.judge(rule, st, State::Firing, Verdict::clear(preview(r)), now);
                    }
                }
                _ if st.preview.is_empty() => st.preview = preview(r),
                _ => {}
            }
        }
    }

    fn state(&self, rule: &str, conn: &str, subj: &str) -> Arc<Mutex<SubjectState>> {
        let k = key(rule, conn, subj);
        if let Some(st) = self.states.read().get(&k) {
            return st.clone();
        }
        let new = || {
            Arc::new(Mutex::new(SubjectState {
                rule_id: rule.into(),
                conn_id: conn.into(),
                subject: subj.into(),
                ..Default::default()
            }))
        };
        self.states.write().entry(k).or_insert_with(new).clone()
    }

    /// Everything a message cannot trigger: silence, a window with too few
    /// messages, a value that has not moved, a mute that ran out.
    fn tick(self: &Arc<Self>, now: i64) {
        let rules = self.rules.read().clone();
        let states: Vec<_> = self.states.read().values().cloned().collect();
        for state in states {
            let st = &mut *state.lock();
            let Some(c) = rules.get(&st.rule_id).filter(|c| c.rule.enabled) else {
                continue;
            };
            self.check_stale(&c.rule, st, now);
            self.check_window(&c.rule, st, now);
            self.check_stuck(&c.rule, st, now);
        }
        self.refresh_muted(now);
    }

    fn check_stale(self: &Arc<Self>, rule: &Rule, st: &mut SubjectState, now: i64) {
        let mut after = rule.stale_after * 1000;
        if rule.stale_auto {
            // Until the subject has shown a rhythm it cannot be late.
            let Some(gap) = st.typical_gap() else { return };
            after = after.max(gap * STALE_FACTOR);
        }
        if after > 0 && !st.holds(State::Stale) && now - st.last_seen > after {
            self.judge(
                rule,
                st,
                State::Stale,
                Verdict::holds(st.preview.clone()),
                now,
            );
        }
    }

    fn check_window(self: &Arc<Self>, rule: &Rule, st: &mut SubjectState, now: i64) {
        let Some(totals) = st.window.as_ref().map(|w| w.totals(now)) else {
            return;
        };
        if rule.min_count.or(rule.max_count).is_some() {
            let mut v = rule.rate_verdict(totals.count);
            // Too few is only judged after watching for a whole window.
            if rule.min_count.is_some_and(|min| totals.count < min)
                && now - st.first_seen < rule.window * 1000
            {
                v.holds = false;
            }
            self.judge(rule, st, State::Rate, v, now);
        }
        if rule.has_aggregate() {
            self.judge(rule, st, State::Level, rule.level_verdict(&totals), now);
        }
    }

    /// One message is a value, not a stuck one.
    fn check_stuck(self: &Arc<Self>, rule: &Rule, st: &mut SubjectState, now: i64) {
        let still = now - st.last_change;
        if rule.unchanged_for == 0
            || st.holds(State::Stuck)
            || st.seen < 2
            || still <= rule.unchanged_for * 1000
        {
            return;
        }
        let what = match (rule.field.as_str(), &st.last_value) {
            ("", _) => "payload".into(),
            (f, Some(v)) => format!("{f} = {v}"),
            (f, None) => format!("{f} missing,"),
        };
        let pv = format!("{what} unchanged for {}", format_seconds(still / 1000));
        self.judge(rule, st, State::Stuck, Verdict::holds(pv), now);
    }

    /// Takes in what one condition says now. A change becomes an event; when
    /// one of several ends, the alert shows what is left.
    fn judge(
        self: &Arc<Self>,
        rule: &Rule,
        st: &mut SubjectState,
        cond: State,
        v: Verdict,
        now: i64,
    ) {
        let held = &mut st.held[cond as usize];
        match (held.is_some(), v.holds) {
            (false, false) => return,
            (false, true) => {
                *held = Some(v.preview.clone());
                return self.change(rule, st, cond, v.preview, now);
            }
            (true, true) if held.as_ref() == Some(&v.preview) => return,
            (true, true) => *held = Some(v.preview),
            (true, false) => {
                *held = None;
                if st.held.iter().all(Option::is_none) {
                    return self.change(rule, st, State::Resolved, v.preview, now);
                }
            }
        }
        let mut shown = self.shown.lock();
        if let Some(a) = shown.active.get_mut(&key(&rule.id, &st.conn_id, &st.subject))
            // A condition that reads differently now only matters where it shows.
            && (!v.holds || a.state == cond)
            && let Some((state, pv)) = CONDITIONS.iter().zip(&st.held).find_map(|(s, h)| Some((*s, h.clone()?)))
        {
            a.state = if v.holds { cond } else { state };
            a.preview = if v.holds {
                st.held[cond as usize].clone().unwrap_or_default()
            } else {
                pv
            };
        }
        drop(shown);
        self.dirty.notify_one();
    }

    fn change(
        self: &Arc<Self>,
        rule: &Rule,
        st: &SubjectState,
        state: State,
        preview: String,
        now: i64,
    ) {
        let muted = self.is_muted(rule, &st.subject, now);
        let k = key(&rule.id, &st.conn_id, &st.subject);
        let mut shown = self.shown.lock();
        if state == State::Resolved {
            shown.active.remove(&k);
        } else {
            let alert = Alert {
                key: k.clone(),
                rule_id: rule.id.clone(),
                rule_name: rule.name.clone(),
                conn_id: st.conn_id.clone(),
                subject: st.subject.clone(),
                state,
                severity: rule.severity.clone(),
                since: now,
                preview: preview.clone(),
                at: st.last_seen,
                muted,
                acked_at: 0,
                acked_by: String::new(),
            };
            shown.active.insert(k, alert);
        }
        drop(shown);
        let ev = Event {
            time: now,
            rule_id: rule.id.clone(),
            rule_name: rule.name.clone(),
            conn_id: st.conn_id.clone(),
            subject: st.subject.clone(),
            state,
            severity: rule.severity.clone(),
            preview,
            webhook_error: String::new(),
            muted,
        };
        self.notify(rule, ev);
    }

    /// Sends an event where the rule says, off the hot path, and logs it once
    /// it is sent, with what went wrong.
    fn notify(self: &Arc<Self>, rule: &Rule, mut ev: Event) {
        if ev.muted || rule.webhook.is_empty() && rule.email.is_empty() {
            return self.record(ev);
        }
        let engine = self.clone();
        let (url, format, email) = (
            rule.webhook.clone(),
            rule.webhook_format.clone(),
            rule.email.clone(),
        );
        self.runtime.spawn(async move {
            let mut errors = Vec::new();
            if !url.is_empty()
                && let Err(e) = notify::post(&url, &notify::webhook_body(&format, &ev)).await
            {
                crate::log!("alert webhook of rule {}: {e}", ev.rule_name);
                errors.push(format!("webhook: {e}"));
            }
            if !email.is_empty()
                && let Err(e) = engine.smtp.send(&email, &ev).await
            {
                crate::log!("alert email of rule {}: {e}", ev.rule_name);
                errors.push(format!("email: {e}"));
            }
            ev.webhook_error = errors.join("; ");
            engine.record(ev);
        });
    }

    fn record(&self, ev: Event) {
        let mut shown = self.shown.lock();
        if shown.events.len() == MAX_EVENTS {
            shown.events.pop_front();
        }
        shown.events.push_back(ev.clone());
        shown.pending.push(ev);
        drop(shown);
        self.dirty.notify_one();
    }

    /// Re-reads whether each active alert is muted. One that just came out of
    /// a mute and still holds is sent now: it was held back, not lost.
    fn refresh_muted(self: &Arc<Self>, now: i64) {
        let rules = self.rules.read().clone();
        let mut send = Vec::new();
        for a in self.shown.lock().active.values_mut() {
            let Some(c) = rules.get(&a.rule_id) else {
                continue;
            };
            let muted = self.is_muted(&c.rule, &a.subject, now);
            if a.muted && !muted {
                let ev = Event {
                    time: now,
                    rule_id: a.rule_id.clone(),
                    rule_name: c.rule.name.clone(),
                    conn_id: a.conn_id.clone(),
                    subject: a.subject.clone(),
                    state: a.state,
                    severity: c.rule.severity.clone(),
                    preview: a.preview.clone(),
                    ..Default::default()
                };
                send.push((c, ev));
            }
            a.muted = muted;
        }
        for (c, ev) in send {
            self.notify(&c.rule, ev);
        }
    }

    /// Delivers pending changes now.
    pub fn flush(&self) {
        let pending = std::mem::take(&mut self.shown.lock().pending);
        (self.on_change)(self.active(), pending);
    }

    /// The active alerts, newest first.
    pub fn active(&self) -> Vec<Alert> {
        let mut out: Vec<_> = self.shown.lock().active.values().cloned().collect();
        out.sort_by(|a, b| b.since.cmp(&a.since).then_with(|| a.key.cmp(&b.key)));
        out
    }

    /// The newest events first.
    pub fn events(&self, limit: usize) -> Vec<Event> {
        self.shown
            .lock()
            .events
            .iter()
            .rev()
            .take(limit)
            .cloned()
            .collect()
    }

    /// Drops the state of a connection that was closed.
    pub fn forget(&self, conn: &str) {
        self.forget_where(|st| st.conn_id == conn);
    }

    fn forget_where(&self, gone: impl Fn(&SubjectState) -> bool) {
        let mut states = self.states.write();
        states.retain(|k, st| {
            let gone = gone(&st.lock());
            if gone {
                self.shown.lock().active.remove(k);
            }
            !gone
        });
        drop(states);
        self.dirty.notify_one();
    }
}

#[cfg(test)]
mod tests;
