//! Reducing the samples of a numeric field to what a chart can draw.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::history::db::RollupPoint;
use crate::http::{ApiResult, Params, bad_request};

/// Unix milliseconds and a value.
pub type Point = (f64, f64);

/// What is done to each bucket of samples.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Aggregation {
    /// Both extremes, so no outlier is ever hidden.
    #[default]
    MinMax,
    Avg,
    Min,
    Max,
    Sum,
    /// How many messages carried the field.
    Count,
    /// The change per second: what a counter is actually doing.
    Rate,
}

impl Aggregation {
    /// An unknown one is refused: a chart labelled "avg" must not show
    /// something else.
    pub fn param(q: &Params) -> ApiResult<Self> {
        match q.get("agg") {
            "" => Ok(Self::default()),
            a => serde_json::from_value(a.into())
                .map_err(|_| bad_request(format!("unknown aggregation {a}"))),
        }
    }

    /// Reduces time-ordered samples to about `points` buckets.
    pub fn reduce(self, samples: &[Point], points: usize) -> Vec<Point> {
        let buckets = buckets(samples, points.max(1));
        if self == Aggregation::Rate {
            let last: Vec<_> = buckets.filter_map(|b| b.last().copied()).collect();
            return rate(&last);
        }
        buckets.flat_map(|b| self.bucket(b)).collect()
    }

    fn bucket(self, bucket: &[Point]) -> Vec<Point> {
        let Some(&(end, _)) = bucket.last() else {
            return vec![];
        };
        let sum = || bucket.iter().map(|p| p.1).sum::<f64>();
        // The first of equals, for both.
        let min = bucket
            .iter()
            .enumerate()
            .min_by(|a, b| a.1.1.total_cmp(&b.1.1));
        let max = bucket
            .iter()
            .enumerate()
            .rev()
            .max_by(|a, b| a.1.1.total_cmp(&b.1.1));
        let (Some((lo, &min)), Some((hi, &max))) = (min, max) else {
            return vec![];
        };
        match self {
            Aggregation::Min => vec![min],
            Aggregation::Max => vec![max],
            Aggregation::Sum => vec![(end, sum())],
            Aggregation::Count => vec![(end, bucket.len() as f64)],
            Aggregation::Avg => vec![(end, sum() / bucket.len() as f64)],
            // In the order they occurred.
            _ if lo == hi => vec![min],
            _ if lo < hi => vec![min, max],
            _ => vec![max, min],
        }
    }

    /// One stored minute. Rate takes the maximum, which for a counter is its
    /// last value.
    pub fn rollup(self, m: &RollupPoint) -> Vec<Point> {
        let t = m.t as f64;
        match self {
            Aggregation::Avg => vec![(t, m.avg)],
            Aggregation::Min => vec![(t, m.min)],
            Aggregation::Max | Aggregation::Rate => vec![(t, m.max)],
            Aggregation::Sum => vec![(t, m.avg * m.count as f64)],
            Aggregation::Count => vec![(t, m.count as f64)],
            Aggregation::MinMax if m.min == m.max => vec![(t, m.min)],
            Aggregation::MinMax => vec![(t, m.min), (t, m.max)],
        }
    }
}

/// About n contiguous groups, none smaller than one sample.
fn buckets(samples: &[Point], n: usize) -> impl Iterator<Item = &[Point]> {
    let size = (samples.len() as f64 / n as f64).max(1.0);
    let at = move |i: usize| ((i as f64 * size) as usize).min(samples.len());
    (0..)
        .map(move |i| (at(i), at(i + 1)))
        .take_while(|(start, _)| *start < samples.len())
        .map(|(start, end)| &samples[start..end])
        .filter(|b| !b.is_empty())
}

/// The change per second between neighbours. A decrease is a counter that
/// started over, not a negative rate.
pub fn rate(points: &[Point]) -> Vec<Point> {
    let change = |w: &[Point]| {
        let seconds = (w[1].0 - w[0].0) / 1e3;
        let v = (w[1].1 - w[0].1).max(0.0) / seconds;
        (seconds > 0.0 && v.is_finite()).then_some((w[1].0, v))
    };
    points.windows(2).filter_map(change).collect()
}

/// The number at a dotted path of a JSON payload.
pub fn number_at(payload: &[u8], path: &str) -> Option<f64> {
    let doc: Value = serde_json::from_slice(payload).ok()?;
    let step = |v: &Value, key: &str| match v {
        Value::Object(m) => m.get(key).cloned(),
        Value::Array(a) => a.get(key.parse::<usize>().ok()?).cloned(),
        _ => None,
    };
    path.split('.')
        .try_fold(doc, |v, key| step(&v, key))?
        .as_f64()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples(values: &[f64]) -> Vec<Point> {
        values
            .iter()
            .enumerate()
            .map(|(i, v)| (i as f64 * 1000.0, *v))
            .collect()
    }

    #[test]
    fn reductions() {
        let s = samples(&[1.0, 9.0, 3.0, 4.0, 0.0, 5.0]);
        let r = |a: Aggregation| a.reduce(&s, 2);
        assert_eq!(
            r(Aggregation::MinMax),
            [(0.0, 1.0), (1000.0, 9.0), (4000.0, 0.0), (5000.0, 5.0)]
        );
        assert_eq!(r(Aggregation::Avg), [(2000.0, 13.0 / 3.0), (5000.0, 3.0)]);
        assert_eq!(r(Aggregation::Min), [(0.0, 1.0), (4000.0, 0.0)]);
        assert_eq!(r(Aggregation::Max), [(1000.0, 9.0), (5000.0, 5.0)]);
        assert_eq!(r(Aggregation::Sum), [(2000.0, 13.0), (5000.0, 9.0)]);
        assert_eq!(r(Aggregation::Count), [(2000.0, 3.0), (5000.0, 3.0)]);
        // Fewer samples than buckets stay as they are.
        assert_eq!(Aggregation::MinMax.reduce(&s, 100), s);
        assert!(Aggregation::Avg.reduce(&[], 10).is_empty());
    }

    #[test]
    fn a_reset_counter_is_no_negative_rate() {
        let r = Aggregation::Rate.reduce(&samples(&[10.0, 20.0, 5.0, 6.0]), 100);
        assert_eq!(r, [(1000.0, 10.0), (2000.0, 0.0), (3000.0, 1.0)]);
        assert!(rate(&[(1.0, 1.0)]).is_empty());
        assert!(rate(&[(1.0, 1.0), (1.0, 2.0)]).is_empty(), "no time passed");
    }

    #[test]
    fn numbers_by_path() {
        let doc = br#"{"a":{"b":[1,{"c":2.5}]},"s":"1"}"#;
        assert_eq!(number_at(doc, "a.b.1.c"), Some(2.5));
        assert_eq!(number_at(doc, "a.b.0"), Some(1.0));
        for miss in ["a.b.9", "s", "a", "x.y"] {
            assert_eq!(number_at(doc, miss), None, "{miss}");
        }
        assert_eq!(number_at(b"no json", "a"), None);
    }
}
