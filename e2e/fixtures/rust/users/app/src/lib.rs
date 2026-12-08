//! A downstream app that declares typed handlers and an Axum entry point.

use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{Router, routing::get};

pub static CALLS: AtomicUsize = AtomicUsize::new(0);

pub mod users {
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
    pub struct LookupInput {
        #[serde(rename = "userId")]
        pub user_id: String,
    }

    #[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
    pub struct LookupOutput {
        #[serde(rename = "displayName")]
        pub display_name: String,
    }

    #[derive(Debug)]
    pub struct LookupError;

    #[tako::handler("lookup")]
    pub async fn lookup(input: LookupInput) -> Result<LookupOutput, LookupError> {
        super::CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(LookupOutput {
            display_name: format!("user:{}", input.user_id),
        })
    }

    #[tako::handler("fail")]
    pub async fn fail(_input: LookupInput) -> Result<LookupOutput, LookupError> {
        Err(LookupError)
    }
}

/// The one registration list shared by the binary and schema exporter.
pub fn handlers() -> Result<tako::handler::Registry, tako::handler::RegistryError> {
    tako::handler::Registry::new([users::lookup_handler(), users::fail_handler()])
}

pub fn public_router() -> Router {
    Router::new()
        .route("/", get(|| async { "users" }))
        .route("/calls", get(|| async { CALLS.load(Ordering::SeqCst).to_string() }))
        .route("/reload-marker", get(|| async { std::env::var("RELOAD_MARKER").unwrap_or_default() }))
        .route("/network", get(|| async { "public network route" }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_handler_is_still_an_ordinary_function() {
        let output = users::lookup(users::LookupInput {
            user_id: "u1".into(),
        })
        .await
        .unwrap();
        assert_eq!(output.display_name, "user:u1");
    }

    #[tako::handler("lookup")]
    async fn duplicate_lookup(
        input: users::LookupInput,
    ) -> Result<users::LookupOutput, users::LookupError> {
        users::lookup(input).await
    }

    #[test]
    fn duplicate_public_names_are_rejected_before_serving() {
        let error =
            tako::handler::Registry::new([users::lookup_handler(), duplicate_lookup_handler()])
                .unwrap_err();
        assert_eq!(
            error,
            tako::handler::RegistryError::DuplicateName("lookup")
        );
    }
}
