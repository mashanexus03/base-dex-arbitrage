//! Non-blocking JSONL journal.
//!
//! The hot path calls [`Journal::log`], which never waits: records go through
//! a bounded channel to a dedicated writer thread that does the serialisation
//! and file I/O. If the writer falls behind, records are dropped rather than
//! slowing block processing down, but every record that does not reach the
//! file is counted in [`JournalStats`] (queue full, file could not be opened,
//! write failed, could not be serialised). Those counts go into the
//! `health-*.jsonl` heartbeat so `arb report` can say how complete the data is.
//!
//! The writer flushes to the OS whenever the queue is empty, so a crash loses
//! at most the records still queued. A line cut short by a crash is closed
//! with a newline when the file is reopened, so the next record never gets
//! glued onto it.

use serde::Serialize;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;

/// Running totals for one journal. All counts are records, not bytes.
#[derive(Debug, Default)]
pub struct JournalStats {
    /// Accepted into the queue.
    pub queued: AtomicU64,
    /// Written to the file (handed to the OS).
    pub written: AtomicU64,
    /// Refused because the queue was full.
    pub dropped_queue_full: AtomicU64,
    /// Lost because the file could not be opened or written.
    pub lost_io: AtomicU64,
    /// Lost because the record could not be serialised.
    pub lost_serialize: AtomicU64,
    /// Number of open or write errors (each may lose several records).
    pub io_errors: AtomicU64,
}

/// Snapshot of [`JournalStats`] as written to the health log.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct JournalHealth {
    pub name: String,
    pub queued: u64,
    pub written: u64,
    pub dropped_queue_full: u64,
    pub lost_io: u64,
    pub lost_serialize: u64,
    pub io_errors: u64,
}

impl JournalHealth {
    /// Records that were produced but never reached the file.
    pub fn lost(&self) -> u64 {
        self.dropped_queue_full + self.lost_io + self.lost_serialize
    }
}

impl JournalStats {
    pub fn snapshot(&self, name: &str) -> JournalHealth {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        JournalHealth {
            name: name.to_string(),
            queued: g(&self.queued),
            written: g(&self.written),
            dropped_queue_full: g(&self.dropped_queue_full),
            lost_io: g(&self.lost_io),
            lost_serialize: g(&self.lost_serialize),
            io_errors: g(&self.io_errors),
        }
    }
}

/// Open `path` for appending. If the file does not end with a newline (a
/// previous process died mid-line), write one first so the partial line stays
/// a single malformed line instead of corrupting the next record too.
pub fn open_append(path: &Path) -> std::io::Result<File> {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(path)?;
    let len = f.metadata()?.len();
    if len > 0 {
        let mut last = [0u8; 1];
        f.seek(SeekFrom::Start(len - 1))?;
        f.read_exact(&mut last)?;
        if last[0] != b'\n' {
            f.write_all(b"\n")?;
        }
    }
    Ok(f)
}

/// `<dir>/<prefix>-YYYY-MM-DD.jsonl` for the current UTC day.
pub fn daily_path(dir: &Path, prefix: &str) -> (String, PathBuf) {
    let day = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let path = dir.join(format!("{prefix}-{day}.jsonl"));
    (day, path)
}

#[derive(Clone)]
pub struct Journal<T> {
    tx: mpsc::Sender<T>,
    stats: Arc<JournalStats>,
}

