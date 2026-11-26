//! Interval selection from forgetting curves: the first day on which predicted recall falls
//! to the target retention, searched on the reference's day grid and refined with
//! Illinois-style regula falsi; per-button curves are first made non-decreasing in the
//! button order (pool-adjacent-violators), so Again ≤ Hard ≤ Good ≤ Easy.

use crate::features::SECONDS_PER_DAY;
use crate::model::ReviewCurve;

/// Target retention of the S90 stability readout.
pub const S90_TARGET_RETENTION: f32 = 0.9;

const SUB_DAY_SEARCH_POINTS: [f32; 15] = [
    1.0 / SECONDS_PER_DAY as f32,
    1.0 / 1440.0,
    5.0 / 1440.0,
    10.0 / 1440.0,
    20.0 / 1440.0,
    30.0 / 1440.0,
    1.0 / 24.0,
    2.0 / 24.0,
    3.0 / 24.0,
    4.0 / 24.0,
    6.0 / 24.0,
    8.0 / 24.0,
    12.0 / 24.0,
    16.0 / 24.0,
    20.0 / 24.0,
];

fn search_days(max_interval_days: u32) -> Vec<u32> {
    if max_interval_days <= 30 {
        return (1..=max_interval_days).collect();
    }
    let mut days: Vec<u32> = (1..=30).collect();
    let mut day = 45;
    while day < max_interval_days {
        days.push(day);
        day = ((day as f32) * 1.5) as u32;
    }
    days.push(max_interval_days);
    days
}

fn crossing_between(
    low: f32,
    low_margin: f32,
    high: f32,
    high_margin: f32,
    margin: impl Fn(f32) -> f32,
) -> f32 {
    const MAX_STEPS: usize = 64;
    let (mut low, mut low_margin) = (f64::from(low), f64::from(low_margin));
    let (mut high, mut high_margin) = (f64::from(high), f64::from(high_margin));
    let mut last_moved = 0;
    for _ in 0..MAX_STEPS {
        let tolerance = (1.0 / SECONDS_PER_DAY as f64).max(high * 1e-6);
        if high - low <= tolerance || low_margin <= high_margin {
            break;
        }
        let mut day = (low * high_margin - high * low_margin) / (high_margin - low_margin);
        if !(day > low && day < high) {
            day = 0.5 * (low + high);
        }
        let day_margin = f64::from(margin(day as f32));
        if day_margin > 0.0 {
            low = day;
            low_margin = day_margin;
            if last_moved == -1 {
                high_margin *= 0.5;
            }
            last_moved = -1;
        } else {
            high = day;
            high_margin = day_margin;
            if last_moved == 1 {
                low_margin *= 0.5;
            }
            last_moved = 1;
        }
    }
    high as f32
}

fn crossings_on_grid<const N: usize>(
    max_interval_days: u32,
    margins_at: impl Fn(f32) -> [f32; N],
) -> [f32; N] {
    let mut points = Vec::new();
    if margins_at(1.0).iter().any(|m| *m <= 0.0) {
        points.extend(SUB_DAY_SEARCH_POINTS);
    }
    points.extend(search_days(max_interval_days).into_iter().map(|d| d as f32));

    let maximum = max_interval_days as f32;
    let mut crossings: [Option<f32>; N] = [None; N];
    let mut previous: [Option<(f32, f32)>; N] = [None; N];
    let mut at_zero: Option<[f32; N]> = None;
    for point in points {
        let margins = margins_at(point);
        for index in 0..N {
            if crossings[index].is_some() {
                continue;
            }
            let margin = margins[index];
            if margin <= 0.0 {
                let (low, low_margin) = previous[index]
                    .unwrap_or_else(|| (0.0, at_zero.get_or_insert_with(|| margins_at(0.0))[index]));
                let crossing = if low_margin > 0.0 {
                    crossing_between(low, low_margin, point, margin, |d| margins_at(d)[index])
                } else {
                    point
                };
                crossings[index] = Some(crossing.min(maximum));
            }
            previous[index] = Some((point, margin));
        }
        if crossings.iter().all(Option::is_some) {
            break;
        }
    }
    crossings.map(|c| c.unwrap_or(maximum))
}

