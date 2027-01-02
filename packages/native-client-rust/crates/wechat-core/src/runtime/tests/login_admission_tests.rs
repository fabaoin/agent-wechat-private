//! Login admission: the account gate is held from admission, a busy gate
//! fails immediately, and cancelling releases the active-login slot.

use crate::{
    upstream::{LoginChallenge, Upstream, UpstreamKind},
    Core, LoginRequest, LoginStrategy, Store,
};
use anyhow::Result;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use wechat_error::{codes, ErrorCode};
use wechat_protocol::{AccountState, DeviceProfile, LoginStatus, NativeOptions};
use wechat_store::Operation;

// A guard against a hang, not a timing check.
const WAIT_DEADLINE: Duration = Duration::from_secs(20);

#[derive(Default)]
struct CountingUpstream {
    qr_logins: AtomicUsize,
}

struct StubChallenge;

impl LoginChallenge for StubChallenge {
    fn qr_png(&self) -> &[u8] {
        &[]
    }
    fn expires_at(&self) -> u32 {
        u32::MAX
    }
    fn poll(
        &mut self,
        _deadline: Instant,
        _cancelled: Box<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<LoginStatus> {
        Ok(LoginStatus::Cancelled)
    }
    fn complete(&mut self) -> Result<AccountState> {
        anyhow::bail!("unused")
    }
    fn refresh(&self) -> Result<Box<dyn LoginChallenge>> {
        anyhow::bail!("unused")
    }
}

impl Upstream for CountingUpstream {
    fn kind(&self) -> UpstreamKind {
        UpstreamKind::Native
    }
    fn start_qr_login(
        &self,
        _account: &str,
        _options: NativeOptions,
        _device: DeviceProfile,
        _computer_name: &str,
        _key_info: &[u8],
    ) -> Result<Box<dyn LoginChallenge>> {
        self.qr_logins.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(StubChallenge))
    }
}

fn setup() -> (tempfile::TempDir, Arc<Core>, Arc<CountingUpstream>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("data")).unwrap());
    store.create_account("one").unwrap();
    store.create_account("two").unwrap();
    let upstream = Arc::new(CountingUpstream::default());
    let core = Core::with_upstream(store, None, upstream.clone()).unwrap();
    (dir, core, upstream)
}

fn qr_request() -> LoginRequest {
    LoginRequest {
        strategy: LoginStrategy::Qr,
        ..Default::default()
    }
}

/// Wait until the login task has finished and released the account gate.
/// The active-login registration is removed before the guard drops, so
/// taking the gate also proves the slot was cleaned up.
async fn wait_gate_free(core: &Core, account: &str) {
    let gate = core.gate(account).unwrap();
    drop(
        tokio::time::timeout(WAIT_DEADLINE, gate.lock())
            .await
            .expect("login task did not release the account gate"),
    );
}

#[tokio::test]
async fn admission_holds_the_account_gate_before_the_worker_runs() {
    let (_dir, core, _upstream) = setup();
    let op = core.login("one", qr_request()).await.unwrap();
    // No await since admission: the spawned worker has not been scheduled
    // yet on this current-thread runtime, so only a guard retained from
    // admission can make the gate busy here.
    assert!(
        core.gate("one").unwrap().try_lock().is_none(),
        "gate must be held from admission, not taken later by the worker"
    );
    core.cancel_operation("one", &op.id).unwrap();
    wait_gate_free(&core, "one").await;
}

#[tokio::test]
async fn busy_gate_fails_immediately_without_network_or_slot() {
    let (_dir, core, upstream) = setup();
    let held = core.gate("one").unwrap().try_lock().unwrap();
    let err = core.login("one", qr_request()).await.unwrap_err();
    assert_eq!(ErrorCode::of(&err), Some(codes::OPERATION_IN_PROGRESS));
    assert_eq!(upstream.qr_logins.load(Ordering::SeqCst), 0);
    drop(held);
    // The refused attempt left no active-login slot behind.
    let op = core.login("one", qr_request()).await.unwrap();
    core.cancel_operation("one", &op.id).unwrap();
    wait_gate_free(&core, "one").await;
}

#[tokio::test]
async fn cancelling_releases_the_slot_for_a_new_login() {
    let (_dir, core, upstream) = setup();
    let op = core.login("one", qr_request()).await.unwrap();
    let cancelled = core.cancel_operation("one", &op.id).unwrap();
    assert_eq!(cancelled.state, "cancelled");
    wait_gate_free(&core, "one").await;
    assert_eq!(
        core.store.operation("one", &op.id).unwrap().state,
        "cancelled"
    );
    assert_eq!(upstream.qr_logins.load(Ordering::SeqCst), 0);
    let next = core.login("one", qr_request()).await.unwrap();
    assert_ne!(next.id, op.id);
    core.cancel_operation("one", &next.id).unwrap();
    wait_gate_free(&core, "one").await;
}

#[tokio::test]
async fn worker_entry_expires_before_any_network_call() {
    let (_dir, core, upstream) = setup();
    let op = Operation {
        id: "expired-at-entry".into(),
        account_id: "one".into(),
        kind: "login".into(),
        state: "starting".into(),
        result: serde_json::json!({}),
        created_at: "2026-01-01T00:00:00Z".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
    };
    core.store.save_operation(&op).unwrap();
    let request = LoginRequest {
        timeout_seconds: 10,
        ..qr_request()
    };
    let admitted = Instant::now() - Duration::from_secs(11);
    core.login_worker(
        op.clone(),
        request,
        Arc::new(AtomicBool::new(false)),
        None,
        admitted,
    )
    .await
    .unwrap();
    assert_eq!(
        core.store.operation("one", &op.id).unwrap().state,
        "expired"
    );
    assert_eq!(upstream.qr_logins.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn idempotent_replay_bypasses_the_held_gate() {
    let (_dir, core, _upstream) = setup();
    let request = qr_request();
    let op = core
        .login_keyed("one", request.clone(), Some("key-1"))
        .await
        .unwrap();
    // Replay succeeds while the first login holds the gate.
    let replay = core
        .login_keyed("one", request.clone(), Some("key-1"))
        .await
        .unwrap();
    assert_eq!(replay.id, op.id);
    let different = LoginRequest {
        timeout_seconds: 11,
        ..request
    };
    let err = core
        .login_keyed("one", different, Some("key-1"))
        .await
        .unwrap_err();
    assert_eq!(ErrorCode::of(&err), Some(codes::IDEMPOTENCY_CONFLICT));
    core.cancel_operation("one", &op.id).unwrap();
    wait_gate_free(&core, "one").await;
}

#[tokio::test]
async fn admission_is_isolated_per_account() {
    let (_dir, core, _upstream) = setup();
    let held = core.gate("one").unwrap().try_lock().unwrap();
    let op = core.login("two", qr_request()).await.unwrap();
    let err = core.login("one", qr_request()).await.unwrap_err();
    assert_eq!(ErrorCode::of(&err), Some(codes::OPERATION_IN_PROGRESS));
    drop(held);
    core.cancel_operation("two", &op.id).unwrap();
    wait_gate_free(&core, "two").await;
}
