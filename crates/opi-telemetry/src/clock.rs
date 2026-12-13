use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const TOLERANCE_MS: f64 = 10.0;

struct Clock {
    origin: Instant,
    anchor_ms: Mutex<f64>,
}

/// Return the process telemetry clock in epoch milliseconds, rounded to the
/// microsecond. Recorders and custom adapters can use this clock for span starts.
///
/// Elapsed monotonic time advances the clock. If it differs from the system
/// wall clock by more than 10 ms, the clock follows the wall time again, including
/// backwards adjustments. Measure span durations independently with `Instant`.
pub fn telemetry_now() -> f64 {
    static CLOCK: OnceLock<Clock> = OnceLock::new();
    let clock = CLOCK.get_or_init(|| Clock {
        origin: Instant::now(),
        anchor_ms: Mutex::new(wall_time_ms()),
    });
    let mut anchor = clock.anchor_ms.lock().expect("telemetry clock poisoned");
    let elapsed_ms = clock.origin.elapsed().as_secs_f64() * 1_000.0;
    anchored_ms(&mut anchor, elapsed_ms, wall_time_ms())
}

fn anchored_ms(anchor_ms: &mut f64, elapsed_ms: f64, wall_ms: f64) -> f64 {
    if (*anchor_ms + elapsed_ms - wall_ms).abs() > TOLERANCE_MS {
        *anchor_ms = wall_ms - elapsed_ms;
    }
    round_ms(*anchor_ms + elapsed_ms)
}

pub(crate) fn wall_time_ms() -> f64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_millis() as f64,
        Err(error) => {
            let before = error.duration();
            -(before.as_millis() as f64)
                - f64::from(u8::from(!before.subsec_nanos().is_multiple_of(1_000_000)))
        }
    }
}

pub(crate) fn round_ms(ms: f64) -> f64 {
    let scaled = ms * 1_000.0;
    let lower = scaled.floor();
    let rounded = if scaled - lower >= 0.5 {
        lower + 1.0
    } else {
        lower
    };
    (rounded / 1_000.0).copysign(scaled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_wall_steps_but_retains_spacing_within_the_tolerance() {
        let epoch = 1_700_000_000_000.0;
        let mut anchor = epoch;
        let samples = [
            (1.125, 1.0),
            (2.125, 11.0),
            (3.0, 13.0),
            (4.0, 15.0),
            (7.25, 18.0),
            (8.0, 0.0),
        ];
        let observed =
            samples.map(|(elapsed, wall)| anchored_ms(&mut anchor, elapsed, epoch + wall) - epoch);
        assert_eq!(observed, [1.125, 2.125, 3.0, 15.0, 18.25, 0.0]);

        let parent_start = anchored_ms(&mut anchor, 10.0, epoch + 2.0);
        let child_start = anchored_ms(&mut anchor, 13.0, epoch + 30_002.0);
        assert_eq!(parent_start - epoch, 2.0);
        assert_eq!(child_start - epoch, 30_002.0);
        assert_eq!(round_ms(parent_start + (17.0 - 10.0)) - parent_start, 7.0);
    }
}
