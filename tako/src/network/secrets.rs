//! Workspace secrets and project credentials: an independent draft journal in each worktree,
//! published to and merged from the network state.
use super::state::{pull, read_cache};
use super::{Profile, Result};
use crate::config::{LocalNetwork, LocalNetworks, SecretsStore, TakoToml};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use tako_network::api::{RpcRequest, RpcResponse};
use tako_network::sealed::SealedValue;
use tako_network::shared::{
    PUBLICATION_RETRY_SECONDS, RecordAddress, RecordContent, RecordKind, RecordMutation,
    RecordReceipt, SharedSnapshot,
};
use tako_network::{DeviceId, LocalDeviceKeys, NetworkId, ProjectEnv, RequestId};
use zeroize::Zeroizing;
mod local;
use local::{Row, RowKey, Rows};

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Workspace {
    #[serde(default)]
    values: SecretsStore,
    #[serde(default)]
    environments: BTreeMap<String, EnvironmentState>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvironmentState {
    network: NetworkId,
    scope: ProjectEnv,
    base: Vec<Row>,
    // Version identities survive re-encryption and removing the last local
    // value (which also drops the worktree's encryption key reference).
    versions: BTreeMap<String, RequestId>,
    pending: Vec<Pending>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    issuer: DeviceId,
    mutation: RecordMutation,
    local: Option<Row>,
}

fn lock(project: &Path) -> Result<std::fs::File> {
    let directory = project.join(".tako");
    super::private_directory(&directory)?;
    let lock = super::private_file(&directory.join("state.lock"), true)?;
    lock.lock()?;
    let ignore = directory.join(".gitignore");
    if !ignore.try_exists()? {
        super::write_bytes(&ignore, b"*\n", false)?;
    }
    Ok(lock)
}

fn read_workspace(project: &Path) -> Result<Workspace> {
    let path = SecretsStore::default_path(project);
    if path.try_exists()? {
        return super::read_json(&path);
    }
    Ok(Workspace::default())
}

fn write_workspace(project: &Path, state: &Workspace) -> Result<()> {
    state.values.validate()?;
    super::write_json(&SecretsStore::default_path(project), state, true)
}

pub(crate) fn load_local(project: &Path) -> Result<SecretsStore> {
    let config = TakoToml::load_from_dir(project).ok();
    load_local_with_config(project, config.as_ref(), None, false)
}

pub(crate) fn load_local_with_config(
    project: &Path,
    config: Option<&TakoToml>,
    environment: Option<&str>,
    dry_run: bool,
) -> Result<SecretsStore> {
    let _lock = if dry_run { None } else { Some(lock(project)?) };
    let mut state = read_workspace(project)?;
    let mut materialized = false;
    // A new worktree starts from the machine's authenticated shared cache. It
    // never reads another checkout's unpublished values.
    if let Some(config) = config
        && let Some(app) = config.name.as_deref()
    {
        // Read saved networks only for an environment that needs one, so an
        // unreadable profile never breaks apps that use no network.
        let mut saved_networks = None;
        for env in config.envs.keys() {
            if environment.is_some_and(|selected| selected != env) {
                continue;
            }
            let Some(id) = crate::commands::env_network::current_id(config, env) else {
                continue;
            };
            let scope: ProjectEnv = format!("{app}/{env}").parse()?;
            let network: NetworkId = id.parse()?;
            state
                .values
                .targets
                .insert(env.clone(), (scope.clone(), network.clone()));
            if state
                .environments
                .get(env)
                .is_some_and(|entry| entry.network == network && entry.scope == scope)
            {
                continue;
            }
            // Unbound, or bound to another network or app: start from the
            // target's cache. A binding elsewhere gives way only when nothing
            // in it is unpublished.
            let networks = match &mut saved_networks {
                Some(networks) => &*networks,
                empty => &*empty.insert(LocalNetworks::load()?),
            };
            let cached = match networks.networks.get(&id) {
                Some(alias) => read_cache(alias)?.map(|cache| (alias, cache)),
                None => None,
            };
            let Some((alias, cache)) = cached else {
                if state.environments.contains_key(env) {
                    bind(&mut state, env, &scope, &network)?;
                }
                continue;
            };
            let profile = super::load_profile(alias)?;
            merge_remote(&mut state, env, &scope, &profile, &cache, dry_run)?;
            materialized = true;
        }
    }
    // Persist the baseline together with any cache materialization; otherwise
    // a later edit could mistake cached values for unpublished local changes.
    // A read must not rewrite existing drafts: dev watches this file and reloads
    // secrets when it changes, so rewriting here would trigger a restart loop.
    if !dry_run && materialized {
        write_workspace(project, &state)?;
    }
    let mut values = state.values;
    values.loaded = Some(values.environments.clone());
    Ok(values)
}

pub(crate) fn save_local(project: &Path, values: &SecretsStore) -> Result<()> {
    let _lock = lock(project)?;
    let mut state = read_workspace(project)?;
    if values
        .loaded
        .as_ref()
        .is_some_and(|loaded| loaded != &state.values.environments)
    {
        return Err(
            "Secrets changed in this checkout while the command was running; retry the edit".into(),
        );
    }
    for (env, (scope, network)) in &values.targets {
        if values.environments.get(env) != state.values.environments.get(env) {
            bind(&mut state, env, scope, network)?;
        }
    }
    state.values = values.clone();
    write_workspace(project, &state)
}

fn bind<'a>(
    state: &'a mut Workspace,
    env: &str,
    scope: &ProjectEnv,
    network: &NetworkId,
) -> Result<&'a mut EnvironmentState> {
    if let Some(entry) = state.environments.get(env)
        && (&entry.network != network || &entry.scope != scope)
    {
        let current = local::rows(state.values.environments.get(env))?;
        if !entry.pending.is_empty() || !unpublished(entry, &current).is_empty() {
            return Err(format!(
                "This checkout has unpublished {env} secrets for app {} on network {}. Publish them with `tako secret sync --env {env} --network {}`, or remove them.",
                entry.scope, entry.network, entry.network
            )
            .into());
        }
        // Every value here is a copy of what the other network has, so the
        // environment starts over from its new network.
        state.environments.remove(env);
        state.values.environments.remove(env);
    }
    let entry = state
        .environments
        .entry(env.into())
        .or_insert_with(|| EnvironmentState {
            network: network.clone(),
            scope: scope.clone(),
            base: vec![],
            versions: BTreeMap::new(),
            pending: vec![],
        });
    Ok(entry)
}
/// Whether this checkout has unpublished `env` secrets bound to a network
/// other than `network`. Reads local state only.
pub(crate) fn unpublished_elsewhere(project: &Path, env: &str, network: &str) -> Result<bool> {
    let state = read_workspace(project)?;
    let Some(entry) = state.environments.get(env) else {
        return Ok(false);
    };
    if entry.network.to_string() == network {
        return Ok(false);
    }
    let current = local::rows(state.values.environments.get(env))?;
    Ok(!entry.pending.is_empty() || !unpublished(entry, &current).is_empty())
}

