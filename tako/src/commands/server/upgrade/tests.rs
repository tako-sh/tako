use super::*;
use base64::Engine;

#[test]
fn missing_stale_or_partial_membership_stops_rollout() {
    assert!(fresh_membership("servers=3 observed=14\n20\n", 3));
    for output in [
        "servers=2 observed=20\n20",
        "servers=3 observed=13\n20",
        "servers=3 observed=22\n20",
        "",
        "servers=3 observed=20\n",
    ] {
        assert!(!fresh_membership(output, 3));
    }
}

#[test]
fn operator_approval_selects_a_fixed_unit() {
    assert!(update_command(false).ends_with(" start tako-updater.service"));
    assert!(update_command(true).ends_with(" start tako-updater-approved.service"));
}

// Keep this signed fixture byte-for-byte: its asset names are opaque signature input.
const TEST_SERVER_CHECKSUM_MANIFEST: &str = "1111111111111111111111111111111111111111111111111111111111111111  tako-server-linux-x86_64-glibc.tar.zst\n\
     2222222222222222222222222222222222222222222222222222222222222222  tako-server-linux-aarch64-musl.tar.zst\n";
const TEST_SERVER_CHECKSUM_MANIFEST_SIG_BASE64: &str = "nZdPJ9zO2xgD3KYpdDWovNaMNko8XtBjcqSJVdNZs0aIwKKfc4pG8g0paADEUHIjwabW80jfj35n5qmEH1ko111qsUUsNwdB0ewUAckN5fvO+tprTmhWsFV9653I7q36LzFT3E3ORNI5JUHLQKqgn15DoOloPR7pi1sU/r4y2FFXJcfBIir0LR5jrR9eXuyPAqDDJSX2QJX19WtEnWNXZsAZUaTsHUtXrlHdqtQDb9fA+pr3w+dVUjg12mYRBi1CJbnxTbrZUyy7+LMDQwXWagTjivHXCaSiZVGz4JGuEMds838wNsy8nfwCqXhffrMXuIb3sOZ6sfPVLZgeUnr12ZpkDjYEiDAz0HEekNQUIIQqjvlcIkgxZYByZLRap0Vvi4NMfPkRI7K7FDtY1hhs7CurJ7Xcag784cx5V+pFEPIbCfMnEjK/beP+V36UbSbjnbOtbw4WUKQZH+knspw+MUBmy3ZdqGsgYDSyVQ6dE5u7lvl4V9/ai8f5pue5uWgL";

#[test]
fn build_upgrade_owner_is_shell_safe() {
    let owner = build_upgrade_owner("prod-1").unwrap();
    assert_ne!(owner, build_upgrade_owner("prod-1").unwrap());
    assert!(owner.contains("upgrade-prod-1-"));
    assert!(owner.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
}

#[tokio::test]
async fn lost_upgrade_reply_releases_only_the_attempted_owner_without_replaying_entry() {
    let mut calls = Vec::new();
    let result = enter_upgrade_mode("attempt", |command| {
        std::future::ready(match command {
            Command::EnterUpgrading { owner } => {
                calls.push(("enter", owner));
                Err(crate::ssh::SshError::Timeout("lost reply".into()))
            }
            Command::ExitUpgrading { owner } => {
                calls.push(("exit", owner));
                Ok(Response::ok(serde_json::Value::Null))
            }
            _ => panic!("unexpected command"),
        })
    })
    .await;
    assert!(result.unwrap_err().contains("lost reply"));
    assert_eq!(
        calls,
        [("enter", "attempt".into()), ("exit", "attempt".into())]
    );
}

#[tokio::test]
async fn rejected_upgrade_does_not_attempt_to_release_another_owner() {
    let result = enter_upgrade_mode("attempt", |command| {
        assert!(matches!(command, Command::EnterUpgrading { .. }));
        std::future::ready(Ok(Response::error("already upgrading")))
    })
    .await;
    assert_eq!(result.unwrap_err(), "already upgrading");
}

#[test]
fn classical_release_signature_alone_is_rejected() {
    let signature = base64::engine::general_purpose::STANDARD
        .decode(TEST_SERVER_CHECKSUM_MANIFEST_SIG_BASE64)
        .unwrap();
    assert!(
        crate::release_trust::verify(TEST_SERVER_CHECKSUM_MANIFEST.as_bytes(), &signature, &[])
            .is_err()
    );
}

#[test]
fn verify_signed_server_checksum_manifest_rejects_tampering() {
    let signature = base64::engine::general_purpose::STANDARD
        .decode(TEST_SERVER_CHECKSUM_MANIFEST_SIG_BASE64)
        .unwrap();
    let err = crate::release_trust::verify(
        b"1111111111111111111111111111111111111111111111111111111111111111  tako-server-linux-x86_64-glibc.tar.zst\n",
        &signature,
        &[],
    )
    .unwrap_err();
    assert!(err.contains("signature verification failed"));
}

#[test]
fn build_upgrade_owner_differs_by_server_name() {
    let a = build_upgrade_owner("prod-1").unwrap();
    let b = build_upgrade_owner("prod-2").unwrap();
    assert_ne!(a, b, "different servers should produce different owner IDs");
    assert!(a.contains("prod-1"));
    assert!(b.contains("prod-2"));
}
