//! The subject hierarchy of one connection and what each browser tab sees of
//! it. The server keeps the tree and its aggregates; a tab only receives the
//! nodes visible in its view.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use indexmap::IndexSet;
use serde::{Deserialize, Serialize};

use crate::filter::{self, Program};
use crate::message::{Kind, Record};

/// A tree row renders at most 80 characters, and the preview is the largest
/// part of every entry.
const PREVIEW_MAX_CHARS: usize = 100;

/// The wire form of one node. Keys are short on purpose: with tens of
/// thousands of subjects the feed is the largest thing on the socket.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SubjectEntry {
    #[serde(rename = "s")]
    pub subject: Arc<str>,
    #[serde(rename = "n")]
    pub count: usize,
    #[serde(rename = "r")]
    pub rate: f64,
    /// Messages and rate of the whole subtree, the node included.
    #[serde(rename = "t")]
    pub total: usize,
    #[serde(rename = "tr")]
    pub total_rate: f64,
    #[serde(rename = "c", skip_serializing_if = "is_zero")]
    pub children: usize,
    /// Subjects that have seen a message in the subtree, the node included.
    #[serde(rename = "sc", skip_serializing_if = "is_zero")]
    pub subjects: usize,
    /// The start of the newest payload; binary carries only its type.
    #[serde(rename = "p", skip_serializing_if = "String::is_empty")]
    pub payload: String,
    #[serde(rename = "pt", skip_serializing_if = "Option::is_none")]
    pub payload_type: Option<Kind>,
    #[serde(rename = "ts", skip_serializing_if = "is_zero_i64")]
    pub timestamp: i64,
    #[serde(rename = "sz", skip_serializing_if = "is_zero")]
    pub size: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}
fn is_zero_i64(n: &i64) -> bool {
    *n == 0
}

/// One tree message for one browser tab.
#[derive(Debug, Default)]
pub struct TreeUpdate {
    /// Replaces everything the browser knows about the connection.
    pub full: bool,
    pub entries: Vec<SubjectEntry>,
    pub removed: Vec<Arc<str>>,
}

type Id = usize;

struct Node {
    subject: Arc<str>,
    depth: usize,
    parent: Option<Id>,
    children: IndexSet<Id, ahash::RandomState>,
    count: usize,
    rate: f64,
    last: Option<Arc<Record>>,
    total: usize,
    total_rate: f64,
    subjects: usize,
    dirty: bool,
    gone: bool,
}

/// Nodes live in an arena and refer to each other by index.
#[derive(Default)]
pub struct Tree {
    arena: Vec<Node>,
    by_subject: HashMap<Arc<str>, Id, ahash::RandomState>,
    roots: IndexSet<Id, ahash::RandomState>,
    dirty: Vec<Id>,
    /// Slots of removed nodes; reused only once the dirty list is done with
    /// them, so an index in it never means another node.
    removed: Vec<Id>,
    free: Vec<Id>,
}

impl Tree {
    /// The node of a subject, created along with its ancestors.
    fn get(&mut self, subject: &str) -> Id {
        if let Some(&id) = self.by_subject.get(subject) {
            return id;
        }
        let mut parent = None;
        let ends = subject
            .match_indices('.')
            .map(|(i, _)| i)
            .chain([subject.len()]);
        for end in ends {
            let full = &subject[..end];
            let id = match self.by_subject.get(full) {
                Some(&id) => id,
                None => self.create(full, parent),
            };
            parent = Some(id);
        }
        parent.expect("a subject has at least one token")
    }

    fn create(&mut self, subject: &str, parent: Option<Id>) -> Id {
        let node = Node {
            subject: subject.into(),
            depth: parent.map_or(0, |p| self.arena[p].depth + 1),
            parent,
            children: Default::default(),
            count: 0,
            rate: 0.0,
            last: None,
            total: 0,
            total_rate: 0.0,
            subjects: 0,
            dirty: false,
            gone: false,
        };
        let key = node.subject.clone();
        let id = match self.free.pop() {
            Some(id) => {
                self.arena[id] = node;
                id
            }
            None => {
                self.arena.push(node);
                self.arena.len() - 1
            }
        };
        self.by_subject.insert(key, id);
        match parent {
            Some(p) => self.arena[p].children.insert(id),
            None => self.roots.insert(id),
        };
        self.mark_dirty(id);
        id
    }