/// Rows whose local value differs from the last published one, including
/// rows whose publication is not confirmed yet.
fn unpublished(entry: &EnvironmentState, current: &Rows) -> BTreeSet<RowKey> {
    let previous: Rows = entry
        .base
        .iter()
        .map(|row| (row.key.clone(), row.clone()))
        .collect();
    let mut dirty: BTreeSet<_> = current
        .keys()
        .chain(previous.keys())
        .filter(|key| current.get(*key) != previous.get(*key))
        .cloned()
        .collect();
    dirty.extend(entry.pending.iter().map(|pending| RowKey {
        kind: pending.mutation.address.kind,
        name: pending.mutation.address.name.clone(),
    }));
    dirty
}

/// Who last changed an app secret, as this worktree knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LastChange {
    /// A change in this worktree that is not published yet.
    Draft,
    /// The device that published the current value, with its name while it
    /// is still in the network's membership.
    Published {
        device: DeviceId,
        name: Option<String>,
    },
}

/// The last change of each app secret of a network-bound environment, by
/// secret name, read from local state only. Secrets of an environment without
/// a network, or without a cached network state, have no entry.
pub(crate) fn last_changes(
    project: &Path,
    config: &TakoToml,
    env: &str,
    dry_run: bool,
) -> Result<BTreeMap<String, LastChange>> {
    let mut changes = BTreeMap::new();
    let (Some(app), Some(id)) = (
        config.name.as_deref(),
        crate::commands::env_network::current_id(config, env),
    ) else {
        return Ok(changes);
    };
    let scope: ProjectEnv = format!("{app}/{env}").parse()?;
    let networks = LocalNetworks::load()?;
    let Some(alias) = networks.networks.get(&id) else {
        return Ok(changes);
    };
    if let Some(cache) = read_cache(alias)? {
        let profile = super::load_profile(alias)?;
        // Clients keep one name across their keys, so history reads the same
        // after a key is replaced or a client comes back.
        let clients = profile.snapshot().client_names();
        let names: BTreeMap<_, _> = profile
            .snapshot()
            .members
            .iter()
            .map(|member| {
                let name = clients
                    .get(&member.device_id)
                    .map_or(member.request.name.as_str(), String::as_str);
                (&member.device_id, name)
            })
            .collect();
        for record in &cache.records {
            if record.address.scope == record.address.kind.scope_for(&scope)
                && record.address.kind == RecordKind::WorkspaceSecret
                && !record.is_deletion()
            {
                changes.insert(
                    record.address.name.clone(),
                    LastChange::Published {
                        device: record.author.clone(),
                        name: names.get(&record.author).map(|name| (*name).to_owned()),
                    },
                );
            }
        }
    }
    let _lock = if dry_run { None } else { Some(lock(project)?) };
    let state = read_workspace(project)?;
    let current = local::rows(state.values.environments.get(env))?;
    let drafts = match state.environments.get(env) {
        Some(entry) => unpublished(entry, &current),
        // Nothing in this worktree has been published for the environment.
        None => current.keys().cloned().collect(),
    };
    for key in drafts {
        if key.kind == RecordKind::WorkspaceSecret && current.contains_key(&key) {
            changes.insert(key.name, LastChange::Draft);
        }
    }
    Ok(changes)
}

