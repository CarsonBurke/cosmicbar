//! Desktop entries: where they live and what their `[Desktop Entry]` group
//! says. The launcher starts apps through them, the taskbar finds window icons
//! in them, and notifications name and reopen the app that sent one.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// An XDG base-directory variable. The spec is explicit that an empty value
/// means "unset", and treating `XDG_CONFIG_HOME=` as a directory would silently
/// resolve every lookup against the process's working directory.
pub fn xdg_var(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

/// `$XDG_DATA_HOME` then `$XDG_DATA_DIRS`, with the spec's defaults. On this
/// session the list is where flatpak exports its entries, which is how a
/// flatpak app is found at all.
pub fn data_dirs() -> impl Iterator<Item = PathBuf> {
    let home = xdg_var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")));
    let dirs = xdg_var("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    // The spec ignores relative entries, and an empty one - a stray `:` from
    // a prepending script - would resolve against the working directory.
    home.into_iter()
        .chain(std::env::split_paths(&dirs).collect::<Vec<_>>())
        .filter(|dir| dir.is_absolute())
}

/// `applications/` under every data directory, in precedence order.
pub fn application_dirs() -> impl Iterator<Item = PathBuf> {
    data_dirs().map(|dir| dir.join("applications"))
}

/// The installed entry with this id, given as `helium.desktop` or `helium`.
pub fn find(id: &str) -> Option<PathBuf> {
    let id = id.strip_suffix(".desktop").unwrap_or(id);
    if id.is_empty() || id.contains('/') {
        return None;
    }
    application_dirs()
        .map(|dir| dir.join(format!("{id}.desktop")))
        .find(|candidate| candidate.is_file())
}

/// The entries in `dir` whose `StartupWMClass` is `app_id`: how an app
/// declares a window class that does not match its file name. Several can
/// claim one class (an app and its URL handler). One directory scan, so
/// callers cache what they find.
pub fn claiming(dir: &Path, app_id: &str) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "desktop"))
        .filter(move |path| {
            value(path, "StartupWMClass").is_some_and(|class| class.eq_ignore_ascii_case(app_id))
        })
}

/// `key` in the entry's `[Desktop Entry]` group. Later groups (the desktop
/// actions) carry their own `Name=` and `Icon=`, which are not the app's, and
/// localised `Name[xx]=` keys are not `Name=`.
pub fn value(path: &Path, key: &str) -> Option<String> {
    entry_value(&std::fs::read_to_string(path).ok()?, key)
}

fn entry_value(text: &str, key: &str) -> Option<String> {
    let mut in_entry = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            if in_entry {
                return None;
            }
            in_entry = line == "[Desktop Entry]";
        } else if in_entry
            && let Some((name, value)) = line.split_once('=')
            && name.trim_end() == key
        {
            let value = value.trim();
            return (!value.is_empty()).then(|| value.to_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::entry_value;

    #[test]
    fn values_come_from_the_entry_group_only() {
        let text = "\
# comment
[Desktop Entry]
Name[de]=Fenster
Name = cagents
Icon=
StartupWMClass=dev.cagents.Cagents

[Desktop Action new]
Name=New window
Icon=window-new
";
        assert_eq!(entry_value(text, "Name").as_deref(), Some("cagents"));
        assert_eq!(entry_value(text, "Icon"), None, "empty is absent");
        assert_eq!(
            entry_value(text, "StartupWMClass").as_deref(),
            Some("dev.cagents.Cagents")
        );
        assert_eq!(entry_value(text, "Exec"), None);
        assert_eq!(entry_value("[Desktop Action x]\nName=y", "Name"), None);
    }
}
