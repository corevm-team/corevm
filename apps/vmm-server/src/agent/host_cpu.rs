//! Aggregate Linux CPU time for the host heartbeat. No sleeps on the request path.
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
struct Counters([u64; 8]);

impl Counters {
    fn parse(line: &str) -> Option<Self> {
        let mut fields = line.split_whitespace();
        if fields.next()? != "cpu" {
            return None;
        }
        // user, nice, system, idle, iowait, irq, softirq, steal.
        // guest and guest_nice are already included in user and nice.
        let mut ticks = [0; 8];
        for field in &mut ticks {
            *field = fields.next()?.parse().ok()?;
        }
        Some(Self(ticks))
    }

    fn usage_since(self, previous: Self) -> Option<f32> {
        let mut total = 0u128;
        let mut busy = 0u128;
        for (i, (new, old)) in self.0.into_iter().zip(previous.0).enumerate() {
            let elapsed = u128::from(new.checked_sub(old)?);
            total += elapsed;
            if i != 3 && i != 4 {
                busy += elapsed;
            }
        }
        (total != 0).then(|| (100.0 * busy as f64 / total as f64) as f32)
    }
}

#[derive(Default)]
struct Sampler {
    last: Option<(Instant, Counters)>,
    recent: Option<f32>,
}

impl Sampler {
    fn observe(&mut self, now: Instant, read: impl FnOnce() -> Option<Counters>) -> Option<f32> {
        // Several clients may poll the same server. Keep one measurement window.
        if self
            .last
            .is_some_and(|(t, _)| now.duration_since(t) < Duration::from_secs(1))
        {
            return self.recent;
        }
        let current = read();
        self.recent = self.last.and_then(|(t, previous)| {
            if now.duration_since(t) > Duration::from_secs(30) {
                return None;
            }
            current?.usage_since(previous)
        });
        self.last = current.map(|counts| (now, counts));
        self.recent
    }
}

pub(super) fn usage() -> Option<f32> {
    use std::io::{BufRead, BufReader};
    static SAMPLER: Mutex<Sampler> = Mutex::new(Sampler {
        last: None,
        recent: None,
    });
    SAMPLER.lock().ok()?.observe(Instant::now(), || {
        let mut line = String::new();
        BufReader::new(std::fs::File::open("/proc/stat").ok()?)
            .read_line(&mut line)
            .ok()?;
        Counters::parse(&line)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_excludes_idle_wait_and_avoids_double_counting_guests() {
        let a = Counters::parse("cpu  10 2 3 4 5 6 7 8 9 2").unwrap();
        let b = Counters::parse("cpu  12 3 4 9 6 6 7 8 11 3").unwrap();
        assert_eq!(b.usage_since(a), Some(40.0));
        assert_eq!(a.usage_since(b), None);
        assert_eq!(a.usage_since(a), None);
        for bad in ["cpu0 1 2 3 4 5 6 7 8", "cpu 1 2", "cpu 1 x 3 4 5 6 7 8"] {
            assert!(Counters::parse(bad).is_none());
        }
    }

    #[test]
    fn no_invented_load_on_start_reset_read_error_or_long_gap() {
        let t = Instant::now();
        let mut s = Sampler::default();
        let mut sample = |seconds, ticks: Option<[u64; 8]>| {
            s.observe(t + Duration::from_secs(seconds), || ticks.map(Counters))
        };
        assert_eq!(sample(0, Some([0; 8])), None);
        assert_eq!(sample(10, Some([1; 8])), Some(75.0));
        assert_eq!(sample(10, None), Some(75.0));
        assert_eq!(sample(20, Some([0; 8])), None);
        assert_eq!(sample(30, Some([0, 0, 0, 50, 0, 0, 0, 0])), Some(0.0));
        assert_eq!(sample(40, None), None);
        assert_eq!(sample(50, Some([0; 8])), None);
        assert_eq!(sample(90, Some([1; 8])), None);
        assert_eq!(sample(100, Some([2; 8])), Some(75.0));
    }
}
