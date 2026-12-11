//! Prevent automatic idle sleep while leaving display power management alone.
//! Windows inhibition is per thread. The session worker creates and drops the guard.

pub(crate) fn inhibit_sleep() -> Option<impl Sized> {
    #[cfg(target_os = "linux")]
    let guard = crate::linux_desktop::inhibit_idle();
    #[cfg(not(target_os = "linux"))]
    let guard = keepawake::Builder::default()
        .idle(true)
        .reason("Converting video")
        .app_name("CRFty")
        .app_reverse_domain("io.github.loufe.crfty")
        .create();
    match guard {
        Ok(guard) => Some(guard),
        Err(error) => {
            tracing::warn!("sleep inhibition unavailable; continuing without it: {error}");
            None
        }
    }
}
