use std::path::Path;
use xiaohu_pipeline::{Cache, CacheKey};

// Generated from clean, isolated old and new release translations by the
// shader_reuse example. Embedding binds the trusted records to the binary.
const ENTRIES: &str = include_str!("reuse.txt");

/// Promote verified translations before offline preload starts its workers.
pub fn reuse_preload_entries(dir: &Path) {
    if ENTRIES.is_empty() || std::env::var("XIAOHU_SHADER_OUTPUT_REUSE").as_deref() != Ok("1") {
        return;
    }
    let Ok(cache) = Cache::open(dir) else { return };
    let promoted = promote(&cache, ENTRIES);
    tracing::info!(promoted, "shader preload: reused identical translations");
}

fn promote(cache: &Cache, entries: &str) -> usize {
    let mut promoted = 0;
    for line in entries.lines() {
        let Some((sources, targets)) = line.split_once(" : ") else {
            continue;
        };
        let mut sources = sources.split_ascii_whitespace();
        let Some(digest) = sources.next().and_then(|s| blake3::Hash::from_hex(s).ok()) else {
            continue;
        };
        let mut missing = targets
            .split_ascii_whitespace()
            .filter_map(CacheKey::from_hex)
            .filter(|key| !cache.path_for(key).is_file())
            .peekable();
        if missing.peek().is_none() {
            continue;
        }
        let bytes = sources
            .filter_map(CacheKey::from_hex)
            .filter_map(|key| cache.read_bytes(&key))
            .find(|bytes| blake3::hash(bytes) == digest);
        if let Some(bytes) = bytes {
            for key in missing {
                if cache.write_bytes(&key, &bytes).is_ok() {
                    promoted += 1;
                }
            }
        }
    }
    promoted
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn shader_output_reuse_checks_metadata_and_preserves_existing_entries() {
        let dir = std::env::temp_dir().join(format!(
            "shader-reuse-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cache = Cache::open(&dir).unwrap();
        let key = |i| CacheKey::from_parts("shader.dxil", 2, &[&[i]]);
        let expected = b"VSH1-same-dxil-metadata-A";
        let other = b"VSH1-same-dxil-metadata-B";
        let row = format!(
            "{} {} {} : {} {}",
            blake3::hash(expected),
            key(0).to_hex(),
            key(1).to_hex(),
            key(2).to_hex(),
            key(3).to_hex()
        );
        cache.write_bytes(&key(0), other).unwrap();
        cache.write_bytes(&key(3), other).unwrap();
        assert_eq!(promote(&cache, &row), 0);
        assert!(cache.read_bytes(&key(2)).is_none());
        cache.write_bytes(&key(1), expected).unwrap();
        assert_eq!(promote(&cache, &row), 1);
        assert_eq!(cache.read_bytes(&key(2)).unwrap(), expected.as_slice());
        assert_eq!(cache.read_bytes(&key(3)).unwrap(), other.as_slice());
        assert_eq!(promote(&cache, &row), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
