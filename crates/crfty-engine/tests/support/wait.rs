use std::{
    error::Error,
    path::Path,
    thread,
    time::{Duration, Instant},
};

pub fn file(path: &Path, timeout: Duration) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        if Instant::now() >= deadline {
            return Err(format!("fixture did not create {}", path.display()).into());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

// Append so readers never see an empty marker between beats.
pub fn heartbeat(path: &Path, running: impl Fn() -> bool) -> std::io::Result<()> {
    use std::io::Write;
    let mut marker = std::fs::File::create(path)?;
    while running() {
        marker.write_all(b".")?;
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}
