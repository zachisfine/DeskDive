//! XDG base directory and desktop entry lookups shared by Linux desktop integrations.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use super::DesktopError;

pub(crate) fn resolve_data_home(
    xdg_data_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, DesktopError> {
    if let Some(dir) = xdg_data_home
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return Ok(dir);
    }
    let home = home.filter(|value| !value.is_empty()).ok_or_else(|| {
        DesktopError::Unavailable("HOME is unset; cannot locate desktop entries".into())
    })?;
    Ok(PathBuf::from(home).join(".local/share"))
}

/// XDG `applications` directories in lookup order, user directory first.
pub(crate) fn application_dirs_from(data_home: &Path, data_dirs: Option<&str>) -> Vec<PathBuf> {
    let mut dirs = vec![data_home.join("applications")];
    let data_dirs = data_dirs
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("/usr/local/share:/usr/share");
    for dir in data_dirs.split(':') {
        let dir = dir.trim();
        if dir.is_empty() {
            continue;
        }
        let base = PathBuf::from(dir);
        if !base.is_absolute() {
            continue;
        }
        let path = base.join("applications");
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    }
    dirs
}

/// Desktop entry directories for the current user.
pub(crate) fn application_dirs() -> Vec<PathBuf> {
    let xdg = std::env::var_os("XDG_DATA_HOME");
    let home = std::env::var_os("HOME");
    let data_dirs = std::env::var("XDG_DATA_DIRS").ok();
    resolve_data_home(xdg.as_deref(), home.as_deref())
        .map(|home| application_dirs_from(&home, data_dirs.as_deref()))
        .unwrap_or_default()
}

/// Keys of the `[Desktop Entry]` group (first value wins), or `None` without one.
pub(crate) fn parse_desktop_entry_section(content: &str) -> Option<BTreeMap<String, String>> {
    let mut in_desktop = false;
    let mut saw_desktop = false;
    let mut values = BTreeMap::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_desktop = trimmed == "[Desktop Entry]";
            if in_desktop {
                saw_desktop = true;
            }
            continue;
        }
        if !in_desktop || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=') {
            values
                .entry(key.trim().to_owned())
                .or_insert_with(|| value.trim().to_owned());
        }
    }
    saw_desktop.then_some(values)
}

pub(crate) async fn resolve_launch_target(target: String) -> Result<String, DesktopError> {
    tokio::task::spawn_blocking(move || {
        let desktops = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        let dirs = application_dirs();
        resolve_app_id(&target, &dirs, &desktops)
    })
    .await
    .map_err(|err| DesktopError::Unavailable(err.to_string()))
}

/// The desktop entry id for an app named as users see it ("Brave" ->
/// "brave-browser"), since gtk-launch only accepts ids. An exact id is kept;
/// otherwise the application entry shown on `desktops` (`XDG_CURRENT_DESKTOP`)
/// whose `Name` in any locale matches best wins: exact, then prefix, then
/// substring, shortest name first. As in XDG lookup, the first directory that
/// defines an id owns it, so a user entry with `Hidden=true` removes the system
/// one. Without a match the target is returned unchanged.
pub(crate) fn resolve_app_id(target: &str, dirs: &[PathBuf], desktops: &str) -> String {
    let target = target.trim();
    let exact = target.strip_suffix(".desktop").unwrap_or(target);
    if !exact.is_empty()
        && !exact.contains('/')
        && dirs
            .iter()
            .any(|dir| dir.join(format!("{exact}.desktop")).is_file())
    {
        return exact.to_owned();
    }
    let wanted = target.to_lowercase();
    let mut seen = BTreeSet::new();
    let mut best: Option<(u8, usize, String)> = None;
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            let (Some(id), Some("desktop")) = (
                path.file_stem().and_then(|s| s.to_str()),
                path.extension().and_then(|s| s.to_str()),
            ) else {
                continue;
            };
            if !seen.insert(id.to_owned()) {
                continue;
            }
            if !std::fs::metadata(&path).is_ok_and(|m| m.is_file()) {
                continue;
            }
            let Some(names) = std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| parse_desktop_entry_section(&text))
                .and_then(|values| visible_app_names(&values, desktops))
            else {
                continue;
            };
            for name in names {
                let rank = if name == wanted {
                    0
                } else if name.starts_with(&wanted) {
                    1
                } else if name.contains(&wanted) {
                    2
                } else {
                    continue;
                };
                if best
                    .as_ref()
                    .is_none_or(|(r, len, _)| (rank, name.len()) < (*r, *len))
                {
                    best = Some((rank, name.len(), id.to_owned()));
                }
            }
        }
    }
    best.map_or_else(|| target.to_owned(), |(_, _, id)| id)
}