fn merge_remote(
    state: &mut Workspace,
    env: &str,
    scope: &ProjectEnv,
    profile: &Profile,
    cache: &SharedSnapshot,
    dry_run: bool,
) -> Result<()> {
    // Bind first: moving to another network drops the old network's copies,
    // and rows read before that would come back as drafts for the new one.
    bind(state, env, scope, &cache.network)?;
    let current = local::rows(state.values.environments.get(env))?;
    let dirty = unpublished(&state.environments[env], &current);
    let keys = LocalDeviceKeys::load(&super::keys_path(&profile.request().request_id)?)?;
    let device = profile.request().device_id_for(&cache.network)?;
    let permissions = profile.snapshot().permissions(&device, super::now()?)?;
    let read_app = crate::commands::auth::platform::for_profile(profile)?
        .is_some_and(|(_, access)| access.read.contains(scope));
    if matches!(permissions, tako_network::Permissions::Platform { .. }) && !read_app {
        return Ok(());
    }
    let latest = cache.latest()?;
    let records: Vec<_> = latest
        .values()
        .filter(|record| {
            record.address.scope == record.address.kind.scope_for(scope)
                && !matches!(
                    record.address.kind,
                    RecordKind::Database | RecordKind::DatabaseKey | RecordKind::NetworkStorage
                )
                && (record.address.readable(permissions)
                    || (read_app && record.address.kind == RecordKind::WorkspaceSecret))
        })
        .copied()
        .collect();
    if records.is_empty() && current.is_empty() {
        return Ok(());
    }
    let had_values = state.values.env_has_encrypted_values(env);
    let key_id = state.values.ensure_env_key_id(env)?;
    let store = crate::crypto::KeyStore::for_key_id(&key_id)?;
    let encryption = match store.load_key_optional()? {
        Some(key) => key,
        None if !had_values => {
            let key = crate::crypto::EncryptionKey::generate()?;
            if !dry_run {
                store.save_key(&key)?;
            }
            key
        }
        None => return Err("Existing encrypted secrets need their original local key; import it before synchronizing".into()),
    };
    let mut versions = BTreeMap::new();
    let mut remote = Rows::new();
    for record in records {
        let Some(bytes) = record.open(cache, &keys, &device)? else {
            continue;
        };
        let content: RecordContent = serde_json::from_slice(&bytes)?;
        let key = RowKey {
            kind: record.address.kind,
            name: record.address.name.clone(),
        };
        if key.kind == RecordKind::WorkspaceSecret {
            versions.insert(key.name.clone(), record.id.clone());
        }
        remote.insert(key.clone(), local::encrypted(key, content, &encryption)?);
    }
    let mut merged = remote.clone();
    for key in dirty {
        let entry = &state.environments[env];
        if key.kind == RecordKind::WorkspaceSecret
            && !entry
                .pending
                .iter()
                .any(|p| p.mutation.address.kind == key.kind && p.mutation.address.name == key.name)
            && entry.versions.get(&key.name) != versions.get(&key.name)
            && (current.contains_key(&key) || remote.contains_key(&key))
        {
            return Err(format!("Workspace secret {} changed elsewhere. Review the draft. To discard it, run `tako secret sync --env {env} --discard-local {}`.",key.name,key.name).into());
        }
        match current.get(&key) {
            Some(value) => {
                merged.insert(key, value.clone());
            }
            None => {
                merged.remove(&key);
            }
        }
    }
    state.values.environments.insert(env.into(), {
        let mut e = local::environment(key_id, &merged)?;
        e.project_values(tako_network::shared::project(scope));
        e
    });
    let entry = bind(state, env, scope, &cache.network)?;
    entry.versions = versions;
    entry.base = remote.into_values().collect();
    Ok(())
}

