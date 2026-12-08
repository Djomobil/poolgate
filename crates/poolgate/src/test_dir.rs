//! Folders the unit tests make in the temp directory, each removed by a guard.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A folder of the test's own in the temp directory, `poolgate-<tag>-<random>`, removed with
/// everything in it when the guard is dropped.
///
/// A store or a server opened on the folder may keep files open until the test's runtime is
/// gone, which happens after the test body; on Windows such a folder cannot be removed yet.
/// It is then removed when the test's thread ends, which libtest waits for before it reports
/// the test.
pub(crate) struct TestDir {
    path: PathBuf,
}

impl TestDir {
    /// Creates the folder.
    pub(crate) fn new(tag: &str) -> TestDir {
        let dir = Self::unmade(tag);
        std::fs::create_dir_all(&dir.path).unwrap();
        dir
    }

    /// Names the folder without creating it, for a test of what creates it.
    pub(crate) fn unmade(tag: &str) -> TestDir {
        TestDir { path: std::env::temp_dir().join(format!("poolgate-{tag}-{}", uuid::Uuid::new_v4().simple())) }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if std::fs::remove_dir_all(&self.path).is_ok() || !self.path.exists() {
            return;
        }
        let queued = LATE_REMOVALS.try_with(|late| late.0.borrow_mut().push(self.path.clone())).is_ok();
        if !queued {
            remove_with_retries(&self.path);
        }
    }
}

/// Longest wait, once the test's thread ends, for files that are still open in a folder.
const LATE_REMOVAL_WAIT: Duration = Duration::from_secs(10);

/// Folders whose removal waits for the end of the thread, removed by the destructor.
struct LateRemovals(RefCell<Vec<PathBuf>>);

impl Drop for LateRemovals {
    fn drop(&mut self) {
        for path in self.0.take() {
            remove_with_retries(&path);
        }
    }
}

thread_local! {
    static LATE_REMOVALS: LateRemovals = const { LateRemovals(RefCell::new(Vec::new())) };
}

/// Tries to remove `path` until it is gone, for at most `LATE_REMOVAL_WAIT`.
fn remove_with_retries(path: &Path) {
    let started = Instant::now();
    while std::fs::remove_dir_all(path).is_err() && path.exists() && started.elapsed() < LATE_REMOVAL_WAIT {
        std::thread::sleep(Duration::from_millis(20));
    }
}
