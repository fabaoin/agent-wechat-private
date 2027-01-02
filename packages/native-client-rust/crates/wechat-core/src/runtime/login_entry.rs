use super::*;

impl Core {
    pub(super) fn login_entry_terminal(
        &self,
        op: &Operation,
        cancel: &AtomicBool,
        start: Instant,
        timeout_seconds: u64,
    ) -> Result<bool> {
        let stopped = cancel.load(Ordering::SeqCst) || self.stopping.load(Ordering::SeqCst);
        if stopped || start.elapsed() > Duration::from_secs(timeout_seconds) {
            self.progress(op, if stopped { "cancelled" } else { "expired" }, json!({}))?;
            return Ok(true);
        }
        Ok(false)
    }
}