/// The environment's network, which the command resolved before acting.
fn environment_target(app: &str, env: &str) -> Result<(LocalNetwork, ProjectEnv)> {
    let alias = crate::commands::env_network::resolved(env)
        .ok_or_else(|| format!("Environment '{env}' has no resolved network"))?;
    let scope: ProjectEnv = format!("{app}/{env}").parse()?;
    Ok((alias, scope))
}

/// Restore only the selected name. Never publish or re-encrypt other drafts.
pub(crate) fn restore_draft(project: &Path, app: &str, env: &str, name: &str) -> Result<()> {
    let (alias, scope) = environment_target(app, env)?;
    let _lock = lock(project)?;
    let mut state = read_workspace(project)?;
    let (profile, cache) = pull(&alias, Some(scope.clone()))?;
    let device = profile.request().device_id_for(&cache.network)?;
    if !profile.snapshot().is_full(&device, super::now()?)? {
        return Err("Restoring a workspace draft requires a full network client.".into());
    }
    let key = RowKey {
        kind: RecordKind::WorkspaceSecret,
        name: name.into(),
    };
    bind(&mut state, env, &scope, &cache.network)?;
    let mut rows = local::rows(state.values.environments.get(env))?;
    let entry = &state.environments[env];
    if !unpublished(entry, &rows).contains(&key) {
        return Err(format!("No unpublished draft of {name} in {env}").into());
    }
    if entry
        .pending
        .iter()
        .any(|p| p.mutation.address.name == name && p.mutation.address.kind == key.kind)
    {
        return Err("Cannot discard an unconfirmed publication. Sync it first.".into());
    }
    let key_id = state.values.ensure_env_key_id(env)?;
    let address = RecordAddress {
        scope: key.kind.scope_for(&scope),
        kind: key.kind,
        name: name.into(),
    };
    let mut replacement = None;
    if let Some(record) = cache.latest()?.get(&address) {
        let keys = LocalDeviceKeys::load(&super::keys_path(&profile.request().request_id)?)?;
        if let Some(bytes) = record.open(&cache, &keys, &device)? {
            let store = crate::crypto::KeyStore::for_key_id(&key_id)?;
            let encryption = match store.load_key_optional()? {
                Some(key) => key,
                None if !state.values.env_has_encrypted_values(env) => {
                    let key = crate::crypto::EncryptionKey::generate()?;
                    store.save_key(&key)?;
                    key
                }
                None => {
                    return Err(
                        "Import the existing environment key before restoring this draft".into(),
                    );
                }
            };
            replacement = Some((
                record.id.clone(),
                local::encrypted(key.clone(), serde_json::from_slice(&bytes)?, &encryption)?,
            ));
        }
    }
    let entry = bind(&mut state, env, &scope, &cache.network)?;
    entry.base.retain(|r| r.key != key);
    rows.remove(&key);
    entry.versions.remove(name);
    if let Some((version, row)) = replacement {
        entry.versions.insert(name.to_string(), version);
        entry.base.push(row.clone());
        rows.insert(key, row);
    }
    let mut values = local::environment(key_id, &rows)?;
    values.project_values(app);
    state.values.environments.insert(env.into(), values);
    write_workspace(project, &state)
}

