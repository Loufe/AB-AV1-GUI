//! The one place that decides which paths CRFty redacts and how a redaction
//! is written.
//!
//! Two rules share one vocabulary:
//!
//! - [`KnownPaths`] replaces paths a run knows (its source, staging file,
//!   output and search workspace) with a [`Placeholder`]. It redacts captured
//!   process output as bytes arrive, before the diagnostic tail is bounded,
//!   and complete failure text before it becomes a durable diagnostic.
//! - [`PathScrubber`] recognizes path-shaped text in log lines that no run
//!   announced and writes a V2-compatible pseudonym (`folder_<hash>`,
//!   `file_<hash>.<ext>`) or a configured-folder [`Placeholder`].
//!
//! Every placeholder is enclosed in angle brackets. The log detection
//! patterns exclude `<` and `>`, so a placeholder is never mistaken for part
//! of a path when a log is scrubbed again.

mod known;
mod log_line;

use std::path::Path;

use crfty_core::DiagnosticTail;

pub(crate) use known::KnownPaths;
pub(crate) use log_line::PathScrubber;

/// What a redacted span stood for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Placeholder {
    /// The full path of the media a run reads.
    Input,
    /// The source's file name where it appears without its folder, including
    /// the prefix of ab-av1 sample names.
    Media,
    /// The partial file an encode or remux writes before it settles.
    Staging,
    /// The settled output file.
    Output,
    /// A search run's private workspace directory.
    Temporary,
    /// The input folder configured in Settings, in log lines.
    InputFolder,
    /// The output folder configured in Settings, in log lines.
    OutputFolder,
    /// The empty folder of a log path at the filesystem root or of an empty
    /// quoted path field.
    Unknown,
}

impl Placeholder {
    #[cfg(test)]
    const ALL: [Self; 8] = [
        Self::Input,
        Self::Media,
        Self::Staging,
        Self::Output,
        Self::Temporary,
        Self::InputFolder,
        Self::OutputFolder,
        Self::Unknown,
    ];

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Input => "<input>",
            Self::Media => "<media>",
            Self::Staging => "<staging>",
            Self::Output => "<output>",
            Self::Temporary => "<temporary>",
            Self::InputFolder => "<input-folder>",
            Self::OutputFolder => "<output-folder>",
            Self::Unknown => "<unknown>",
        }
    }
}

/// Redacts each known run path in complete failure text, then bounds it. The
/// journal never records a real path; retroactive scrubbing is the backstop,
/// not the mechanism.
pub(crate) fn scrub_tail(text: &str, paths: &[(&Path, Placeholder)]) -> DiagnosticTail {
    let known = paths
        .iter()
        .fold(KnownPaths::default(), |known, (path, placeholder)| {
            known.path(path, *placeholder)
        });
    DiagnosticTail::truncated(&known.redact(text))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{Placeholder, scrub_tail};

    #[test]
    fn placeholders_are_distinct_and_bracketed() {
        for (index, placeholder) in Placeholder::ALL.iter().enumerate() {
            let text = placeholder.as_str();
            assert!(text.starts_with('<') && text.ends_with('>'), "{text}");
            assert!(
                Placeholder::ALL
                    .iter()
                    .skip(index + 1)
                    .all(|other| other.as_str() != text),
                "{text} is not unique"
            );
        }
    }

    #[test]
    fn scrub_tail_writes_each_known_path_as_its_placeholder() {
        let tail = scrub_tail(
            "Error opening /videos/movie.mp4; writing /videos/movie.mkv.part failed",
            &[
                (Path::new("/videos/movie.mp4"), Placeholder::Input),
                (Path::new("/videos/movie.mkv.part"), Placeholder::Staging),
                (Path::new("/videos/movie.mkv"), Placeholder::Output),
            ],
        );
        assert_eq!(
            tail.as_str(),
            "Error opening <input>; writing <staging> failed"
        );
    }

    #[test]
    fn scrub_tail_redacts_the_longer_containing_path_before_its_prefix() {
        // The staging path extends the output path; matching the shorter one
        // first would leave "<output>.part" instead of "<staging>".
        let tail = scrub_tail(
            "cannot rename /out/file.mkv.part to /out/file.mkv",
            &[
                (Path::new("/out/file.mkv"), Placeholder::Output),
                (Path::new("/out/file.mkv.part"), Placeholder::Staging),
            ],
        );
        assert_eq!(tail.as_str(), "cannot rename <staging> to <output>");
    }

    #[test]
    fn scrub_tail_ignores_empty_paths_and_bounds_the_result() {
        let long = "x".repeat(crfty_core::DIAGNOSTIC_TAIL_MAX_BYTES + 100);
        let tail = scrub_tail(&long, &[(Path::new(""), Placeholder::Input)]);
        assert_eq!(tail.as_str().len(), crfty_core::DIAGNOSTIC_TAIL_MAX_BYTES);
        assert!(!tail.as_str().contains("<input>"));
    }

    #[test]
    fn scrub_tail_keeps_text_that_only_ends_like_a_path() {
        // Complete text was not cut off, so a trailing fragment that merely
        // begins a known path is ordinary text.
        let tail = scrub_tail(
            "unsupported codec AAC",
            &[(Path::new("C:/Videos/movie.mkv"), Placeholder::Input)],
        );
        assert_eq!(tail.as_str(), "unsupported codec AAC");
    }
}
