//! Literal redaction of paths a run knows, in one left-to-right pass.
//!
//! At each position the longest known spelling wins, so a staging path that
//! extends the output path redacts whole instead of leaving a recognizable
//! suffix. Streaming input waits at a read boundary while the pending bytes
//! could still become a known spelling.

use std::{ffi::OsStr, path::Path};

use super::Placeholder;

/// Known path spellings and what each is written as, longest first.
#[derive(Clone, Debug, Default)]
pub(crate) struct KnownPaths {
    patterns: Vec<(Vec<u8>, Vec<u8>)>,
}

impl KnownPaths {
    /// Redacts `path` in both its native bytes and its lossy display form:
    /// tools print either, and they differ only for non-Unicode paths.
    #[must_use]
    pub(crate) fn path(self, path: &Path, placeholder: Placeholder) -> Self {
        self.spelling(path.as_os_str(), "", placeholder, "")
    }

    /// Redacts a media source: its full path as [`Placeholder::Input`] and its
    /// file name as [`Placeholder::Media`]. ab-av1 names samples
    /// `<stem>.sample…` inside its workspace and logs them by bare file name,
    /// so the stem is redacted only in that form: a bare stem can be a short
    /// common string that would corrupt unrelated diagnostic text.
    #[must_use]
    pub(crate) fn source(self, input: &Path) -> Self {
        let known = self.path(input, Placeholder::Input);
        let known = match input.file_name() {
            Some(name) => known.spelling(name, "", Placeholder::Media, ""),
            None => known,
        };
        match input.file_stem() {
            Some(stem) => known.spelling(stem, ".sample", Placeholder::Media, ".sample"),
            None => known,
        }
    }

    fn spelling(
        mut self,
        value: &OsStr,
        suffix: &str,
        placeholder: Placeholder,
        replacement_suffix: &str,
    ) -> Self {
        if value.is_empty() {
            return self;
        }
        let mut replacement = placeholder.as_str().as_bytes().to_vec();
        replacement.extend_from_slice(replacement_suffix.as_bytes());
        let native = native_bytes(value);
        let display = value.to_string_lossy();
        for text in [native.as_slice(), display.as_bytes()] {
            let mut text = text.to_vec();
            text.extend_from_slice(suffix.as_bytes());
            if !self.patterns.iter().any(|(known, _)| *known == text) {
                self.patterns.push((text, replacement.clone()));
            }
        }
        self.patterns
            .sort_by_key(|(text, _)| std::cmp::Reverse(text.len()));
        self
    }

    /// Redacts complete text. Nothing was cut off, so a trailing fragment that
    /// only begins a known path is ordinary text.
    pub(crate) fn redact(&self, text: &str) -> String {
        let mut output = Vec::with_capacity(text.len());
        scan(&self.patterns, text.as_bytes(), &mut output, End::Complete);
        String::from_utf8_lossy(&output).into_owned()
    }

    pub(crate) fn into_stream(self) -> StreamRedactor {
        StreamRedactor {
            known: self,
            pending: Vec::new(),
        }
    }
}

/// Redacts a byte stream across read boundaries before anything is retained.
pub(crate) struct StreamRedactor {
    known: KnownPaths,
    pending: Vec<u8>,
}

impl StreamRedactor {
    /// Returns the redacted bytes that can no longer become part of a known
    /// spelling and holds back the rest.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.drain(bytes, End::Open)
    }

    /// Flushes the held bytes at end of stream. A trailing fragment that
    /// begins a known spelling is redacted whole: the writer may have been
    /// stopped mid-path.
    pub(crate) fn finish(&mut self) -> Vec<u8> {
        self.drain(&[], End::Truncated)
    }

    fn drain(&mut self, bytes: &[u8], end: End) -> Vec<u8> {
        self.pending.extend_from_slice(bytes);
        let mut output = Vec::new();
        let consumed = scan(&self.known.patterns, &self.pending, &mut output, end);
        self.pending.drain(..consumed);
        output
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    /// More bytes may follow.
    Open,
    /// The stream ended, possibly in the middle of a path.
    Truncated,
    /// The text is whole.
    Complete,
}

/// Writes the redacted form of `input` and returns how many bytes it
/// consumed; only [`End::Open`] can leave bytes for a later call.
fn scan(patterns: &[(Vec<u8>, Vec<u8>)], input: &[u8], output: &mut Vec<u8>, end: End) -> usize {
    let mut cursor = 0;
    'scan: while let Some(remaining) = input.get(cursor..)
        && let Some(byte) = remaining.first()
    {
        for (text, replacement) in patterns {
            if remaining.starts_with(text) {
                output.extend_from_slice(replacement);
                cursor += text.len();
                continue 'scan;
            }
            if text.starts_with(remaining) {
                match end {
                    End::Open => return cursor,
                    End::Truncated => {
                        output.extend_from_slice(replacement);
                        return input.len();
                    }
                    End::Complete => {}
                }
            }
        }
        output.push(*byte);
        cursor += 1;
    }
    cursor
}

