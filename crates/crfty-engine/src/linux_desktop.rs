//! Linux desktop calls run on the session or file worker, outside the renderer.

use std::{fs::File, io, os::unix::ffi::OsStrExt, path::Path, time::Duration};

use dbus::{arg::PropMap, blocking::Connection};
use percent_encoding::{NON_ALPHANUMERIC, percent_encode};

const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// The returned file descriptor owns the logind inhibitor until the session ends.
pub(crate) fn inhibit_idle() -> Result<File, dbus::Error> {
    let bus = Connection::new_system()?;
    let (lock,): (File,) = bus
        .with_proxy(
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            CALL_TIMEOUT,
        )
        .method_call(
            "org.freedesktop.login1.Manager",
            "Inhibit",
            ("idle", "CRFty", "Converting video", "block"),
        )?;
    Ok(lock)
}

fn file_uri(absolute: &Path) -> String {
    const ESCAPE: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
        .remove(b'/')
        .remove(b'.')
        .remove(b'-')
        .remove(b'_')
        .remove(b'~');
    format!(
        "file://{}",
        percent_encode(absolute.as_os_str().as_bytes(), ESCAPE)
    )
}

pub(crate) fn reveal(path: &Path) -> io::Result<()> {
    let absolute = path.canonicalize()?;
    let bus = Connection::new_session().map_err(io::Error::other)?;
    let selection: Result<(), dbus::Error> = bus
        .with_proxy(
            "org.freedesktop.FileManager1",
            "/org/freedesktop/FileManager1",
            CALL_TIMEOUT,
        )
        .method_call(
            "org.freedesktop.FileManager1",
            "ShowItems",
            (vec![file_uri(&absolute)], ""),
        );
    if let Err(error) = selection {
        // Sandboxed desktops may expose only the portal.
        tracing::debug!(%error, "File manager selection failed, trying the desktop portal");
        let _: (dbus::Path<'_>,) = bus
            .with_proxy(
                "org.freedesktop.portal.Desktop",
                "/org/freedesktop/portal/desktop",
                CALL_TIMEOUT,
            )
            .method_call(
                "org.freedesktop.portal.OpenURI",
                "OpenDirectory",
                ("", File::open(absolute)?, PropMap::new()),
            )
            .map_err(io::Error::other)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn selection_uri_preserves_separators_and_escapes_native_bytes() {
        let path = Path::new(OsStr::from_bytes(b"/a b/#?%/\xc3\xa9-\xff.mkv"));
        assert_eq!(file_uri(path), "file:///a%20b/%23%3F%25/%C3%A9-%FF.mkv");
    }
}
