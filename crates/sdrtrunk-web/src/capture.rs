//! Rolling baseband capture: each live tuner's I/Q, exactly as the decoder reads it, saved as sdrtrunk baseband
//! recordings of `FILE_SECONDS` each, so a stretch the decoder missed (a control channel that moved, a wrong setting)
//! can be decoded again later with `serve --replay`. Files are RF64: 30 minutes at 6 MS/s is 43 GB, past WAV's 4 GB.
//! Each is written as NAME.wav.part and renamed to NAME.wav when complete, so a finished name is always a whole file.
//! A retune ends the file, since the name carries the centre frequency; the next starts only once the tuner has stayed
//! on one centre for `SETTLE_SECONDS`, so a decoder hunting for its control channel (a retune every few hundred ms)
//! leaves no trail of tiny files. Recordings older than the keep time are deleted; only files with sdrtrunk's
//! baseband name are ever touched. On a stop (`finish_all`) the recordings being written are completed and renamed.
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use sdrtrunk_source::wav::{baseband_file_name, center_from_name, WavWriter};

use crate::receiver::{IqSource, Sdrs};

/// Length of one recording.
pub const FILE_SECONDS: u64 = 1800;
/// How long a tuner must stay on one centre before a recording starts there.
pub const SETTLE_SECONDS: u64 = 5;
/// Seconds of I/Q that may wait for the folder (a network share that stalls): 1.4 GB at 6 MS/s, 2.4 GB at 10 MS/s,
/// held only while the share is behind. Past that, blocks are dropped and counted; the decoder is never held up.
const QUEUE_SECONDS: u64 = 60;
/// After the folder fails (share unreachable), how long until a new file is tried.
const RETRY: Duration = Duration::from_secs(60);

/// Set by `finish_all`: no new blocks are queued, and each writer completes its recording once its queue is empty.
static STOPPING: AtomicBool = AtomicBool::new(false);
/// The writer threads, for `finish_all` to wait on.
static WRITERS: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

