//! What the bar keeps between runs, and where it keeps it.
//!
//! The config is the user's; this is the bar's own: a small TOML table at
//! `$XDG_STATE_HOME/cosmicbar/state.toml`, one top-level key per owner (a
//! module's name), so two modules never write over each other's values. Reads
//! and writes are whole-file and tiny, and they happen on a change the user
//! made, never on a timer. A write lands in a sibling file first and is renamed
//! over the old one, so a crash mid-write leaves the previous state, not half a
//! file.
//!
//! Derived data that can be thrown away (fetched album art) goes under
//! [`cache_dir`] instead.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::Serialize;
use serde::de::DeserializeOwned;

/// `$XDG_<kind>_HOME/cosmicbar`, else `~/<fallback>/cosmicbar`.
fn base(variable: &str, fallback: &str) -> PathBuf {
    std::env::var_os(variable)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(fallback)))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("cosmicbar")
}

/// Where the state file lives.
pub fn state_path() -> PathBuf {
    base("XDG_STATE_HOME", ".local/state").join("state.toml")
}

/// Where disposable, re-derivable files go.
pub fn cache_dir() -> PathBuf {
    base("XDG_CACHE_HOME", ".cache")
}

/// One read-modify-write at a time: two owners saving at once would otherwise
/// each write back the table they read, and the slower one would drop the
/// other's change.
static LOCK: Mutex<()> = Mutex::new(());

/// `owner`'s value, or `None` when there is none or it no longer parses (a
/// field renamed between versions reads as nothing rather than as an error).
/// Blocking: call it off the UI thread.
pub fn load<T: DeserializeOwned>(owner: &str) -> Option<T> {
    let _guard = LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
    load_from(&state_path(), owner)
}

/// Replace `owner`'s value, or remove it with `None`. Blocking: call it off the
/// UI thread.
pub fn store<T: Serialize>(owner: &str, value: Option<&T>) -> anyhow::Result<()> {
    let _guard = LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
    store_at(&state_path(), owner, value)
}

fn read_table(path: &Path) -> toml::Table {
    match std::fs::read_to_string(path) {
        Ok(text) => text.parse().unwrap_or_else(|error| {
            log::warn!("{}: {error}; starting it over", path.display());
            toml::Table::new()
        }),
        Err(_) => toml::Table::new(),
    }
}

fn load_from<T: DeserializeOwned>(path: &Path, owner: &str) -> Option<T> {
    read_table(path).remove(owner)?.try_into().ok()
}

fn store_at<T: Serialize>(path: &Path, owner: &str, value: Option<&T>) -> anyhow::Result<()> {
    let mut table = read_table(path);
    let changed = match value {
        Some(value) => {
            let value = toml::Value::try_from(value)?;
            table.insert(owner.to_owned(), value.clone()) != Some(value)
        }
        None => table.remove(owner).is_some(),
    };
    if !changed {
        return Ok(());
    }
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)?;
    }
    let staging = path.with_extension("toml.new");
    std::fs::write(&staging, toml::to_string(&table)?)?;
    std::fs::rename(&staging, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Dnd {
        until_ms: i64,
    }

    #[test]
    fn owners_keep_their_own_values() {
        let directory =
            std::env::temp_dir().join(format!("cosmicbar-persist-{}", std::process::id()));
        let path = directory.join("nested/state.toml");
        store_at(&path, "notifications", Some(&Dnd { until_ms: 5 })).unwrap();
        store_at(&path, "power", Some(&7_i64)).unwrap();
        assert_eq!(
            load_from::<Dnd>(&path, "notifications"),
            Some(Dnd { until_ms: 5 })
        );
        assert_eq!(load_from::<i64>(&path, "power"), Some(7));

        store_at::<Dnd>(&path, "notifications", None).unwrap();
        assert_eq!(load_from::<Dnd>(&path, "notifications"), None);
        assert_eq!(
            load_from::<i64>(&path, "power"),
            Some(7),
            "a removal is local"
        );

        // A value of the wrong shape reads as nothing rather than failing.
        assert_eq!(load_from::<Dnd>(&path, "power"), None);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_corrupt_file_starts_over_instead_of_wedging() {
        let directory =
            std::env::temp_dir().join(format!("cosmicbar-corrupt-{}", std::process::id()));
        let path = directory.join("state.toml");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(&path, "this is = = not toml").unwrap();
        assert_eq!(load_from::<i64>(&path, "power"), None);
        store_at(&path, "power", Some(&1_i64)).unwrap();
        assert_eq!(load_from::<i64>(&path, "power"), Some(1));
        std::fs::remove_dir_all(directory).unwrap();
    }
}
