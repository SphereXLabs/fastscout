use std::collections::HashMap;
use std::time::Duration;

use reqwest::Url;
use tokio::sync::Mutex;
use tokio::time::Instant;

/// Spaces out requests to the same host.
pub struct HostLimiter {
    delay: Duration,
    next_slot: Mutex<HashMap<String, Instant>>,
}

impl HostLimiter {
    pub fn new(delay: Duration) -> Self {
        Self {
            delay,
            next_slot: Mutex::default(),
        }
    }

    pub async fn wait(&self, url: &Url) {
        if self.delay.is_zero() {
            return;
        }
        let host = url.host_str().unwrap_or_default().to_string();
        let slot = {
            let mut next_slot = self.next_slot.lock().await;
            let next = next_slot.entry(host).or_insert_with(Instant::now);
            let slot = (*next).max(Instant::now());
            *next = slot + self.delay;
            slot
        };
        tokio::time::sleep_until(slot).await;
    }
}
