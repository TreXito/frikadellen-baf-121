use parking_lot::RwLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;

const MAX_ERROR_SECONDS: f64 = 0.005;
const MAX_STEP: Duration = Duration::from_millis(2);
const REFRESH_INTERVAL: Duration = Duration::from_secs(30);
// Allow the next probe to complete before expiring the previous reading.
const MAX_SAMPLE_AGE: Duration = REFRESH_INTERVAL.saturating_add(Duration::from_secs(1));
static SAMPLE: RwLock<Option<Reading>> = RwLock::new(None);

#[derive(Clone, Copy, Debug)]
pub(super) struct Reading {
    pub wall: SystemTime,
    pub monotonic: Instant,
}

impl Reading {
    pub fn now() -> Self {
        Self {
            wall: SystemTime::now(),
            monotonic: Instant::now(),
        }
    }

    pub fn consistent_with(self, before: Self) -> bool {
        let Some(elapsed) = self.monotonic.checked_duration_since(before.monotonic) else {
            return false;
        };
        self.wall
            .duration_since(before.wall)
            .is_ok_and(|delta| delta.abs_diff(elapsed) <= MAX_STEP)
    }

    pub fn verified(self, sample: Option<Self>) -> bool {
        sample.is_some_and(|s| {
            self.consistent_with(s) && self.monotonic.duration_since(s.monotonic) < MAX_SAMPLE_AGE
        })
    }
}

pub(super) fn sample() -> Option<Reading> {
    *SAMPLE.read()
}

async fn probe() -> Option<Reading> {
    let before = Reading::now();
    let output = tokio::time::timeout(
        Duration::from_millis(250),
        tokio::process::Command::new("chronyc")
            .args(["-n", "-c", "tracking"])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    let now = Reading::now();
    let report = std::str::from_utf8(&output.stdout).ok()?;
    (output.status.success()
        && now.consistent_with(before)
        && tracking_is_healthy(report, now.wall))
    .then_some(now)
}

pub(super) fn start() {
    static START: std::sync::Once = std::sync::Once::new();
    START.call_once(|| {
        tokio::spawn(async {
            let mut last_status = None;
            let mut refresh = tokio::time::interval(REFRESH_INTERVAL);
            refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                refresh.tick().await;
                let reading = probe().await;
                *SAMPLE.write() = reading;
                let healthy = reading.is_some();
                if last_status != Some(healthy) {
                    if healthy {
                        tracing::info!("[AH] Bed skip: Chrony clock check passed");
                    } else {
                        tracing::warn!("[AH] Bed skip paused: cannot verify clock error within 5 ms. Check chronyc tracking. Using normal bed timing.");
                    }
                    last_status = Some(healthy);
                }
            }
        });
    });
}

/// Accept only a recent external Chrony reference with a small error bound.
fn tracking_is_healthy(report: &str, now: SystemTime) -> bool {
    let fields: Vec<_> = report.trim().split(',').map(str::trim).collect();
    if fields.len() != 14 {
        return false;
    }
    let reference = fields[0];
    let Ok(reference_id) = u32::from_str_radix(reference, 16) else {
        return false;
    };
    let Ok(stratum) = fields[2].parse::<u8>() else {
        return false;
    };
    if reference.len() != 8
        || fields[1].is_empty()
        || reference_id == 0
        || reference_id == 0x7f7f0101
        || !(1..=15).contains(&stratum)
        || !matches!(fields[13], "Normal" | "Insert second" | "Delete second")
    {
        return false;
    }
    let parse = |i: usize| fields[i].parse::<f64>().ok().filter(|n| n.is_finite());
    let (Some(reference_time), Some(offset), Some(delay), Some(dispersion), Some(interval)) =
        (parse(3), parse(4), parse(10), parse(11), parse(12))
    else {
        return false;
    };
    let Ok(now) = now.duration_since(UNIX_EPOCH) else {
        return false;
    };
    let age = now.as_secs_f64() - reference_time;
    reference_time > 0.0
        && interval > 0.0
        && delay >= 0.0
        && dispersion >= 0.0
        && age >= 0.0
        && age <= (interval * 2.0).clamp(2.0, 3600.0)
        && offset.abs() + dispersion + delay / 2.0 <= MAX_ERROR_SECONDS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_tracking_report() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000);
        let healthy = "CB00710F,203.0.113.15,2,990,0.001,0,0,0,0,0,0.004,0.001,10,Normal";
        assert!(tracking_is_healthy(healthy, now));
        let captured = "B97DBE7B,185.125.190.123,3,1797206111.081039403,0.000066875,-0.000144889,0.000196414,-37.070,-0.002,0.043,0.020296397,0.001430419,1034.3,Normal";
        let sampled = UNIX_EPOCH + Duration::from_secs(1797206120);
        assert!(!tracking_is_healthy(captured, sampled));
        assert!(tracking_is_healthy(
            &captured.replace("0.020296397", "0.002"),
            sampled
        ));
        for bad in [
            "",
            "CB00710F,203.0.113.15,2,990,NaN,0,0,0,0,0,0.004,0.001,10,Normal",
            "CB00710F,203.0.113.15,2,990,0.003,0,0,0,0,0,0.004,0.001,10,Normal",
            "7F7F0101,127.127.1.1,2,990,0.001,0,0,0,0,0,0.004,0.001,10,Normal",
            "CB00710F,203.0.113.15,2,900,0.001,0,0,0,0,0,0.004,0.001,10,Normal",
            "CB00710F,203.0.113.15,2,990,0.001,0,0,0,0,0,0.004,0.001,10,Not synchronised",
        ] {
            assert!(!tracking_is_healthy(bad, now), "{bad}");
        }
    }
}