impl<T: Serialize + Send + 'static> Journal<T> {
    /// Start the writer thread. Files are `<dir>/<prefix>-YYYY-MM-DD.jsonl` (UTC).
    /// The returned handle finishes once every clone of the journal is dropped
    /// and the queue has been written out.
    pub fn spawn(
        dir: PathBuf,
        prefix: &str,
        capacity: usize,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (tx, mut rx) = mpsc::channel::<T>(capacity);
        let prefix = prefix.to_string();
        let stats = Arc::new(JournalStats::default());
        let st = stats.clone();
        let handle = tokio::task::spawn_blocking(move || {
            if let Err(e) = std::fs::create_dir_all(&dir) {
                tracing::error!(error = %e, dir = %dir.display(), "cannot create journal directory");
            }
            let mut current: Option<(String, BufWriter<File>)> = None;
            // Records written into the BufWriter but not yet flushed.
            let mut pending: u64 = 0;
            let lose = |st: &JournalStats, n: u64| {
                if n > 0 {
                    st.lost_io.fetch_add(n, Ordering::Relaxed);
                }
            };
            loop {
                let rec = match rx.try_recv() {
                    Ok(r) => r,
                    Err(mpsc::error::TryRecvError::Empty) => {
                        // Queue drained: push everything to the OS before waiting.
                        if let Some((_, w)) = current.as_mut() {
                            match w.flush() {
                                Ok(()) => {
                                    st.written.fetch_add(pending, Ordering::Relaxed);
                                }
                                Err(e) => {
                                    tracing::error!(error = %e, prefix, "journal flush failed");
                                    st.io_errors.fetch_add(1, Ordering::Relaxed);
                                    lose(&st, pending);
                                    current = None;
                                }
                            }
                            pending = 0;
                        }
                        match rx.blocking_recv() {
                            Some(r) => r,
                            None => break,
                        }
                    }
                    Err(mpsc::error::TryRecvError::Disconnected) => break,
                };
                let (day, path) = daily_path(&dir, &prefix);
                if current.as_ref().is_none_or(|(d, _)| *d != day) {
                    if let Some((_, mut old)) = current.take() {
                        match old.flush() {
                            Ok(()) => {
                                st.written.fetch_add(pending, Ordering::Relaxed);
                            }
                            Err(e) => {
                                tracing::error!(error = %e, prefix, "journal flush failed");
                                st.io_errors.fetch_add(1, Ordering::Relaxed);
                                lose(&st, pending);
                            }
                        }
                        pending = 0;
                    }
                    match open_append(&path) {
                        Ok(f) => current = Some((day, BufWriter::with_capacity(64 * 1024, f))),
                        Err(e) => {
                            let n = st.io_errors.fetch_add(1, Ordering::Relaxed) + 1;
                            if n.is_power_of_two() {
                                tracing::error!(error = %e, path = %path.display(), errors = n, "cannot open journal file; records are being lost");
                            }
                            lose(&st, 1);
                            continue;
                        }
                    }
                }
                let Ok(mut line) = serde_json::to_vec(&rec) else {
                    st.lost_serialize.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                line.push(b'\n');
                let (_, w) = current.as_mut().expect("opened above");
                match w.write_all(&line) {
                    Ok(()) => pending += 1,
                    Err(e) => {
                        let n = st.io_errors.fetch_add(1, Ordering::Relaxed) + 1;
                        if n.is_power_of_two() {
                            tracing::error!(error = %e, prefix, errors = n, "journal write failed; records are being lost");
                        }
                        // What was buffered is in an unknown state: count it as lost
                        // and reopen (which also closes any partial line).
                        lose(&st, pending + 1);
                        pending = 0;
                        current = None;
                    }
                }
            }
            if let Some((_, mut w)) = current {
                match w.flush().and_then(|_| w.get_ref().sync_data()) {
                    Ok(()) => {
                        st.written.fetch_add(pending, Ordering::Relaxed);
                    }
                    Err(e) => {
                        tracing::error!(error = %e, prefix, "final journal flush failed");
                        st.io_errors.fetch_add(1, Ordering::Relaxed);
                        lose(&st, pending);
                    }
                }
            }
        });
        (Journal { tx, stats }, handle)
    }

    /// Queue a record without waiting.
    pub fn log(&self, rec: T) {
        if self.tx.try_send(rec).is_err() {
            let n = self
                .stats
                .dropped_queue_full
                .fetch_add(1, Ordering::Relaxed)
                + 1;
            if n.is_power_of_two() {
                tracing::warn!(dropped = n, "journal is behind; dropping records");
            }
        } else {
            self.stats.queued.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn dropped(&self) -> u64 {
        self.stats.dropped_queue_full.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> Arc<JournalStats> {
        self.stats.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize)]
    struct R {
        n: u32,
    }

    fn tmp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "journal-{name}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ))
    }

    #[tokio::test]
    async fn writes_lines_in_the_background_and_counts_them() {
        let dir = tmp("write");
        let (j, handle) = Journal::spawn(dir.clone(), "t", 16);
        let stats = j.stats();
        for n in 0..5 {
            j.log(R { n });
        }
        drop(j);
        handle.await.unwrap();
        let (_, path) = daily_path(&dir, "t");
        let text = std::fs::read_to_string(path).unwrap();
        assert_eq!(text.lines().count(), 5);
        assert!(text.starts_with("{\"n\":0}"));
        let h = stats.snapshot("t");
        assert_eq!((h.queued, h.written, h.lost()), (5, 5, 0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn counts_queue_full_drops() {
        // A queue nobody reads, so the outcome does not depend on thread timing.
        let (tx, _rx) = mpsc::channel::<R>(2);
        let j = Journal {
            tx,
            stats: Arc::new(JournalStats::default()),
        };
        for n in 0..5 {
            j.log(R { n });
        }
        let h = j.stats().snapshot("t");
        assert_eq!((h.queued, h.dropped_queue_full), (2, 3));
        assert_eq!(h.lost(), 3);
        assert_eq!(j.dropped(), 3);
    }

    #[tokio::test]
    async fn counts_records_lost_when_the_file_cannot_be_opened() {
        let dir = tmp("noopen");
        // A file where the directory should be: create_dir_all and open both fail.
        std::fs::write(&dir, "in the way").unwrap();
        let (j, handle) = Journal::spawn(dir.clone(), "t", 16);
        let stats = j.stats();
        for n in 0..3 {
            j.log(R { n });
        }
        drop(j);
        handle.await.unwrap();
        let h = stats.snapshot("t");
        assert_eq!((h.written, h.lost_io), (0, 3));
        assert!(h.io_errors >= 1);
        let _ = std::fs::remove_file(dir);
    }

    #[tokio::test]
    async fn restart_after_a_torn_line_keeps_new_records_intact() {
        let dir = tmp("torn");
        std::fs::create_dir_all(&dir).unwrap();
        let (_, path) = daily_path(&dir, "t");
        // A previous process died halfway through a line.
        std::fs::write(&path, "{\"n\":1}\n{\"n\":").unwrap();
        let (j, handle) = Journal::spawn(dir.clone(), "t", 16);
        j.log(R { n: 2 });
        drop(j);
        handle.await.unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines, vec!["{\"n\":1}", "{\"n\":", "{\"n\":2}"]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
