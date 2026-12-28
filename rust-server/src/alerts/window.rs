//! What a condition over time needs per subject: a ring of buckets that costs
//! the same whether the subject sends once an hour or a thousand times a
//! second.

use serde_json::Value;

const BUCKETS: usize = 60;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Totals {
    pub count: i64,
    /// Messages that had the numeric field, and what it said.
    pub n: i64,
    pub sum: f64,
    pub min: f64,
    pub max: f64,
}

impl Totals {
    fn add(&mut self, o: &Totals) {
        self.count += o.count;
        if o.n > 0 {
            self.min = if self.n == 0 {
                o.min
            } else {
                self.min.min(o.min)
            };
            self.max = if self.n == 0 {
                o.max
            } else {
                self.max.max(o.max)
            };
            self.sum += o.sum;
            self.n += o.n;
        }
    }
}

pub struct Window {
    /// The width of the window and of one bucket, in milliseconds.
    width: i64,
    size: i64,
    /// Each with the slot of time it stands for.
    buckets: [(i64, Totals); BUCKETS],
}

impl Window {
    pub fn new(seconds: i64) -> Self {
        let width = seconds * 1000;
        Window {
            width,
            size: (width / BUCKETS as i64).max(1),
            buckets: [Default::default(); BUCKETS],
        }
    }

    pub fn add(&mut self, now: i64, value: Option<f64>) {
        let slot = now / self.size;
        let bucket = &mut self.buckets[slot as usize % BUCKETS];
        if bucket.0 != slot {
            *bucket = (slot, Totals::default());
        }
        let v = value.unwrap_or_default();
        bucket.1.add(&Totals {
            count: 1,
            n: value.is_some().into(),
            sum: v,
            min: v,
            max: v,
        });
    }

    pub fn totals(&self, now: i64) -> Totals {
        let inside = (now - self.width) / self.size..=now / self.size;
        let mut all = Totals::default();
        for (_, t) in self
            .buckets
            .iter()
            .filter(|(slot, _)| inside.contains(slot))
        {
            all.add(t);
        }
        all
    }
}

/// Follows a dotted path: object keys, and indexes where it meets an array.
pub fn field_at<'a>(payload: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(payload, |v, token| match v {
        Value::Object(m) => m.get(token),
        Value::Array(a) => a.get(token.parse::<usize>().ok()?),
        _ => None,
    })
}

/// How a value reads in a preview, and compares for "unchanged".
pub fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        // 21.0 and 21 are the same reading.
        Value::Number(n) if n.is_f64() => n.as_f64().unwrap_or_default().to_string(),
        v => v.to_string(),
    }
}

/// A number the way someone would type it.
pub fn format_number(f: f64) -> String {
    if f == f.trunc() && f.abs() < 1e15 {
        format!("{}", f as i64)
    } else {
        format!("{f:.2}")
    }
}

/// "45 s", "5 min", "2 h".
pub fn format_seconds(s: i64) -> String {
    if s >= 3600 && s % 3600 == 0 {
        format!("{} h", s / 3600)
    } else if s >= 120 && s % 60 == 0 {
        format!("{} min", s / 60)
    } else {
        format!("{s} s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn slides_and_forgets() {
        let mut w = Window::new(60);
        let t0 = 1_700_000_000_000;
        for i in 0..10 {
            w.add(t0 + i * 1000, Some(i as f64));
        }
        w.add(t0 + 9000, None);
        let t = w.totals(t0 + 9000);
        assert_eq!(
            (t.count, t.n, t.sum, t.min, t.max),
            (11, 10, 45.0, 0.0, 9.0)
        );
        // The first five seconds have left the window.
        let t = w.totals(t0 + 65_000);
        assert_eq!((t.count, t.min), (6, 5.0));
        assert_eq!(w.totals(t0 + 200_000), Totals::default());
        // A reused bucket starts over.
        w.add(t0 + 120_000, Some(-1.0));
        assert_eq!(w.totals(t0 + 120_000).sum, -1.0);
    }

    #[test]
    fn paths_and_texts() {
        let doc = json!({"a":{"b":[1,{"c":2.50}]},"n":null,"i":21,"f":21.0});
        assert_eq!(field_at(&doc, "a.b.1.c"), Some(&json!(2.5)));
        assert_eq!(field_at(&doc, "a.b.7"), None);
        assert_eq!(field_at(&doc, "a.b.c"), None);
        assert_eq!(field_at(&json!("text"), "a"), None);
        assert_eq!(value_text(&doc["i"]), value_text(&doc["f"]));
        assert_eq!(value_text(&doc["n"]), "null");
        assert_eq!(
            [format_number(21.0), format_number(21.456)],
            ["21", "21.46"]
        );
        assert_eq!(
            [45, 90, 300, 7200].map(format_seconds),
            ["45 s", "90 s", "5 min", "2 h"]
        );
    }
}
