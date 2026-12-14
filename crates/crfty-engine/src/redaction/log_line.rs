//! Log-line path masking: BLAKE2b pseudonyms for path-shaped text.
//!
//! Ports the V2 detection patterns (`main:src/privacy.py`) with deliberate
//! changes. Normalization is purely textual, so masking a line never touches
//! the OS. Already-masked tokens are left alone, where V2 re-hashed them on
//! every retroactive scrub. The configured-folder placeholders are wired to
//! Settings. One regex finds every pattern in a single left-to-right pass:
//! V2 ran one pass per pattern, so a later pattern could hash a pseudonym an
//! earlier one had written. The hash itself is byte-identical to V2 (BLAKE2b
//! with a 16-byte digest, hex-encoded and truncated to 12 characters), so V2
//! and V3 logs remain cross-referenceable.

use std::{borrow::Cow, path::Path, sync::LazyLock};

use crate::Blake2b128;
use blake2::Digest;
use regex::{Captures, Regex};

use super::Placeholder;

/// Hex characters kept from the digest, matching V2's 12-character truncation.
const HASH_HEX_CHARS: usize = 12;
/// Longest extension (including the dot) still treated as a file extension by
/// the match classifier, matching V2's `_MAX_EXTENSION_LENGTH`.
const MAX_EXTENSION_LENGTH: usize = 5;

/// Every detection pattern as one alternation. At a given position the first
/// alternative that matches wins, and matches never overlap.
///
/// 1. `field`: a structured path field in `Path`'s quoted Debug form.
/// 2. `quoted`: other quoted text that starts like a path.
/// 3. Windows drive paths (`C:\…`, `C:/…`).
/// 4. UNC paths (`\\server\share\…`).
/// 5. Unix absolute paths under common roots.
/// 6. `delimited`: video file names that may contain spaces after a delimiter.
///    V2 used lookbehind for the delimiter; the `regex` crate has none, so the
///    delimiter is captured and written back.
/// 7. Video file names without spaces.
const LINE_PATTERN: &str = concat!(
    r#"(?P<field>\b(?:path|directory|previous)=)"(?P<field_path>(?:\\.|[^"\\])*)""#,
    r#"|"(?P<quoted>(?:/|\\.|\.\.?/|[A-Za-z]:(?:/|\\.))(?:\\.|[^"\\])*)""#,
    r#"|[A-Za-z]:[\\/][^\s"'<>|*?\n]+"#,
    r#"|\\\\[^\s"'<>|*?\n]+"#,
    r#"|/(?:home|Users|mnt|media|var|tmp|opt|usr|root|srv|run|data)[^\s"'<>|*?\n]*"#,
    r#"|(?P<delimiter>: |-> |= |"|')(?P<delimited>[^<>|*?\n"']+\.(?i:mp4|mkv|avi|wmv|mov|webm))"#,
    r#"|(?i:[^\s"'<>|*?\n/\\]+\.(?:mp4|mkv|avi|wmv|mov|webm))"#,
);

/// Compiled alongside a test asserting it compiles; a pattern that fails to
/// compile is a programming error surfaced there, not a runtime panic in the
/// logging path.
static LINE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(LINE_PATTERN).ok());

/// Matches output this module already produced, so masking is idempotent: a
/// second pass over a masked line changes nothing.
static MASKED_TOKEN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    let folders = [
        Placeholder::InputFolder,
        Placeholder::OutputFolder,
        Placeholder::Unknown,
    ]
    .map(|placeholder| regex::escape(placeholder.as_str()))
    .join("|");
    let file = r"file_[0-9a-f]{12}(?:\.[^./\\]*)?";
    Regex::new(&format!(
        r"^(?:(?:{folders}|folder_[0-9a-f]{{12}})(?:/{file})?|{file})$"
    ))
    .ok()
});

/// BLAKE2b-16 hash of `value`, hex-truncated to 12 characters — byte-identical
/// to V2's `privacy.compute_hash`.
fn compute_hash(value: &str) -> String {
    let mut hex = format!("{:x}", Blake2b128::digest(value.as_bytes()));
    hex.truncate(HASH_HEX_CHARS);
    hex
}

/// Masks path-shaped text in log lines. Holds the platform case-folding
/// choice and the configured-folder placeholders, both fixed per instance so
/// masking stays a pure function of the line.
#[derive(Debug, Clone)]
pub(crate) struct PathScrubber {
    fold_case: bool,
    /// Normalized configured folder and the placeholder it is written as.
    placeholders: Vec<(String, Placeholder)>,
}