/// The bytes a tool on this platform writes for `value`: raw on Unix, and on
/// Windows the UTF-8 form tools print for wide paths.
fn native_bytes(value: &OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        value.as_bytes().to_vec()
    }
    #[cfg(windows)]
    {
        value.to_string_lossy().as_bytes().to_vec()
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{KnownPaths, Placeholder};

    fn stream(known: &KnownPaths, chunks: &[&[u8]]) -> String {
        let mut redact = known.clone().into_stream();
        let mut output = Vec::new();
        for chunk in chunks {
            output.extend(redact.push(chunk));
        }
        output.extend(redact.finish());
        String::from_utf8_lossy(&output).into_owned()
    }

    #[test]
    fn every_read_split_redacts_source_workspace_and_sample_names_before_capture() {
        let known = KnownPaths::default()
            .source(Path::new("/videos/private name.mp4"))
            .path(Path::new("/tmp/search"), Placeholder::Temporary);
        let text = "error /videos/private name.mp4 and /tmp/search/.ab-av1-random/private name.sample3.mkv";
        for split in 0..=text.len() {
            let (head, tail) = text.as_bytes().split_at(split);
            assert_eq!(
                stream(&known, &[head, tail]),
                "error <input> and <temporary>/.ab-av1-random/<media>.sample3.mkv"
            );
        }
    }

    #[test]
    fn short_titles_redact_only_their_sample_and_file_names() {
        let input = Path::new("/videos/a.mkv");
        let known = KnownPaths::default()
            .source(input)
            .path(Path::new("/tmp/crfty-search-x"), Placeholder::Temporary);
        assert_eq!(
            stream(
                &known,
                &[b"Invalid data at /tmp/crfty-search-x/.ab-av1-y/a.sample1+24f.mkv; vmaf a.sample1+24f.av1.crf30.mkv vs a.mkv"]
            ),
            "Invalid data at <temporary>/.ab-av1-y/<media>.sample1+24f.mkv; vmaf <media>.sample1+24f.av1.crf30.mkv vs <media>"
        );
    }

    #[cfg(unix)]
    #[test]
    fn native_bytes_and_truncated_path_prefixes_are_redacted() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let path = b"/videos/private-\xff-name.mkv";
        let known =
            KnownPaths::default().path(Path::new(OsStr::from_bytes(path)), Placeholder::Input);
        for length in 1..=path.len() {
            let prefix = path.get(..length).unwrap_or_default();
            let bytes: Vec<&[u8]> = prefix.chunks(1).collect();
            assert_eq!(stream(&known, &bytes), "<input>");
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_paths_redact_in_their_display_form() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let path = Path::new(OsStr::from_bytes(b"/videos/private-\xff-name.mkv"));
        let known = KnownPaths::default().path(path, Placeholder::Output);
        assert_eq!(
            known.redact(&format!("cannot open {}: denied", path.display())),
            "cannot open <output>: denied"
        );
    }

    fn run_paths() -> KnownPaths {
        KnownPaths::default()
            .source(Path::new("/in/film.mkv"))
            .path(Path::new("/out/.film.part.mkv"), Placeholder::Staging)
            .path(Path::new("/out/film.mkv"), Placeholder::Output)
            .path(Path::new("/scratch/crfty-search-1"), Placeholder::Temporary)
    }

    fn assert_redacts(text: &str, expected: &str) {
        let known = run_paths();
        assert_eq!(known.redact(text), expected);
        assert_eq!(stream(&known, &[text.as_bytes()]), expected);
    }

    #[test]
    fn source_path_is_written_as_input() {
        assert_redacts("read /in/film.mkv failed", "read <input> failed");
    }

    #[test]
    fn source_file_name_is_written_as_media() {
        assert_redacts("probe film.mkv failed", "probe <media> failed");
    }

    #[test]
    fn sample_names_keep_their_suffix_after_media() {
        assert_redacts(
            "sample film.sample2+24f.mkv failed",
            "sample <media>.sample2+24f.mkv failed",
        );
    }

    #[test]
    fn staging_path_is_written_as_staging() {
        assert_redacts("write /out/.film.part.mkv failed", "write <staging> failed");
    }

    #[test]
    fn output_path_is_written_as_output() {
        assert_redacts(
            "rename to /out/film.mkv failed",
            "rename to <output> failed",
        );
    }

    #[test]
    fn workspace_path_is_written_as_temporary() {
        assert_redacts(
            "remove /scratch/crfty-search-1/x failed",
            "remove <temporary>/x failed",
        );
    }

    #[test]
    fn complete_text_keeps_a_fragment_that_only_begins_a_path() {
        let known = KnownPaths::default().path(Path::new("/videos/movie.mkv"), Placeholder::Input);
        assert_eq!(known.redact("trailing /vid"), "trailing /vid");
        assert_eq!(stream(&known, &[b"trailing /vid"]), "trailing <input>");
    }
}
