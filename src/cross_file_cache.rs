//! Per-file data of the cross-file duplicate passes, kept between runs.
//!
//! A hit needs the same path, content, binary and config.
//! An unreadable or foreign cache counts as empty.

use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHasher};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tree_sitter::Parser;

use crate::files::SourceFile;

/// Rewrite once more than 1/8 of the files missed.
/// A rewrite costs about a quarter of a full re-parse.
const REWRITE_MISS_DIVISOR: usize = 8;

/// Each file's source with its `extract` data, cached per file.
/// A file unchanged since the last write skips `extract`.
/// An unreadable file yields an empty source and `T::default()`.
pub fn extract_per_file<T>(
    files: &[&SourceFile],
    cache_dir: Option<&Path>,
    pass: &str,
    config: impl Hash,
    extract: impl Fn(&mut Parser, &SourceFile, &str) -> T + Sync,
) -> Vec<(String, T)>
where
    T: Default + Clone + Serialize + DeserializeOwned + Send + Sync,
{
    let config_key = fx_hash(config);
    let cache = cache_dir
        .zip(binary_stamp())
        .map(|(dir, stamp)| (dir.join(format!("{pass}-{config_key:016x}.bin")), stamp));
    let cached: FxHashMap<PathBuf, (u64, T)> = cache
        .as_ref()
        .map(|(path, stamp)| read_cache(path, *stamp))
        .unwrap_or_default();

    // (source, data, content hash when cached, extracted this run)
    let per_file: Vec<(String, T, Option<u64>, bool)> = files
        .par_iter()
        .map_init(Parser::new, |parser, file| {
            let Ok(source) = std::fs::read_to_string(&file.path) else {
                return (String::new(), T::default(), None, false);
            };
            let hash = cache.is_some().then(|| fx_hash(&source));
            let hit = hash.and_then(|hash| {
                cached
                    .get(&file.path)
                    .filter(|(cached_hash, _)| *cached_hash == hash)
            });
            match hit {
                Some((_, cached_data)) => (source, cached_data.clone(), hash, false),
                None => {
                    let fresh = extract(parser, file, &source);
                    (source, fresh, hash, true)
                }
            }
        })
        .collect();

    let misses = per_file
        .iter()
        .filter(|(_, _, _, extracted)| *extracted)
        .count();
    if let Some((path, stamp)) = cache
        && misses.saturating_mul(REWRITE_MISS_DIVISOR) > files.len()
    {
        let entries: Vec<(&Path, u64, &T)> = files
            .iter()
            .zip(&per_file)
            .filter_map(|(file, (_, file_data, hash, _))| {
                Some((file.path.as_path(), (*hash)?, file_data))
            })
            .collect();
        // A failed write only leaves the next run cold.
        write_cache(&path, &(stamp, entries)).ok();
    }

    per_file
        .into_iter()
        .map(|(source, file_data, _, _)| (source, file_data))
        .collect()
}

/// Identity of the running binary, from its size and mtime.
fn binary_stamp() -> Option<u64> {
    let meta = std::env::current_exe().ok()?.metadata().ok()?;
    let mut hasher = FxHasher::default();
    meta.len().hash(&mut hasher);
    meta.modified().ok()?.hash(&mut hasher);
    Some(hasher.finish())
}

fn fx_hash(value: impl Hash) -> u64 {
    let mut hasher = FxHasher::default();
    value.hash(&mut hasher);
    hasher.finish()
}

fn read_cache<T: DeserializeOwned>(path: &Path, stamp: u64) -> FxHashMap<PathBuf, (u64, T)> {
    let Ok(bytes) = std::fs::read(path) else {
        return FxHashMap::default();
    };
    match bincode::deserialize::<(u64, Vec<(PathBuf, u64, T)>)>(&bytes) {
        Ok((cached_stamp, entries)) if cached_stamp == stamp => entries
            .into_iter()
            .map(|(file, hash, data)| (file, (hash, data)))
            .collect(),
        _ => FxHashMap::default(),
    }
}

/// Renamed into place: readers never see half a file.
fn write_cache(path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    let bytes = bincode::serialize(value).map_err(std::io::Error::other)?;
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut staging = tempfile::NamedTempFile::new_in(dir)?;
    staging.write_all(&bytes)?;
    staging.persist(path)?;
    Ok(())
}
