//! A value together with how much of what it should cover it holds.
//!
//! Every metric adds up items of one kind (requests, tool calls, cycles,
//! sessions, ...). `of` is how many items the value should cover, `n` how
//! many hold a value. The value is null when items exist and none holds a
//! value: "no data", never 0. A sum over no items is 0. `n < of` is a
//! partial value, to be shown as "n of of" beside it.

use serde::{Serialize, Serializer};

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Measure {
    sum: f64,
    /// Items whose value the sum holds.
    pub n: u64,
    /// Items the value should cover.
    pub of: u64,
}

impl Measure {
    /// The sum of the items' values; an item without one (None) counts
    /// towards `of` only.
    pub fn sum<I: IntoIterator<Item = Option<f64>>>(items: I) -> Measure {
        let mut m = Measure::default();
        for v in items {
            m.push(v);
        }
        m
    }

    /// A value over items that all hold one, e.g. a distinct count over
    /// `of` examined items.
    pub fn exact(value: f64, of: u64) -> Measure {
        Measure {
            sum: value,
            n: of,
            of,
        }
    }

    pub fn push(&mut self, v: Option<f64>) {
        self.of += 1;
        if let Some(x) = v {
            self.sum += x;
            self.n += 1;
        }
    }

    /// None when items exist and none held a value.
    pub fn value(&self) -> Option<f64> {
        (self.of == 0 || self.n > 0).then_some(self.sum)
    }

    /// Every item held a value.
    pub fn complete(&self) -> bool {
        self.n == self.of
    }
}

impl Serialize for Measure {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut st = s.serialize_struct("Measure", 3)?;
        st.serialize_field("value", &self.value())?;
        st.serialize_field("n", &self.n)?;
        st.serialize_field("of", &self.of)?;
        st.end()
    }
}

/// How the values of a set of rows are spread: nearest-rank percentiles
/// over the rows that hold a value. Every statistic is null when none does,
/// never 0.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Distribution {
    /// Rows holding a value.
    pub n: u64,
    /// Rows.
    pub of: u64,
    pub min: Option<f64>,
    pub p50: Option<f64>,
    pub p90: Option<f64>,
    pub p99: Option<f64>,
    pub max: Option<f64>,
    pub mean: Option<f64>,
}

impl Distribution {
    pub fn of<I: IntoIterator<Item = Option<f64>>>(values: I) -> Distribution {
        let mut d = Distribution::default();
        let mut v: Vec<f64> = Vec::new();
        for x in values {
            d.of += 1;
            if let Some(x) = x {
                v.push(x);
            }
        }
        if v.is_empty() {
            return d;
        }
        v.sort_by(f64::total_cmp);
        let n = v.len();
        let rank = |p: f64| v[((p * n as f64).ceil() as usize).clamp(1, n) - 1];
        d.n = n as u64;
        d.min = Some(v[0]);
        d.p50 = Some(rank(0.5));
        d.p90 = Some(rank(0.9));
        d.p99 = Some(rank(0.99));
        d.max = Some(v[n - 1]);
        d.mean = Some(v.iter().sum::<f64>() / n as f64);
        d
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_is_not_zero() {
        assert_eq!(Measure::sum([]).value(), Some(0.0));
        let m = Measure::sum([None, None]);
        assert_eq!((m.value(), m.n, m.of), (None, 0, 2));
        let m = Measure::sum([Some(2.0), None, Some(3.0)]);
        assert_eq!((m.value(), m.n, m.of), (Some(5.0), 2, 3));
        assert!(!m.complete());
        assert!(Measure::exact(4.0, 9).complete());
        assert_eq!(
            serde_json::to_string(&Measure::sum([None])).unwrap(),
            r#"{"value":null,"n":0,"of":1}"#
        );
    }

    #[test]
    fn distribution_nearest_rank_and_no_data() {
        let d = Distribution::of((1..=10).map(|x| Some(x as f64)).chain([None]));
        assert_eq!((d.n, d.of), (10, 11));
        assert_eq!((d.p50, d.p90, d.p99), (Some(5.0), Some(9.0), Some(10.0)));
        assert_eq!((d.min, d.max, d.mean), (Some(1.0), Some(10.0), Some(5.5)));
        let d = Distribution::of([None, None]);
        assert_eq!((d.n, d.of, d.p50, d.mean), (0, 2, None, None));
    }
}
