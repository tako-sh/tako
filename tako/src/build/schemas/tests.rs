use super::*;
use serde_json::json;

fn sample() -> Manifest {
    let mut doc = Manifest::empty("mail".into());
    doc.definitions.insert("Node".into(), json!({"type":"object","properties":{"id":{"type":"string"},"note":{"anyOf":[{"type":"string"},{"type":"null"}]},"next":{"$ref":"#/$defs/Node"}},"required":["id"],"additionalProperties":false}));
    doc.tako.primitives.push(Primitive::Handler {name:"lookup".into(),input:json!({"$ref":"#/$defs/Node"}),result:json!({"type":"object","properties":{"ok":{"const":true}},"required":["ok"],"additionalProperties":false})});
    doc
}

#[test]
fn native_bindings_preserve_recursive_optional_nullable_fields() {
    let docs = [sample()];
    let go = golang(&docs, "main").unwrap();
    assert!(go.contains("Note tako.Optional[*string]"));
    assert!(go.contains("Next tako.Optional[*MailSchemaNode]"));
    assert!(go.contains("MailLookupHandlerAddress"));
    let rs = rust(&docs).unwrap();
    assert!(rs.contains("tako::network::Optional<Option<String>>"));
    assert!(rs.contains("tako::network::Optional<Box<MailSchemaNode>>"));
    assert!(rs.contains("MAIL_LOOKUP_HANDLER_ADDRESS"));
}
#[test]
fn typescript_is_standalone_and_quotes_schema_strings() {
    let mut doc = sample();
    doc.definitions.insert("Injection".into(),json!({"type":"string","x-tako-template":{"texts":["` ${evil}",""],"types":[{"type":"string"}]}}));
    let output = typescript(&[doc]).unwrap();
    assert!(output.contains("\\` \\${evil}${string}"));
    assert!(output.contains("readonly address: \"mail.lookup\""));
    assert!(!output.contains("import("));
}
#[test]
fn local_sources_are_relative_and_remote_lock_is_verified_offline() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("mail.json"),
        serde_json::to_vec(&sample()).unwrap(),
    )
    .unwrap();
    assert_eq!(
        resolve(dir.path(), &["mail.json".into()], false)
            .unwrap()
            .manifests[0]
            .tako
            .app,
        "mail"
    );
    let lock = json!({"version":0,"schemas":{"https://invalid.invalid/mail.json":{"sha256":"wrong","schema":sample()}}});
    std::fs::write(dir.path().join("tako-schema.lock"), lock.to_string()).unwrap();
    assert!(
        resolve(
            dir.path(),
            &["https://invalid.invalid/mail.json".into()],
            false
        )
        .err()
        .unwrap()
        .to_string()
        .contains("hash mismatch")
    );
}
#[test]
fn unsupported_native_types_fail_instead_of_losing_type_information() {
    let mut doc = sample();
    doc.definitions
        .insert("Node".into(), json!({"type":"integer","format":"int64"}));
    assert!(golang(&[doc.clone()], "main").is_err());
    assert!(rust(&[doc.clone()]).is_err());
    assert!(typescript(&[doc]).is_err());
}

#[test]
fn recursive_aliases_need_a_nominal_boundary() {
    let mut doc = sample();
    doc.definitions.insert(
        "Node".into(),
        json!({"type":"array","items":{"$ref":"#/$defs/Node"}}),
    );
    assert!(golang(&[doc.clone()], "main").is_err());
    assert!(rust(&[doc.clone()]).is_err());
    doc.definitions
        .insert("Node".into(), json!({"$ref":"#/$defs/Object"}));
    doc.definitions.insert("Object".into(),json!({"type":"object","properties":{"child":{"$ref":"#/$defs/Node"}},"additionalProperties":false}));
    assert!(
        golang(&[doc.clone()], "main")
            .unwrap()
            .contains("type MailSchemaNode = MailSchemaObject")
    );
    assert!(
        rust(&[doc])
            .unwrap()
            .contains("pub type MailSchemaNode = MailSchemaObject")
    );
}