impl PathScrubber {
    pub(crate) fn new(fold_case: bool) -> Self {
        Self {
            fold_case,
            placeholders: Vec::new(),
        }
    }

    /// Installs the configured-folder placeholders from Settings. A folder
    /// equal to a configured folder is written as its placeholder instead of
    /// a hash.
    pub(crate) fn set_configured_folders(
        &mut self,
        input_folder: Option<&Path>,
        output_folder: Option<&Path>,
    ) {
        self.placeholders.clear();
        for (folder, placeholder) in [
            (input_folder, Placeholder::InputFolder),
            (output_folder, Placeholder::OutputFolder),
        ] {
            if let Some(folder) = folder {
                self.placeholders
                    .push((self.normalize(&folder.to_string_lossy()), placeholder));
            }
        }
    }

    /// Masks every recognized path in one line (no trailing newline) in a
    /// single pass. A line without a match is returned without copying.
    pub(crate) fn scrub_line<'line>(&self, line: &'line str) -> Cow<'line, str> {
        match LINE.as_ref() {
            Some(pattern) => {
                pattern.replace_all(line, |captures: &Captures<'_>| self.mask(captures))
            }
            None => Cow::Borrowed(line),
        }
    }

    fn mask(&self, captures: &Captures<'_>) -> String {
        let group = |name: &str| captures.name(name).map(|value| value.as_str());
        if let (Some(field), Some(path)) = (group("field"), group("field_path")) {
            return self.mask_field(field, path);
        }
        if let Some(path) = group("quoted") {
            return format!("\"{}\"", self.anonymize_match(path));
        }
        if let (Some(delimiter), Some(path)) = (group("delimiter"), group("delimited")) {
            return format!("{delimiter}{}", self.anonymize_match(path));
        }
        let path = captures.get(0).map_or("", |value| value.as_str());
        self.anonymize_match(path)
    }

    /// A structured field holds `Path`'s Debug form, which doubles each
    /// backslash; Windows paths are decoded before normalizing. Folder fields
    /// are always folders, whatever their last segment looks like.
    fn mask_field(&self, field: &str, path: &str) -> String {
        let decoded;
        let path = if self.fold_case {
            decoded = path.replace(r"\\", r"\");
            decoded.as_str()
        } else {
            path
        };
        let masked = match field {
            "directory=" | "previous=" if !is_masked(path) => self.anonymize_folder(path),
            _ => self.anonymize_match(path),
        };
        format!("{field}\"{masked}\"")
    }

    /// Textual normalization for hashing: forward slashes, case-folded on
    /// Windows, trailing separator trimmed. V2 additionally resolved mapped
    /// drives and relative paths through the OS; log masking works on text
    /// that may not exist on this machine, so V3 stays textual by design.
    fn normalize(&self, text: &str) -> String {
        let mut normalized = text.replace('\\', "/");
        if self.fold_case {
            normalized.make_ascii_lowercase();
        }
        while normalized.len() > 1 && normalized.ends_with('/') {
            normalized.pop();
        }
        normalized
    }

    /// Port of V2's `_anonymize_path_match`: extension → file or path,
    /// otherwise folder. Every caller passes text with an extension to
    /// [`Self::anonymize_file`] and [`Self::anonymize_path`], so neither
    /// sees an empty name.
    fn anonymize_match(&self, matched: &str) -> String {
        if is_masked(matched) {
            return matched.to_owned();
        }
        let has_directory = matched.contains('/') || matched.contains('\\');
        let extension = file_extension(basename(matched));
        match extension {
            Some(extension) if extension.len() <= MAX_EXTENSION_LENGTH => {
                if has_directory {
                    self.anonymize_path(matched)
                } else {
                    self.anonymize_file(matched)
                }
            }
            _ => self.anonymize_folder(matched),
        }
    }

    fn anonymize_folder(&self, folder: &str) -> String {
        if folder.is_empty() {
            return Placeholder::Unknown.as_str().to_owned();
        }
        let normalized = self.normalize(folder);
        for (configured, placeholder) in &self.placeholders {
            if &normalized == configured {
                return placeholder.as_str().to_owned();
            }
        }
        format!("folder_{}", compute_hash(&normalized))
    }

    fn anonymize_file(&self, filename: &str) -> String {
        let normalized = self.normalize(filename);
        let name = basename(&normalized);
        let (stem, extension) = match file_extension(name) {
            Some(extension) => (
                name.get(..name.len() - extension.len()).unwrap_or(name),
                extension,
            ),
            None => (name, ""),
        };
        format!("file_{}{extension}", compute_hash(stem))
    }

    fn anonymize_path(&self, path: &str) -> String {
        let normalized = self.normalize(path);
        let (folder, file) = match normalized.rsplit_once('/') {
            Some((folder, file)) => (folder, file),
            None => ("", normalized.as_str()),
        };
        format!(
            "{}/{}",
            self.anonymize_folder(folder),
            self.anonymize_file(file)
        )
    }
}

