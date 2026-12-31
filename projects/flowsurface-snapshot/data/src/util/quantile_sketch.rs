use std::collections::BTreeMap;

/// Relative error of every estimate.
pub const DEFAULT_ALPHA: f64 = 0.01;

/// Log-bucket counter: any positive value lands in a bucket whose midpoint is
/// within `alpha` of it, so ranks give values with a fixed relative error.
#[derive(Debug, Clone, PartialEq)]
pub struct QuantileSketch {
    gamma: f64,
    counts: BTreeMap<i32, u32>,
    total: u64,
}

impl QuantileSketch {
    pub fn new(alpha: f64) -> Self {
        Self {
            gamma: (1.0 + alpha) / (1.0 - alpha),
            counts: BTreeMap::new(),
            total: 0,
        }
    }

    /// Non-positive, NaN and infinite values are ignored.
    pub fn insert(&mut self, value: f64) {
        if !value.is_finite() || value <= 0.0 {
            return;
        }
        let index = (value.ln() / self.gamma.ln()).ceil() as i32;
        let count = self.counts.entry(index).or_default();
        *count = count.saturating_add(1);
        self.total = self.total.saturating_add(1);
    }

    pub fn merge(&mut self, other: &Self) {
        if other.gamma != self.gamma {
            return;
        }
        for (&index, &count) in &other.counts {
            let slot = self.counts.entry(index).or_default();
            *slot = slot.saturating_add(count);
        }
        self.total = self.total.saturating_add(other.total);
    }

    pub fn count(&self) -> u64 {
        self.total
    }

    /// The `k`-th largest value, `k` in `1..=count()`.
    pub fn kth_largest(&self, k: u64) -> Option<f64> {
        if k == 0 || k > self.total {
            return None;
        }
        let mut seen = 0_u64;
        for (&index, &count) in self.counts.iter().rev() {
            seen += u64::from(count);
            if seen >= k {
                return Some(self.bucket_value(index));
            }
        }
        None
    }

    fn bucket_value(&self, index: i32) -> f64 {
        2.0 * self.gamma.powi(index) / (self.gamma + 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(estimate: f64, exact: f64) -> bool {
        (estimate - exact).abs() <= exact * 0.01
    }

    #[test]
    fn ranks_of_one_to_a_thousand() {
        let mut sketch = QuantileSketch::new(DEFAULT_ALPHA);
        for value in 1..=1_000 {
            sketch.insert(f64::from(value));
        }
        assert_eq!(sketch.count(), 1_000);
        assert!(close(sketch.kth_largest(1).unwrap(), 1_000.0));
        assert!(close(sketch.kth_largest(500).unwrap(), 501.0));
        assert!(close(sketch.kth_largest(1_000).unwrap(), 1.0));
    }

    #[test]
    fn random_sizes_stay_within_the_error() {
        // Log-uniform $1 to $1e9 from a fixed xorshift seed.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut values: Vec<f64> = (0..200_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let unit = (state >> 11) as f64 / (1_u64 << 53) as f64;
                (unit * 9.0 * std::f64::consts::LN_10).exp()
            })
            .collect();
        let mut sketch = QuantileSketch::new(DEFAULT_ALPHA);
        for &value in &values {
            sketch.insert(value);
        }
        values.sort_by(|a, b| b.total_cmp(a));
        for rank in [1, 10, 100, 1_000, 10_000, 100_000] {
            let estimate = sketch.kth_largest(rank).unwrap();
            assert!(close(estimate, values[rank as usize - 1]), "rank {rank}");
        }
    }

    #[test]
    fn merge_equals_one_sketch() {
        let mut left = QuantileSketch::new(DEFAULT_ALPHA);
        let mut right = QuantileSketch::new(DEFAULT_ALPHA);
        let mut whole = QuantileSketch::new(DEFAULT_ALPHA);
        for value in 1..=300 {
            let value = f64::from(value) * 37.5;
            whole.insert(value);
            if value < 5_000.0 {
                left.insert(value);
            } else {
                right.insert(value);
            }
        }
        left.merge(&right);
        assert_eq!(left, whole);
    }

    #[test]
    fn invalid_values_are_ignored() {
        let mut sketch = QuantileSketch::new(DEFAULT_ALPHA);
        sketch.insert(0.0);
        sketch.insert(-5.0);
        sketch.insert(f64::NAN);
        sketch.insert(f64::INFINITY);
        assert_eq!(sketch.count(), 0);
        assert_eq!(sketch.kth_largest(1), None);
    }

    #[test]
    fn rank_bounds_are_none() {
        let mut sketch = QuantileSketch::new(DEFAULT_ALPHA);
        sketch.insert(10.0);
        assert_eq!(sketch.kth_largest(0), None);
        assert_eq!(sketch.kth_largest(2), None);
    }
}
