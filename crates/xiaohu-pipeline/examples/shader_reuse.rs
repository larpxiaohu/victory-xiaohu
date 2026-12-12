//! Release tool: shader_reuse OLD_SHADERS NEW_SHADERS OUTPUT (fresh trusted snapshots).
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::{Context, Result, ensure};

fn hex_name(name: &str, len: usize) -> bool {
    name.len() == len
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn scan(root: &Path, mut visit: impl FnMut(String, blake3::Hash)) -> Result<()> {
    for shard in fs::read_dir(root)? {
        let shard = shard?;
        let prefix = shard.file_name();
        let prefix = prefix.to_string_lossy();
        if !hex_name(&prefix, 2) || !shard.file_type()?.is_dir() {
            continue;
        }
        for entry in fs::read_dir(shard.path())? {
            let entry = entry?;
            let suffix = entry.file_name();
            let suffix = suffix.to_string_lossy();
            if !hex_name(&suffix, 62) || !entry.file_type()?.is_file() {
                continue;
            }
            let bytes =
                fs::read(entry.path()).with_context(|| entry.path().display().to_string())?;
            if bytes.starts_with(b"VSH1") {
                visit(format!("{prefix}{suffix}"), blake3::hash(&bytes));
            }
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    ensure!(
        args.len() == 3,
        "usage: shader_reuse OLD_SHADERS NEW_SHADERS OUTPUT"
    );
    let mut old = BTreeMap::<_, Vec<String>>::new();
    scan(Path::new(&args[0]), |key, hash| {
        old.entry(*hash.as_bytes()).or_default().push(key);
    })?;
    let mut new = BTreeMap::<_, Vec<String>>::new();
    scan(Path::new(&args[1]), |key, hash| {
        if old.contains_key(hash.as_bytes()) {
            new.entry(*hash.as_bytes()).or_default().push(key);
        }
    })?;
    let mut out = BufWriter::new(fs::File::create_new(&args[2])?);
    for (digest, mut current) in new {
        let mut previous = old.remove(&digest).expect("digest indexed by scan");
        previous.sort_unstable();
        current.sort_unstable();
        if previous != current {
            writeln!(
                out,
                "{} {} : {}",
                blake3::Hash::from_bytes(digest),
                previous.join(" "),
                current.join(" ")
            )?;
        }
    }
    out.flush()?;
    Ok(())
}
