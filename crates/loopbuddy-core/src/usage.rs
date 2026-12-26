//! One local-day rollup, shared by the CLI and desktop. Never store request content.
use crate::config::{ConfigStore, write_secret_file};
use crate::error::Result;
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    io::ErrorKind,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};
use tokio::sync::oneshot;
use tracing::warn;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct DailyUsage {
    pub date: String,
    pub requests: u64,
    pub completed: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub known_tokens: u64,
    pub unknown_usage: u64,
    pub incomplete: bool,
    pub last_success_at: Option<String>,
    pub last_error_at: Option<String>,
}

#[derive(Clone, Copy)]
pub(crate) enum Outcome {
    Completed,
    Failed,
    Cancelled,
}

pub(crate) fn token_count(usage: &Value) -> Option<u64> {
    usage["total_tokens"].as_u64().or_else(|| {
        let input = usage["prompt_tokens"]
            .as_u64()
            .or_else(|| usage["input_tokens"].as_u64())?;
        let output = usage["completion_tokens"]
            .as_u64()
            .or_else(|| usage["output_tokens"].as_u64())?;
        input.checked_add(output)
    })
}

impl DailyUsage {
    fn add(&mut self, outcome: Outcome, tokens: Option<u64>) {
        let now = Local::now();
        let date = now.date_naive().to_string();
        if self.date != date {
            *self = Self {
                date,
                ..Self::default()
            };
        }
        self.requests = self.requests.saturating_add(1);
        match outcome {
            Outcome::Completed => {
                self.completed = self.completed.saturating_add(1);
                self.last_success_at = Some(now.to_rfc3339());
            }
            Outcome::Failed => {
                self.failed = self.failed.saturating_add(1);
                self.last_error_at = Some(now.to_rfc3339());
            }
            Outcome::Cancelled => self.cancelled = self.cancelled.saturating_add(1),
        }
        if let Some(tokens) = tokens {
            self.known_tokens = self.known_tokens.saturating_add(tokens);
        } else {
            self.unknown_usage = self.unknown_usage.saturating_add(1);
        }
    }

    fn merge(&mut self, newer: Self) {
        self.requests = self.requests.saturating_add(newer.requests);
        self.completed = self.completed.saturating_add(newer.completed);
        self.failed = self.failed.saturating_add(newer.failed);
        self.cancelled = self.cancelled.saturating_add(newer.cancelled);
        self.known_tokens = self.known_tokens.saturating_add(newer.known_tokens);
        self.unknown_usage = self.unknown_usage.saturating_add(newer.unknown_usage);
        set_latest(&mut self.last_success_at, newer.last_success_at);
        set_latest(&mut self.last_error_at, newer.last_error_at);
    }
}

// Only a wake-up signal is queued. If the writer is busy, requests continue to
// accumulate in a fixed-size daily delta. Never lock the delta during disk I/O.
#[derive(Clone)]
pub(crate) struct UsageWriter {
    pending: Arc<Mutex<DailyUsage>>,
    wake: mpsc::SyncSender<()>,
}

impl UsageWriter {
    pub(crate) fn start(store: ConfigStore) -> (Self, oneshot::Receiver<()>) {
        let (wake, rx) = mpsc::sync_channel(1);
        let (closed, drained) = oneshot::channel();
        let pending = Arc::new(Mutex::new(DailyUsage::default()));
        let batch = pending.clone();
        let target = store.clone();
        let worker = thread::Builder::new()
            .name("loopbuddy-usage".into())
            .spawn(move || {
                while rx.recv().is_ok() {
                    if target.flush_pending(&batch).is_err() {
                        target.mark_incomplete();
                    }
                }
                let _ = closed.send(());
            });
        if worker.is_err() {
            store.mark_incomplete();
        }
        (Self { pending, wake }, drained)
    }

    pub(crate) fn submit(&self, outcome: Outcome, tokens: Option<u64>) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .add(outcome, tokens);
        // A full channel already contains a wake-up for this delta.
        if let Err(mpsc::TrySendError::Disconnected(_)) = self.wake.try_send(()) {
            warn!("daily usage writer unavailable");
        }
    }
}

