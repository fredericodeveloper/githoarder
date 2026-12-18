//! Live in-memory progress for clone/sync runs in flight.
//!
//! git2 fires its transfer callback per object; the hub throttles what reaches
//! browsers and keeps a short log tail per repo.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

/// One repo's latest progress sample, shown in the live templates while a
/// sync runs.
#[derive(Clone, Serialize)]
pub struct Progress {
    pub repo_id: i64,
    /// 1 = receiving objects, 2 = resolving deltas, 3 = finishing. Phases
    /// only advance; the UI labels them so the bar resetting between them
    /// reads as intentional.
    pub phase: u32,
    pub current: usize,
    pub total: usize,
    /// Percentage of the current phase, 0..=100.
    pub pct: u32,
    /// Seconds since the sync started, pre-formatted as mm:ss.
    pub elapsed_display: String,
    /// Rolling tail of log lines, newest first.
    pub lines: Vec<String>,
}

/// Shared handle to the progress table; cheap to clone (Arc inside).
#[derive(Clone, Default)]
pub struct Hub {
    inner: Arc<Mutex<HashMap<i64, Entry>>>,
}

/// Transfer phase of the sync being tracked; phases never regress.
#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Objects,
    Deltas,
    Done,
}

struct Entry {
    progress: Progress,
    phase: Phase,
    started: Instant,
    last_sent: Instant,
    last_sent_pct: u32,
    last_line_bucket: u32,
}

/// Minimum gap between websocket notifications for one repo.
const SEND_GAP: Duration = Duration::from_millis(200);
/// Whole-percentage steps between log lines.
const LINE_BUCKET: u32 = 5;
/// How many log lines the rolling tail keeps.
const MAX_LINES: usize = 40;

impl Hub {
    /// Record one transfer callback sample. Returns `true` when connected
    /// clients should be re-rendered.
    pub fn sample(
        &self,
        repo_id: i64,
        indexed_objects: usize,
        total_objects: usize,
        indexed_deltas: usize,
        total_deltas: usize,
    ) -> bool {
        let now = Instant::now();
        let mut map = self.inner.lock().expect("progress lock poisoned");
        let entry = map.entry(repo_id).or_insert_with(|| Entry {
            progress: Progress {
                repo_id,
                phase: 1,
                current: 0,
                total: 0,
                pct: 0,
                elapsed_display: "00:00".to_string(),
                lines: Vec::new(),
            },
            phase: Phase::Objects,
            started: now,
            last_sent: now,
            last_sent_pct: u32::MAX,
            last_line_bucket: u32::MAX,
        });


        let mut phase_changed = false;
        loop {
            match entry.phase {
                Phase::Objects => {
                    let objects_done = total_objects > 0 && indexed_objects >= total_objects;
                    if total_objects == 0 && total_deltas == 0 {
                        break; // nothing advertised yet; wait
                    }
                    if objects_done || total_objects == 0 {
                        if total_deltas > 0 {
                            entry.phase = Phase::Deltas;
                            entry.progress.phase = 2;
                            phase_changed = true;
                            continue;
                        }
                        entry.phase = Phase::Done;
                        entry.progress.phase = 3;
                        phase_changed = true;
                        continue;
                    }
                    break;
                }
                Phase::Deltas => {
                    if total_deltas > 0 && indexed_deltas >= total_deltas {
                        entry.phase = Phase::Done;
                        entry.progress.phase = 3;
                        phase_changed = true;
                        continue;
                    }
                    break;
                }
                Phase::Done => break,
            }
        }

        // Each phase's counters are monotonic, so the percentage never regresses.
        let (current, total) = match entry.phase {
            Phase::Objects => (indexed_objects.min(total_objects), total_objects),
            Phase::Deltas => (indexed_deltas.min(total_deltas), total_deltas),
            Phase::Done => (1, 1), // hold 100% until the sync clears the entry
        };
        let p = &mut entry.progress;
        p.current = current;
        p.total = total;
        p.pct = pct_of(current, total);
        let elapsed = now.saturating_duration_since(entry.started).as_secs();
        p.elapsed_display = format!("{:02}:{:02}", elapsed / 60, elapsed % 60);

        // Log a line every few percent (and on every phase change).
        let bucket = p.pct / LINE_BUCKET;
        if phase_changed || bucket != entry.last_line_bucket {
            entry.last_line_bucket = bucket;
            let label = match p.phase {
                2 => "resolving deltas",
                3 => "finishing",
                _ => "receiving objects",
            };
            p.lines.insert(
                0,
                format!(
                    "+{} {} {}/{} ({}%)",
                    p.elapsed_display, label, current, total, p.pct
                ),
            );
            p.lines.truncate(MAX_LINES);
        }

        let send = phase_changed
            || (p.pct != entry.last_sent_pct
                && now.saturating_duration_since(entry.last_sent) >= SEND_GAP);
        if send {
            entry.last_sent = now;
            entry.last_sent_pct = p.pct;
        }
        send
    }

    /// Snapshot of a repo's progress while its sync runs, if any.
    pub fn get(&self, repo_id: i64) -> Option<Progress> {
        self.inner
            .lock()
            .expect("progress lock poisoned")
            .get(&repo_id)
            .map(|e| e.progress.clone())
    }

    /// Forget a repo, once its sync is over.
    pub fn clear(&self, repo_id: i64) {
        self.inner
            .lock()
            .expect("progress lock poisoned")
            .remove(&repo_id);
    }
}

fn pct_of(current: usize, total: usize) -> u32 {
    if total == 0 {
        0
    } else {
        (current.min(total) as u64 * 100 / total as u64) as u32
    }
}
