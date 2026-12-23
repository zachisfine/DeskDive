//! Shared window-ranking and cross-platform metadata helpers for `focus_window`.

/// Visible top-level window descriptor used for `focus_window` ranking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FocusCandidate {
    pub id: String,
    pub title: String,
    pub app: Option<String>,
    /// Platform window class name when distinct from `app` (for example Win32
    /// `MozillaWindowClass` alongside `firefox.exe`, or X11 `WM_CLASS` class
    /// alongside the instance name in `app`).
    pub class: Option<String>,
}

impl FocusCandidate {
    pub(super) fn excluded(&self, apps: &[String]) -> bool {
        super::semantic::app_excluded(apps, || self.app.as_deref())
            || self
                .class
                .as_deref()
                .is_some_and(|name| super::semantic::app_excluded(apps, || Some(name)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FocusMatch<'a> {
    Unique(&'a FocusCandidate),
    Ambiguous(Vec<&'a FocusCandidate>),
    None,
}

impl<'a> FocusMatch<'a> {
    pub(super) fn from_candidates(matches: Vec<&'a FocusCandidate>) -> Self {
        match matches.len() {
            0 => Self::None,
            1 => Self::Unique(matches[0]),
            _ => Self::Ambiguous(matches),
        }
    }
}

/// Extract the executable filename from a Windows or POSIX image path
/// (for example `C:\Program Files\Google\Chrome\Application\chrome.exe` -> `chrome.exe`).
pub fn executable_basename(path: &str) -> Option<String> {
    path.trim_end_matches('\0')
        .rsplit(['\\', '/'])
        .next()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

fn app_matches_lower(app_lower: &str, needle: &str) -> bool {
    if app_lower == needle {
        return true;
    }
    // Windows executables (for example `Acme.Editor.Helper.exe`) match only
    // by full executable name or full stem, never by dot-delimited segments.
    app_lower
        .strip_suffix(".exe")
        .is_some_and(|stem| stem == needle)
}

fn title_suffix_matches_lower(title_lower: &str, needle: &str) -> bool {
    let title_lower = title_lower.trim_end();
    for sep in [" - ", " — ", " – ", " | "] {
        if let Some((_, suffix)) = title_lower.rsplit_once(sep)
            && suffix.trim() == needle
        {
            return true;
        }
    }
    false
}

/// An exact window ID wins even if another window displays it as its title.
/// Otherwise rank visible candidates so an exact title, app/process/class name,
/// or title suffix wins over incidental substring matches (for example another
/// app whose title mentions the target), and ties at the best tier are
/// reported as ambiguous.
pub fn pick_focus_window<'a>(candidates: &'a [FocusCandidate], target: &str) -> FocusMatch<'a> {
    let target = target.trim();
    if target.is_empty() {
        return FocusMatch::None;
    }
    let needle = target.to_lowercase();
    let mut best_tier: Option<u8> = None;
    let mut matches: Vec<&'a FocusCandidate> = Vec::new();

    for candidate in candidates {
        if candidate.id.eq_ignore_ascii_case(target) {
            return FocusMatch::Unique(candidate);
        }
        let title = candidate.title.trim();
        let title_lower = (!title.is_empty()).then(|| title.to_lowercase());
        let app_lower = candidate
            .app
            .as_deref()
            .map(|app| app.trim().to_lowercase());
        let class_lower = candidate
            .class
            .as_deref()
            .map(|class| class.trim().to_lowercase());
        let tier = if title_lower.as_deref() == Some(needle.as_str()) {
            Some(0)
        } else if app_lower
            .as_deref()
            .is_some_and(|app| app_matches_lower(app, &needle))
            || class_lower.as_deref() == Some(needle.as_str())
        {
            Some(1)
        } else if title_lower
            .as_deref()
            .is_some_and(|title| title_suffix_matches_lower(title, &needle))
        {
            Some(2)
        } else if title_lower
            .as_deref()
            .is_some_and(|title| title.contains(&needle))
            || app_lower
                .as_deref()
                .is_some_and(|app| app.contains(&needle))
        {
            // Class names match only exactly (Tier 1). Toolkit classes such as
            // Win32 `Chrome_WidgetWin_1` (every Chromium/Electron app) or
            // `HwndWrapper[...]` (every WPF app) are shared by unrelated apps,
            // so a substring of one says nothing about which app was meant.
            Some(3)
        } else {
            None
        };

        let Some(tier) = tier else {
            continue;
        };
        match best_tier {
            None => {
                best_tier = Some(tier);
                matches.push(candidate);
            }
            Some(best) if tier < best => {
                best_tier = Some(tier);
                matches.clear();
                matches.push(candidate);
            }
            Some(best) if tier == best => {
                matches.push(candidate);
            }
            Some(_) => {}
        }
    }

    FocusMatch::from_candidates(matches)
}

pub fn format_ambiguous(target: &str, matches: &[&FocusCandidate]) -> String {
    let listed: Vec<String> = matches
        .iter()
        .take(5)
        .map(|candidate| format!("\"{}\" (id: {})", candidate.title, candidate.id))
        .collect();
    let extra = if matches.len() > 5 {
        format!(" (+{} more)", matches.len() - 5)
    } else {
        String::new()
    };
    format!(
        "Ambiguous focus_window target \"{target}\"; matching windows: {}{extra}. Pass a more exact window title or window ID.",
        listed.join(", ")
    )
}

/// Parse a raw X11 `WM_CLASS` property (`instance\0Class\0`) into separate
/// `(instance, class)` fields without splitting on dots or whitespace.
pub fn parse_x11_wm_class(raw: &[u8]) -> (Option<String>, Option<String>) {
    let mut parts = raw.split(|&byte| byte == 0);
    let instance = parts
        .next()
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned());
    let class = parts
        .next()
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned());
    (instance, class)
}

/// Format a normalized decimal X11 window ID for `wmctrl -i -a <id>`.
pub fn format_wmctrl_window_id(id: &str) -> String {
    if let Ok(value) = id.parse::<u64>() {
        return format!("0x{value:x}");
    }
    id.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(id: &str, title: &str, app: Option<&str>, class: Option<&str>) -> FocusCandidate {
        FocusCandidate {
            id: id.into(),
            title: title.into(),
            app: app.map(str::to_owned),
            class: class.map(str::to_owned),
        }
    }

    #[test]
    fn executable_basename_extracts_windows_and_posix_process_names() {
        assert_eq!(
            executable_basename(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
            Some("chrome.exe".into())
        );
        assert_eq!(
            executable_basename("C:\\Users\\dev\\target\\release\\RustGIS.exe\0"),
            Some("RustGIS.exe".into())
        );
        assert_eq!(
            executable_basename("C:\\Windows\\notepad.EXE\0"),
            Some("notepad.EXE".into())
        );
        assert_eq!(
            executable_basename("/usr/bin/firefox"),
            Some("firefox".into())
        );
        assert_eq!(executable_basename(""), None);
    }

    #[test]
    fn focus_window_ranks_realistic_windows_process_metadata_above_substrings() {
        let browser_candidates = vec![
            candidate(
                "0x1001",
                "Debugging chrome focus bug",
                Some("WindowsTerminal.exe"),
                Some("CASCADIA_HOSTING_WINDOW_CLASS"),
            ),
            candidate(
                "0x1002",
                "Docs - Google Chrome",
                Some("chrome.exe"),
                Some("Chrome_WidgetWin_1"),
            ),
        ];
        assert_eq!(
            pick_focus_window(&browser_candidates, "chrome"),
            FocusMatch::Unique(&browser_candidates[1])
        );

        let rustgis_candidates = vec![
            candidate(
                "0x2001",
                "Working on RustGIS bug - Visual Studio Code",
                Some("Code.exe"),
                Some("Chrome_WidgetWin_1"),
            ),
            candidate("0x2002", "Workspace", Some("RustGIS.exe"), Some("eframe")),
        ];
        assert_eq!(
            pick_focus_window(&rustgis_candidates, "RustGIS"),
            FocusMatch::Unique(&rustgis_candidates[1])
        );
    }

    #[test]
    fn toolkit_class_substrings_do_not_match_unrelated_apps() {
        // Chrome is not running: Edge and Electron apps share the Chromium
        // window class, which must not make them match "Chrome".
        let edge_only = vec![
            candidate(
                "0x1e0464",
                "New tab - Personal - Microsoft\u{200b} Edge",
                Some("msedge.exe"),
                Some("Chrome_WidgetWin_1"),
            ),
            candidate(
                "0x10250",
                "Program Manager",
                Some("explorer.exe"),
                Some("Progman"),
            ),
        ];
        assert_eq!(pick_focus_window(&edge_only, "Chrome"), FocusMatch::None);
        let electron_only = vec![candidate(
            "0x270928",
            "GitHub Desktop",
            Some("GitHubDesktop.exe"),
            Some("Chrome_WidgetWin_1"),
        )];
        assert_eq!(
            pick_focus_window(&electron_only, "chrome"),
            FocusMatch::None
        );
        let wpf = vec![candidate(
            "0x508ae",
            "Status",
            Some("NetTool.exe"),
            Some("HwndWrapper[NetTool.exe;;006eff03]"),
        )];
        assert_eq!(pick_focus_window(&wpf, "wrapper"), FocusMatch::None);
        // An exact class name still matches at Tier 1.
        assert_eq!(
            pick_focus_window(&electron_only, "Chrome_WidgetWin_1"),
            FocusMatch::Unique(&electron_only[0])
        );
    }

    #[test]
    fn windows_executable_does_not_split_on_dots_for_tier1_app_match() {
        let candidates = vec![
            candidate(
                "0x1",
                "Helper Status",
                Some("Acme.Editor.Helper.exe"),
                Some("HelperWindow"),
            ),
            candidate(
                "0x2",
                "Notes - Editor",
                Some("writer.exe"),
                Some("WriterMain"),
            ),
        ];
        // Full executable stem is "Acme.Editor.Helper", not "Editor", so
        // the Tier 2 title suffix on "Notes - Editor" wins over the Tier 3
        // app-name substring in "Acme.Editor.Helper.exe".
        assert_eq!(
            pick_focus_window(&candidates, "Editor"),
            FocusMatch::Unique(&candidates[1])
        );
        // Full executable stem and full executable name still match at Tier 1.
        assert_eq!(
            pick_focus_window(&candidates, "Acme.Editor.Helper"),
            FocusMatch::Unique(&candidates[0])
        );
        assert_eq!(
            pick_focus_window(&candidates, "Acme.Editor.Helper.exe"),
            FocusMatch::Unique(&candidates[0])
        );
    }

    #[test]
    fn windows_candidates_preserve_class_name_matching_alongside_executable_name() {
        let candidates = vec![
            candidate(
                "0x1",
                "Docs - Mozilla Firefox",
                Some("firefox.exe"),
                Some("MozillaWindowClass"),
            ),
            candidate(
                "0x2",
                "Terminal",
                Some("WindowsTerminal.exe"),
                Some("CASCADIA_HOSTING_WINDOW_CLASS"),
            ),
        ];
        // Both executable stem and observed Win32 class name match Firefox at Tier 1.
        assert_eq!(
            pick_focus_window(&candidates, "firefox"),
            FocusMatch::Unique(&candidates[0])
        );
        assert_eq!(
            pick_focus_window(&candidates, "MozillaWindowClass"),
            FocusMatch::Unique(&candidates[0])
        );
    }

    #[test]
    fn focus_window_prefers_exact_title_over_app_and_app_over_suffix_and_substring() {
        let candidates = vec![
            candidate("0x1", "Notes - RustGIS", Some("notepad.exe"), None),
            candidate("0x2", "Workspace", Some("RustGIS.exe"), Some("eframe")),
            candidate("0x3", "RustGIS notes", Some("WindowsTerminal.exe"), None),
        ];
        assert_eq!(
            pick_focus_window(&candidates, "RustGIS"),
            FocusMatch::Unique(&candidates[1])
        );
        assert_eq!(
            pick_focus_window(&candidates, "Notes - RustGIS"),
            FocusMatch::Unique(&candidates[0])
        );
        let suffix_vs_substring = vec![
            candidate("0x4", "Editor tips", Some("chrome.exe"), None),
            candidate("0x5", "Notes - Editor", Some("notepad.exe"), None),
        ];
        assert_eq!(
            pick_focus_window(&suffix_vs_substring, "Editor"),
            FocusMatch::Unique(&suffix_vs_substring[1])
        );
    }

    #[test]
    fn focus_window_tier3_matches_substring_in_title_or_app_but_not_class_name() {
        let candidates = vec![
            candidate(
                "0x1",
                "Inbox",
                Some("thunderbird.exe"),
                Some("MozillaMailClass"),
            ),
            candidate("0x2", "Untitled", Some("notepad.exe"), Some("Notepad")),
        ];
        assert_eq!(
            pick_focus_window(&candidates, "thunder"),
            FocusMatch::Unique(&candidates[0])
        );
        // Class names match only exactly (Tier 1), never by substring.
        assert_eq!(
            pick_focus_window(&candidates, "MozillaMail"),
            FocusMatch::None
        );
        assert_eq!(
            pick_focus_window(&candidates, "MozillaMailClass"),
            FocusMatch::Unique(&candidates[0])
        );
    }

    #[test]
    fn focus_window_reports_ambiguity_with_candidate_ids_when_windows_tie() {
        let identical_titles = vec![
            candidate("0x10", "Untitled", Some("notepad.exe"), Some("Notepad")),
            candidate("0x20", "Untitled", Some("notepad.exe"), Some("Notepad")),
        ];
        match pick_focus_window(&identical_titles, "Untitled") {
            FocusMatch::Ambiguous(matches) => {
                assert_eq!(matches.len(), 2);
                let message = format_ambiguous("Untitled", &matches);
                assert!(message.contains("\"Untitled\" (id: 0x10)"), "{message}");
                assert!(message.contains("\"Untitled\" (id: 0x20)"), "{message}");
            }
            other => panic!("expected Ambiguous, got {other:?}"),
        }

        let substring_tie = vec![
            candidate("0x3", "Editor tips - Browser", Some("chrome.exe"), None),
            candidate("0x4", "Editor guide - Browser", Some("chrome.exe"), None),
        ];
        assert!(matches!(
            pick_focus_window(&substring_tie, "Editor"),
            FocusMatch::Ambiguous(ref m) if m.len() == 2
        ));
        assert_eq!(
            pick_focus_window(&substring_tie, "Missing"),
            FocusMatch::None
        );
    }

    #[test]
    fn parse_x11_wm_class_preserves_dotted_and_spaced_instance_and_class() {
        assert_eq!(
            parse_x11_wm_class(b"org.gnome.Nautilus\0org.gnome.Nautilus\0"),
            (
                Some("org.gnome.Nautilus".into()),
                Some("org.gnome.Nautilus".into())
            )
        );
        assert_eq!(
            parse_x11_wm_class(b"VirtualBox Machine\0VirtualBox Machine\0"),
            (
                Some("VirtualBox Machine".into()),
                Some("VirtualBox Machine".into())
            )
        );
        assert_eq!(
            parse_x11_wm_class(b"Navigator\0firefox\0"),
            (Some("Navigator".into()), Some("firefox".into()))
        );
        assert_eq!(
            parse_x11_wm_class(b"\0OnlyClass\0"),
            (None, Some("OnlyClass".into()))
        );
        assert_eq!(
            parse_x11_wm_class(b"OnlyInstance\0"),
            (Some("OnlyInstance".into()), None)
        );
        assert_eq!(parse_x11_wm_class(b""), (None, None));
        assert_eq!(format_wmctrl_window_id("42"), "0x2a");
    }

    #[test]
    fn x11_dotted_and_spaced_classes_outrank_competing_title_suffix_windows() {
        let (firefox_instance, firefox_class) = parse_x11_wm_class(b"Navigator\0firefox\0");
        let (nautilus_instance, nautilus_class) =
            parse_x11_wm_class(b"org.gnome.Nautilus\0org.gnome.Nautilus\0");
        let nautilus_candidates = vec![
            FocusCandidate {
                id: "100".into(),
                title: "Notes - org.gnome.Nautilus".into(),
                app: firefox_instance.clone(),
                class: firefox_class.clone(),
            },
            FocusCandidate {
                id: "42".into(),
                title: "Home".into(),
                app: nautilus_instance,
                class: nautilus_class,
            },
        ];
        assert_eq!(
            pick_focus_window(&nautilus_candidates, "org.gnome.Nautilus"),
            FocusMatch::Unique(&nautilus_candidates[1])
        );
        assert_eq!(
            pick_focus_window(&nautilus_candidates, "42"),
            FocusMatch::Unique(&nautilus_candidates[1])
        );

        let (vbox_instance, vbox_class) =
            parse_x11_wm_class(b"VirtualBox Machine\0VirtualBox Machine\0");
        let vbox_candidates = vec![
            FocusCandidate {
                id: "200".into(),
                title: "Notes - VirtualBox Machine".into(),
                app: firefox_instance.clone(),
                class: firefox_class.clone(),
            },
            FocusCandidate {
                id: "201".into(),
                title: "Ubuntu   24.04\t[Running]".into(),
                app: vbox_instance,
                class: vbox_class,
            },
        ];
        assert_eq!(
            pick_focus_window(&vbox_candidates, "VirtualBox Machine"),
            FocusMatch::Unique(&vbox_candidates[1])
        );
        assert_eq!(
            pick_focus_window(&vbox_candidates, "Ubuntu   24.04\t[Running]"),
            FocusMatch::Unique(&vbox_candidates[1])
        );

        let (distinct_instance, distinct_class) =
            parse_x11_wm_class(b"com.example.App\0Example Suite App\0");
        let distinct_candidates = vec![
            FocusCandidate {
                id: "300".into(),
                title: "Notes - com.example.App".into(),
                app: firefox_instance.clone(),
                class: firefox_class.clone(),
            },
            FocusCandidate {
                id: "301".into(),
                title: "Notes - Example Suite App".into(),
                app: firefox_instance,
                class: firefox_class,
            },
            FocusCandidate {
                id: "302".into(),
                title: "Workspace".into(),
                app: distinct_instance,
                class: distinct_class,
            },
        ];
        assert_eq!(
            pick_focus_window(&distinct_candidates, "com.example.App"),
            FocusMatch::Unique(&distinct_candidates[2])
        );
        assert_eq!(
            pick_focus_window(&distinct_candidates, "Example Suite App"),
            FocusMatch::Unique(&distinct_candidates[2])
        );
    }

    #[test]
    fn focus_window_uses_unicode_case_folding_across_all_tiers() {
        let title_vs_suffix = vec![
            candidate("0x1", "Notes - éditeur", Some("chrome.exe"), None),
            candidate("0x2", "Éditeur", Some("notes.exe"), None),
        ];
        assert_eq!(
            pick_focus_window(&title_vs_suffix, "éditeur"),
            FocusMatch::Unique(&title_vs_suffix[1])
        );

        let app_vs_suffix = vec![
            candidate("0x3", "Notes - éditeur", Some("chrome.exe"), None),
            candidate(
                "0x4",
                "Workspace",
                Some("Éditeur.exe"),
                Some("ÉditeurClass"),
            ),
        ];
        assert_eq!(
            pick_focus_window(&app_vs_suffix, "éditeur"),
            FocusMatch::Unique(&app_vs_suffix[1])
        );
        assert_eq!(
            pick_focus_window(&app_vs_suffix, "éditeurclass"),
            FocusMatch::Unique(&app_vs_suffix[1])
        );

        let suffix_vs_substring = vec![
            candidate("0x5", "Éditeur guide", Some("chrome.exe"), None),
            candidate("0x6", "Notes - Éditeur", Some("notes.exe"), None),
        ];
        assert_eq!(
            pick_focus_window(&suffix_vs_substring, "éditeur"),
            FocusMatch::Unique(&suffix_vs_substring[1])
        );

        let cyrillic = vec![
            candidate("0x7", "Заметки (help)", Some("chrome.exe"), None),
            candidate("0x8", "ЗАМЕТКИ", Some("notes.exe"), None),
        ];
        assert_eq!(
            pick_focus_window(&cyrillic, "заметки"),
            FocusMatch::Unique(&cyrillic[1])
        );
    }
}
