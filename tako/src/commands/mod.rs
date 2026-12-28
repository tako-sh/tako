// Terminal rendering and machine-readable output share the invocation UI.
#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]

pub mod agents;
mod app_target;
pub mod auth;
pub mod broker;
pub mod codegen;
pub mod completions;
pub mod mcp;
pub mod network;

pub mod credentials;
pub mod db;
pub mod delete;
pub mod deploy;
pub mod dev;
pub mod doctor;
pub(crate) mod env_network;
pub mod helpers;
pub mod implode;
pub mod init;
pub mod kv;
pub mod lifecycle;
mod log_style;
pub mod logs;
pub mod project_context;
pub(crate) mod project_resources;
pub mod releases;
pub mod run;
pub mod scale;
pub mod secret;
mod selection;
pub mod server;
pub(crate) mod server_target;
pub mod status;
pub mod storage;
pub mod upgrade;
pub mod workflows;
