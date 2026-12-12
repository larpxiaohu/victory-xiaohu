//! The table of everything we implement.

use std::sync::LazyLock;

use crate::modules;

/// One function we implement, under the name the title imports (`#n` for an
/// ordinal).
#[derive(Debug, Clone, Copy)]
pub struct HleExport {
    pub name: &'static str,
    pub address: usize,
}

impl HleExport {
    #[doc(hidden)]
    pub fn instrumentable(
        name: &'static str,
        address: usize,
        entry: usize,
        count: &'static std::sync::atomic::AtomicU64,
    ) -> Self {
        let address = crate::export_counts::register(address, entry, count);
        Self { name, address }
    }
}

/// A group of implementations and the DLL names they answer for.
#[derive(Debug)]
pub struct HleModule {
    /// Human-readable name, e.g. "kernel".
    pub name: &'static str,
    /// Lower-case DLL names served. A trailing `*` matches a prefix, which
    /// covers versioned API sets (`api-ms-win-core-libraryloader-l1-2-0.dll`).
    pub dlls: &'static [&'static str],
    pub exports: Vec<HleExport>,
}

impl HleModule {
    pub fn serves(&self, dll: &str) -> bool {
        let dll = dll.to_ascii_lowercase();
        self.dlls
            .iter()
            .any(|pattern| match pattern.strip_suffix('*') {
                Some(prefix) => dll.starts_with(prefix),
                None => dll == *pattern,
            })
    }
}

/// Declares an export whose Rust name equals the imported name.
#[macro_export]
macro_rules! hle_export {
    ($f:ident) => { $crate::hle_export!(stringify!($f), $f) };
    ($name:expr, $f:path) => {{
        static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        // Win64 passes no arguments in the arithmetic flags. Keep all registers,
        // stack arguments and the original return address (used by Sleep).
        #[unsafe(naked)]
        unsafe extern "system" fn entry() {
            core::arch::naked_asm!(
                "lock inc qword ptr [rip + {count}]",
                "jmp {target}",
                count = sym CALLS, target = sym $f,
            )
        }
        $crate::HleExport::instrumentable($name, $f as *const () as usize, entry as *const () as usize, &CALLS)
    }};
}

static REGISTRY: LazyLock<Vec<HleModule>> = LazyLock::new(|| {
    if xiaohu_gpu::diag_hle_calls() {
        crate::export_counts::instrument(modules::all)
    } else {
        modules::all()
    }
});

/// All modules we implement.
pub fn registry() -> &'static [HleModule] {
    &REGISTRY
}

pub(crate) fn lookup(dll: &str, name: &str) -> Option<usize> {
    lookup_in(registry(), dll, name)
}

/// The address `name` in `dll` resolves to among `modules`: the first module
/// that serves `dll` and exports it, in the order given. Split out of
/// [`lookup`] so that precedence between two modules serving the same name can
/// be tested without the process's own registry.
pub(crate) fn lookup_in(modules: &[HleModule], dll: &str, name: &str) -> Option<usize> {
    modules
        .iter()
        .filter(|m| m.serves(dll))
        .flat_map(|m| m.exports.iter())
        .find(|e| e.name == name)
        .map(|e| e.address)
}