pub(crate) fn sync_environment(
    project: &Path,
    app: &str,
    env: &str,
    publish: bool,
    retry_expired: bool,
) -> Result<SecretsStore> {
    let (alias, scope) = environment_target(app, env)?;
    let _lock = lock(project)?;
    let mut state = read_workspace(project)?;
    let (profile, cache) = pull(&alias, Some(scope.clone()))?;
    if let Some((_, access)) = crate::commands::auth::platform::for_profile(&profile)?
        && !access.read.contains(&scope)
    {
        return Err(format!("Platform secret read access required for {scope}.").into());
    }
    merge_remote(&mut state, env, &scope, &profile, &cache, false)?;
    write_workspace(project, &state)?;
    let mut published = Vec::new();
    if publish {
        if retry_expired {
            let now = super::now()?;
            bind(&mut state, env, &scope, &cache.network)?
                .pending
                .retain(|pending| pending.mutation.expires_at > now);
            write_workspace(project, &state)?;
        }
        published = publish_changes(project, &mut state, env, &scope, &alias, &profile, None)?;
        let (profile, cache) = pull(&alias, Some(scope.clone()))?;
        merge_remote(&mut state, env, &scope, &profile, &cache, false)?;
        write_workspace(project, &state)?;
    }
    let mut values = state.values;
    values.published = published;
    values.targets.insert(env.into(), (scope, cache.network));
    values.loaded = Some(values.environments.clone());
    Ok(values)
}

/// Names `clear_environment` would delete, from this worktree's drafts and the
/// device's cached network state. Reads no network and writes nothing.
pub(crate) fn preview_clear(project: &Path, app: &str, env: &str) -> Result<Vec<String>> {
    let (alias, scope) = environment_target(app, env)?;
    let network: NetworkId = alias.id.parse()?;
    let mut state = read_workspace(project)?;
    bind(&mut state, env, &scope, &network)?;
    let mut names: BTreeSet<String> = state
        .values
        .environments
        .get(env)
        .map(|values| values.names().cloned().collect())
        .unwrap_or_default();
    if let Some(cache) = read_cache(&alias)? {
        names.extend(
            cache
                .latest()?
                .into_values()
                .filter(|record| {
                    record.address.scope == record.address.kind.scope_for(&scope)
                        && record.address.kind == RecordKind::WorkspaceSecret
                        && !record.is_deletion()
                })
                .map(|record| record.address.name.clone()),
        );
    }
    Ok(names.into_iter().collect())
}