    /// Deletes a subject's numbers, and its node with the ancestors that
    /// leaves empty; a branch with children stays as a branch.
    pub fn remove(&mut self, subject: &str) {
        let Some(&id) = self.by_subject.get(subject) else {
            return;
        };
        let n = &mut self.arena[id];
        (n.count, n.rate, n.last) = (0, 0.0, None);
        let mut cur = Some(id);
        while let Some(id) = cur {
            let n = &mut self.arena[id];
            if !n.children.is_empty() || n.count > 0 {
                self.mark_dirty(id);
                return;
            }
            n.gone = true;
            cur = n.parent;
            self.by_subject.remove(&n.subject);
            self.removed.push(id);
            match cur {
                Some(p) => self.arena[p].children.swap_remove(&id),
                None => self.roots.swap_remove(&id),
            };
        }
    }

    /// Flags a node and its ancestors for the next tick.
    fn mark_dirty(&mut self, id: Id) {
        let mut cur = Some(id);
        while let Some(id) = cur {
            let n = &mut self.arena[id];
            if n.dirty {
                return;
            }
            n.dirty = true;
            cur = n.parent;
            self.dirty.push(id);
        }
    }

    pub fn observe(&mut self, subject: &str, count: usize, rate: f64, last: Option<Arc<Record>>) {
        let id = self.get(subject);
        let n = &mut self.arena[id];
        (n.count, n.rate, n.last) = (count, rate, last);
        self.mark_dirty(id);
    }

    pub fn rate_of(&self, subject: &str) -> Option<f64> {
        self.by_subject.get(subject).map(|&id| self.arena[id].rate)
    }

    /// Recomputes the aggregates of the changed nodes.
    pub fn refresh(&mut self) {
        let arena = &mut self.arena;
        self.dirty.retain(|&id| !arena[id].gone);
        // Deepest first, so a child is fresh when its parent sums.
        self.dirty
            .sort_unstable_by_key(|&id| std::cmp::Reverse(arena[id].depth));
        for &id in &self.dirty {
            let n = &arena[id];
            let mut sum = (n.count, n.rate, usize::from(n.count > 0));
            for &c in &n.children {
                let c = &arena[c];
                sum = (sum.0 + c.total, sum.1 + c.total_rate, sum.2 + c.subjects);
            }
            let n = &mut arena[id];
            (n.total, n.total_rate, n.subjects) = sum;
        }
    }

    pub fn clear_dirty(&mut self) {
        for id in self.dirty.drain(..) {
            self.arena[id].dirty = false;
        }
        self.free.append(&mut self.removed);
    }

    fn entry(&self, id: Id, preview: bool) -> SubjectEntry {
        let n = &self.arena[id];
        let mut e = SubjectEntry {
            subject: n.subject.clone(),
            count: n.count,
            rate: n.rate,
            total: n.total,
            total_rate: n.total_rate,
            children: n.children.len(),
            subjects: n.subjects,
            payload: String::new(),
            payload_type: None,
            timestamp: 0,
            size: 0,
        };
        if let Some(r) = &n.last {
            e.payload_type = Some(r.kind());
            e.timestamp = r.timestamp;
            e.size = r.data.len();
            if preview && r.kind() != Kind::Binary {
                e.payload = truncate(&r.data, PREVIEW_MAX_CHARS);
            }
        }
        e
    }
}

/// What a browser tab shows of the tree: which branches are open, or a filter
/// that shows the paths of every match regardless of expansion.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct View {
    /// Expands every branch; `paths` then lists the collapsed exceptions.
    pub all: bool,
    #[serde(deserialize_with = "crate::connection::null_default")]
    pub paths: Vec<String>,
    /// Terms a subject must contain, all of them, in any case.
    pub filter: String,
    /// CEL, judged against the newest message of a subject.
    pub expr: String,
    /// Leaves the previews out, for a tab that shows counts only. Negated so
    /// a tab that does not send the field keeps them.
    pub no_preview: bool,
}

/// A [`View`] plus what has been sent to the tab, to build deltas.
pub struct ClientView {
    all: bool,
    paths: HashSet<String>,
    terms: Vec<String>,
    program: Option<Arc<Program>>,
    no_preview: bool,
    sent: HashSet<Arc<str>, ahash::RandomState>,
    /// Changed since the last update.
    pub dirty: bool,
    /// Nothing is sent before the tab said what it shows.
    loaded: bool,
    /// The next update replaces everything the tab has.
    pub need_full: bool,
}

impl Default for ClientView {
    fn default() -> Self {
        ClientView {
            all: false,
            paths: HashSet::new(),
            terms: Vec::new(),
            program: None,
            no_preview: false,
            sent: Default::default(),
            dirty: false,
            loaded: false,
            need_full: true,
        }
    }
}