/// Lowercased `Name` values (any locale) of an application entry shown on
/// `desktops`, or `None` when the entry is hidden there or not an application.
fn visible_app_names(values: &BTreeMap<String, String>, desktops: &str) -> Option<Vec<String>> {
    let lists_current = |key: &str| {
        values.get(key).map(|list| {
            list.split(';')
                .any(|d| !d.is_empty() && desktops.split(':').any(|c| c == d))
        })
    };
    let is_true = |key: &str| values.get(key).is_some_and(|v| v == "true");
    if values.get("Type").map(String::as_str) != Some("Application")
        || is_true("NoDisplay")
        || is_true("Hidden")
        || lists_current("OnlyShowIn") == Some(false)
        || lists_current("NotShowIn") == Some(true)
    {
        return None;
    }
    Some(
        values
            .iter()
            .filter(|(key, _)| *key == "Name" || key.starts_with("Name["))
            .map(|(_, name)| name.to_lowercase())
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_xdg_data_home_is_ignored() {
        assert_eq!(
            resolve_data_home(
                Some(OsStr::new("relative/data")),
                Some(OsStr::new("/home/me"))
            )
            .unwrap(),
            PathBuf::from("/home/me/.local/share")
        );
        assert_eq!(
            resolve_data_home(Some(OsStr::new("/data/home")), Some(OsStr::new("/home/me")))
                .unwrap(),
            PathBuf::from("/data/home")
        );
        assert_eq!(
            resolve_data_home(Some(OsStr::new("")), Some(OsStr::new("/home/me"))).unwrap(),
            PathBuf::from("/home/me/.local/share")
        );
        assert!(resolve_data_home(None, None).is_err());
    }

    /// A user directory and a system directory, in XDG lookup order.
    fn entries(
        user: &[(&str, &str)],
        system: &[(&str, &str)],
    ) -> (tempfile::TempDir, Vec<PathBuf>) {
        let root = tempfile::tempdir().unwrap();
        let dirs = vec![root.path().join("user"), root.path().join("system")];
        for (dir, list) in dirs.iter().zip([user, system]) {
            std::fs::create_dir(dir).unwrap();
            for (id, keys) in list {
                let body = format!("[Desktop Entry]\nType=Application\n{keys}\n");
                std::fs::write(dir.join(format!("{id}.desktop")), body).unwrap();
            }
        }
        (root, dirs)
    }

    #[test]
    fn exact_desktop_filename_resolves_only_inside_application_dirs() {
        let (root, dirs) = entries(&[], &[("org.gnome.Calculator", "Name=Calculator")]);
        std::fs::write(root.path().join("x.desktop"), "").unwrap();
        assert_eq!(
            resolve_app_id("org.gnome.Calculator.desktop", &dirs, ""),
            "org.gnome.Calculator"
        );
        assert_eq!(resolve_app_id("../x.desktop", &dirs, ""), "../x.desktop");
    }

    #[test]
    fn desktop_symlink_to_fifo_does_not_block_name_lookup() {
        let (root, dirs) = entries(&[], &[("org.gnome.Calculator", "Name=Calculator")]);
        let fifo = root.path().join("pipe");
        let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: path is a live, NUL-terminated pathname.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        std::os::unix::fs::symlink(fifo, dirs[0].join("pipe.desktop")).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(resolve_app_id("Calculator", &dirs, "")).unwrap());
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(),
            "org.gnome.Calculator"
        );
    }

    #[test]
    fn visible_names_resolve_to_ids_by_match_quality() {
        let (_root, dirs) = entries(
            &[("foo", "Name=Something Else")],
            &[
                ("bar", "Name=foo"),
                ("org.gnome.Calculator", "Name=Calculator"),
                ("calc-pro", "Name=Calculator Pro"),
                ("pro-calc", "Name=Pro Calc"),
                (
                    "brave-browser",
                    "Name=Brave Web Browser\n[Desktop Action new-window]\nName=New Window",
                ),
            ],
        );
        let resolve = |name| resolve_app_id(name, &dirs, "GNOME");
        assert_eq!(resolve("Brave"), "brave-browser");
        // Exact name beats a prefix; a prefix beats a shorter substring; the
        // shorter of two prefixes wins.
        assert_eq!(resolve("calculator"), "org.gnome.Calculator");
        assert_eq!(resolve("calc"), "org.gnome.Calculator");
        assert_eq!(resolve("calculator p"), "calc-pro");
        // An existing id is kept even when another entry is named like it.
        assert_eq!(resolve("foo"), "foo");
        // Action names and unknown names are passed through unchanged.
        assert_eq!(resolve("New Window"), "New Window");
        assert_eq!(resolve(" Unknown App "), "Unknown App");
    }

    #[test]
    fn entries_not_shown_on_the_current_desktop_are_skipped() {
        let (_root, dirs) = entries(
            &[("masked", "Name=Masked App\nHidden=true")],
            &[
                ("masked", "Name=Masked App"),
                ("brave-browser", "Name=Brave Web Browser"),
                ("brave-helper", "Name=Brave Helper\nNoDisplay=true"),
                ("old-brave", "Name=Brave\nHidden=true"),
                (
                    "org.gnome.Terminal",
                    "Name=Terminal\nOnlyShowIn=GNOME;Unity;",
                ),
                (
                    "xfce4-terminal-emulator",
                    "Name=Terminal Emulator\nName[pt]=Terminal\nOnlyShowIn=XFCE;",
                ),
                ("notes-kde", "Name=Notes\nNotShowIn=GNOME;"),
                ("notes-app", "Name=Notes App"),
            ],
        );
        std::fs::write(
            dirs[1].join("brave-docs.desktop"),
            "[Desktop Entry]\nType=Link\nName=Brave\n",
        )
        .unwrap();
        let gnome = |name| resolve_app_id(name, &dirs, "ubuntu:GNOME");
        let xfce = |name| resolve_app_id(name, &dirs, "XFCE");
        assert_eq!(gnome("Brave"), "brave-browser");
        assert_eq!(gnome("terminal"), "org.gnome.Terminal");
        assert_eq!(xfce("terminal"), "xfce4-terminal-emulator");
        assert_eq!(gnome("notes"), "notes-app");
        assert_eq!(xfce("notes"), "notes-kde");
        // The user's Hidden entry removes the system entry with the same id.
        assert_eq!(gnome("Masked App"), "Masked App");
    }
}
