//! Writeback: applies durable log records to the lower filesystem in LSN
//! order, off the critical path, and checkpoints (DESIGN.md §8).

use crate::apply::{Dirty, Outcome, apply};
use crate::log::{Log, Lsn};
use crate::lower::{Lower, PendingSync};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Stats {
    pub applied: AtomicU64,
    pub skipped: AtomicU64,
    pub checkpoints: AtomicU64,
    pub errors: AtomicU64,
}

pub struct Writeback {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    pub stats: Arc<Stats>,
}

/// How often to checkpoint while records keep arriving.
const CHECKPOINT_EVERY: Duration = Duration::from_millis(500);
const CHECKPOINT_RECORDS: u64 = 4096;

impl Writeback {
    pub fn start(lower: Arc<Lower>, log: Arc<Log>) -> Writeback {
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Stats::default());
        let (s, st) = (stop.clone(), stats.clone());
        let thread = std::thread::Builder::new()
            .name("writeback".into())
            .spawn(move || run(&lower, &log, &s, &st))
            .expect("spawn writeback");
        Writeback { stop, thread: Some(thread), stats }
    }

    /// Applies everything queued, checkpoints, and stops.
    pub fn finish(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            t.join().expect("writeback thread panicked");
        }
    }
}

/// A checkpoint begun but not yet recorded: the lower filesystem is being
/// synced (on ZFS, its transaction group), and once it is, everything before
/// `lsn` is durable there.
struct Pending {
    lsn: Lsn,
    sync: PendingSync,
    epoch: u64,
    started: Instant,
}

fn run(lower: &Lower, log: &Log, stop: &AtomicBool, stats: &Stats) {
    let mut dirty = Dirty::new();
    let mut since_checkpoint = 0u64;
    let mut last_checkpoint = Instant::now();
    let mut pending: Option<Pending> = None;
    let mut retry_at = Instant::now();
    loop {
        let wait = if pending.is_some() { Duration::from_millis(20) } else { Duration::from_millis(100) };
        let batch = log.next_durable(256, wait);
        // Records applied in this batch but not yet reported to the log.
        let mut done = 0usize;
        for q in &batch {
            if q.record.moves_dir() {
                // Rule 3 (apply.rs): checkpoint right before a directory
                // move, so no record before it is ever replayed. This one
                // waits: the move must not reach the lower filesystem first.
                log.applied(done);
                done = 0;
                pending = None;
                checkpoint(lower, log, stats, false);
                dirty.clear();
                since_checkpoint = 0;
                last_checkpoint = Instant::now();
            }
            let mut delay = Duration::from_millis(10);
            loop {
                match apply(lower, q.lsn, &q.record, &mut dirty) {
                    Ok(Outcome::Applied) => {
                        log::trace!("lsn {}: applied: {}", q.lsn, q.record.summary());
                        stats.applied.fetch_add(1, Ordering::Relaxed);
                        break;
                    }
                    Ok(Outcome::Skipped(why)) => {
                        log::debug!("lsn {}: skipped ({why}): {}", q.lsn, q.record.summary());
                        stats.skipped.fetch_add(1, Ordering::Relaxed);
                        break;
                    }
                    Err(e) if crate::apply::is_permanent(&q.record, &e) => {
                        crate::apply::report_divergence(lower, q.lsn, &q.record, &e);
                        stats.errors.fetch_add(1, Ordering::Relaxed);
                        break;
                    }
                    Err(e) => {
                        // Retry until the lower fs works again (a full disk,
                        // say). The log fills up and writers wait meanwhile.
                        stats.errors.fetch_add(1, Ordering::Relaxed);
                        log::error!("writeback lsn {}: {e}; retrying in {delay:?}: {:?}", q.lsn, q.record);
                        std::thread::sleep(delay);
                        delay = (delay * 2).min(Duration::from_secs(5));
                    }
                }
            }
            done += 1;
        }
        log.applied(done);
        since_checkpoint += done as u64;
        if let Some(p) = &pending {
            if lower.sync_done(&p.sync) {
                match log.checkpoint(p.lsn, false) {
                    Ok(()) => {
                        stats.checkpoints.fetch_add(1, Ordering::Relaxed);
                        dirty.synced(p.epoch);
                        pending = None;
                    }
                    Err(e) => log::error!("checkpoint at {}: {e}; retrying", p.lsn),
                }
            } else if p.started.elapsed() > Duration::from_secs(120) {
                log::error!("checkpoint at {}: {:?} not synced after 120 s; starting again", p.lsn, p.sync);
                pending = None;
            }
        }
        let idle = batch.is_empty();
        let due = since_checkpoint >= CHECKPOINT_RECORDS || last_checkpoint.elapsed() >= CHECKPOINT_EVERY;
        if since_checkpoint > 0 && (idle || due) && pending.is_none() && Instant::now() >= retry_at {
            // Only what was applied before the sync starts is covered.
            let lsn = log.applied_lsn();
            let epoch = dirty.sync_started();
            match lower.sync_start() {
                Ok(sync) => {
                    pending = Some(Pending { lsn, sync, epoch, started: Instant::now() });
                    since_checkpoint = 0;
                    last_checkpoint = Instant::now();
                }
                Err(e) => {
                    log::error!("checkpoint at {lsn}: {e}; retrying");
                    retry_at = Instant::now() + Duration::from_secs(1);
                }
            }
        }
        if stop.load(Ordering::SeqCst) && log.is_drained() {
            checkpoint(lower, log, stats, true);
            return;
        }
        if stop.load(Ordering::SeqCst) {
            // Make sure the flusher writes out the tail so it becomes durable.
            let _ = log.wait_durable(log.head());
        }
    }
}

/// A checkpoint that waits until the lower filesystem has synced.
fn checkpoint(lower: &Lower, log: &Log, stats: &Stats, clean: bool) {
    let lsn = log.applied_lsn();
    let mut delay = Duration::from_millis(10);
    loop {
        match lower.syncfs().and_then(|()| log.checkpoint(lsn, clean)) {
            Ok(()) => {
                stats.checkpoints.fetch_add(1, Ordering::Relaxed);
                return;
            }
            Err(e) => {
                log::error!("checkpoint at {lsn}: {e}; retrying");
                std::thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_secs(5));
            }
        }
    }
}