impl ClientView {
    pub fn set(&mut self, v: View) {
        self.all = v.all;
        self.paths = v.paths.into_iter().collect();
        self.terms = v
            .filter
            .to_lowercase()
            .split_whitespace()
            .map(Into::into)
            .collect();
        // The browser checks the expression on its own; one that does not
        // compile filters nothing.
        self.program = filter::compile_opt(&v.expr).unwrap_or_default();
        if self.no_preview != v.no_preview {
            // What was sent has the wrong shape now.
            self.no_preview = v.no_preview;
            self.need_full = true;
        }
        self.dirty = true;
        self.loaded = true;
    }

    fn expanded(&self, subject: &str) -> bool {
        self.all != self.paths.contains(subject)
    }

    fn matches(&self, subject: &str) -> bool {
        let s = subject.to_lowercase();
        self.terms.iter().all(|t| s.contains(t.as_str()))
    }

    /// The terms and the expression. A branch without messages of its own is
    /// judged by its descendants, which the callers walk anyway.
    fn matches_node(&self, n: &Node) -> bool {
        self.matches(&n.subject)
            && self
                .program
                .as_ref()
                .is_none_or(|p| n.last.as_ref().is_some_and(|r| p.matches(r)))
    }

    /// The complete visible set.
    fn collect(&self, t: &Tree) -> HashSet<Arc<str>, ahash::RandomState> {
        let mut out = HashSet::default();
        for &r in &t.roots {
            if self.terms.is_empty() && self.program.is_none() {
                self.collect_expanded(t, r, &mut out);
            } else {
                self.collect_matching(t, r, false, &mut out);
            }
        }
        out
    }

    fn collect_expanded(&self, t: &Tree, id: Id, out: &mut HashSet<Arc<str>, ahash::RandomState>) {
        let n = &t.arena[id];
        out.insert(n.subject.clone());
        if self.expanded(&n.subject) {
            for &c in &n.children {
                self.collect_expanded(t, c, out);
            }
        }
    }

    /// A node shows when it matches or when something below it does. Terms
    /// that match a branch match everything under it, because the subjects
    /// contain it; an expression judges every node on its own.
    fn collect_matching(
        &self,
        t: &Tree,
        id: Id,
        above: bool,
        out: &mut HashSet<Arc<str>, ahash::RandomState>,
    ) -> bool {
        let n = &t.arena[id];
        let own = (above && self.program.is_none()) || self.matches_node(n);
        let mut shown = own;
        for &c in &n.children {
            shown |= self.collect_matching(t, c, own, out);
        }
        if shown {
            out.insert(n.subject.clone());
        }
        shown
    }

    /// Decides for one changed node under an unchanged view.
    fn visible(&self, t: &Tree, id: Id) -> bool {
        let n = &t.arena[id];
        if self.program.is_some() {
            return self.matches_node(n);
        }
        if !self.terms.is_empty() {
            return self.sent.contains(&n.subject) || self.matches(&n.subject);
        }
        std::iter::successors(n.parent, |&p| t.arena[p].parent)
            .all(|p| self.expanded(&t.arena[p].subject))
    }

    /// The message for the tab: after a view change the difference between
    /// the old and the new visible set, otherwise the changed nodes it shows.
    /// None when there is nothing to send.
    pub fn update(&mut self, t: &Tree) -> Option<TreeUpdate> {
        if !self.loaded {
            return None;
        }
        let full = std::mem::take(&mut self.need_full);
        if full {
            self.sent.clear();
        }
        let preview = !self.no_preview;
        if std::mem::take(&mut self.dirty) || full {
            let want = self.collect(t);
            let mut removed: Vec<_> = self.sent.difference(&want).cloned().collect();
            removed.sort_unstable();
            let mut entries: Vec<_> = want
                .iter()
                .filter(|s| !self.sent.contains(*s))
                .map(|s| t.entry(t.by_subject[s], preview))
                .collect();
            // Changed nodes that stay visible are part of the delta too.
            entries.extend(
                t.dirty
                    .iter()
                    .filter(|&&id| {
                        let s = &t.arena[id].subject;
                        self.sent.contains(s) && want.contains(s)
                    })
                    .map(|&id| t.entry(id, preview)),
            );
            self.sent = want;
            let something = full || !entries.is_empty() || !removed.is_empty();
            return something.then_some(TreeUpdate {
                full,
                entries,
                removed,
            });
        }
        let mut entries = Vec::new();
        let mut done: HashSet<Id, ahash::RandomState> = HashSet::default();
        for &id in &t.dirty {
            if !self.visible(t, id) {
                continue;
            }
            // The browser can only place a node whose ancestors it has.
            let mut path = vec![id];
            let mut parent = t.arena[id].parent;
            while let Some(p) = parent.filter(|&p| !self.sent.contains(&t.arena[p].subject)) {
                path.push(p);
                parent = t.arena[p].parent;
            }
            for id in path {
                if done.insert(id) {
                    self.sent.insert(t.arena[id].subject.clone());
                    entries.push(t.entry(id, preview));
                }
            }
        }
        (!entries.is_empty()).then_some(TreeUpdate {
            entries,
            ..Default::default()
        })
    }
}

