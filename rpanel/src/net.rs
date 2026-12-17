use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sysinfo::Networks;

const MONTH: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Samples kept in memory and on disk: one month plus a baseline sample so the
/// month window can still be computed between polls.
pub const RETENTION: Duration = Duration::from_secs(32 * 24 * 60 * 60);

/// How often network counters are sampled for the panel.
pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(10);

/// History is saved at most this often.
pub const SAVE_INTERVAL: Duration = Duration::from_secs(60);

/// Samples newer than this keep full resolution; older ones are bucketed so
/// the state file stays small however long the process runs.
const RAW_HORIZON: Duration = Duration::from_secs(2 * 60 * 60);
const FINE_HORIZON: Duration = Duration::from_secs(2 * 24 * 60 * 60);
const FINE_BUCKET: u64 = 5 * 60 * 1000;
const COARSE_BUCKET: u64 = 60 * 60 * 1000;

const STATE_VERSION: u32 = 2;
const LEGACY_STATE_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct Sample {
    /// Unix timestamp in milliseconds. Wall-clock rather than `Instant` so the
    /// history can be reloaded after a restart.
    at: u64,
    // Wider than Transfer so windows still work after lifetime has saturated.
    // In version 1 these same fields held raw aggregate counters.
    #[serde(rename = "rx")]
    cumulative_rx: u128,
    #[serde(rename = "tx")]
    cumulative_tx: u128,
}