fn pava_non_decreasing(values: [f32; 4]) -> [f32; 4] {
    #[derive(Clone, Copy)]
    struct Block {
        first: usize,
        last: usize,
        sum: f32,
        count: usize,
    }
    impl Block {
        fn mean(self) -> f32 {
            self.sum / self.count as f32
        }
    }
    let mut blocks = [Block {
        first: 0,
        last: 0,
        sum: 0.0,
        count: 0,
    }; 4];
    let mut len = 0;
    for (index, value) in values.into_iter().enumerate() {
        blocks[len] = Block {
            first: index,
            last: index,
            sum: value,
            count: 1,
        };
        len += 1;
        while len >= 2 {
            let (left, right) = (blocks[len - 2], blocks[len - 1]);
            if left.mean() <= right.mean() {
                break;
            }
            blocks[len - 2] = Block {
                first: left.first,
                last: right.last,
                sum: left.sum + right.sum,
                count: left.count + right.count,
            };
            len -= 1;
        }
    }
    let mut out = [0.0; 4];
    for block in &blocks[..len] {
        out[block.first..=block.last].fill(block.mean());
    }
    out
}

/// Fractional days until `curve` reaches `target_retention` (capped at `max_interval_days`).
pub fn unrounded_interval(curve: &ReviewCurve, target_retention: f32, max_interval_days: u32) -> Option<f32> {
    if !(0.0..=1.0).contains(&target_retention) || max_interval_days < 1 {
        return None;
    }
    let [crossing] = crossings_on_grid(max_interval_days, |days| {
        [curve.predict(days * SECONDS_PER_DAY as f32) - target_retention]
    });
    Some(crossing)
}

/// Whole-day interval (`ceil`, at least 1) for a single curve.
pub fn interval_days(curve: &ReviewCurve, target_retention: f32, max_interval_days: u32) -> Option<u32> {
    unrounded_interval(curve, target_retention, max_interval_days)
        .map(|days| days.ceil().clamp(1.0, max_interval_days as f32) as u32)
}

/// Fractional intervals for the four hypothetical answers (Again..Easy), with the
/// button-order constraint the reference enforces by default.
pub fn answer_intervals(
    curves: [&ReviewCurve; 4],
    target_retention: f32,
    max_interval_days: u32,
) -> Option<[f32; 4]> {
    if !(0.0..=1.0).contains(&target_retention) || max_interval_days < 1 {
        return None;
    }
    Some(crossings_on_grid(max_interval_days, |days| {
        pava_non_decreasing(std::array::from_fn(|i| {
            curves[i].predict(days * SECONDS_PER_DAY as f32) - target_retention
        }))
    }))
}

/// Rounds a fractional answer interval to scheduled days.
pub fn round_interval(days: f32, max_interval_days: u32) -> u32 {
    days.ceil().clamp(1.0, max_interval_days as f32) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn curve(scale_days: f32) -> ReviewCurve {
        ReviewCurve {
            weights: [1.0, 0.0, 0.0],
            scales: [(scale_days * SECONDS_PER_DAY as f32).ln(); 3],
            decays: [0.0; 3],
        }
    }

    #[test]
    fn longer_memory_gives_longer_interval() {
        let short = interval_days(&curve(1.0), 0.9, 36500).unwrap_or(0);
        let long = interval_days(&curve(30.0), 0.9, 36500).unwrap_or(0);
        assert!(short >= 1 && long > short, "{short} vs {long}");
        assert!(interval_days(&curve(1.0), 0.8, 36500).unwrap_or(0) >= short);
        assert_eq!(interval_days(&curve(1e6), 0.9, 30), Some(30));
        assert_eq!(interval_days(&curve(1.0), 1.5, 30), None);
    }

    #[test]
    fn answer_intervals_are_ordered() {
        let curves = [curve(5.0), curve(1.0), curve(10.0), curve(20.0)];
        let refs = [&curves[0], &curves[1], &curves[2], &curves[3]];
        let ivl = answer_intervals(refs, 0.9, 36500).unwrap_or([0.0; 4]);
        assert!(ivl.windows(2).all(|w| w[0] <= w[1]), "{ivl:?}");
    }
}
