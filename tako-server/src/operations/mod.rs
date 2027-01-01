/// Who sent a management command. A deploy client may not add a route that
/// shares requests with another app environment's route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Caller {
    Full,
    Deploy,
}
mod compose;
mod deploy;
mod dispatch;
pub(crate) use dispatch::{ManagementLock, command_policy};
mod drain;
mod lifecycle;
pub(crate) mod logs;
mod queries;
mod release_catalog;
mod release_images;
pub(crate) use release_images::{
    OLD_RELEASE_RETENTION, RecoveryMode, archive_inventory, available_bytes, release_disk_pressure,
    sweep_release_staging_dirs,
};
mod releases;
mod retired_archives;
#[cfg(test)]
pub(crate) use releases::ReleaseRun;
pub(crate) use retired_archives::sweep_retired_archive_state;
mod service_inventory;
mod tls;
mod workflows;