#[test]
fn tako_dependency_key_honors_a_cargo_rename() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"users\"\n\n[dependencies]\nruntime = { package = \"tako\", path = \"../sdk/rust\" }\n",
    )
    .unwrap();
    assert_eq!(
        crate::build::schemas::native::tako_dependency_key(dir.path()),
        "runtime"
    );
}

#[test]
fn tako_dependency_key_resolves_a_renamed_workspace_dependency() {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("app");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\n\n[workspace.dependencies]\nruntime = { package = \"tako\", path = \"../sdk/rust\" }\n",
    )
    .unwrap();
    std::fs::write(
        app.join("Cargo.toml"),
        "[package]\nname = \"app\"\n\n[dependencies]\nruntime.workspace = true\n",
    )
    .unwrap();
    assert_eq!(
        crate::build::schemas::native::tako_dependency_key(&app),
        "runtime"
    );
}

#[test]
fn tako_dependency_key_defaults_to_the_package_name() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"users\"\n\n[dependencies]\ntako = \"0.2\"\n",
    )
    .unwrap();
    assert_eq!(
        crate::build::schemas::native::tako_dependency_key(dir.path()),
        "tako"
    );
    assert_eq!(
        crate::build::schemas::native::tako_dependency_key(&dir.path().join("missing")),
        "tako"
    );
}

#[test]
fn rust_native_project_requires_no_local_javascript_manifest() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"users\"\n",
    )
    .unwrap();
    let config = crate::config::TakoToml {
        container: Some("Dockerfile".to_string()),
        ..Default::default()
    };
    std::fs::write(dir.path().join("package.json"), r#"{"name":"users"}"#).unwrap();
    assert!(!crate::build::schemas::is_rust_native_project(
        dir.path(),
        &config
    ));
    std::fs::remove_file(dir.path().join("package.json")).unwrap();
    assert!(crate::build::schemas::is_rust_native_project(
        dir.path(),
        &config
    ));
}

#[test]
fn explicit_rust_exporter_wins_over_a_local_javascript_manifest() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("examples")).unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"users\"\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("package.json"), r#"{"name":"users"}"#).unwrap();
    let config = crate::config::TakoToml {
        container: Some("Dockerfile".to_string()),
        ..Default::default()
    };
    assert!(!crate::build::schemas::has_rust_schema_exporter(
        dir.path(),
        &config
    ));
    std::fs::write(dir.path().join("examples/tako_schema.rs"), "fn main() {}\n").unwrap();
    assert!(crate::build::schemas::has_rust_schema_exporter(
        dir.path(),
        &config
    ));
}

#[test]
fn tako_dependency_key_reads_target_specific_dependencies() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"users\"\n\n[target.'cfg(unix)'.dependencies]\nruntime = { package = \"tako\", path = \"../sdk/rust\" }\n",
    )
    .unwrap();
    assert_eq!(
        crate::build::schemas::native::tako_dependency_key(dir.path()),
        "runtime"
    );
}

#[test]
fn tako_dependency_key_follows_an_explicit_workspace_path() {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("app");
    let workspace = dir.path().join("cargo-workspace");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(
        workspace.join("Cargo.toml"),
        "[workspace]\nmembers = [\"../app\"]\n\n[workspace.dependencies]\nruntime = { package = \"tako\", path = \"../sdk/rust\" }\n",
    )
    .unwrap();
    std::fs::write(
        app.join("Cargo.toml"),
        "[package]\nname = \"app\"\nworkspace = \"../cargo-workspace\"\n\n[dependencies]\nruntime.workspace = true\n",
    )
    .unwrap();
    assert_eq!(
        crate::build::schemas::native::tako_dependency_key(&app),
        "runtime"
    );
}