fn is_masked(text: &str) -> bool {
    MASKED_TOKEN
        .as_ref()
        .is_some_and(|token| token.is_match(text))
}

/// Last path segment, accepting both separators (matched text may still
/// carry backslashes).
fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// The extension including its dot, per Python `os.path.splitext`: the last
/// dot of the basename, unless it is the leading character.
fn file_extension(name: &str) -> Option<&str> {
    let index = name.rfind('.')?;
    if index == 0 {
        return None;
    }
    name.get(index..)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{LINE, MASKED_TOKEN, PathScrubber, compute_hash};

    /// Vectors generated from the V2 oracle:
    /// `hashlib.blake2b(value, digest_size=16).hexdigest()[:12]`.
    #[test]
    fn hash_matches_the_python_oracle() {
        assert_eq!(compute_hash("vacation video"), "355457aba2b4");
        assert_eq!(compute_hash("c:/users/someone/videos"), "cffde3ba23f7");
        assert_eq!(compute_hash("movie"), "2b3bd5fa4119");
        assert_eq!(compute_hash("my film 2024"), "61e6dc28cb20");
        assert_eq!(compute_hash(""), "cae66941d9ef");
    }

    #[test]
    fn every_pattern_compiles() {
        assert!(LINE.is_some());
        assert!(MASKED_TOKEN.is_some());
    }

    #[test]
    fn windows_paths_are_hashed_with_case_folding() {
        let scrubber = PathScrubber::new(true);
        assert_eq!(
            scrubber.scrub_line(r"Converting C:\Users\Someone\Videos\movie.mp4 now"),
            "Converting folder_cffde3ba23f7/file_2b3bd5fa4119.mp4 now"
        );
    }

    #[test]
    fn unc_paths_are_hashed() {
        let scrubber = PathScrubber::new(true);
        assert_eq!(
            scrubber.scrub_line(r"reading \\server\share\clip.wmv"),
            "reading folder_be4ae07bf1df/file_9e64679e2f6c.wmv"
        );
    }

    #[test]
    fn unix_paths_are_hashed_without_case_folding() {
        let scrubber = PathScrubber::new(false);
        assert_eq!(
            scrubber.scrub_line("probing /mnt/media/sample.mkv failed"),
            "probing folder_d5127c96b35c/file_8d5a8c8c9e18.mkv failed"
        );
    }

    #[test]
    fn pathless_folders_are_hashed_as_folders() {
        let scrubber = PathScrubber::new(false);
        // No extension: the whole match is treated as a folder (V2 dispatch).
        assert_eq!(
            scrubber.scrub_line("scanning /mnt/media"),
            "scanning folder_d5127c96b35c"
        );
    }

    #[test]
    fn delimited_filenames_with_spaces_are_hashed_and_keep_the_delimiter() {
        let scrubber = PathScrubber::new(true);
        assert_eq!(
            scrubber.scrub_line(r#"input: "my film 2024.mkv" queued"#),
            r#"input: "file_61e6dc28cb20.mkv" queued"#
        );
    }

    #[test]
    fn bare_video_filenames_are_hashed() {
        let scrubber = PathScrubber::new(true);
        assert_eq!(
            scrubber.scrub_line("finished movie.mp4"),
            "finished file_2b3bd5fa4119.mp4"
        );
    }

    #[test]
    fn configured_input_folder_is_written_as_its_placeholder() {
        let mut scrubber = PathScrubber::new(true);
        scrubber.set_configured_folders(Some(Path::new(r"C:\Videos\In")), None);
        assert_eq!(
            scrubber.scrub_line(r"queued C:\Videos\In\movie.mp4"),
            "queued <input-folder>/file_2b3bd5fa4119.mp4"
        );
    }

    #[test]
    fn configured_output_folder_is_written_as_its_placeholder() {
        let mut scrubber = PathScrubber::new(false);
        scrubber.set_configured_folders(Some(Path::new("/mnt/in")), Some(Path::new("/mnt/media/")));
        assert_eq!(
            scrubber
                .scrub_line(r#"settled path="/mnt/media/sample.mkv" into directory="/mnt/media""#),
            r#"settled path="<output-folder>/file_8d5a8c8c9e18.mkv" into directory="<output-folder>""#
        );
    }

    #[test]
    fn a_folderless_path_is_written_with_the_unknown_placeholder() {
        let scrubber = PathScrubber::new(false);
        for (line, expected) in [
            (
                r#"opening path="/movie.mp4""#,
                r#"opening path="<unknown>/file_2b3bd5fa4119.mp4""#,
            ),
            (
                r#"opening directory="""#,
                r#"opening directory="<unknown>""#,
            ),
        ] {
            assert_eq!(scrubber.scrub_line(line), expected);
            assert_eq!(scrubber.scrub_line(expected), expected);
        }
    }

    #[test]
    fn complete_quoted_fields_precede_free_text_patterns() {
        let mut scrubber = PathScrubber::new(true);
        scrubber.set_configured_folders(Some(Path::new(r"C:\Synthetic Folder.tmp")), None);
        for (line, expected) in [
            (
                r#"opening path="C:\\Synthetic Folder.tmp\\my film 2024.mkv" retry=false"#,
                r#"opening path="<input-folder>/file_61e6dc28cb20.mkv" retry=false"#,
            ),
            (
                r#"opening directory="C:\\Synthetic Folder.tmp" retry=false"#,
                r#"opening directory="<input-folder>" retry=false"#,
            ),
        ] {
            assert_eq!(scrubber.scrub_line(line), expected);
            assert_eq!(scrubber.scrub_line(expected), expected);
        }
    }

    #[test]
    fn quoted_text_that_starts_like_a_path_is_masked_whole() {
        let scrubber = PathScrubber::new(true);
        assert_eq!(
            scrubber.scrub_line(r#"moved "\\server\share\my film 2024.mkv" and "status" "#),
            r#"moved "folder_be4ae07bf1df/file_61e6dc28cb20.mkv" and "status" "#
        );
    }

    #[test]
    fn a_delimited_name_that_spans_a_path_is_hashed_once_from_the_original_text() {
        // Separate passes per pattern hashed the Unix pseudonym again as part
        // of the delimited name; one pass hashes the original text.
        let scrubber = PathScrubber::new(false);
        assert_eq!(
            scrubber.scrub_line("input: /mnt/media/my film 2024.mkv"),
            "input: folder_d5127c96b35c/file_61e6dc28cb20.mkv"
        );
    }

    #[test]
    fn several_paths_in_one_line_are_each_masked() {
        let scrubber = PathScrubber::new(true);
        assert_eq!(
            scrubber.scrub_line(
                r"copy C:\Users\Someone\Videos\movie.mp4 to \\server\share\clip.wmv then movie.mp4"
            ),
            "copy folder_cffde3ba23f7/file_2b3bd5fa4119.mp4 to folder_be4ae07bf1df/file_9e64679e2f6c.wmv then file_2b3bd5fa4119.mp4"
        );
    }

    #[test]
    fn scrubbing_is_idempotent() {
        let mut scrubber = PathScrubber::new(true);
        scrubber.set_configured_folders(
            Some(Path::new(r"C:\Videos\In")),
            Some(Path::new(r"C:\Videos\Out")),
        );
        let lines = [
            r"Converting C:\Users\Someone\Videos\movie.mp4 now",
            r"queued C:\Videos\In\movie.mp4 for C:\Videos\Out",
            r#"input: "my film 2024.mkv" queued"#,
            "probing /mnt/media/sample.mkv failed",
            "crfty_engine::coordinator: converting /mnt/media/my film 2024.mkv to AV1",
            r#"opening path="/movie.mp4" directory="C:\\Videos\\In""#,
        ];
        for line in lines {
            let once = scrubber.scrub_line(line).into_owned();
            assert_eq!(scrubber.scrub_line(&once), once, "double scrub of {line}");
        }
    }

    #[test]
    fn lines_without_paths_pass_through_without_copying() {
        let scrubber = PathScrubber::new(true);
        let line = "worker finished: 3 succeeded, 1 skipped (ratio 0.62)";
        assert!(matches!(
            scrubber.scrub_line(line),
            std::borrow::Cow::Borrowed(text) if text == line
        ));
    }
}