/// Completes every recording being written (what is queued is written first) and waits up to `limit` for that; a
/// recording still not done then stays NAME.wav.part. Call once, when the program stops.
pub fn finish_all(limit: Duration) {
    STOPPING.store(true, Ordering::Relaxed);
    let writers = std::mem::take(&mut *WRITERS.lock().unwrap_or_else(|e| e.into_inner()));
    let deadline = Instant::now() + limit;
    while writers.iter().any(|w| !w.is_finished()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let left = writers.iter().filter(|w| !w.is_finished()).count();
    if left > 0 { eprintln!("baseband capture: {left} recording(s) not completed within {limit:?} of the stop"); }
}

/// A block for the writer: the centre it was taken at, when it was taken, and its I/Q.
type Block = (u32, SystemTime, Vec<i16>);

/// Shared by a tuner and its writer: complex samples not recorded, and bytes queued for the writer.
#[derive(Default)]
struct Counters { lost: AtomicU64, queued: AtomicU64 }

/// `sdrs` with every live tuner it opens captured into `dir`; unchanged when `dir` is None. Replayed recordings
/// ("file:" tuners) are never captured again.
pub fn wrap(sdrs: Sdrs, dir: Option<PathBuf>, keep: Duration) -> Sdrs {
    let Some(dir) = dir else { return sdrs };
    let open = sdrs.open.clone();
    Sdrs {
        list: sdrs.list,
        open: Arc::new(move |cfg, center, id| {
            let src = open(cfg, center, id)?;
            if id.starts_with(sdrtrunk_source::FILE_PREFIX) { return Ok(src); }
            let label = sdrtrunk_source::tuner_label(id).replace(' ', "_");
            Ok(Box::new(Capture::start(src, center, label, dir.clone(), keep, SETTLE_SECONDS)) as Box<dyn IqSource>)
        }),
    }
}

/// A tuner whose blocks are also queued, tagged with the centre they were taken at, for the writer thread.
struct Capture { src: Box<dyn IqSource>, center: u32, tx: Sender<Block>, counters: Arc<Counters>, max_queued: u64 }

impl Capture {
    fn start(src: Box<dyn IqSource>, center: u32, label: String, dir: PathBuf, keep: Duration, settle_secs: u64) -> Capture {
        let (tx, rx) = channel();
        let counters = Arc::new(Counters::default());
        let (rate, c) = (src.rate_hz(), counters.clone());
        // Not joined on a decoder restart, so a hung share cannot hold one up: it ends once the Capture is dropped.
        let spawned = std::thread::Builder::new().name("capture".into())
            .spawn(move || {
                let (file, settle) = (rate as u64 * FILE_SECONDS, rate as u64 * settle_secs);
                write_files(rx, rate, file, settle, &label, &dir, keep, &c, &STOPPING)
            });
        match spawned {
            Ok(h) => {
                let mut w = WRITERS.lock().unwrap_or_else(|e| e.into_inner());
                w.retain(|h| !h.is_finished());
                w.push(h);
            }
            Err(e) => eprintln!("baseband capture: {e}"),
        }
        Capture { src, center, tx, counters, max_queued: rate as u64 * 4 * QUEUE_SECONDS }
    }
}

impl IqSource for Capture {
    fn next_block(&mut self, wait: Duration) -> Option<Vec<i16>> {
        let b = self.src.next_block(wait);
        if let Some(iq) = b.as_ref().filter(|iq| !iq.is_empty() && !STOPPING.load(Ordering::Relaxed)) {
            let (c, bytes) = (&self.counters, iq.len() as u64 * 2);
            if c.queued.load(Ordering::Relaxed) + bytes > self.max_queued {
                c.lost.fetch_add(iq.len() as u64 / 2, Ordering::Relaxed);
            } else {
                c.queued.fetch_add(bytes, Ordering::Relaxed);
                let _ = self.tx.send((self.center, SystemTime::now(), iq.clone())); // fails only if the writer is gone
            }
        }
        b
    }
    fn tune(&mut self, center_hz: u32) -> Result<(), String> {
        self.src.tune(center_hz)?;
        self.center = center_hz;
        Ok(())
    }
    fn dropped(&self) -> u64 { self.src.dropped() }
    fn rate_hz(&self) -> u32 { self.src.rate_hz() }
}

/// The recording being written.
struct Open { w: WavWriter, part: PathBuf, name: String, center: u32, samples: u64 }

/// Writes the queued blocks into recordings of `file_samples` complex samples, until the queue's sender is dropped
/// or, with `stop` set, the queue is empty. A recording starts only after `settle` samples at one centre; those
/// before are not recorded (and not lost). Samples that could not be written are counted as lost and reported when
/// the next recording is saved.
#[allow(clippy::too_many_arguments)]
fn write_files(rx: Receiver<Block>, rate: u32, file_samples: u64, settle: u64, label: &str, dir: &Path, keep: Duration, counters: &Counters, stop: &AtomicBool) {
    let lost = &counters.lost;
    prune(dir, keep);
    let (mut cur, mut retry_at): (Option<Open>, Option<Instant>) = (None, None);
    // The centre now and the samples taken there since the tuner last moved.
    let mut steady = (0u32, 0u64);
    loop {
        let (center, taken, iq) = match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(block) => block,
            Err(RecvTimeoutError::Timeout) if !stop.load(Ordering::Relaxed) => continue,
            Err(_) => break, // the tuner is gone, or stopping and all queued blocks are written
        };
        counters.queued.fetch_sub(iq.len() as u64 * 2, Ordering::Relaxed);
        let n = iq.len() as u64 / 2;
        if steady.0 != center { steady = (center, 0); }
        steady.1 += n;
        if cur.as_ref().is_some_and(|f| f.center != center || f.samples >= file_samples) {
            close(cur.take(), dir, rate, lost);
            prune(dir, keep);
        }
        if cur.is_none() && steady.1 <= settle { continue; } // still moving: not recorded
        if cur.is_none() && retry_at.is_none_or(|t| Instant::now() >= t) {
            match open(dir, label, center, rate, taken) {
                Ok(f) => (cur, retry_at) = (Some(f), None),
                Err(e) => {
                    eprintln!("baseband capture {label}: {}: {e}", dir.display());
                    retry_at = Some(Instant::now() + RETRY);
                }
            }
        }
        let Some(f) = cur.as_mut() else { lost.fetch_add(n, Ordering::Relaxed); continue };
        match f.w.write(&iq) {
            Ok(()) => f.samples += n,
            Err(e) => {
                eprintln!("baseband capture {label}: {}: {e}", f.part.display());
                lost.fetch_add(n, Ordering::Relaxed);
                close(cur.take(), dir, rate, lost);
                retry_at = Some(Instant::now() + RETRY);
            }
        }
    }
    close(cur.take(), dir, rate, lost);
}

/// A new recording named for `at`, when its first block was taken (not when the writer gets to it: closing the last
/// recording on a share can take seconds); a later second when that name is taken (a retune in the same second).
fn open(dir: &Path, label: &str, center: u32, rate: u32, at: SystemTime) -> io::Result<Open> {
    let now = at;
    for k in 0..10 {
        let at: chrono::DateTime<chrono::Local> = (now + Duration::from_secs(k)).into();
        let name = baseband_file_name(label, center, &at.format("%Y%m%d_%H%M%S").to_string());
        if dir.join(&name).exists() { continue; }
        let part = dir.join(format!("{name}.part"));
        match WavWriter::create_rf64(&part, rate) {
            Ok(w) => return Ok(Open { w, part, name, center, samples: 0 }),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "no free recording name in the next 10 s"))
}

