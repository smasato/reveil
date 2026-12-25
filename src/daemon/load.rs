//! How busy this machine is, for choosing where a run executes.

use crate::model::delegation::Load;
use std::time::{Duration, Instant};
use sysinfo::{MemoryRefreshKind, System};

const SAMPLE_EVERY: Duration = Duration::from_secs(5);
/// CPU use swings within seconds, while a run stays where it was placed for
/// minutes: follow it over about a minute.
const SMOOTHING: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Meter {
    system: Option<System>,
    sampled: Option<Instant>,
    /// `None` until two samples exist: CPU use is the change between them.
    pub current: Option<Load>,
}

impl Meter {
    /// Take a sample when one is due.
    pub fn sample(&mut self) {
        let since = self.sampled.map(|at| at.elapsed());
        if since.is_some_and(|since| since < SAMPLE_EVERY) {
            return;
        }
        self.sampled = Some(Instant::now());
        if self.system.is_none() {
            self.system = System::new()
                .inspect_err(|error| tracing::warn!(%error, "cannot read this machine's load"))
                .ok();
        }
        let Some(system) = &mut self.system else {
            return;
        };
        system.refresh_cpu_usage();
        system.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
        let Some(since) = since else {
            return;
        };
        let now = Load {
            cpu: f64::from(system.global_cpu_usage()),
            memory: system.used_memory() as f64 / system.total_memory() as f64 * 100.,
        };
        if now.cpu.is_finite() && now.memory.is_finite() {
            self.current = Some(smooth(self.current, now, since));
        }
    }
}

/// Memory changes slowly enough to be taken as it is.
fn smooth(before: Option<Load>, now: Load, since: Duration) -> Load {
    let Some(before) = before else {
        return now;
    };
    let weight = 1. - (-since.as_secs_f64() / SMOOTHING.as_secs_f64()).exp();
    Load {
        cpu: before.cpu + (now.cpu - before.cpu) * weight,
        memory: now.memory,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_burst_counts_less_than_lasting_work() {
        let idle = Load {
            cpu: 0.,
            memory: 40.,
        };
        let busy = Load {
            cpu: 100.,
            memory: 70.,
        };
        assert_eq!(smooth(None, busy, SAMPLE_EVERY), busy);
        let burst = smooth(Some(idle), busy, SAMPLE_EVERY);
        assert!(burst.cpu < 10., "{burst:?}");
        assert_eq!(burst.memory, 70.);
        let lasting = (0..24).fold(idle, |load, _| smooth(Some(load), busy, SAMPLE_EVERY));
        assert!(lasting.cpu > 80., "{lasting:?}");
    }

    #[test]
    fn this_machine_reports_percentages_from_the_second_sample() {
        let mut meter = Meter::default();
        meter.sample();
        assert_eq!(meter.current, None);
        std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
        meter.sampled = Instant::now().checked_sub(SAMPLE_EVERY);
        meter.sample();
        let load = meter.current.unwrap();
        assert!((0. ..=100.).contains(&load.cpu), "{load:?}");
        assert!(load.memory > 0. && load.memory <= 100., "{load:?}");
    }
}
