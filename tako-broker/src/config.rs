//! Single-node and replicated brokers share the image, accounts, quotas and fsync policy.
use std::net::SocketAddr;

pub(crate) const IMAGE: &str = include_str!("../nats.image").trim_ascii();

pub(crate) fn config(name: &str, addr: SocketAddr, token: &str) -> String {
    format!(
        r#"server_name: "{name}"
listen: "{addr}"
system_account: SYS
accounts {{
    SYS {{ users: [{{user: repair, password: "{repair}", permissions: {{publish: ["$JS.API.SERVER.REMOVE"], subscribe: ["_INBOX.>"]}}}}] }}
    KV {{ jetstream: {{ max_file: 6GB, max_memory: 0 }}, users: [{{user: kv, password: "{token}"}}] }}
    WORKFLOW {{ jetstream: {{ max_file: 8GB, max_memory: 0 }}, users: [{{user: workflow, password: "{token}"}}] }}
    REPLAY {{ jetstream: {{ max_file: 2GB, max_memory: 0 }}, users: [{{user: replay, password: "{token}"}}] }}
}}
max_payload: 8388608
jetstream {{
    store_dir: "./store"
    key: "@STORAGE_KEY@"
    max_memory_store: 64MB
    max_file_store: 16GB
    sync_interval: always
}}
"#,
        repair = repair_key(token)
    )
}

pub(crate) fn repair_key(token: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(format!("repair/{token}")))
}
