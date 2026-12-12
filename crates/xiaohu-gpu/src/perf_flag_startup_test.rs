use std::process::Command;
use std::thread;

// Each child has a fresh flag cell and an isolated process environment.
pub(super) fn check(name: &str, init: fn(), enabled: fn() -> bool) {
    const CHILD: &str = "XIAOHU_TEST_STARTUP_FLAG";
    if std::env::var(CHILD).as_deref() != Ok(name) {
        let current = thread::current();
        let test = current.name().unwrap();
        for value in [None, Some("yes")] {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child
                .args(["--exact", test])
                .env(CHILD, name)
                .env_remove(name);
            if let Some(value) = value {
                child.env(name, value);
            }
            assert!(child.status().unwrap().success());
        }
        return;
    }

    let startup = thread::current().id();
    let writes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = writes.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(move || {
            assert_eq!(thread::current().id(), startup);
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            thread::sleep(std::time::Duration::from_millis(10));
            std::io::sink()
        })
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();
    assert!(!thread::spawn(enabled).join().unwrap());
    init();
    assert_eq!(
        thread::spawn(enabled).join().unwrap(),
        std::env::var_os(name).is_some()
    );
    init();
    assert_eq!(writes.load(std::sync::atomic::Ordering::Relaxed), 1);
}
