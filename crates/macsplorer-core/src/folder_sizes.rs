//! View > Calculate folder sizes: the size of every folder in the open
//! listing, walked on worker threads while the window stays usable. Explorer
//! has no such option (its Size column is empty for folders), so this is not
//! from Windows; the walk itself is [`FolderSize`], the one Properties uses.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::properties::FolderSize;

/// Folders walked at the same time, each by [`THREADS_PER_WALK`] threads.
/// Several at once keep a folder full of small subfolders from waiting on
/// one big one, and a big one still gets threads of its own.
const WALKS: usize = 3;
const THREADS_PER_WALK: usize = 4;

/// One run over a list of folders. [`cancel`](Self::cancel) stops it, also
/// in the middle of a walk, so a new listing never waits for the old one.
#[derive(Default)]
pub struct SizeJob {
    stopped: std::sync::atomic::AtomicBool,
    walking: Mutex<Vec<Arc<FolderSize>>>,
}

impl SizeJob {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn cancel(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        for walk in self.walking.lock().unwrap().iter() {
            walk.cancel();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    /// Measures each folder in `dirs`, in order, and calls `report` with
    /// its total bytes as soon as it is known (from several threads). A
    /// folder cut short by [`cancel`](Self::cancel) is not reported. Blocks
    /// until the list is done: call from a worker.
    pub fn run(&self, dirs: &[PathBuf], report: impl Fn(&PathBuf, u64) + Sync) {
        let next = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..WALKS.min(dirs.len()) {
                scope.spawn(|| {
                    while !self.is_cancelled() {
                        let Some(dir) = dirs.get(next.fetch_add(1, Ordering::Relaxed)) else { break };
                        let walk = Arc::new(FolderSize::default());
                        self.walking.lock().unwrap().push(walk.clone());
                        // Cancelled between the check above and the push.
                        if self.is_cancelled() {
                            walk.cancel();
                        }
                        walk.measure_with_threads(dir, THREADS_PER_WALK);
                        self.walking.lock().unwrap().retain(|w| !Arc::ptr_eq(w, &walk));
                        if !self.is_cancelled() {
                            report(dir, walk.totals().bytes);
                        }
                    }
                });
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("macsplorer-fs-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reports_every_folder_with_everything_below_it() {
        let dir = scratch("all");
        fs::create_dir_all(dir.join("a/deep")).unwrap();
        fs::create_dir_all(dir.join("b")).unwrap();
        fs::create_dir_all(dir.join("empty")).unwrap();
        fs::write(dir.join("a/x"), [0u8; 10]).unwrap();
        fs::write(dir.join("a/deep/y"), [0u8; 5]).unwrap();
        fs::write(dir.join("b/z"), [0u8; 7]).unwrap();
        let dirs = [dir.join("a"), dir.join("b"), dir.join("empty")];
        let found = Mutex::new(Vec::new());
        SizeJob::new().run(&dirs, |path, bytes| found.lock().unwrap().push((path.clone(), bytes)));
        let mut found = found.into_inner().unwrap();
        found.sort();
        assert_eq!(found, [(dir.join("a"), 15), (dir.join("b"), 7), (dir.join("empty"), 0)]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_cancelled_job_reports_nothing() {
        let dir = scratch("cancel");
        fs::create_dir_all(dir.join("a")).unwrap();
        fs::write(dir.join("a/x"), [0u8; 10]).unwrap();
        let job = SizeJob::new();
        job.cancel();
        let reported = AtomicUsize::new(0);
        job.run(&[dir.join("a")], |_, _| {
            reported.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(reported.load(Ordering::Relaxed), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_folders_is_fine() {
        SizeJob::new().run(&[], |_, _| panic!("nothing to report"));
    }
}
