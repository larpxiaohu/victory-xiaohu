//! Per-test temporary home directory guard.
//!
//! Prevents unit tests from resolving or writing paths inside the user's real
//! `%LOCALAPPDATA%\victory` profile, even when `cargo test` is run by hand
//! without redirected environment variables.
//!
//! Compiled only under `#[cfg(any(test, feature = "test-support"))]` (enabled
//! solely through `[dev-dependencies]`, never in production builds).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static CURRENT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// RAII guard that binds the current test thread to a fresh unique temporary
/// directory under `std::env::temp_dir()` and removes it on drop.
pub struct TestHome {
    root: PathBuf,
    prev: Option<PathBuf>,
}

impl TestHome {
    /// Creates a unique temporary home directory and binds it to this thread.
    pub fn new(label: &str) -> Self {
        let safe: String = label
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "xiaohu-test-home-{safe}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create per-test home directory");
        let prev = CURRENT.with(|slot| slot.borrow_mut().replace(root.clone()));
        Self { root, prev }
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    pub fn data_dir(&self) -> PathBuf {
        self.root.join("data")
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.root.join("cache-v3")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    pub fn settings_ini(&self) -> PathBuf {
        self.root.join("settings.ini")
    }

    pub fn victory_settings(&self) -> PathBuf {
        self.root.join("victory-settings.txt")
    }
}

impl Drop for TestHome {
    fn drop(&mut self) {
        CURRENT.with(|slot| {
            *slot.borrow_mut() = self.prev.take();
        });
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Returns the active per-test home directory for this thread, if any.
pub fn current() -> Option<PathBuf> {
    CURRENT.with(|slot| slot.borrow().clone())
}

/// Returns the active per-test home directory for this thread, or panics with
/// a clear message refusing to resolve a real user-profile path.
pub fn require(what: &str) -> PathBuf {
    current().unwrap_or_else(|| {
        panic!(
            "test attempted to resolve real-profile path ({what}) without a TestHome; \
             construct `let _home = xiaohu_core::test_home::TestHome::new(\"...\");` in the test"
        )
    })
}

/// Returns the real `%LOCALAPPDATA%\victory` directory derived strictly from
/// `USERPROFILE` (ignoring redirected `LOCALAPPDATA`, `VICTORY_HOME`,
/// `XIAOHU_HOME`, and `VICTORY_MENU_FILE`). Read-only use only.
pub fn real_user_victory_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(|p| PathBuf::from(p).join("AppData").join("Local").join("victory"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|p| PathBuf::from(p).join(".cache").join("victory"))
    }
}

/// Asserts that a file write target in a unit test is absolute, outside the
/// user's real `%LOCALAPPDATA%\victory` profile, and inside either the active
/// [`TestHome`] or `std::env::temp_dir()`.
pub fn assert_safe_write_path(path: &Path, what: &str) {
    assert!(
        path.is_absolute(),
        "test attempted to write {what} to relative path {path:?}; use TestHome or a temp dir"
    );
    let norm = |p: &Path| {
        p.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    };
    let target = norm(path);
    if let Some(real_dir) = real_user_victory_dir() {
        let real = norm(&real_dir);
        assert!(
            target != real && !target.starts_with(&format!("{real}\\")),
            "test attempted to write {what} inside real user profile: {}",
            path.display()
        );
    }
    let allowed_temp = norm(&std::env::temp_dir());
    let allowed_home = current().map(|h| norm(&h));
    let in_temp = target.starts_with(&format!("{allowed_temp}\\"));
    let in_home = allowed_home
        .as_ref()
        .is_some_and(|h| target == *h || target.starts_with(&format!("{h}\\")));
    assert!(
        in_temp || in_home,
        "test attempted to write {what} outside TestHome/temp_dir: {}",
        path.display()
    );
}
