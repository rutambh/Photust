//! Live folder watcher built on `FindFirstChangeNotificationW`.
//!
//! The folder listing used to refresh only when the window regained focus (a
//! stand-in for a real watcher). Now a worker thread waits on the filesystem
//! notification handle for the current folder; once the folder has been quiet
//! for ~350 ms it sends a single `()` through a channel and the UI runs the
//! same path-anchored refresh it uses on focus. Focus refresh stays as a
//! fallback for network shares, which don't reliably deliver notifications.
//!
//! Design notes:
//! - The notification handle is created synchronously in `watch()` so changes
//!   made right after switching folders are not missed while a thread starts.
//! - `unwatch()` signals a stop event; the worker waits on both handles, so
//!   switching folders never blocks the UI thread and old workers exit at once.
//! - Non-recursive (subtree = false), matching the non-recursive folder scan.

use std::path::Path;

#[cfg(windows)]
mod imp {
    use super::Path;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::Arc;
    use std::thread;

    use crossbeam_channel::{unbounded, Receiver, Sender};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        CloseHandle, BOOL, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows::Win32::Storage::FileSystem::{
        FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
        FILE_NOTIFY_CHANGE, FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_FILE_NAME,
        FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    };
    use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects};

    /// Quiet period after the last filesystem event before asking the UI to
    /// rescan (a burst of writes from one save/copy becomes a single scan).
    const QUIET_MS: u32 = 350;

    const FILTER: FILE_NOTIFY_CHANGE = FILE_NOTIFY_CHANGE(
        FILE_NOTIFY_CHANGE_FILE_NAME.0
            | FILE_NOTIFY_CHANGE_SIZE.0
            | FILE_NOTIFY_CHANGE_LAST_WRITE.0
            | FILE_NOTIFY_CHANGE_CREATION.0,
    );

    /// Owned Win32 event used to stop a watcher worker.
    struct OwnedEvent(HANDLE);
    // A kernel event handle can be waited on / signaled from any thread.
    unsafe impl Send for OwnedEvent {}
    unsafe impl Sync for OwnedEvent {}

    impl Drop for OwnedEvent {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    #[derive(Clone)]
    struct StopEvent(Arc<OwnedEvent>);

    impl StopEvent {
        fn new() -> Option<Self> {
            let handle = unsafe { CreateEventW(None, BOOL(0), BOOL(0), None) }.ok()?;
            Some(Self(Arc::new(OwnedEvent(handle))))
        }
        fn signal(&self) {
            unsafe {
                let _ = SetEvent(self.0 .0);
            }
        }
        fn handle(&self) -> HANDLE {
            self.0 .0
        }
    }

    /// Owned change-notification handle (closed with FindCloseChangeNotification,
    /// not CloseHandle).
    struct NotifyHandle(HANDLE);
    // Moved once into the watcher thread.
    unsafe impl Send for NotifyHandle {}

    impl Drop for NotifyHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = FindCloseChangeNotification(self.0);
            }
        }
    }

    pub struct FolderWatcher {
        tx: Sender<()>,
        pub changed_rx: Receiver<()>,
        stop: Option<StopEvent>,
    }

    impl FolderWatcher {
        pub fn new() -> Self {
            let (tx, changed_rx) = unbounded();
            Self {
                tx,
                changed_rx,
                stop: None,
            }
        }

        /// Start watching `folder` (non-recursive). Replaces any previous watch.
        pub fn watch(&mut self, folder: &Path) {
            self.unwatch();
            self.stop = spawn(folder, self.tx.clone());
        }

        /// Stop watching; the worker exits immediately without joining.
        pub fn unwatch(&mut self) {
            if let Some(stop) = self.stop.take() {
                stop.signal();
            }
        }
    }

    impl Default for FolderWatcher {
        fn default() -> Self {
            Self::new()
        }
    }

    impl Drop for FolderWatcher {
        fn drop(&mut self) {
            self.unwatch();
        }
    }

    fn spawn(folder: &Path, tx: Sender<()>) -> Option<StopEvent> {
        let stop = StopEvent::new()?;
        let mut wide: Vec<u16> = folder.as_os_str().encode_wide().collect();
        wide.push(0);
        let notify = match unsafe {
            FindFirstChangeNotificationW(PCWSTR(wide.as_ptr()), BOOL(0), FILTER)
        } {
            Ok(h) if !h.is_invalid() => NotifyHandle(h),
            // Folder vanished / can't be watched: focus refresh still covers it.
            _ => return None,
        };
        let stop_thread = stop.clone();
        let spawned = thread::Builder::new()
            .name("photust-folder-watch".into())
            .spawn(move || watch_loop(notify, &tx, &stop_thread));
        match spawned {
            Ok(_) => Some(stop),
            Err(_) => None,
        }
    }

    fn watch_loop(notify: NotifyHandle, tx: &Sender<()>, stop: &StopEvent) {
        let handles = [stop.handle(), notify.0];
        let stop_idx = WAIT_OBJECT_0.0;
        let notify_idx = WAIT_OBJECT_0.0 + 1;

        'outer: loop {
            // Block until the folder changes or the watcher is stopped.
            let r = unsafe { WaitForMultipleObjects(&handles, BOOL(0), u32::MAX) };
            if r.0 != notify_idx {
                break;
            }
            // Debounce: re-arm, then keep waiting while events keep arriving.
            // A quiet window of QUIET_MS triggers exactly one refresh request.
            loop {
                if unsafe { FindNextChangeNotification(notify.0) }.is_err() {
                    break 'outer;
                }
                let r = unsafe { WaitForMultipleObjects(&handles, BOOL(0), QUIET_MS) };
                if r.0 == stop_idx {
                    break 'outer;
                } else if r.0 == notify_idx {
                    continue;
                } else if r == WAIT_TIMEOUT {
                    let _ = tx.send(());
                    break; // already re-armed: back to the blocking wait
                } else {
                    break 'outer;
                }
            }
        }
        // NotifyHandle closes the change handle on drop.
    }
}

