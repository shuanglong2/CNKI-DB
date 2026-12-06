use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::error::{Error, Result};

struct Throttle {
    last: Option<Instant>,
}

static THROTTLE: Mutex<Throttle> = Mutex::new(Throttle { last: None });
static PDF_AT: Mutex<Option<Instant>> = Mutex::new(None);

fn jitter_ms(span: u64) -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    nanos % span.max(1)
}

pub async fn wait_turn() {
    if crate::lane::current().is_some() {
        crate::lane::pace_http().await;
        return;
    }
    let delay = {
        let mut gate = THROTTLE.lock().unwrap_or_else(|err| err.into_inner());
        let gap = Duration::from_millis(1200 + jitter_ms(900));
        let wait = gate.last.and_then(|last| {
            let earliest = last + gap;
            earliest.checked_duration_since(Instant::now())
        });
        gate.last = Some(Instant::now() + wait.unwrap_or_default());
        wait
    };
    if let Some(delay) = delay {
        tokio::time::sleep(delay).await;
    }
}

pub async fn wait_pdf() {
    if crate::lane::current().is_some() {
        crate::lane::pace_pdf().await;
        return;
    }
    let delay = {
        let mut gate = PDF_AT.lock().unwrap_or_else(|err| err.into_inner());
        let gap = Duration::from_millis(11000 + jitter_ms(3000));
        let wait = gate.and_then(|last| {
            let earliest = last + gap;
            earliest.checked_duration_since(Instant::now())
        });
        *gate = Some(Instant::now() + wait.unwrap_or_default());
        wait
    };
    if let Some(delay) = delay {
        tokio::time::sleep(delay).await;
    }
}

pub async fn with_retry<T, F, Fut>(attempts: u32, mut op: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let attempts = attempts.max(1);
    let mut last = Error::msg("重试失败");
    for i in 0..attempts {
        match op().await {
            Ok(value) => return Ok(value),
            Err(err) => {
                if matches!(err, Error::CookieExpired | Error::Blocked) {
                    return Err(err);
                }
                last = err;
                if i + 1 < attempts {
                    let backoff =
                        Duration::from_secs(1 << i) + Duration::from_millis(jitter_ms(500));
                    tokio::time::sleep(backoff).await;
                }
            }
        }
    }
    Err(last)
}