/// Delete every app secret of one environment from its network and from this
/// worktree's drafts, publishing the deletions immediately. Unpublished drafts
/// of other kinds, such as provider credentials, stay local. Storage
/// credentials are never touched: hosted database backups need them.
pub(crate) fn clear_environment(project: &Path, app: &str, env: &str) -> Result<Vec<String>> {
    let (alias, scope) = environment_target(app, env)?;
    let _lock = lock(project)?;
    let mut state = read_workspace(project)?;
    // Merge first so values published by other devices or worktrees are known
    // and receive a deletion marker, not only this worktree's drafts.
    let (profile, cache) = pull(&alias, Some(scope.clone()))?;
    merge_remote(&mut state, env, &scope, &profile, &cache, false)?;
    // Published values whose drafts were already removed are deleted as well.
    let mut cleared: BTreeSet<String> = bind(&mut state, env, &scope, &cache.network)?
        .base
        .iter()
        .filter(|row| row.key.kind == RecordKind::WorkspaceSecret)
        .map(|row| row.key.name.clone())
        .collect();
    if let Some(values) = state.values.environments.get_mut(env) {
        cleared.extend(std::mem::take(&mut values.app).into_keys());
        cleared.extend(std::mem::take(&mut values.workspace).into_keys());
        values.bindings.clear();
    }
    // The deletions supersede expired app-secret commands. Values those
    // commands may have published already are in the merged baseline above.
    let now = super::now()?;
    bind(&mut state, env, &scope, &cache.network)?
        .pending
        .retain(|pending| {
            pending.mutation.address.kind != RecordKind::WorkspaceSecret
                || pending.mutation.expires_at > now
        });
    write_workspace(project, &state)?;
    // From here the deletions are saved drafts: a later sync or deploy of this
    // environment publishes them even if this command stops.
    (|| -> Result<()> {
        publish_changes(
            project,
            &mut state,
            env,
            &scope,
            &alias,
            &profile,
            Some(RecordKind::WorkspaceSecret),
        )?;
        let (profile, cache) = pull(&alias, Some(scope.clone()))?;
        merge_remote(&mut state, env, &scope, &profile, &cache, false)?;
        write_workspace(project, &state)
    })()
    .map_err(|error| {
        format!(
            "Clearing {env} did not finish: {error}. The deletions are saved in this worktree; run `tako secret clear --env {env}` again to finish. Syncing or deploying {env} also publishes them."
        )
    })?;
    Ok(cleared.into_iter().collect())
}

