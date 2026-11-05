//! Deleting for good: Shift+Delete, which skips the Trash.
//!
//! Explorer's delete verb recycles unless the Shift key is down when it runs
//! (`DeleteItemsInDataObject` in shell32 asks `GetKeyState(VK_SHIFT)` and only
//! passes `FOF_ALLOWUNDO` without it; `DeleteItemsThreadProc` is the thread
//! that calls it). The file operation then deletes without a way back, and
//! Undo has nothing to undo (`docs/file-browser-findings.md` §2.11).
//!
//! How it is done is not from Windows. Removing a million small files is
//! mostly waiting for the file system, one `unlink` after another, so the work
//! is spread over a few threads:
//!
//! 1. The folders below the selection are listed level by level (the
//!    listing itself runs on all threads, with [`dirscan`]) and everything is
//!    counted, so the progress bar knows its total.
//! 2. Files are removed in chunks. A thread that lists a folder puts the
//!    names in chunks on a shared queue, and every thread takes chunks from
//!    it, so one folder with a million files is shared as well as many small
//!    folders. A folder is never changed while it is listed.
//! 3. Folders go last, the deepest level first, so each is empty when its
//!    turn comes.
//!
//! Symbolic links are removed, never followed. The first failure stops the
//! operation (what was removed stays removed), and so does Cancel.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use crate::dirscan::{self, Scratch};
use crate::fileops::Progress;

/// Names per chunk of files on the queue.
const CHUNK: usize = 512;
/// The most threads: the file system's own locking stops helping after this.
const MAX_THREADS: usize = 8;
/// Folders on one level that are worth removing on several threads.
const PARALLEL_DIRS: usize = 256;

/// What a [`purge`] did.
#[derive(Debug, Default)]
pub struct Purged {
    /// The item that couldn't be removed and why; the operation stopped there.
    pub error: Option<(PathBuf, io::Error)>,
    pub cancelled: bool,
}

/// Removes `paths` and everything below them, without the Trash, reporting
/// to `progress` (one unit per file, link or folder) and stopping when it is
/// cancelled.
pub fn purge(paths: &[PathBuf], progress: &Progress) -> Purged {
    if let Some(first) = paths.first() {
        progress.set_item(first, first.parent().unwrap_or(first));
    }
    let threads = thread::available_parallelism().map_or(2, usize::from).clamp(2, MAX_THREADS);
    let Some(survey) = survey(paths, threads, progress) else {
        return Purged { error: None, cancelled: true };
    };
    if let Some(error) = survey.refused {
        return Purged { error: Some(error), cancelled: false };
    }
    progress.begin(survey.items.max(1));

    let job = Job {
        dirs: survey.levels.iter().flatten().map(PathBuf::as_path).collect(),
        cursor: AtomicUsize::new(0),
        queue: Mutex::new(survey.loose.chunks(CHUNK).map(<[PathBuf]>::to_vec).collect()),
        scanning: AtomicUsize::new(0),
        failed: AtomicBool::new(false),
        error: Mutex::new(None),
        progress,
    };
    run_threads(threads, || job.work());
    if !job.failed.load(Ordering::Relaxed) && !progress.is_cancelled() {
        // The folders, deepest first, each level once the one below is gone.
        for level in survey.levels.iter().rev() {
            if job.failed.load(Ordering::Relaxed) || progress.is_cancelled() {
                break;
            }
            if level.len() >= PARALLEL_DIRS {
                let next = AtomicUsize::new(0);
                run_threads(threads, || {
                    while let Some(dir) = level.get(next.fetch_add(1, Ordering::Relaxed)) {
                        if job.failed.load(Ordering::Relaxed) || progress.is_cancelled() {
                            break;
                        }
                        job.remove_dir(dir);
                    }
                });
            } else {
                for dir in level {
                    if job.failed.load(Ordering::Relaxed) || progress.is_cancelled() {
                        break;
                    }
                    job.remove_dir(dir);
                }
            }
        }
    }
    let error = job.error.into_inner().unwrap_or(None);
    Purged { cancelled: error.is_none() && progress.is_cancelled(), error }
}

/// What lies below the selection.
struct Survey {
    /// Files and links that were selected themselves.
    loose: Vec<PathBuf>,
    /// The folders by depth: level 0 holds the selected folders.
    levels: Vec<Vec<PathBuf>>,
    /// Everything there is to remove.
    items: u64,
    /// A selected item that must not be removed.
    refused: Option<(PathBuf, io::Error)>,
}