/// Completes `f` and gives it its finished name.
fn close(f: Option<Open>, dir: &Path, rate: u32, lost: &AtomicU64) {
    let Some(f) = f else { return };
    let lost = lost.swap(0, Ordering::Relaxed);
    let secs = f.samples / rate.max(1) as u64;
    match f.w.finish().and_then(|_| std::fs::rename(&f.part, dir.join(&f.name))) {
        Ok(()) if lost > 0 => eprintln!("baseband capture: saved {} ({secs} s, {lost} samples dropped)", f.name),
        Ok(()) => eprintln!("baseband capture: saved {} ({secs} s)", f.name),
        Err(e) => eprintln!("baseband capture: {}: {e}", f.part.display()),
    }
}

/// Deletes recordings in `dir`, finished or not, last written more than `keep` ago. Only sdrtrunk baseband names
/// (`NAME_HZ_baseband_yyyyMMdd_HHmmss.wav`, or that plus ".part") are considered.
fn prune(dir: &Path, keep: Duration) {
    let (Ok(entries), Some(cutoff)) = (std::fs::read_dir(dir), SystemTime::now().checked_sub(keep)) else { return };
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        if center_from_name(name.strip_suffix(".part").unwrap_or(name)).is_none() { continue; }
        if !e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < cutoff) { continue; }
        match std::fs::remove_file(e.path()) {
            Ok(()) => eprintln!("baseband capture: deleted {name} (older than {} h)", keep.as_secs() / 3600),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {} // another tuner's writer got there first
            Err(err) => eprintln!("baseband capture: {name}: {err}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sdrtrunk_source::wav::read_header;
    use std::sync::mpsc::sync_channel;

    fn tmp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("capture_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// (name, complex samples) of the files in `d`, by name; u64::MAX for one that is not a recording.
    fn recordings(d: &Path) -> Vec<(String, u64)> {
        let mut v: Vec<(String, u64)> = std::fs::read_dir(d).unwrap().flatten().map(|e| {
            let n = e.file_name().into_string().unwrap();
            let len = read_header(&mut std::fs::File::open(e.path()).unwrap()).map_or(u64::MAX, |i| i.data_len / 4);
            (n, len)
        }).collect();
        v.sort();
        v
    }

    #[test]
    fn rolls_at_length_and_on_retune_and_renames_when_done() {
        let d = tmp_dir("roll");
        let (tx, rx) = sync_channel(64);
        let block = vec![1i16; 100]; // 50 complex samples
        for _ in 0..5 { tx.send((851_000_000, SystemTime::now(), block.clone())).unwrap(); }
        tx.send((852_000_000, SystemTime::now(), block.clone())).unwrap();
        drop(tx);
        let c = Counters::default();
        write_files(rx, 100, 200, 0, "Airspy_X", &d, Duration::from_secs(3600), &c, &AtomicBool::new(false));
        let got = recordings(&d);
        let names: Vec<&str> = got.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(got.len(), 3, "{names:?}");
        assert!(names.iter().all(|n| n.ends_with(".wav") && center_from_name(n).is_some()), "{names:?}");
        assert_eq!(names.iter().filter(|n| n.starts_with("Airspy_X_851000000_baseband_")).count(), 2, "{names:?}");
        let mut lens: Vec<u64> = got.iter().map(|(_, l)| *l).collect();
        lens.sort();
        assert_eq!(lens, [50, 50, 200], "200 then the rest at 851 MHz, 50 at 852 MHz");
        assert_eq!(c.lost.load(Ordering::Relaxed), 0);
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn records_only_once_the_centre_holds() {
        let d = tmp_dir("settle");
        let (tx, rx) = sync_channel(64);
        let block = vec![1i16; 100]; // 50 complex samples; settle: 100 samples
        for hz in [851_000_000, 852_000_000, 851_000_000, 851_000_000, 851_000_000, 851_000_000] { tx.send((hz, SystemTime::now(), block.clone())).unwrap(); }
        drop(tx);
        let c = Counters::default();
        write_files(rx, 100, 1000, 100, "Airspy_X", &d, Duration::from_secs(3600), &c, &AtomicBool::new(false));
        let got = recordings(&d);
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(got[0].0.contains("_851000000_baseband_") && got[0].1 == 100, "{got:?}: the last two blocks, once 100 samples held");
        assert_eq!(c.lost.load(Ordering::Relaxed), 0, "skipped while settling is not lost");
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn unwritable_folder_counts_samples_lost() {
        let d = std::env::temp_dir().join(format!("capture_missing_{}", std::process::id()));
        let (tx, rx) = sync_channel(4);
        tx.send((851_000_000, SystemTime::now(), vec![0i16; 20])).unwrap();
        tx.send((851_000_000, SystemTime::now(), vec![0i16; 20])).unwrap();
        drop(tx);
        let c = Counters::default();
        write_files(rx, 100, 200, 0, "Airspy_X", &d, Duration::from_secs(3600), &c, &AtomicBool::new(false));
        assert_eq!(c.lost.load(Ordering::Relaxed), 20, "both blocks; the second waits for the retry, not a new error");
        assert!(!d.exists());
    }

    #[test]
    fn stop_completes_the_recording_once_the_queue_is_written() {
        let d = tmp_dir("stop");
        let (tx, rx) = sync_channel(64);
        for _ in 0..3 { tx.send((851_000_000, SystemTime::now(), vec![1i16; 100])).unwrap(); }
        let stop = AtomicBool::new(true);
        // The tuner is still there (tx not dropped): only the stop ends the writer.
        write_files(rx, 100, 1000, 0, "Airspy_X", &d, Duration::from_secs(3600), &Counters::default(), &stop);
        let got = recordings(&d);
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(got[0].0.ends_with(".wav") && got[0].1 == 150, "{got:?}: all three queued blocks, renamed");
        drop(tx);
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn named_for_when_the_first_block_was_taken() {
        use chrono::TimeZone;
        let d = tmp_dir("name");
        let (tx, rx) = sync_channel(4);
        let taken: SystemTime = chrono::Local.with_ymd_and_hms(2026, 12, 18, 12, 0, 0).unwrap().into();
        tx.send((851_000_000, taken, vec![1i16; 100])).unwrap();
        tx.send((851_000_000, taken + Duration::from_millis(500), vec![1i16; 100])).unwrap();
        drop(tx);
        write_files(rx, 100, 1000, 0, "Airspy_X", &d, Duration::from_secs(3600), &Counters::default(), &AtomicBool::new(false));
        let got = recordings(&d);
        assert_eq!(got, [("Airspy_X_851000000_baseband_20261218_120000.wav".to_string(), 100)]);
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn prune_deletes_only_old_baseband_recordings() {
        let d = tmp_dir("prune");
        let old = SystemTime::now() - Duration::from_secs(25 * 3600);
        let make = |name: &str, at: Option<SystemTime>| {
            let f = std::fs::File::create(d.join(name)).unwrap();
            if let Some(t) = at { f.set_modified(t).unwrap(); }
        };
        make("A_851000000_baseband_20261217_120000.wav", Some(old));
        make("A_851000000_baseband_20261217_123000.wav.part", Some(old));
        make("A_851000000_baseband_20261218_120000.wav", None);
        make("notes.wav", Some(old));
        make("20261217_120000_SGCo_TG233.mp3", Some(old));
        prune(&d, Duration::from_secs(24 * 3600));
        let left: Vec<String> = recordings(&d).into_iter().map(|(n, _)| n).collect();
        assert_eq!(left, ["20261217_120000_SGCo_TG233.mp3", "A_851000000_baseband_20261218_120000.wav", "notes.wav"]);
        std::fs::remove_dir_all(d).ok();
    }

    /// A tuner giving `left` blocks of 50 complex samples, then the end.
    struct Fake { left: usize }
    impl IqSource for Fake {
        fn next_block(&mut self, _: Duration) -> Option<Vec<i16>> {
            (self.left > 0).then(|| { self.left -= 1; vec![1; 100] })
        }
        fn tune(&mut self, _: u32) -> Result<(), String> { Ok(()) }
        fn dropped(&self) -> u64 { 0 }
        fn rate_hz(&self) -> u32 { 100 }
    }

    #[test]
    fn capture_passes_blocks_through_and_records_each_centre() {
        let d = tmp_dir("tee");
        let mut c = Capture::start(Box::new(Fake { left: 4 }), 851_000_000, "Airspy_X".into(), d.clone(), Duration::from_secs(3600), 0);
        assert_eq!(c.next_block(Duration::ZERO).map(|b| b.len()), Some(100), "the decoder still gets every block");
        c.next_block(Duration::ZERO);
        c.tune(852_000_000).unwrap();
        c.next_block(Duration::ZERO);
        drop(c);
        let deadline = Instant::now() + Duration::from_secs(5);
        let got = loop {
            let got = recordings(&d);
            if (got.len() == 2 && got.iter().all(|(n, _)| n.ends_with(".wav"))) || Instant::now() > deadline { break got; }
            std::thread::sleep(Duration::from_millis(20));
        };
        let has = |hz: u32, n: u64| got.iter().any(|(name, l)| name.contains(&format!("_{hz}_baseband_")) && *l == n);
        assert!(has(851_000_000, 100) && has(852_000_000, 50), "{got:?}");
        std::fs::remove_dir_all(d).ok();
    }
}