fn publish_changes(
    project: &Path,
    state: &mut Workspace,
    env: &str,
    scope: &ProjectEnv,
    alias: &LocalNetwork,
    profile: &Profile,
    // Publish only changes of this kind; other drafts stay local.
    only: Option<RecordKind>,
) -> Result<Vec<tako_core::PublishedSecret>> {
    let network = &profile.snapshot().network.id;
    let mut published = Vec::new();
    // Finish durable commands first, even when a subsequent edit superseded
    // their local values. They retain their original server-assigned revision.
    // Commands of other kinds stay queued, in order, for the next full sync.
    loop {
        let entry = bind(state, env, scope, network)?;
        let Some(index) = entry
            .pending
            .iter()
            .position(|pending| only.is_none_or(|kind| pending.mutation.address.kind == kind))
        else {
            break;
        };
        let pending = entry.pending[index].clone();
        if pending.mutation.expires_at <= super::now()? {
            return Err("Secret publication retry expired. Local drafts are preserved. Run `tako secret sync --retry-expired` to publish the current drafts as new changes".into());
        }
        let observed = read_cache(alias)?.and_then(|cache| {
            cache
                .records
                .into_iter()
                .find(|record| record.id == pending.mutation.id)
        });
        let record = if let Some(record) = observed {
            RecordReceipt::from(&record)
        } else {
            let RpcResponse::RecordPublished(record) = super::client::call(
                profile,
                &pending.issuer,
                RpcRequest::PublishRecord(Box::new(pending.mutation.clone())),
            )?
            else {
                return Err("Unexpected secret publication response".into());
            };
            record
        };
        if record.id != pending.mutation.id
            || record.address != pending.mutation.address
            || record.issuer != pending.issuer
            || record.author != profile.request().device_id_for(network)?
            || record.revision <= pending.mutation.observed_revision
        {
            return Err("Secret publication response does not match the pending command".into());
        }
        published.push(tako_core::PublishedSecret {
            kind: serde_json::to_value(pending.mutation.address.kind)?
                .as_str()
                .unwrap_or_default()
                .to_string(),
            name: pending.mutation.address.name.clone(),
            revision: record.revision,
        });
        let entry = bind(state, env, scope, network)?;
        let key = RowKey {
            kind: pending.mutation.address.kind,
            name: pending.mutation.address.name,
        };
        entry.base.retain(|row| row.key != key);
        if key.kind == RecordKind::WorkspaceSecret {
            if pending.local.is_some() {
                entry.versions.insert(key.name.clone(), record.id.clone());
            } else {
                entry.versions.remove(&key.name);
            }
        }
        if let Some(row) = pending.local {
            entry.base.push(row);
        }
        entry.pending.remove(index);
        write_workspace(project, state)?;
    }
    // Every selected pending command has drained, so only edits remain unpublished.
    let current = local::rows(state.values.environments.get(env))?;
    let dirty: BTreeSet<_> = unpublished(bind(state, env, scope, network)?, &current)
        .into_iter()
        .filter(|key| only.is_none_or(|kind| key.kind == kind))
        .collect();
    if dirty.is_empty() {
        return Ok(published);
    }
    if let Some((_, access)) = crate::commands::auth::platform::for_profile(profile)?
        && (!access.write.contains(scope)
            || dirty.iter().any(|k| k.kind != RecordKind::WorkspaceSecret))
    {
        return Err(format!("Platform write access required for application secrets on {scope}. Local drafts are preserved.").into());
    }
    let issuer = super::client::available_server(profile)?;
    let members = profile.snapshot().effective_members(super::now()?)?;
    let recipient = &members
        .get(&issuer)
        .ok_or("Publication server is no longer a member")?
        .request
        .encryption_public_key;
    let key = state
        .values
        .get_key_id(env)
        .map(crate::crypto::KeyStore::for_key_id)
        .transpose()?
        .map(|store| store.load_key())
        .transpose()?;
    let observed_cache =
        read_cache(alias)?.unwrap_or_else(|| SharedSnapshot::empty(network.clone()));
    let observed = observed_cache.latest()?;
    for row_key in dirty {
        let id = RequestId::random()?;
        let address = RecordAddress {
            scope: row_key.kind.scope_for(scope),
            kind: row_key.kind,
            name: row_key.name.clone(),
        };
        let observed_revision = observed.get(&address).map_or(0, |record| record.revision);
        let mut mutation = RecordMutation {
            id,
            address,
            value: None,
            observed_revision,
            expires_at: super::now()?
                .checked_add(PUBLICATION_RETRY_SECONDS)
                .ok_or("Secret retry deadline overflow")?,
        };
        mutation.value = current
            .get(&row_key)
            .map(|row| -> Result<_> {
                let content =
                    local::plaintext(row, key.as_ref().ok_or("Local secret key is missing")?)?;
                let bytes = Zeroizing::new(serde_json::to_vec(&content)?);
                Ok(SealedValue::seal(
                    recipient,
                    &bytes,
                    &mutation.context(network)?,
                )?)
            })
            .transpose()?;
        bind(state, env, scope, network)?.pending.push(Pending {
            issuer: issuer.clone(),
            mutation,
            local: current.get(&row_key).cloned(),
        });
    }
    write_workspace(project, state)?;
    // The second pass only drains the just-persisted operations. No new dirty
    // records remain once their exact local values become the baseline.
    published.extend(publish_changes(
        project, state, env, scope, alias, profile, only,
    )?);
    Ok(published)
}

#[cfg(test)]
mod tests;
