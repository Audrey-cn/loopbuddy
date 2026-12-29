//! Seven local-day rollups, shared by the CLI and desktop. Never store request content.
use crate::config::{ConfigStore, write_secret_file};
use crate::error::Result;
use chrono::{DateTime, Days, Local, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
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

#[derive(Serialize)]
pub struct UsageDay {
    pub date: String,
    pub requests: Option<u64>,
    pub known_tokens: Option<u64>,
    pub unknown_usage: Option<u64>,
    pub incomplete: bool,
}

// Keep the latest day's fields at the top level for previous clients.
#[derive(Default, Serialize, Deserialize)]
struct UsageFile {
    #[serde(flatten)]
    latest: DailyUsage,
    #[serde(default)]
    history: BTreeMap<NaiveDate, Totals>,
}

#[derive(Default, Serialize, Deserialize)]
struct Totals {
    requests: u64,
    known_tokens: u64,
    unknown_usage: u64,
    incomplete: bool,
}

impl Totals {
    fn merge(&mut self, day: &DailyUsage) {
        self.requests = self.requests.saturating_add(day.requests);
        self.known_tokens = self.known_tokens.saturating_add(day.known_tokens);
        self.unknown_usage = self.unknown_usage.saturating_add(day.unknown_usage);
        self.incomplete |= day.incomplete;
    }
}

impl UsageFile {
    fn roll_forward(&mut self, today: NaiveDate) {
        if self.latest.date != today.to_string() {
            if let Ok(date) = self.latest.date.parse() {
                self.history.entry(date).or_default().merge(&self.latest);
            }
            self.latest = DailyUsage {
                date: today.to_string(),
                ..Default::default()
            };
        }
        self.history
            .retain(|date, _| (1..=6).contains(&(today - *date).num_days()));
    }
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
    fn add(&mut self, now: DateTime<Local>, outcome: Outcome, tokens: Option<u64>) {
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
// accumulate in a bounded set of daily deltas. Never lock the delta during disk I/O.
#[derive(Clone)]
pub(crate) struct UsageWriter {
    pending: Arc<Mutex<BTreeMap<NaiveDate, DailyUsage>>>,
    wake: mpsc::SyncSender<()>,
}

impl UsageWriter {
    pub(crate) fn start(store: ConfigStore) -> (Self, oneshot::Receiver<()>) {
        let (wake, rx) = mpsc::sync_channel(1);
        let (closed, drained) = oneshot::channel();
        let pending = Arc::new(Mutex::new(BTreeMap::new()));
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
        {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            let now = Local::now();
            let date = now.date_naive();
            pending.retain(|day, _| (0..=6).contains(&(date - *day).num_days()));
            pending.entry(date).or_default().add(now, outcome, tokens);
        }
        // A full channel already contains a wake-up for this delta.
        if let Err(mpsc::TrySendError::Disconnected(_)) = self.wake.try_send(()) {
            warn!("daily usage writer unavailable");
        }
    }
}

impl ConfigStore {
    fn usage_file(&self) -> Result<UsageFile> {
        match fs::read(self.dir().join("usage.json")) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(UsageFile::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn incomplete_marker(&self) -> Option<String> {
        match fs::read_to_string(self.dir().join("usage-incomplete")) {
            Ok(marker) => Some(marker.trim().to_owned()),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(_) => Some(String::new()),
        }
    }

    pub fn usage(&self) -> Result<DailyUsage> {
        let mut file = self.usage_file()?;
        file.roll_forward(Local::now().date_naive());
        file.latest.incomplete |= self.incomplete_marker().is_some_and(|marker| {
            marker == file.latest.date || marker.parse::<NaiveDate>().is_err()
        });
        Ok(file.latest)
    }

    pub fn usage_history(&self) -> Result<Vec<UsageDay>> {
        let mut file = self.usage_file()?;
        let today = Local::now().date_naive();
        file.roll_forward(today);
        let marker = self
            .incomplete_marker()
            .map(|m| m.parse::<NaiveDate>().unwrap_or(today));
        if file.latest.requests > 0 {
            file.history.entry(today).or_default().merge(&file.latest);
        }
        Ok((0..7)
            .rev()
            .map(|offset| {
                let date = today - Days::new(offset);
                let totals = file.history.get(&date);
                UsageDay {
                    date: date.to_string(),
                    requests: totals.map(|t| t.requests),
                    known_tokens: totals.map(|t| t.known_tokens),
                    unknown_usage: totals.map(|t| t.unknown_usage),
                    incomplete: totals.is_some_and(|t| t.incomplete) || marker == Some(date),
                }
            })
            .collect())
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

    fn flush_pending(&self, pending: &Mutex<BTreeMap<NaiveDate, DailyUsage>>) -> Result<()> {
        // A wake-up may already have been covered by the previous flush.
        if pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
            return Ok(());
        }
        // Collect arrivals during lock contention in the same flush. Never
        // hold the in-memory mutex while waiting for the file or writing it.
        let lock = self.usage_lock();
        let delta = std::mem::take(&mut *pending.lock().unwrap_or_else(|e| e.into_inner()));
        // A persistent failure marks this whole batch incomplete once, rather
        // than starting a second lock wait for events queued during shutdown.
        let _lock = lock?;
        let today = Local::now().date_naive();
        let mut file = self.usage_file()?;
        file.roll_forward(today);
        for (date, day) in delta {
            if date == today {
                file.latest.merge(day);
            } else if (1..=6).contains(&(today - date).num_days()) {
                file.history.entry(date).or_default().merge(&day);
            }
        }
        if let Some(date) = self.incomplete_marker().and_then(|m| m.parse().ok())
            && let Some(day) = file.history.get_mut(&date)
        {
            day.incomplete = true;
        }
        write_secret_file(&self.dir().join("usage.json"), &serde_json::to_vec(&file)?)
    }

    #[cfg(test)]
    fn record(&self, outcome: Outcome, usage: Option<&Value>) -> Result<()> {
        let mut delta = DailyUsage::default();
        let now = Local::now();
        delta.add(now, outcome, usage.and_then(token_count));
        self.flush_pending(&Mutex::new(BTreeMap::from([(now.date_naive(), delta)])))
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
        assert_eq!(store.usage_history().unwrap()[6].requests, Some(11));
        assert!(
            !fs::read_to_string(dir.path().join("usage.json"))
                .unwrap()
                .contains("private")
        );
    }

    #[test]
    fn history_rolls_legacy_data_forward_and_merges_late_batches() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::with_dir(dir.path());
        let today = Local::now().date_naive();
        let yesterday = today - Days::new(1);
        let path = dir.path().join("usage.json");
        fs::write(
            &path,
            json!({
                "date": yesterday, "requests": 1, "known_tokens": 9,
                "last_success_at": "private", "model": "private"
            })
            .to_string(),
        )
        .unwrap();
        fs::write(dir.path().join("usage-incomplete"), yesterday.to_string()).unwrap();
        let rows = store.usage_history().unwrap();
        assert_eq!(rows.len(), 7);
        assert_eq!(rows[0].date, (today - Days::new(6)).to_string());
        assert_eq!(rows[5].known_tokens, Some(9));
        assert_eq!(rows[6].requests, None);
        let late = DailyUsage {
            requests: 1,
            unknown_usage: 1,
            ..Default::default()
        };
        store
            .flush_pending(&Mutex::new(BTreeMap::from([(yesterday, late)])))
            .unwrap();
        store
            .record(Outcome::Completed, Some(&json!({"total_tokens":0})))
            .unwrap();
        let rows = store.usage_history().unwrap();
        assert_eq!(rows[5].requests, Some(2));
        assert_eq!(rows[5].unknown_usage, Some(1));
        assert!(rows[5].incomplete);
        assert_eq!(rows[6].known_tokens, Some(0));
        let bytes = fs::read_to_string(path).unwrap();
        assert!(!bytes.contains("private"));
        let old: DailyUsage = serde_json::from_str(&bytes).unwrap();
        assert_eq!(old.requests, 1);
        let mut file = store.usage_file().unwrap();
        file.roll_forward(today + Days::new(7));
        assert!(file.history.is_empty());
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
