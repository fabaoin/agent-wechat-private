//! ClientCheck diagnostic event tests: exact match, shape mismatch,
//! receipt replay, multi-account isolation and sensitive-content checks.
use super::*;

pub(super) fn assert_exact_client_check_event(store: &Store) {
    let checks: Vec<_> = store
        .events("one", 0, 200)
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == "sync.client_check")
        .collect();
    assert_eq!(checks.len(), 1);
    assert_eq!(
        checks[0].data["classification"],
        "client_check_without_handler"
    );
    assert_eq!(checks[0].data["exactMatch"], true);
    assert!(!checks[0].data.to_string().contains("private-check"));
}

/// The only event is the exact-match ClientCheck diagnostic recorded before
/// a restart; replaying the controls adds none.
pub(super) fn assert_only_client_check_event(store: &Store) {
    let events = store.events("one", 0, 100).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "sync.client_check");
    assert_eq!(
        events[0].data["classification"],
        "client_check_without_handler"
    );
}

#[test]
fn shape_mismatch_event_and_unsafe_push_replay_once_per_account() {
    let temporary = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&temporary.path().join("data")).unwrap());
    for account in ["one", "two"] {
        store.create_account(account).unwrap();
    }
    let core = Core::new(store.clone(), None).unwrap();
    core.allow_unsafe_protocol
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let (_guard, mut notifications, _) = core.subscribe_unsafe_pushes("one").unwrap();
    // A decodable AddMsg (field 4 = type 10002, field 5 content carrying
    // the marker): an undecodable command-5 payload is fail-closed as call
    // signaling and never reaches the unsafe-push inbox.
    let marker = b"synthetic-private-check-marker";
    let mut payload = vec![
        0x20,
        0x92,
        0x4e,
        0x2a,
        (marker.len() + 2) as u8,
        0x0a,
        marker.len() as u8,
    ];
    payload.extend_from_slice(marker);
    let command = SyncCommand { id: 5, payload };
    let blocked = ProjectionBlocked {
        command_id: 5,
        message_type: Some(10002),
        classification: "system_control",
        operation_ids: vec![],
        system_kind: Some("ClientCheckGetExtInfo"),
        peer_kind: Some("system"),
        reason: "unsupported_sync_control",
    };
    // The same receipt on two accounts, each replayed as after a crash
    // between the unsafe enqueue and the event transaction.
    for account in ["one", "two"] {
        for _ in 0..2 {
            core.skip_unsupported_command(
                account,
                &command,
                "projected:batch:0",
                "catchup",
                &blocked,
            )
            .unwrap();
        }
        let events: Vec<_> = store
            .events(account, 0, 100)
            .unwrap()
            .into_iter()
            .filter(|event| event.kind == "sync.client_check")
            .collect();
        assert_eq!(events.len(), 1, "{account}");
        assert_eq!(
            events[0].data["classification"],
            "client_check_shape_mismatch_skipped"
        );
        assert_eq!(events[0].data["exactMatch"], false);
        assert_eq!(events[0].data["receipt"], "projected:batch:0");
        assert!(!events[0]
            .data
            .to_string()
            .contains("synthetic-private-check-marker"));
        assert!(store
            .runtime(account, "projected:batch:0")
            .unwrap()
            .is_some());
        assert_eq!(store.unsafe_push_counts(account).unwrap().0, 1);
    }
    // Only the first enqueue notified; the replay was deduplicated.
    assert!(notifications.try_recv().is_ok());
    assert!(notifications.try_recv().is_err());
}
