//! File names shown to people. A record can come from another platform, so
//! both `/` and `\` separate components regardless of the host.

use std::path::Path;

const MAX_NAME_CHARS: usize = 255;

/// The last non-empty component of `path`, with control characters replaced
/// and the length capped. `None` when the path has no such component.
#[must_use]
pub fn display_file_name(path: &Path) -> Option<String> {
    let text = path.as_os_str().to_string_lossy();
    let name = text.rsplit(['/', '\\']).find(|part| !part.is_empty())?;
    Some(
        name.chars()
            .take(MAX_NAME_CHARS)
            .map(|ch| if ch.is_control() { '\u{fffd}' } else { ch })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(path: &str) -> Option<String> {
        display_file_name(Path::new(path))
    }

    #[test]
    fn splits_on_either_separator() {
        assert_eq!(name(r"C:\Videos\Old\x.mkv").as_deref(), Some("x.mkv"));
        assert_eq!(name("/srv/videos/x.mkv").as_deref(), Some("x.mkv"));
        assert_eq!(name(r"/srv/mixed\x.mkv").as_deref(), Some("x.mkv"));
        assert_eq!(name("x.mkv").as_deref(), Some("x.mkv"));
    }

    #[test]
    fn trailing_separators_name_the_last_component_and_bare_roots_name_nothing() {
        assert_eq!(name("/srv/videos/").as_deref(), Some("videos"));
        assert_eq!(name(r"C:\Videos\\").as_deref(), Some("Videos"));
        assert_eq!(name(""), None);
        assert_eq!(name("/"), None);
        assert_eq!(name(r"\\"), None);
    }

    #[test]
    fn replaces_control_characters_and_caps_length() {
        assert_eq!(
            name("/srv/a\u{1b}[2Jb\n.mkv").as_deref(),
            Some("a\u{fffd}[2Jb\u{fffd}.mkv")
        );
        let long = "é".repeat(MAX_NAME_CHARS + 10);
        let capped = name(&format!("/srv/{long}")).unwrap_or_default();
        assert_eq!(capped.chars().count(), MAX_NAME_CHARS);
        assert!(capped.chars().all(|ch| ch == 'é'));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_names_are_replaced_lossily() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let path = Path::new(OsStr::from_bytes(b"/srv/bad\xffname.mkv"));
        assert_eq!(
            display_file_name(path).as_deref(),
            Some("bad\u{fffd}name.mkv")
        );
    }
}