/// Lists the folders level by level and counts the items. `None` when it
/// was cancelled meanwhile.
fn survey(paths: &[PathBuf], threads: usize, progress: &Progress) -> Option<Survey> {
    let mut out = Survey { loose: Vec::new(), levels: Vec::new(), items: 0, refused: None };
    let mut top = Vec::new();
    for path in paths {
        // A drive or `/` has no parent: it isn't something to delete.
        if path.parent().is_none() {
            out.refused = Some((path.clone(), io::Error::other("this can't be deleted")));
            return Some(out);
        }
        match path.symlink_metadata() {
            Ok(meta) if meta.is_dir() => top.push(path.clone()),
            Ok(_) => out.loose.push(path.clone()),
            // Gone already; nothing to do. Anything else fails when it is removed.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => out.loose.push(path.clone()),
        }
    }
    out.items = (out.loose.len() + top.len()) as u64;
    let mut level = top;
    while !level.is_empty() {
        let next = AtomicUsize::new(0);
        let found = run_threads(threads.min(level.len()), || {
            let mut scratch = Scratch::default();
            let (mut dirs, mut items) = (Vec::new(), 0u64);
            while let Some(dir) = level.get(next.fetch_add(1, Ordering::Relaxed)) {
                if progress.is_cancelled() {
                    break;
                }
                // An unreadable folder fails when it is removed.
                let _ = dirscan::scan(dir, &mut scratch, |entry| {
                    items += 1;
                    if entry.is_dir {
                        dirs.push(dir.join(entry.name));
                    }
                });
            }
            (dirs, items)
        });
        if progress.is_cancelled() {
            return None;
        }
        let mut below = Vec::new();
        for (dirs, items) in found {
            below.extend(dirs);
            out.items += items;
        }
        out.levels.push(level);
        level = below;
    }
    Some(out)
}

/// Runs `work` on `threads` threads (this one is one of them) and returns
/// what each gave back.
fn run_threads<T: Send>(threads: usize, work: impl Fn() -> T + Sync) -> Vec<T> {
    let work = &work;
    thread::scope(|scope| {
        let others: Vec<_> = (1..threads.max(1)).map(|_| scope.spawn(work)).collect();
        let mut out = vec![work()];
        out.extend(others.into_iter().filter_map(|t| t.join().ok()));
        out
    })
}

/// The shared state of the file-removing threads.
struct Job<'a> {
    /// Every folder, to list for its files.
    dirs: Vec<&'a Path>,
    /// The next of `dirs` to list.
    cursor: AtomicUsize,
    /// Chunks of files to remove.
    queue: Mutex<Vec<Vec<PathBuf>>>,
    /// Threads that are listing a folder and may add to `queue` yet.
    scanning: AtomicUsize,
    failed: AtomicBool,
    /// The first failure.
    error: Mutex<Option<(PathBuf, io::Error)>>,
    progress: &'a Progress,
}