fn truncate(data: &[u8], max: usize) -> String {
    // A character has at most four bytes, so the rest cannot matter.
    let text = String::from_utf8_lossy(&data[..data.len().min(4 * (max + 1))]);
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::test_record;

    fn tree(items: &[(&str, usize)]) -> Tree {
        let mut t = Tree::default();
        for (s, n) in items {
            t.observe(s, *n, *n as f64, Some(test_record(s, r#"{"v":1}"#, 1, 1)));
        }
        t.refresh();
        t
    }

    fn subjects(u: &TreeUpdate) -> Vec<&str> {
        let mut s: Vec<_> = u.entries.iter().map(|e| &*e.subject).collect();
        s.sort();
        s
    }

    fn view(v: View) -> ClientView {
        let mut c = ClientView::default();
        c.set(v);
        c
    }

    #[test]
    fn aggregates_reach_the_root() {
        let t = tree(&[("a.b", 2), ("a.c.d", 3), ("a", 1)]);
        let e = t.entry(t.by_subject["a"], true);
        assert_eq!((e.count, e.total, e.subjects, e.children), (1, 6, 3, 2));
        assert_eq!(e.total_rate, 6.0);
        assert_eq!(t.entry(t.by_subject["a.c"], true).payload_type, None);
    }

    #[test]
    fn only_open_branches_are_sent() {
        let mut t = tree(&[("a.b.c", 1), ("x.y", 1)]);
        let mut v = view(View::default());
        assert_eq!(subjects(&v.update(&t).unwrap()), ["a", "x"]);
        t.clear_dirty();
        assert!(v.update(&t).is_none());
        v.set(View {
            paths: vec!["a".into()],
            ..Default::default()
        });
        assert_eq!(subjects(&v.update(&t).unwrap()), ["a.b"]);
        v.set(View::default());
        assert_eq!(v.update(&t).unwrap().removed, ["a.b".into()]);
        // A change deep in a closed branch shows as its root's aggregate.
        t.observe("a.b.c", 5, 0.0, None);
        t.refresh();
        let u = v.update(&t).unwrap();
        assert_eq!((subjects(&u), u.entries[0].total), (vec!["a"], 5));
    }

    #[test]
    fn filters_show_paths_to_matches() {
        let mut t = tree(&[("a.b.temp", 1), ("a.c", 1), ("x.TEMP.z", 1)]);
        let mut v = view(View {
            filter: "temp".into(),
            ..Default::default()
        });
        assert_eq!(
            subjects(&v.update(&t).unwrap()),
            ["a", "a.b", "a.b.temp", "x", "x.TEMP", "x.TEMP.z"]
        );
        t.clear_dirty();
        t.observe("q.w.temp", 1, 0.0, None);
        t.refresh();
        assert_eq!(subjects(&v.update(&t).unwrap()), ["q", "q.w", "q.w.temp"]);
        let mut v = view(View {
            expr: "payload.v == 2".into(),
            ..Default::default()
        });
        assert!(v.update(&t).unwrap().entries.is_empty());
    }

    #[test]
    fn removal_takes_empty_ancestors_and_reuses_slots() {
        let mut t = tree(&[("a.b.c", 1), ("a.d", 1)]);
        let mut v = view(View {
            all: true,
            ..Default::default()
        });
        v.update(&t);
        t.clear_dirty();
        t.remove("a.b.c");
        v.dirty = true;
        t.refresh();
        let u = v.update(&t).unwrap();
        assert_eq!(u.removed, ["a.b".into(), "a.b.c".into()]);
        assert_eq!((subjects(&u), u.entries[0].total), (vec!["a"], 1));
        t.clear_dirty();
        let slots = t.arena.len();
        t.observe("n.m", 1, 0.0, None);
        assert_eq!(t.arena.len(), slots);
    }

    #[test]
    fn preview_is_cut_at_characters() {
        assert_eq!(
            truncate("ä".repeat(101).as_bytes(), 100),
            format!("{}…", "ä".repeat(100))
        );
        assert_eq!(truncate("ä".repeat(100).as_bytes(), 100), "ä".repeat(100));
        let t = tree(&[("a", 1)]);
        let mut v = view(View {
            no_preview: true,
            ..Default::default()
        });
        assert_eq!(v.update(&t).unwrap().entries[0].payload, "");
    }
}
