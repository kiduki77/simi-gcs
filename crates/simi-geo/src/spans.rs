//! Sets of positions along a segment, as closed intervals of its parameter `t` in `[0, 1]`.

/// Sorted, disjoint closed intervals within `[0, 1]`. A single point is an interval of length 0.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Spans(Vec<(f64, f64)>);

impl Spans {
    pub fn empty() -> Self {
        Self(Vec::new())
    }

    pub fn whole() -> Self {
        Self(vec![(0.0, 1.0)])
    }

    /// `[lo, hi]` cut to `[0, 1]`. Empty when it misses `[0, 1]` or `lo > hi`.
    pub fn interval(lo: f64, hi: f64) -> Self {
        let (lo, hi) = (lo.max(0.0), hi.min(1.0));
        if lo <= hi {
            Self(vec![(lo, hi)])
        } else {
            Self::empty()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn intervals(&self) -> &[(f64, f64)] {
        &self.0
    }

    pub fn first(&self) -> Option<(f64, f64)> {
        self.0.first().copied()
    }

    pub fn union(&self, other: &Spans) -> Spans {
        let mut all: Vec<(f64, f64)> = self.0.iter().chain(&other.0).copied().collect();
        all.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut merged: Vec<(f64, f64)> = Vec::with_capacity(all.len());
        for (lo, hi) in all {
            match merged.last_mut() {
                Some(last) if lo <= last.1 => last.1 = last.1.max(hi),
                _ => merged.push((lo, hi)),
            }
        }
        Spans(merged)
    }

    pub fn intersect(&self, other: &Spans) -> Spans {
        let mut out = Vec::new();
        for &(a_lo, a_hi) in &self.0 {
            for &(b_lo, b_hi) in &other.0 {
                let (lo, hi) = (a_lo.max(b_lo), a_hi.min(b_hi));
                if lo <= hi {
                    out.push((lo, hi));
                }
            }
        }
        Spans(out).union(&Spans::empty())
    }

    /// The closure of `[0, 1]` minus this set. Boundaries are shared, so a set and its complement
    /// overlap at their end points; queries decide by length, never by those points.
    pub fn complement(&self) -> Spans {
        let mut out = Vec::new();
        let mut from = 0.0;
        for &(lo, hi) in &self.0 {
            if lo > from {
                out.push((from, lo));
            }
            from = hi;
        }
        if from < 1.0 {
            out.push((from, 1.0));
        }
        Spans(out)
    }

    /// Drops intervals shorter than `min_len`.
    pub fn without_shorter_than(&self, min_len: f64) -> Spans {
        Spans(
            self.0
                .iter()
                .copied()
                .filter(|(lo, hi)| hi - lo >= min_len)
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn union_merges_overlapping_and_touching_intervals() {
        let a = Spans::interval(0.1, 0.3).union(&Spans::interval(0.5, 0.6));
        let b = Spans::interval(0.3, 0.4).union(&Spans::interval(0.55, 0.9));
        assert_eq!(a.union(&b).intervals(), &[(0.1, 0.4), (0.5, 0.9)]);
    }

    #[test]
    fn complement_and_intersect() {
        let a = Spans::interval(0.2, 0.4).union(&Spans::interval(0.6, 1.0));
        assert_eq!(a.complement().intervals(), &[(0.0, 0.2), (0.4, 0.6)]);
        assert_eq!(
            a.intersect(&Spans::interval(0.3, 0.7)).intervals(),
            &[(0.3, 0.4), (0.6, 0.7)]
        );
        assert!(Spans::interval(1.2, 2.0).is_empty());
        assert_eq!(Spans::whole().complement(), Spans::empty());
    }
}
