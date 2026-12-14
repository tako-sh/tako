//! A workflow store served from an in-process database host, for tests.
//!
//! The store's client blocks, so open and use it off the async runtime:
//! from a plain `#[test]`, or inside `tokio::task::block_in_place` on a
//! multi-threaded test runtime.

use std::sync::Arc;

use tako_db::testing::TestServer;

use crate::enqueue::{RunsDb, WorkflowStoreConfig};

/// One hosted database, served for as long as the fixture lives.
pub(crate) struct HostedFixture {
    server: TestServer,
    token: String,
}

impl HostedFixture {
    pub(crate) fn start() -> Self {
        let server = TestServer::start();
        let database = server.database("workflow-test/production#workflows");
        Self {
            server,
            token: database.token,
        }
    }

    pub(crate) fn config(&self, app_id: &str) -> WorkflowStoreConfig {
        WorkflowStoreConfig::hosted(self.server.url.clone(), self.token.clone(), app_id)
    }

    /// A store resolver for a `WorkflowManager`: every app gets this
    /// database, scoped by its own name.
    #[allow(dead_code)]
    pub(crate) fn resolver(&self) -> crate::manager::StoreResolver {
        let (url, token) = (self.server.url.clone(), self.token.clone());
        Arc::new(move |app| Some(WorkflowStoreConfig::hosted(url.clone(), token.clone(), app)))
    }

    /// A new handle for `app_id`, as another server would open it.
    pub(crate) fn open(&self, app_id: &str) -> RunsDb {
        RunsDb::open(self.config(app_id)).unwrap()
    }

    /// A handle on a server whose clock is `clock`.
    #[allow(dead_code)]
    pub(crate) fn open_with_clock(&self, app_id: &str, clock: fn() -> i64) -> RunsDb {
        RunsDb::open_with_clock(self.config(app_id), clock).unwrap()
    }
}