impl Sample {
    fn advance(self, at: u64, delta: Transfer) -> Self {
        Self {
            // Keep the timeline monotonic if the wall clock steps backwards.
            at: at.max(self.at),
            cumulative_rx: self.cumulative_rx.saturating_add(u128::from(delta.rx)),
            cumulative_tx: self.cumulative_tx.saturating_add(u128::from(delta.tx)),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Rate {
    pub rx: f64,
    pub tx: f64,
}

/// Bytes transferred over a window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Transfer {
    pub rx: u64,
    pub tx: u64,
}

impl Transfer {
    fn saturating_add(self, other: Self) -> Self {
        Self {
            rx: self.rx.saturating_add(other.rx),
            tx: self.tx.saturating_add(other.tx),
        }
    }

    fn from_wide(rx: u128, tx: u128) -> Self {
        Self {
            rx: rx.try_into().unwrap_or(u64::MAX),
            tx: tx.try_into().unwrap_or(u64::MAX),
        }
    }

    fn since_raw(self, previous: Self) -> Self {
        Self {
            rx: counter_delta(previous.rx, self.rx),
            tx: counter_delta(previous.tx, self.tx),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Snapshot {
    /// Current speed, derived from the last two samples.
    pub now: Rate,
    pub five_min: Transfer,
    pub hour: Transfer,
    pub day: Transfer,
    pub month: Transfer,
    pub all_time: Transfer,
}

/// Rolling totals of all non-loopback interfaces, used to derive throughput.
#[derive(Debug)]
pub struct NetworkHistory {
    inner: Mutex<History>,
}

#[derive(Debug)]
struct History {
    samples: Vec<Sample>,
    raw_baseline: Option<RawCounters>,
    /// Everything transferred since the history was created, including traffic
    /// seen by earlier runs of the process. Saved alongside the samples.
    lifetime: Transfer,
    max_age: Duration,
    path: Option<PathBuf>,
    dirty: bool,
}

type InterfaceCounters = BTreeMap<String, Transfer>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RawCounters {
    Aggregate(Transfer),
    Interfaces(InterfaceCounters),
}

impl RawCounters {
    fn since(&self, previous: Option<&Self>) -> Transfer {
        match (self, previous) {
            (Self::Aggregate(current), Some(Self::Aggregate(previous))) => {
                current.since_raw(*previous)
            }
            (Self::Interfaces(current), Some(Self::Interfaces(previous))) => current
                .iter()
                // New and returning names start at their current totals, not zero.
                .filter_map(|(name, total)| previous.get(name).map(|old| total.since_raw(*old)))
                .fold(Transfer::default(), Transfer::saturating_add),
            // A legacy aggregate can't be split reliably into interface baselines.
            // Record a fresh baseline without guessing the transfer in that gap.
            _ => Transfer::default(),
        }
    }
}

/// On-disk form of the history.
#[derive(Debug, Serialize, Deserialize)]
struct Saved {
    version: u32,
    #[serde(default)]
    lifetime: Transfer,
    #[serde(default)]
    samples: Vec<Sample>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    raw_baseline: Option<RawCounters>,
}

impl NetworkHistory {
    /// History that lives only in memory.
    pub fn new(max_age: Duration) -> Self {
        Self {
            inner: Mutex::new(History::new(max_age, None)),
        }
    }

    /// Load the history stored at `path` (if it exists) and persist future
    /// samples there.
    pub fn with_state(max_age: Duration, path: PathBuf) -> Self {
        let mut history = History::new(max_age, Some(path.clone()));
        match load(&path) {
            Ok(saved) => history.restore(saved),
            Err(err) if err.kind() != io::ErrorKind::NotFound => {
                tracing::warn!(path = %path.display(), %err, "ignoring network history");
            }
            Err(_) => {}
        }
        history.prune(now_ms());
        Self {
            inner: Mutex::new(history),
        }
    }

    /// Record raw aggregate counters. The sampler uses per-interface counters
    /// instead so it can distinguish counter resets from membership changes.
    pub fn push(&self, rx: u64, tx: u64) {
        self.push_at(now_ms(), rx, tx);
    }

    pub fn snapshot(&self) -> Snapshot {
        let history = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let samples = &history.samples;
        let Some(latest) = samples.last().copied() else {
            return Snapshot {
                all_time: history.lifetime,
                ..Snapshot::default()
            };
        };

        let now_rate = if samples.len() >= 2 {
            rate_between(&samples[samples.len() - 2], &latest)
        } else {
            Rate::default()
        };

        let now = now_ms().max(latest.at);
        let window = |duration: Duration| {
            let cutoff = now.saturating_sub(millis(duration));
            let index = samples.partition_point(|sample| sample.at <= cutoff);
            let base = if index == 0 {
                &samples[0]
            } else {
                &samples[index - 1]
            };
            transfer_between(base, &latest)
        };

        Snapshot {
            now: now_rate,
            five_min: window(Duration::from_secs(5 * 60)),
            hour: window(Duration::from_secs(60 * 60)),
            day: window(Duration::from_secs(24 * 60 * 60)),
            month: window(MONTH),
            all_time: history.lifetime,
        }
    }

    /// Write the history to disk. Returns `Ok(())` when there is nothing to
    /// write or persistence is disabled.
    pub fn save(&self) -> io::Result<()> {
        let mut history = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(path) = history.path.clone() else {
            return Ok(());
        };
        if !history.dirty {
            return Ok(());
        }
        let saved = Saved {
            version: STATE_VERSION,
            lifetime: history.lifetime,
            samples: history.samples.clone(),
            raw_baseline: history.raw_baseline.clone(),
        };
        write_atomic(&path, &saved)?;
        history.dirty = false;
        Ok(())
    }

    fn push_at(&self, at: u64, rx: u64, tx: u64) {
        self.record_at(at, RawCounters::Aggregate(Transfer { rx, tx }));
    }

    fn record_at(&self, at: u64, raw: RawCounters) {
        let mut history = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let delta = raw.since(history.raw_baseline.as_ref());
        let sample = history
            .samples
            .last()
            .copied()
            .unwrap_or_default()
            .advance(at, delta);
        history.samples.push(sample);
        history.raw_baseline = Some(raw);
        history.lifetime = history.lifetime.saturating_add(delta);
        history.dirty = true;
        history.prune(sample.at);
    }
}

impl History {
    fn new(max_age: Duration, path: Option<PathBuf>) -> Self {
        Self {
            samples: Vec::new(),
            raw_baseline: None,
            lifetime: Transfer::default(),
            max_age,
            path,
            dirty: false,
        }
    }

    fn restore(&mut self, saved: Saved) {
        let mut samples = saved.samples;
        samples.sort_by_key(|sample| sample.at);
        self.raw_baseline = match saved.version {
            STATE_VERSION => saved.raw_baseline,
            LEGACY_STATE_VERSION => {
                // V1 retained only raw aggregate samples. Replay the deltas still
                // visible, but keep the saved lifetime (which includes old traffic
                // and resets no longer visible after compaction) unchanged.
                let mut previous = None;
                let mut cumulative = Sample::default();
                for sample in &mut samples {
                    let raw = Transfer::from_wide(sample.cumulative_rx, sample.cumulative_tx);
                    let delta = previous.map_or(Transfer::default(), |old| raw.since_raw(old));
                    cumulative = cumulative.advance(sample.at, delta);
                    *sample = cumulative;
                    previous = Some(raw);
                }
                self.dirty = true;
                previous.map(RawCounters::Aggregate)
            }
            version => {
                tracing::warn!(version, "ignoring network history with an unknown version");
                return;
            }
        };
        self.samples = samples;
        self.lifetime = saved.lifetime;
    }

    fn prune(&mut self, now: u64) {
        if self.samples.is_empty() {
            return;
        }
        let cutoff = now.saturating_sub(millis(self.max_age));
        let keep_from = self.samples.partition_point(|sample| sample.at < cutoff);
        if keep_from > 1 {
            self.samples.drain(..keep_from - 1);
        }
        compact(&mut self.samples, now);
    }
}

/// Downsample old samples in place: full resolution for the last two hours,
/// five-minute buckets up to two days, and hourly buckets beyond that.
/// Counters are cumulative, so a kept sample stands in for the span it covers.
fn compact(samples: &mut Vec<Sample>, now: u64) {
    if samples.len() < 3 {
        return;
    }
    let raw_from = now.saturating_sub(millis(RAW_HORIZON));
    let fine_from = now.saturating_sub(millis(FINE_HORIZON));

    let mut compacted = Vec::with_capacity(samples.len().min(4096));
    // The oldest sample is the baseline for the widest window; always keep it.
    compacted.push(samples[0]);
    let mut pending: Option<((u8, u64), Sample)> = None;
    for &sample in &samples[1..] {
        let key = if sample.at >= raw_from {
            (2, sample.at)
        } else if sample.at >= fine_from {
            (1, sample.at / FINE_BUCKET)
        } else {
            (0, sample.at / COARSE_BUCKET)
        };
        match pending {
            Some((previous, _)) if previous == key => pending = Some((key, sample)),
            Some((_, previous)) => {
                compacted.push(previous);
                pending = Some((key, sample));
            }
            None => pending = Some((key, sample)),
        }
    }
    if let Some((_, sample)) = pending {
        compacted.push(sample);
    }
    *samples = compacted;
}

fn rate_between(a: &Sample, b: &Sample) -> Rate {
    let seconds = b.at.saturating_sub(a.at) as f64 / 1000.0;
    if seconds <= 0.0 {
        return Rate::default();
    }
    let transfer = transfer_between(a, b);
    Rate {
        rx: transfer.rx as f64 / seconds,
        tx: transfer.tx as f64 / seconds,
    }
}

fn transfer_between(a: &Sample, b: &Sample) -> Transfer {
    Transfer::from_wide(
        b.cumulative_rx.saturating_sub(a.cumulative_rx),
        b.cumulative_tx.saturating_sub(a.cumulative_tx),
    )
}

/// Counters can reset when an interface is recreated or the host reboots; treat
/// a decrease as a fresh counter rather than underflowing.
fn counter_delta(old: u64, new: u64) -> u64 {
    if new >= old { new - old } else { new }
}

fn millis(duration: Duration) -> u64 {
    duration.as_millis().try_into().unwrap_or(u64::MAX)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().try_into().unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn load(path: &Path) -> io::Result<Saved> {
    let text = fs::read_to_string(path)?;
    serde_yaml_ng::from_str(&text).map_err(io::Error::other)
}

fn write_atomic(path: &Path, saved: &Saved) -> io::Result<()> {
    let yaml = serde_yaml_ng::to_string(saved).map_err(io::Error::other)?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);
    let (tmp, mut file) = loop {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".rpanel-network-{}-{id}.tmp", std::process::id()));
        if tmp.file_name() == path.file_name() {
            continue;
        }
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => break (tmp, file),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    };
    let written = file.write_all(yaml.as_bytes());
    drop(file);
    let result = written.and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Sample network counters in the background. The first sample is taken
/// immediately so the panel has a baseline, and the history is written to disk
/// periodically.
pub fn spawn_sampler(
    history: Arc<NetworkHistory>,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut networks = Networks::new_with_refreshed_list();
        history.record_at(
            now_ms(),
            RawCounters::Interfaces(interface_totals(&networks)),
        );

        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;

        let mut saved_at = Instant::now();
        loop {
            ticker.tick().await;
            networks.refresh(true);
            history.record_at(
                now_ms(),
                RawCounters::Interfaces(interface_totals(&networks)),
            );
            if saved_at.elapsed() >= SAVE_INTERVAL {
                save(&history);
                saved_at = Instant::now();
            }
        }
    })
}

/// Save the history, logging instead of failing: a read-only state directory
/// should not stop the proxy from running.
pub fn save(history: &NetworkHistory) {
    if let Err(err) = history.save() {
        tracing::warn!(%err, "saving network history");
    }
}

fn interface_totals(networks: &Networks) -> InterfaceCounters {
    networks
        .iter()
        .filter(|(name, _)| !is_loopback(name))
        .map(|(name, data)| {
            (
                name.clone(),
                Transfer {
                    rx: data.total_received(),
                    tx: data.total_transmitted(),
                },
            )
        })
        .collect()
}

fn is_loopback(name: &str) -> bool {
    name == "lo" || name == "lo0" || name.starts_with("lo:") || name.starts_with("Loopback")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ago(now: u64, seconds: u64) -> u64 {
        now.saturating_sub(seconds * 1000)
    }

    fn temp_path(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("rpanel-net-{}-{name}.yaml", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    fn push_interfaces(history: &NetworkHistory, at: u64, totals: &[(&str, u64, u64)]) {
        let counters = totals
            .iter()
            .map(|&(name, rx, tx)| (name.to_owned(), Transfer { rx, tx }))
            .collect();
        history.record_at(at, RawCounters::Interfaces(counters));
    }

    #[test]
    fn computes_rates_over_windows() {
        let history = NetworkHistory::new(MONTH);
        let now = now_ms();
        history.push_at(ago(now, 20), 0, 0);
        history.push_at(ago(now, 10), 1_000, 2_000);
        history.push_at(now, 3_000, 6_000);

        let stats = history.snapshot();
        assert_eq!(
            stats.now,
            Rate {
                rx: 200.0,
                tx: 400.0
            }
        );
        assert_eq!(
            stats.five_min,
            Transfer {
                rx: 3_000,
                tx: 6_000
            }
        );
        assert_eq!(
            stats.all_time,
            Transfer {
                rx: 3_000,
                tx: 6_000
            }
        );
    }

    #[test]
    fn handles_counter_reset() {
        let history = NetworkHistory::new(MONTH);
        let now = now_ms();
        history.push_at(ago(now, 10), 1_000, 1_000);
        history.push_at(now, 500, 500);

        let stats = history.snapshot();
        assert_eq!(stats.now, Rate { rx: 50.0, tx: 50.0 });
        assert_eq!(stats.all_time, Transfer { rx: 500, tx: 500 });
    }

    #[test]
    fn windows_sum_multiple_resets_without_including_older_traffic() {
        let history = NetworkHistory::new(RETENTION);
        let now = now_ms() + 1_000;
        history.push_at(ago(now, 600), 800, 300);
        history.push_at(ago(now, 360), 1_000, 400);
        history.push_at(ago(now, 40), 1_300, 90);
        history.push_at(ago(now, 30), 80, 100);
        history.push_at(ago(now, 20), 110, 120);
        history.push_at(ago(now, 10), 30, 50);
        history.push_at(now, 90, 70);

        let stats = history.snapshot();
        assert_eq!(stats.now, Rate { rx: 6.0, tx: 2.0 });
        assert_eq!(stats.five_min, Transfer { rx: 500, tx: 190 });
        assert_eq!(stats.hour, Transfer { rx: 700, tx: 290 });
        assert_eq!(stats.all_time, stats.hour);
    }

    #[test]
    fn empty_history_is_zero() {
        let history = NetworkHistory::new(MONTH);
        let stats = history.snapshot();
        assert_eq!(stats.now, Rate::default());
        assert_eq!(stats.all_time, Transfer::default());
    }

    #[test]
    fn prunes_old_samples_but_keeps_one_baseline() {
        let history = NetworkHistory::new(Duration::from_secs(10));
        let now = now_ms();
        history.push_at(ago(now, 40), 0, 0);
        history.push_at(ago(now, 20), 1, 1);
        history.push_at(now, 2, 2);

        let inner = history.inner.lock().unwrap();
        assert_eq!(inner.samples.len(), 2);
        assert_eq!(inner.samples[0].at, ago(now, 20));
    }

    #[test]
    fn detects_loopback_interfaces() {
        assert!(is_loopback("lo"));
        assert!(is_loopback("lo0"));
        assert!(is_loopback("lo:1"));
        assert!(is_loopback("Loopback Pseudo-Interface 1"));
        assert!(!is_loopback("eth0"));
    }

    #[test]
    fn all_time_survives_pruning() {
        let history = NetworkHistory::new(Duration::from_secs(10));
        let now = now_ms();
        history.push_at(ago(now, 100), 0, 0);
        history.push_at(ago(now, 20), 1_000, 1_000);
        history.push_at(now, 2_000, 2_000);

        let stats = history.snapshot();
        assert_eq!(
            stats.all_time,
            Transfer {
                rx: 2_000,
                tx: 2_000
            }
        );
    }

    #[test]
    fn saves_and_restores_history() {
        let path = temp_path("roundtrip");
        let now = now_ms();

        let history = NetworkHistory::with_state(MONTH, path.clone());
        history.push_at(ago(now, 120), 0, 0);
        history.push_at(ago(now, 60), 1_000, 2_000);
        history.push_at(now, 3_000, 6_000);
        history.save().unwrap();

        let restored = NetworkHistory::with_state(MONTH, path.clone());
        let stats = restored.snapshot();
        assert_eq!(
            stats.all_time,
            Transfer {
                rx: 3_000,
                tx: 6_000
            }
        );
        assert_eq!(
            stats.hour,
            Transfer {
                rx: 3_000,
                tx: 6_000
            }
        );
        // The rate is still derived from the two most recent saved samples
        // until the sampler records a fresh one.
        assert_eq!(
            stats.now,
            Rate {
                rx: 2_000.0 / 60.0,
                tx: 4_000.0 / 60.0
            }
        );

        // New samples continue from the restored totals.
        restored.push_at(now + 10_000, 4_000, 8_000);
        assert_eq!(
            restored.snapshot().all_time,
            Transfer {
                rx: 4_000,
                tx: 8_000
            }
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn recent_windows_outlive_lifetime_saturation() {
        let path = temp_path("saturation");
        let now = now_ms();
        let history = NetworkHistory::with_state(RETENTION, path.clone());
        history.push_at(ago(now, 620), 0, 0);
        history.push_at(ago(now, 610), u64::MAX, u64::MAX);
        history.push_at(ago(now, 600), 100, 200);
        history.save().unwrap();

        let restored = NetworkHistory::with_state(RETENTION, path.clone());
        restored.push_at(ago(now, 10), 120, 220);
        restored.push_at(now, 140, 250);
        let stats = restored.snapshot();
        assert_eq!(stats.now, Rate { rx: 2.0, tx: 3.0 });
        assert_eq!(stats.five_min, Transfer { rx: 40, tx: 50 });
        assert_eq!(
            stats.hour,
            Transfer {
                rx: u64::MAX,
                tx: u64::MAX
            }
        );
        assert_eq!(stats.all_time, stats.hour);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn joining_and_leaving_interfaces_do_not_recount_traffic() {
        let path = temp_path("interfaces");
        let now = now_ms();
        let history = NetworkHistory::with_state(RETENTION, path.clone());

        push_interfaces(&history, ago(now, 50), &[("eth0", 100, 200)]);
        push_interfaces(
            &history,
            ago(now, 40),
            &[("eth0", 120, 240), ("eth1", 8_000, 9_000)],
        );
        push_interfaces(
            &history,
            ago(now, 30),
            &[("eth0", 150, 300), ("eth1", 8_020, 9_030)],
        );
        push_interfaces(&history, ago(now, 20), &[("eth0", 180, 350)]);
        push_interfaces(
            &history,
            ago(now, 10),
            &[("eth0", 190, 390), ("eth1", 8_500, 9_900)],
        );
        push_interfaces(&history, now, &[("eth0", 3, 410), ("eth1", 8_510, 20)]);

        let stats = history.snapshot();
        assert_eq!(stats.now, Rate { rx: 1.3, tx: 4.0 });
        assert_eq!(stats.five_min, Transfer { rx: 123, tx: 260 });
        assert_eq!(stats.all_time, stats.five_min);
        history.save().unwrap();

        let restored = NetworkHistory::with_state(RETENTION, path.clone());
        push_interfaces(
            &restored,
            now + 10_000,
            &[("eth0", 8, 420), ("eth2", 20_000, 20_000)],
        );
        let stats = restored.snapshot();
        assert_eq!(stats.now, Rate { rx: 0.5, tx: 1.0 });
        assert_eq!(stats.all_time, Transfer { rx: 128, tx: 270 });
        assert_eq!(stats.five_min, stats.all_time);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn migrates_v1_history_and_rebaselines_the_first_interface_poll() {
        let path = temp_path("migration");
        let now = now_ms();
        fs::write(
            &path,
            format!(
                "version: 1\nlifetime: {{rx: 10000, tx: 20000}}\nsamples:\n\
                 - {{at: {}, rx: 1000, tx: 2000}}\n\
                 - {{at: {}, rx: 1200, tx: 2300}}\n\
                 - {{at: {}, rx: 100, tx: 200}}\n\
                 - {{at: {}, rx: 180, tx: 260}}\n",
                ago(now, 40),
                ago(now, 30),
                ago(now, 20),
                ago(now, 10),
            ),
        )
        .unwrap();

        let history = NetworkHistory::with_state(RETENTION, path.clone());
        let migrated = history.snapshot();
        assert_eq!(migrated.five_min, Transfer { rx: 380, tx: 560 });
        assert_eq!(
            migrated.all_time,
            Transfer {
                rx: 10_000,
                tx: 20_000
            }
        );
        history.save().unwrap();
        assert_eq!(load(&path).unwrap().version, STATE_VERSION);

        let restored = NetworkHistory::with_state(RETENTION, path.clone());
        push_interfaces(&restored, now, &[("eth0", 2_000, 3_000)]);
        let stats = restored.snapshot();
        assert_eq!(stats.now, Rate::default());
        assert_eq!(stats.five_min, migrated.five_min);
        assert_eq!(stats.all_time, migrated.all_time);

        push_interfaces(&restored, now + 10_000, &[("eth0", 2_100, 3_150)]);
        let stats = restored.snapshot();
        assert_eq!(stats.five_min, Transfer { rx: 480, tx: 710 });
        assert_eq!(
            stats.all_time,
            Transfer {
                rx: 10_100,
                tx: 20_150
            }
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn atomic_save_leaves_the_old_tmp_sibling_untouched() {
        let path = temp_path("atomic");
        let sibling = path.with_extension("tmp");
        fs::write(&sibling, "unrelated content").unwrap();
        let history = NetworkHistory::with_state(RETENTION, path.clone());
        history.push(1, 1);
        history.save().unwrap();

        assert_eq!(fs::read_to_string(&sibling).unwrap(), "unrelated content");
        assert_eq!(load(&path).unwrap().version, STATE_VERSION);
        fs::remove_file(path).unwrap();
        fs::remove_file(sibling).unwrap();
    }

    #[test]
    fn atomic_save_cleans_up_after_rename_fails() {
        let dir = temp_path("failed-rename");
        let path = dir.join("network.yaml");
        fs::create_dir_all(&path).unwrap();
        let history = NetworkHistory::with_state(RETENTION, path.clone());
        history.push(1, 1);
        assert!(history.save().is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

        // The unsuccessful write left history dirty and can be retried.
        fs::remove_dir(&path).unwrap();
        history.save().unwrap();
        assert_eq!(load(&path).unwrap().version, STATE_VERSION);
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn save_without_a_path_is_a_noop() {
        let history = NetworkHistory::new(MONTH);
        history.push_at(now_ms(), 1, 1);
        history.save().unwrap();
    }

    #[test]
    fn ignores_history_from_another_version() {
        let path = temp_path("version");
        let invalid = Saved {
            version: STATE_VERSION + 1,
            lifetime: Transfer { rx: 9, tx: 9 },
            samples: vec![Sample {
                at: now_ms(),
                cumulative_rx: 9,
                cumulative_tx: 9,
            }],
            raw_baseline: None,
        };
        write_atomic(&path, &invalid).unwrap();

        let history = NetworkHistory::with_state(MONTH, path.clone());
        let stats = history.snapshot();
        assert_eq!(stats.all_time, Transfer::default());
        assert_eq!(stats.now, Rate::default());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn compaction_preserves_transfer_across_resets_inside_a_bucket() {
        let history = NetworkHistory::new(RETENTION);
        let now = (now_ms() / COARSE_BUCKET + 1) * COARSE_BUCKET;
        let bucket = ago(now, 4 * 24 * 60 * 60);
        history.push_at(ago(bucket, 1), 1_000, 2_000);
        history.push_at(bucket + 10_000, 1_300, 2_400);
        history.push_at(bucket + 20_000, 100, 120);
        history.push_at(bucket + 30_000, 700, 850);
        history.push_at(bucket + 40_000, 40, 50);
        history.push_at(now, 120, 180);

        assert_eq!(history.inner.lock().unwrap().samples.len(), 3);
        let stats = history.snapshot();
        assert_eq!(
            stats.month,
            Transfer {
                rx: 1_120,
                tx: 1_430
            }
        );
        assert_eq!(stats.month, stats.all_time);
    }

    #[test]
    fn compaction_keeps_recent_detail_and_bounds_size() {
        let history = NetworkHistory::new(RETENTION);
        let now = now_ms();
        // Ten-second samples over 40 days: ~345,600 pushes would be far too
        // slow, so step by ten minutes and assert the bound instead.
        let mut rx = 0;
        for step in (0..=40 * 24 * 6).rev() {
            rx += 1_000;
            history.push_at(ago(now, step * 600), rx, rx);
        }

        let inner = history.inner.lock().unwrap();
        assert!(inner.samples.len() < 3_000, "{}", inner.samples.len());
        // Everything from the last two hours is still full resolution.
        let raw_from = ago(now, 2 * 60 * 60);
        let recent: Vec<_> = inner
            .samples
            .iter()
            .filter(|sample| sample.at >= raw_from)
            .collect();
        assert!(recent.len() >= 12, "{}", recent.len());
    }
}
