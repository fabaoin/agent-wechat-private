use super::{call, setup, OWNER};
use super::super::*;
use wechat_store::{Diagnostic, EventKind};

fn client_check(classification: &str) -> Diagnostic {
    Diagnostic::new(
        EventKind::SyncClientCheck,
        json!({"classification": classification, "exactMatch": true}),
    )
}

#[tokio::test]
async fn diagnostics_empty_account_and_redaction() {
    let (_temp, core, app) = setup();
    core.store
        .append_event("one", &client_check("client_check_without_handler"))
        .unwrap();
    core.store
        .append_event("one", &client_check("client_check_shape_mismatch_skipped"))
        .unwrap();
    let (status, body) = call(
        app.clone(),
        "GET",
        "/v1/accounts/one/diagnostics",
        Some(OWNER),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["clientCheckExactCount"], 1);
    assert_eq!(body["clientCheckMismatchCount"], 1);
    assert_eq!(body["evidenceTrimmed"], false);
    assert_eq!(body["evidenceEarliestSequence"], 1);
    let alias = body["accountAlias"].as_str().unwrap();
    assert!(alias.starts_with("acct_") && alias.len() == 21, "{alias}");
    let text = body.to_string();
    for forbidden in ["ownUsername", "\"one\"", "classification", "exactMatch"] {
        assert!(!text.contains(forbidden), "{forbidden} leaked: {text}");
    }
    // The other account is empty and isolated, with a different alias.
    let (status, other) = call(
        app,
        "GET",
        "/v1/accounts/two/diagnostics",
        Some(OWNER),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(other["clientCheckExactCount"], 0);
    assert_eq!(other["evidenceEarliestSequence"], Value::Null);
    assert_ne!(other["accountAlias"], body["accountAlias"]);
}

#[tokio::test]
async fn diagnostics_requires_read_scope_for_the_account() {
    let (_temp, core, app) = setup();
    let scoped = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    core.store
        .issue_token(
            "scoped-read",
            &format!("{:x}", Sha256::digest(scoped.as_bytes())),
            &["one".into()],
            &["read".into()],
            None,
        )
        .unwrap();
    let path = "/v1/accounts/one/diagnostics";
    assert_eq!(
        call(app.clone(), "GET", path, None, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(app.clone(), "GET", path, Some(scoped), None).await.0,
        StatusCode::OK
    );
    assert_eq!(
        call(
            app,
            "GET",
            "/v1/accounts/two/diagnostics",
            Some(scoped),
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn diagnostics_concurrent_first_alias_is_consistent() {
    let (_temp, _core, app) = setup();
    let mut handles = Vec::new();
    for _ in 0..8 {
        let app = app.clone();
        handles.push(tokio::spawn(async move {
            call(
                app,
                "GET",
                "/v1/accounts/one/diagnostics",
                Some(OWNER),
                None,
            )
            .await
        }));
    }
    let mut aliases = std::collections::BTreeSet::new();
    for handle in handles {
        let (status, body) = handle.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        aliases.insert(body["accountAlias"].as_str().unwrap().to_owned());
    }
    assert_eq!(aliases.len(), 1);
}

#[tokio::test]
async fn diagnostics_reports_trimmed_evidence() {
    let (_temp, core, app) = setup();
    for _ in 0..10_005 {
        core.store
            .append_event(
                "one",
                &Diagnostic::new(EventKind::AccountPush, json!({"n": 1})),
            )
            .unwrap();
    }
    let (status, body) = call(
        app,
        "GET",
        "/v1/accounts/one/diagnostics",
        Some(OWNER),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["evidenceTrimmed"], true);
    assert_eq!(body["evidenceEarliestSequence"], 6);
    assert_eq!(body["evidenceLatestSequence"], 10_005);
}
