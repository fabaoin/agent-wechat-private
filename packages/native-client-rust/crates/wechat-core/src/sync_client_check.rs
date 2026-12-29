//! Recording `ClientCheckGetExtInfo` observations as diagnostic events.
//!
//! Both the exact-match control and the shape-mismatch skip record the
//! observation once per command receipt, atomically with that receipt, so a
//! replay after a crash cannot duplicate the event. The event carries only
//! classification metadata, never the control's field values.
use super::*;

impl Core {
    pub(super) fn record_client_check_receipt(
        &self,
        account: &str,
        origin: &str,
        receipt: &str,
        exact_match: bool,
    ) -> Result<()> {
        let classification = if exact_match {
            "client_check_without_handler"
        } else {
            "client_check_shape_mismatch_skipped"
        };
        self.store.append_event_once_and_put(
            account,
            &format!("client-check:{receipt}"),
            &crate::client_check_event(classification, exact_match, origin, receipt),
            receipt,
            b"1",
        )?;
        Ok(())
    }
}
