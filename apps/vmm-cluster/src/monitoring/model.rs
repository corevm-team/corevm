//! Pure functions over ascending, distinct UTC samples. No interpolation.
use serde::{Deserialize, Serialize};
pub(super) const MIN: usize = 12;
pub(super) const WINDOW: usize = 36;
pub(super) const STALE: i64 = 30;
// Ten-second heartbeats with five seconds of scheduling tolerance.
pub(super) const TWO_MISSED: i64 = 25;
pub(super) type Point = (i64, f64);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Baseline {
    median: f64,
    mad: f64,
    lower: f64,
    upper: f64,
}
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Forecast {
    limit: f64,
    slope_per_hour: f64,
    pub lead_s: i64,
    earliest_s: i64,
    latest_s: Option<i64>,
    method: String,
}
#[derive(Default, Debug, Serialize, Deserialize)]
pub(super) struct Analysis {
    pub hold: usize,
    pub baseline: Option<Baseline>,
    pub forecast: Option<Forecast>,
    pub status: String,
    pub samples: usize,
    pub missing: i64,
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_unstable_by(f64::total_cmp);
    (v[v.len() / 2] + v[(v.len() - 1) / 2]) / 2.
}

fn forecast(points: &[Point]) -> Option<Forecast> {
    let &(now, last) = points.last()?;
    if last >= 100. {
        return None;
    }
    let mut slopes = Vec::new();
    for (i, &(t, y)) in points.iter().enumerate() {
        for &(u, z) in &points[..i] {
            slopes.push((y - z) / (t - u) as f64);
        }
    }
    let slope = median(&mut slopes);
    let slow = slopes[slopes.len() / 4];
    let fast = slopes[3 * slopes.len() / 4];
    if slow <= 0. {
        return None;
    }
    // Estimate current level robustly. A single terminal spike must not advance ETA.
    let mut levels: Vec<_> = points
        .iter()
        .map(|&(t, y)| y + slope * (now - t) as f64)
        .collect();
    let headroom = 100. - median(&mut levels);
    let eta = headroom / slope;
    if !(0.0..=86400.).contains(&eta) || eta == 0. {
        return None;
    }
    let upper = (headroom / slow).ceil();
    Some(Forecast {
        limit: 100.,
        slope_per_hour: slope * 3600.,
        lead_s: eta.ceil() as i64,
        earliest_s: (headroom / fast).ceil() as i64,
        latest_s: (upper <= 86400.).then_some(upper as i64),
        method: "Theil-Sen, pairwise slope quartiles".into(),
    })
}

pub(super) fn analyze(all: &[Point], capacity: bool, frozen: Option<Baseline>) -> Analysis {
    let start = all
        .windows(2)
        .rposition(|w| {
            let gap = w[1].0 - w[0].0;
            gap > STALE || (capacity && gap >= TWO_MISSED)
        })
        .map_or(0, |i| i + 1);
    let p = &all[start..];
    let missing = all
        .windows(2)
        .map(|w| ((w[1].0 - w[0].0 + 5) / 10 - 1).max(0))
        .sum();
    let mut a = Analysis {
        samples: p.len(),
        missing,
        status: "warming".into(),
        ..Default::default()
    };
    if !capacity {
        a.status = "normal".into();
        return a;
    }
    // A burst after reconnect cannot prove recovery in less time than
    // the minimum observation span required to make a prediction.
    if p.len() < MIN || p[p.len() - 1].0 - p[0].0 < 110 {
        a.baseline = frozen;
        return a;
    }
    let mut prior: Vec<_> = p[..p.len() - 1].iter().map(|p| p.1).collect();
    let b = frozen.unwrap_or_else(|| {
        let center = median(&mut prior);
        for v in &mut prior {
            *v = (*v - center).abs()
        }
        let mad = median(&mut prior);
        let radius = (4.5 * 1.4826 * mad).max(3.);
        Baseline {
            median: center,
            mad,
            lower: center - radius,
            upper: center + radius,
        }
    });
    let last = p.last().unwrap().1;
    let out = last < b.lower || last > b.upper || last >= 100.;
    a.baseline = Some(b);
    if !out {
        a.forecast = forecast(p)
    }
    a.status = if out {
        "anomaly"
    } else if a.forecast.as_ref().is_some_and(|f| f.lead_s <= 3600) {
        "forecast"
    } else {
        "normal"
    }
    .into();

    a
}