impl Job<'_> {
    fn stopped(&self) -> bool {
        self.failed.load(Ordering::Relaxed) || self.progress.is_cancelled()
    }

    fn fail(&self, path: &Path, e: io::Error) {
        if let Ok(mut error) = self.error.lock() {
            error.get_or_insert_with(|| (path.to_path_buf(), e));
        }
        self.failed.store(true, Ordering::Relaxed);
    }

    /// One thread's share: chunks from the queue, else the next folder to
    /// list. Ends when there is nothing left and nobody can add more.
    fn work(&self) {
        let mut scratch = Scratch::default();
        while !self.stopped() {
            let chunk = self.queue.lock().ok().and_then(|mut q| q.pop());
            if let Some(chunk) = chunk {
                self.remove_files(&chunk);
            } else if let Some(&dir) = self.dirs.get(self.cursor.fetch_add(1, Ordering::Relaxed)) {
                self.scanning.fetch_add(1, Ordering::SeqCst);
                self.list(dir, &mut scratch);
                self.scanning.fetch_sub(1, Ordering::SeqCst);
            } else if self.scanning.load(Ordering::SeqCst) == 0 && self.queue.lock().is_ok_and(|q| q.is_empty()) {
                break;
            } else {
                // Another thread is listing a folder that will give chunks.
                thread::sleep(Duration::from_micros(200));
            }
        }
    }

    /// Puts the files of `dir` on the queue, chunk by chunk. The folders in
    /// it are left to their own turn (they were listed by the survey).
    fn list(&self, dir: &Path, scratch: &mut Scratch) {
        let mut chunk = Vec::new();
        let listed = dirscan::scan(dir, scratch, |entry| {
            if entry.is_dir {
                return;
            }
            chunk.push(dir.join(entry.name));
            if chunk.len() >= CHUNK
                && let Ok(mut queue) = self.queue.lock()
            {
                queue.push(std::mem::take(&mut chunk));
            }
        });
        if let Err(e) = listed {
            self.fail(dir, e);
        }
        if !chunk.is_empty()
            && let Ok(mut queue) = self.queue.lock()
        {
            queue.push(chunk);
        }
    }

    fn remove_files(&self, files: &[PathBuf]) {
        let mut done = 0;
        for file in files {
            if self.stopped() {
                break;
            }
            match std::fs::remove_file(file) {
                Ok(()) => {}
                // Gone meanwhile.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    self.fail(file, e);
                    break;
                }
            }
            done += 1;
        }
        self.progress.add(done);
    }

    fn remove_dir(&self, dir: &Path) {
        match std::fs::remove_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => self.fail(dir, e),
        }
        self.progress.add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("macsplorer-purge-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn removes_files_folders_and_what_is_in_them() {
        let root = scratch("tree");
        fs::write(root.join("a.txt"), "a").unwrap();
        fs::create_dir_all(root.join("dir/sub/deeper")).unwrap();
        fs::write(root.join("dir/b.txt"), "b").unwrap();
        fs::write(root.join("dir/sub/deeper/c.txt"), "c").unwrap();
        fs::create_dir(root.join("empty")).unwrap();
        fs::write(root.join("keep.txt"), "k").unwrap();
        let progress = Progress::default();
        let out = purge(&[root.join("a.txt"), root.join("dir"), root.join("empty")], &progress);
        assert!(out.error.is_none() && !out.cancelled, "{out:?}");
        assert!(!root.join("a.txt").exists() && !root.join("dir").exists() && !root.join("empty").exists());
        assert!(root.join("keep.txt").exists());
        // a.txt, dir, sub, deeper, b.txt, c.txt, empty.
        let view = progress.view();
        assert_eq!((view.done, view.total), (7, 7));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn many_files_in_one_folder_and_in_many() {
        let root = scratch("many");
        let flat = root.join("flat");
        fs::create_dir(&flat).unwrap();
        for i in 0..3000 {
            fs::write(flat.join(format!("{i}.txt")), "").unwrap();
        }
        let spread = root.join("spread");
        for i in 0..400 {
            let dir = spread.join(format!("d{i}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("f"), "").unwrap();
        }
        let progress = Progress::default();
        let out = purge(&[flat.clone(), spread.clone()], &progress);
        assert!(out.error.is_none(), "{out:?}");
        assert!(!flat.exists() && !spread.exists());
        let view = progress.view();
        assert_eq!(view.done, view.total);
        assert_eq!(view.total, 1 + 3000 + 1 + 400 * 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn links_are_removed_and_never_followed() {
        let root = scratch("links");
        let outside = root.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("precious"), "p").unwrap();
        let victim = root.join("victim");
        fs::create_dir(&victim).unwrap();
        std::os::unix::fs::symlink(&outside, victim.join("link")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("toplink")).unwrap();
        let out = purge(&[victim.clone(), root.join("toplink")], &Progress::default());
        assert!(out.error.is_none(), "{out:?}");
        assert!(!victim.exists() && root.join("toplink").symlink_metadata().is_err());
        assert!(outside.join("precious").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn something_already_gone_is_fine() {
        let root = scratch("gone");
        let out = purge(&[root.join("nothing")], &Progress::default());
        assert!(out.error.is_none() && !out.cancelled);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_drive_root_is_refused() {
        let out = purge(&[PathBuf::from("/")], &Progress::default());
        assert!(out.error.is_some());
    }

    #[test]
    fn cancel_before_the_work_starts_removes_nothing() {
        let root = scratch("cancel");
        fs::write(root.join("a"), "").unwrap();
        let progress = Progress::default();
        progress.cancel();
        let out = purge(&[root.join("a")], &progress);
        assert!(out.cancelled);
        assert!(root.join("a").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_failure_stops_and_names_the_item() {
        let root = scratch("fail");
        let locked = root.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("f"), "").unwrap();
        // The folder can't be changed, so its file can't be removed.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
            let out = purge(std::slice::from_ref(&locked), &Progress::default());
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
            // Running as root ignores the mode.
            if let Some((path, _)) = out.error {
                assert_eq!(path, locked.join("f"));
                assert!(locked.join("f").exists());
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    /// `PURGE_BENCH=<folder> cargo test -p macsplorer-core --release purge_speed -- --ignored --nocapture`
    /// removes that folder and says how long it took.
    #[test]
    #[ignore]
    fn purge_speed() {
        let Ok(dir) = std::env::var("PURGE_BENCH") else { return };
        let progress = Progress::default();
        let start = std::time::Instant::now();
        let out = purge(&[PathBuf::from(&dir)], &progress);
        println!("{} items in {:?}, {:?}", progress.view().total, start.elapsed(), out.error);
    }
}
