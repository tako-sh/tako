#[test]
fn platform_grants_require_local_trust_live_membership_and_exact_scopes() {
    use crate::api::ManagementAction;
    use crate::platform::{Access, Claims, Grant, PREFIX, Trust};
    use crate::shared::RecordKind;
    use ed25519_dalek::{Signer, SigningKey};
    let f = Fixture::new();
    let mut runtime = f.open();
    let key = SigningKey::from_bytes(&[21; 32]);
    let laptop = LocalDeviceKeys::generate().unwrap();
    let network = f.config.network.id.clone();
    let device = laptop.device_id(&network, DeviceKind::Laptop).unwrap();
    let staging: crate::ProjectEnv = "shop/staging".parse().unwrap();
    let production: crate::ProjectEnv = "shop/production".parse().unwrap();
    let mut claims = Claims {
        network: network.clone(),
        device: device.clone(),
        workspace: "studio".into(),
        member: "alice".into(),
        issued: 10,
        expires: 910,
        access: Access {
            deploy: [staging.clone()].into(),
            read: Default::default(),
            write: Default::default(),
        },
    };
    let sign = |claims: &Claims| {
        let payload = serde_json::to_string(claims).unwrap();
        let signature = hex::encode(key.sign(format!("{PREFIX}{payload}").as_bytes()).to_bytes());
        Grant { payload, signature }
    };
    let trust = Trust {
        workspace: "studio".into(),
        key: hex::encode(key.verifying_key().to_bytes()),
        access: Access {
            deploy: [staging.clone()].into(),
            read: [staging.clone()].into(),
            write: [staging.clone()].into(),
        },
    };
    let send = |runtime: &mut ServerRuntime<MemoryStore>, req: RpcRequest, grant: Grant, now| {
        let path = req.path();
        let signed = SignedRequest::sign_with_grant(
            &laptop,
            network.clone(),
            f.config.server_id.clone(),
            DeviceKind::Laptop,
            now,
            req,
            Some(grant),
        )
        .unwrap();
        runtime.handle(signed, "POST", path, now)
    };
    let enroll = laptop
        .enrollment_request(
            Some(network.clone()),
            DeviceKind::Laptop,
            "alice".parse().unwrap(),
        )
        .unwrap();
    let join = RpcRequest::JoinPlatform(Box::new(enroll.clone()));
    assert!(send(&mut runtime, join.clone(), sign(&claims), 10).is_err());
    f.call(
        &mut runtime,
        &f.admin,
        RpcRequest::ConfigurePlatform {
            trust: Some(trust.clone()),
        },
        10,
    )
    .unwrap();
    drop(runtime);
    let mut runtime = f.open();
    for i in 0..6 {
        let mut invalid = claims.clone();
        match i {
            0 => invalid.device = f.config.server_id.clone(),
            1 => invalid.workspace = "other".into(),
            2 => invalid.network = NetworkId::random().unwrap(),
            3 => invalid.expires += 1,
            4 => invalid.issued = 99,
            _ => {
                invalid.access.deploy.insert(production.clone());
            }
        }
        assert!(send(&mut runtime, join.clone(), sign(&invalid), 10).is_err());
    }
    let mut forged = sign(&claims);
    forged.payload.push(' ');
    assert!(send(&mut runtime, join.clone(), forged, 10).is_err());
    let RpcResponse::Pending(pending) = send(&mut runtime, join, sign(&claims), 10).unwrap() else {
        panic!()
    };
    let mut grant = f.grant(&laptop);
    grant.request = enroll;
    grant.pending_id = pending.pending_id;
    let complete = f.challenge(&mut runtime, &laptop, &grant, 11);
    assert!(matches!(
        f.call(&mut runtime, &laptop, complete, 12).unwrap(),
        RpcResponse::Active(_)
    ));
    let action = RpcRequest::Authorize {
        action: ManagementAction::Rpc {
            scope: Some(staging.clone()),
            sha256: "a".repeat(64),
        },
    };
    assert!(f.call(&mut runtime, &laptop, action.clone(), 13).is_err());
    let RpcResponse::Authorized { permissions, .. } =
        send(&mut runtime, action.clone(), sign(&claims), 13).unwrap()
    else {
        panic!()
    };
    assert!(permissions.can_deploy(&staging));
    assert!(!permissions.can_deploy(&production));
    let forbidden = RpcRequest::Authorize {
        action: ManagementAction::Rpc {
            scope: Some(production.clone()),
            sha256: "a".repeat(64),
        },
    };
    assert!(send(&mut runtime, forbidden, sign(&claims), 13).is_err());
    assert!(permissions.ssh_user().is_none());
    assert!(
        send(
            &mut runtime,
            RpcRequest::ConfigurePlatform { trust: None },
            sign(&claims),
            13
        )
        .is_err()
    );
    let mut other = claims.clone();
    other.member = "bob".into();
    assert!(send(&mut runtime, action.clone(), sign(&other), 13).is_err());
    for (scope, kind) in [
        ("shop/staging", RecordKind::WorkspaceSecret),
        ("shop/production", RecordKind::WorkspaceSecret),
        ("shop/staging", RecordKind::Credential),
    ] {
        let mutation = secret_mutation(&f, scope, kind, "TOKEN", Some("saved"));
        f.call(
            &mut runtime,
            &f.admin,
            RpcRequest::PublishRecord(Box::new(mutation)),
            14,
        )
        .unwrap();
    }
    let pull = RpcRequest::PullRecords { scope: None };
    let RpcResponse::Records(data) = send(&mut runtime, pull.clone(), sign(&claims), 15).unwrap()
    else {
        panic!()
    };
    assert!(data.records.is_empty());
    claims.access.read.insert(staging.clone());
    let RpcResponse::Records(data) = send(&mut runtime, pull.clone(), sign(&claims), 16).unwrap()
    else {
        panic!()
    };
    assert_eq!(data.records.len(), 1);
    assert!(
        data.records[0]
            .open(&data, &laptop, &device)
            .unwrap()
            .is_some()
    );
    assert!(
        f.store
            .0
            .borrow()
            .shared
            .records
            .iter()
            .all(|r| !r.keys.contains_key(&device))
    );
    let publication = |kind| {
        RpcRequest::PublishRecord(Box::new(secret_mutation_at_revision(
            &f,
            "shop/staging",
            kind,
            "TOKEN",
            Some("rotated"),
            1,
        )))
    };
    assert!(
        send(
            &mut runtime,
            publication(RecordKind::WorkspaceSecret),
            sign(&claims),
            17
        )
        .is_err()
    );
    claims.access.write.insert(staging);
    assert!(
        send(
            &mut runtime,
            publication(RecordKind::Credential),
            sign(&claims),
            18
        )
        .is_err()
    );
    send(
        &mut runtime,
        publication(RecordKind::WorkspaceSecret),
        sign(&claims),
        18,
    )
    .unwrap();
    assert!(send(&mut runtime, action.clone(), sign(&claims), 910).is_err());
    claims.issued = 910;
    claims.expires = 1000;
    f.call(
        &mut runtime,
        &f.admin,
        RpcRequest::ConfigurePlatform { trust: None },
        911,
    )
    .unwrap();
    assert!(send(&mut runtime, action, sign(&claims), 911).is_err());
}
