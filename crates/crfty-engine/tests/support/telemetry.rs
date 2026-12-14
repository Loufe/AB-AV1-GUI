pub fn wait_for_update<T: Send + 'static, P: Clone + Send + 'static>(
    timeout: std::time::Duration,
    job: &crfty_engine::job::JobHandle<crfty_engine::ab_av1::JobTerminal<T>, P>,
) -> Result<(), Box<dyn std::error::Error>> {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if job.latest_telemetry().is_some() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Err("job produced no telemetry".into())
}
