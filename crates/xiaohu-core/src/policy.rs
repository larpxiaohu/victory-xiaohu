//! Rule #1, enforced at runtime: game-derived data never lands in the repo.
//!
//! Everything Xiaohu produces from the user's files (converted assets,
//! prepared images, shader caches, crash dumps) is as much "from the game"
//! as the files themselves. Every tool that writes such output must call
//! [`ensure_outside_repo`] on the destination first.

use std::path::{Component, Path, PathBuf};

/// Marker file at the root of the source tree.
pub const ROOT_MARKER: &str = ".xiaohu-root";

/// All recognized source-tree root markers (catches Xiaohu / Victory / Xiaohu clones).
const ROOT_MARKERS: [&str; 3] = [ROOT_MARKER, ".victory-root", ".xiaohu-root"];

fn has_root_marker(dir: &Path) -> bool {
    ROOT_MARKERS.iter().any(|m| dir.join(m).is_file())
}

#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error(
        "refusing to use {path} for game-derived data: it is inside the Xiaohu source tree \
         ({root}). Keep game files, caches and outputs outside the repository"
    )]
    InsideRepo { path: PathBuf, root: PathBuf },
    #[error("cannot resolve {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

/// Returns `Ok` only if `path` is outside every Xiaohu source tree.
///
/// `path` does not have to exist yet. It is refused when one of its
/// ancestors contains the [`ROOT_MARKER`] file: the tree this binary was
/// built from, or any other clone or copy of the repository.
///
/// The tree is found by its marker at run time and not by
/// the manifest directory cargo gives at build time: that would put the build machine's
/// absolute source path in every binary, and such a path can name the
/// account of whoever built it. (A tree counted only when its marker was
/// there, so the marker alone refuses the same paths.)
pub fn ensure_outside_repo(path: &Path) -> Result<(), PolicyError> {
    let resolved = resolve(path)?;

    for ancestor in resolved.ancestors() {
        if has_root_marker(ancestor) {
            return Err(PolicyError::InsideRepo {
                path: path.to_path_buf(),
                root: ancestor.to_path_buf(),
            });
        }
    }
    Ok(())
}

/// True if `path` is `root` or lies below it, after resolving symlinks and
/// `..` (neither path has to exist yet). Compares whole components, so
/// `cache-v3` is not inside `cache`.
pub fn is_within(path: &Path, root: &Path) -> Result<bool, PolicyError> {
    Ok(resolve(path)?.starts_with(resolve(root)?))
}

/// Canonicalizes the longest existing prefix of `path` and re-appends the
/// rest, so that paths which do not exist yet can still be compared.
fn resolve(path: &Path) -> Result<PathBuf, PolicyError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|source| PolicyError::Io {
                path: path.to_path_buf(),
                source,
            })?
            .join(path)
    };

    let mut existing = absolute.as_path();
    let mut rest = Vec::new();
    loop {
        match std::fs::canonicalize(existing) {
            Ok(canon) => {
                let mut out = canon;
                for component in rest.iter().rev() {
                    out.push(component);
                }
                return Ok(normalize(&out));
            }
            Err(source) => match (existing.parent(), existing.file_name()) {
                (Some(parent), Some(name)) => {
                    rest.push(name.to_os_string());
                    existing = parent;
                }
                // `file_name()` is None for a trailing `..`; keep it so `normalize` resolves it.
                (Some(parent), None) if existing.ends_with("..") => {
                    rest.push("..".into());
                    existing = parent;
                }
                _ => {
                    return Err(PolicyError::Io {
                        path: path.to_path_buf(),
                        source,
                    });
                }
            },
        }
    }
}

/// Removes `.` and resolves `..` lexically (only used on the non-existing tail).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_dot_dot_in_missing_tail() {
        let base = std::env::temp_dir().join("xiaohu-policy-no-such");
        let path = base.join("a").join("..").join("b");
        let resolved = resolve(&path).expect("a `..` in the missing tail must resolve lexically");
        assert_eq!(resolved, resolve(&base.join("b")).unwrap());
    }

    /// The tree this crate is built from is refused by its marker, as it
    /// was when its path was compiled in.
    #[test]
    fn rejects_the_tree_it_is_built_from() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
        assert!(root.join(ROOT_MARKER).is_file(), "the source tree has its marker");
        for inside in [root.join("target").join("cache"), root.join("crates").join("xiaohu-core").join("out")] {
            match ensure_outside_repo(&inside) {
                Err(PolicyError::InsideRepo { root: found, .. }) => {
                    assert_eq!(found, std::fs::canonicalize(&root).expect("the source tree"));
                }
                other => panic!("expected InsideRepo for {inside:?}, got {other:?}"),
            }
        }
    }

    /// No absolute source path is compiled into the library: only tests
    /// may name `CARGO_MANIFEST_DIR`.
    #[test]
    fn no_source_path_is_compiled_in_outside_tests() {
        let needle = concat!("env!(\"CARGO_", "MANIFEST_DIR\")");
        for (name, text) in [("policy.rs", include_str!("policy.rs")), ("config.rs", include_str!("config.rs"))] {
            let code = text.split("#[cfg(test)]").next().expect("the part before the tests");
            assert!(!code.contains(needle), "{name} compiles the source path in");
        }
    }

    #[test]
    fn is_within_compares_whole_components() {
        let base = std::env::temp_dir().join("xiaohu-policy-within");
        assert!(is_within(&base.join("cache").join("sub"), &base.join("cache")).unwrap());
        assert!(!is_within(&base.join("cache-v3"), &base.join("cache")).unwrap());
    }
}
