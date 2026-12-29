//! The local worker supervisor uses the same JetStream journal as a deployment.
//! Runtime names can be reused. Storage follows the registration across renames.
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use tako_broker::Bus;
use tako_workflows::{StoreResolver, WorkflowStoreConfig};

static STORES: LazyLock<Mutex<HashMap<String, WorkflowStoreConfig>>> =
    LazyLock::new(Mutex::default);

pub(crate) fn resolver() -> StoreResolver {
    Arc::new(|app| STORES.lock().unwrap().get(app).cloned())
}

pub(crate) fn provision(config_path: &str, app_name: &str, bus: Bus) {
    let id = tako_cli::local::scope(config_path);
    let mut stores = STORES.lock().unwrap();
    stores.retain(|_, store| store.app_id != id);
    stores.insert(
        app_name.to_owned(),
        WorkflowStoreConfig::broker(bus, &id, true),
    );
}

pub(crate) fn release(config_path: &str, app_name: &str) {
    let id = tako_cli::local::scope(config_path);
    let mut stores = STORES.lock().unwrap();
    if stores.get(app_name).is_some_and(|store| store.app_id == id) {
        stores.remove(app_name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_follows_registration_and_never_leaks_to_a_reused_name() {
        let resolve = resolver();
        let bus = Bus::default();
        let first = "/a/tako.toml";
        let other = "test-e2e:/a/tako.toml";
        provision(first, "dev-store-shop", bus.clone());
        let development = resolve("dev-store-shop").unwrap();
        provision(other, "dev-store-shop", bus.clone());
        let test = resolve("dev-store-shop").unwrap();
        assert_ne!(development.app_id, test.app_id);
        release(first, "dev-store-shop");
        assert_eq!(resolve("dev-store-shop"), Some(test.clone()));
        provision(other, "dev-store-shop-2", bus);
        assert!(resolve("dev-store-shop").is_none());
        assert_eq!(resolve("dev-store-shop-2"), Some(test));
        release(other, "dev-store-shop-2");
        assert!(resolve("dev-store-shop-2").is_none());
    }
}