impl ConfigStore {
    fn daily_for(&self, date: &str) -> Result<DailyUsage> {
        match fs::read(self.dir().join("usage.json")) {
            Ok(bytes) => {
                let totals: DailyUsage = serde_json::from_slice(&bytes)?;
                if totals.date == date {
                    return Ok(totals);
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(DailyUsage {
            date: date.to_owned(),
            ..Default::default()
        })
    }

    pub fn usage(&self) -> Result<DailyUsage> {
        let mut day = self.daily_for(&Local::now().date_naive().to_string())?;
        day.incomplete |= match fs::read_to_string(self.dir().join("usage-incomplete")) {
            Ok(marker) => {
                let text = marker.trim();
                text == day.date || text.parse::<chrono::NaiveDate>().is_err()
            }
            Err(e) => e.kind() != ErrorKind::NotFound,
        };
        Ok(day)
    }

    fn mark_incomplete(&self) {
        warn!("could not persist daily usage, statistics may be incomplete");
        let date = Local::now().date_naive().to_string();
        if write_secret_file(&self.dir().join("usage-incomplete"), date.as_bytes()).is_err() {
            warn!("could not write incomplete usage marker");
        }
    }

    fn usage_lock(&self) -> Result<fs::File> {
        // Lock a stable sidecar: the summary itself is replaced atomically.
        let lock = fs::File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .open(self.dir().join("usage.lock"))?;
        // Stay within the server's three-second shutdown budget. Poll less
        // often while another process is syncing a slow filesystem.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut delay = Duration::from_millis(2);
        loop {
            match lock.try_lock() {
                Ok(()) => return Ok(lock),
                Err(fs::TryLockError::WouldBlock) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(std::io::Error::from(ErrorKind::WouldBlock).into());
                    }
                    thread::sleep(delay.min(remaining));
                    delay = (delay * 2).min(Duration::from_millis(16));
                }
                Err(err) => return Err(std::io::Error::from(err).into()),
            }
        }
    }

    fn flush_pending(&self, pending: &Mutex<DailyUsage>) -> Result<()> {
        // A wake-up may already have been covered by the previous flush.
        if pending.lock().unwrap_or_else(|e| e.into_inner()).requests == 0 {
            return Ok(());
        }
        // Collect arrivals during lock contention in the same flush. Never
        // hold the in-memory mutex while waiting for the file or writing it.
        let lock = self.usage_lock();
        let delta = std::mem::take(&mut *pending.lock().unwrap_or_else(|e| e.into_inner()));
        // A persistent failure marks this whole batch incomplete once, rather
        // than starting a second lock wait for events queued during shutdown.
        let _lock = lock?;
        // A batch queued before midnight cannot replace the next day's data.
        if delta.date != Local::now().date_naive().to_string() {
            return Ok(());
        }
        let mut day = self.daily_for(&delta.date)?;
        day.merge(delta);
        write_secret_file(&self.dir().join("usage.json"), &serde_json::to_vec(&day)?)
    }

    #[cfg(test)]
    fn record(&self, outcome: Outcome, usage: Option<&Value>) -> Result<()> {
        let mut delta = DailyUsage::default();
        delta.add(outcome, usage.and_then(token_count));
        self.flush_pending(&Mutex::new(delta))
    }
}

fn set_latest(slot: &mut Option<String>, newer: Option<String>) {
    // Different listeners can finish persisting events in a different order.
    let parse = |s: &String| DateTime::parse_from_rfc3339(s).ok();
    if newer.as_ref().and_then(parse) > slot.as_ref().and_then(parse) {
        *slot = newer;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn concurrent_counts_are_shared_and_unknown_is_not_zero() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::with_dir(dir.path());
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    store
                        .record(
                            Outcome::Completed,
                            Some(
                                &json!({"prompt_tokens":5,"completion_tokens":2,"other":"private"}),
                            ),
                        )
                        .unwrap()
                });
            }
        });
        store.record(Outcome::Failed, None).unwrap();
        store.record(Outcome::Cancelled, None).unwrap();
        store
            .record(Outcome::Completed, Some(&json!({"total_tokens":0})))
            .unwrap();
        let day = store.usage().unwrap();
        assert_eq!(
            (day.requests, day.completed, day.failed, day.cancelled),
            (11, 9, 1, 1)
        );
        assert_eq!((day.known_tokens, day.unknown_usage), (56, 2));
        assert!(day.last_success_at.is_some());
        assert_eq!(store.daily_for("2100-12-31").unwrap().requests, 0);
        assert!(
            !fs::read_to_string(dir.path().join("usage.json"))
                .unwrap()
                .contains("private")
        );
    }

    #[tokio::test]
    async fn temporary_lock_and_busy_writer_keep_every_pending_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::with_dir(dir.path());
        let lock = fs::File::create(dir.path().join("usage.lock")).unwrap();
        lock.lock().unwrap();
        let (writer, drained) = UsageWriter::start(store.clone());
        writer.submit(Outcome::Completed, Some(7));
        // A busy desktop or CLI can hold the shared lock for over a second.
        tokio::time::sleep(Duration::from_millis(1250)).await;
        for _ in 0..2048 {
            writer.submit(Outcome::Failed, Some(2));
        }
        drop(writer);
        drop(lock);
        tokio::time::timeout(Duration::from_secs(3), drained)
            .await
            .unwrap()
            .unwrap();
        let day = store.usage().unwrap();
        assert_eq!(
            (day.requests, day.completed, day.failed, day.known_tokens),
            (2049, 1, 2048, 4103)
        );
        assert!(!day.incomplete);
    }

    #[tokio::test]
    async fn persistent_lock_is_bounded_and_flags_the_day_even_after_later_success() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::with_dir(dir.path());
        let lock = fs::File::create(dir.path().join("usage.lock")).unwrap();
        lock.lock().unwrap();
        let (writer, drained) = UsageWriter::start(store.clone());
        writer.submit(Outcome::Completed, Some(10));
        tokio::time::sleep(Duration::from_millis(150)).await;
        writer.submit(Outcome::Completed, Some(20));
        drop(writer);
        tokio::time::timeout(Duration::from_secs(3), drained)
            .await
            .unwrap()
            .unwrap();
        drop(lock);
        store.record(Outcome::Failed, None).unwrap();
        let day = store.usage().unwrap();
        assert_eq!(day.requests, 1);
        assert!(day.incomplete);

        let marker = dir.path().join("usage-incomplete");
        fs::write(&marker, "2000-01-01").unwrap();
        assert!(!store.usage().unwrap().incomplete);
        fs::write(&marker, "bad date").unwrap();
        assert!(store.usage().unwrap().incomplete);
        fs::remove_file(&marker).unwrap();
        fs::create_dir(&marker).unwrap();
        assert!(store.usage().unwrap().incomplete);
    }
}