#[cfg(not(windows))]
mod imp {
    use super::Path;
    use crossbeam_channel::{unbounded, Receiver};

    pub struct FolderWatcher {
        pub changed_rx: Receiver<()>,
    }

    impl FolderWatcher {
        pub fn new() -> Self {
            let (_tx, changed_rx) = unbounded();
            Self { changed_rx }
        }
        pub fn watch(&mut self, _folder: &Path) {}
        pub fn unwatch(&mut self) {}
    }
}

pub use imp::FolderWatcher;

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn watcher_reports_a_new_file_after_quiet_period() {
        let dir = std::env::temp_dir().join(format!("photust_watch_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut watcher = FolderWatcher::new();
        watcher.watch(&dir);
        std::fs::write(dir.join("new_photo.jpg"), b"x").unwrap();
        let got = watcher.changed_rx.recv_timeout(Duration::from_secs(5));
        assert!(got.is_ok(), "expected a change notification, got {got:?}");

        // After unwatching, further changes must stay quiet.
        watcher.unwatch();
        std::thread::sleep(Duration::from_millis(450));
        let _ = watcher.changed_rx.try_iter().count();
        std::fs::write(dir.join("another.jpg"), b"y").unwrap();
        std::thread::sleep(Duration::from_millis(800));
        assert!(
            watcher.changed_rx.try_recv().is_err(),
            "unwatched folder must not notify"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watcher_switches_folders_without_old_notifications() {
        let base = std::env::temp_dir().join(format!("photust_watch_sw_{}", std::process::id()));
        let a = base.join("a");
        let b = base.join("b");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();

        let mut watcher = FolderWatcher::new();
        watcher.watch(&a);
        watcher.watch(&b);
        std::thread::sleep(Duration::from_millis(200));
        let _ = watcher.changed_rx.try_iter().count();

        std::fs::write(a.join("ignored.jpg"), b"1").unwrap();
        std::thread::sleep(Duration::from_millis(700));
        assert!(
            watcher.changed_rx.try_recv().is_err(),
            "old folder must not notify after switching"
        );

        std::fs::write(b.join("seen.jpg"), b"2").unwrap();
        let got = watcher.changed_rx.recv_timeout(Duration::from_secs(5));
        assert!(got.is_ok(), "new folder should notify, got {got:?}");

        watcher.unwatch();
        let _ = std::fs::remove_dir_all(&base);
    }
}
