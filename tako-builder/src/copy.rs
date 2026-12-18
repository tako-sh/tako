use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::dockerignore::{DockerIgnore, component_match};
use crate::layer::{self, LinkTracker};
use crate::tarwrite::{HashingWriter, TarWriter};
use crate::unpack::IdMap2;
use crate::{BuildError, Result};

pub struct CopyMode {
    /// Force an owner for every copied entry (--chown).
    pub owner: Option<(u64, u64)>,
    /// Force a file mode for every copied entry (--chmod).
    pub mode: Option<u32>,
    /// Preserve source ownership for COPY --from when IDs can be mapped.
    pub preserve_owner: bool,
    /// Context-relative ignore rules (None for COPY --from).
    pub ignore: Option<DockerIgnore>,
    /// Whether this is a COPY from the build context (ignore + default root).
    pub context: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpandedSource {
    pub path: String,
    /// Logical source path for ignore-rule matching and destination naming.
    pub logical: String,
    /// Logical filename of the source when final symlinks are resolved.
    pub name: Option<String>,
}

#[cfg(test)]
pub fn expand_sources(root: &Path, patterns: &[String]) -> Result<Vec<String>> {
    Ok(expand_sources_for(root, patterns, false)?
        .into_iter()
        .map(|source| source.path)
        .collect())
}

pub fn expand_sources_for(
    root: &Path,
    patterns: &[String],
    follow_final: bool,
) -> Result<Vec<ExpandedSource>> {
    if patterns.is_empty() {
        return Err(BuildError::new("COPY requires at least one source"));
    }
    let mut sources = Vec::new();
    let mut seen = HashSet::new();
    for raw in patterns {
        let mut expanded = expand_one_pattern(root, raw)?;
        expanded.sort();
        expanded.dedup();
        for (path, logical) in expanded {
            if !seen.insert(path.clone()) {
                continue;
            }
            let name = if follow_final && !logical.is_empty() {
                Some(filename_of(&logical)?.to_string())
            } else {
                None
            };
            let path = if follow_final {
                resolve_path_below(root, &path, true, false)?.unwrap_or(path)
            } else {
                path
            };
            sources.push(ExpandedSource {
                path,
                logical,
                name,
            });
        }
    }
    if sources.is_empty() {
        return Err(BuildError::new("COPY has no matching source files"));
    }
    Ok(sources)
}

fn logical_child(parent: &str, child: &str) -> String {
    if parent.is_empty() {
        child.to_string()
    } else {
        format!("{parent}/{child}")
    }
}

/// Resolve symlinks in a path relative to an image/context root. Symlink
/// targets are interpreted inside that root; absolute targets restart at the
/// root and parent components never escape above it.
pub fn resolve_path_below(
    root: &Path,
    relative: &str,
    follow_final: bool,
    allow_missing: bool,
) -> Result<Option<String>> {
    use std::collections::VecDeque;
    let mut resolved: Vec<String> = Vec::new();
    let mut queue: VecDeque<String> = relative
        .split('/')
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect();
    let mut links = 0usize;
    while let Some(part) = queue.pop_front() {
        match part.as_str() {
            "" | "." => continue,
            ".." => {
                resolved.pop();
                continue;
            }
            _ => {}
        }
        if part.contains('\0') {
            return Err(BuildError::new("path contains NUL"));
        }
        let is_final = queue.is_empty();
        let mut candidate_parts = resolved.clone();
        candidate_parts.push(part.clone());
        let candidate = candidate_parts.join("/");
        let full = root.join(&candidate);
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.file_type().is_symlink() && (!is_final || follow_final) => {
                links += 1;
                if links > 40 {
                    return Err(BuildError::new(format!(
                        "too many symlinks resolving /{relative}"
                    )));
                }
                let target = fs::read_link(&full)
                    .map_err(|e| BuildError::new(format!("read link /{candidate}: {e}")))?;
                let target = target.to_str().ok_or_else(|| {
                    BuildError::new(format!("symlink /{candidate} target is not UTF-8"))
                })?;
                if target.starts_with('/') {
                    resolved.clear();
                }
                let target_parts: Vec<String> = target
                    .split('/')
                    .filter(|part| !part.is_empty())
                    .map(str::to_string)
                    .collect();
                for target_part in target_parts.into_iter().rev() {
                    queue.push_front(target_part);
                }
            }
            Ok(meta) => {
                resolved.push(part);
                if !is_final && !meta.is_dir() {
                    return Err(BuildError::new(format!(
                        "path /{relative} traverses non-directory /{candidate}"
                    )));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !allow_missing {
                    return Ok(None);
                }
                resolved.push(part);
                while let Some(remaining) = queue.pop_front() {
                    match remaining.as_str() {
                        "" | "." => {}
                        ".." => {
                            resolved.pop();
                        }
                        _ => resolved.push(remaining),
                    }
                }
                return Ok(Some(resolved.join("/")));
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Some(resolved.join("/")))
}

fn expand_one_pattern(root: &Path, raw: &str) -> Result<Vec<(String, String)>> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(BuildError::new("COPY source cannot be empty"));
    }
    let cleaned = raw.trim_start_matches('/');
    if cleaned.split('/').any(|p| p == "..") {
        return Err(BuildError::new(format!(
            "COPY source '{raw}' cannot contain '..'"
        )));
    }
    let parts: Vec<&str> = cleaned
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts.is_empty() {
        return Ok(vec![(String::new(), String::new())]);
    }
    let mut current = vec![(String::new(), String::new())];
    for (index, part) in parts.iter().enumerate() {
        let last = index + 1 == parts.len();
        if *part == ".." {
            return Err(BuildError::new(format!("invalid COPY source '{raw}'")));
        }
        let mut next = Vec::new();
        if *part == "**" {
            for (dir, dir_logical) in &current {
                let mut found = Vec::new();
                if last {
                    collect_all(root, dir, &mut found, 0)?;
                } else {
                    collect_dirs_including_root(root, dir, &mut found, 0)?;
                }
                for found_path in found {
                    let suffix = if dir.is_empty() {
                        found_path.clone()
                    } else {
                        found_path
                            .strip_prefix(&format!("{dir}/"))
                            .unwrap_or(&found_path)
                            .to_string()
                    };
                    let logical = if dir_logical.is_empty() {
                        suffix.clone()
                    } else if suffix.is_empty() {
                        dir_logical.clone()
                    } else {
                        format!("{dir_logical}/{suffix}")
                    };
                    next.push((found_path, logical));
                }
            }
            next.sort();
            next.dedup();
            current = next;
            continue;
        }
        let wildcard = part.bytes().any(|b| matches!(b, b'*' | b'?' | b'['));
        for (dir, dir_logical) in &current {
            let dir_path = if dir.is_empty() {
                root.to_path_buf()
            } else {
                root.join(dir)
            };
            if wildcard {
                let meta = match fs::symlink_metadata(&dir_path) {
                    Ok(meta) => meta,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        return Err(BuildError::new(format!(
                            "inspect '{}': {e}",
                            dir_path.display()
                        )));
                    }
                };
                if !meta.is_dir() {
                    continue;
                }
                let mut names = Vec::new();
                for entry in fs::read_dir(&dir_path)? {
                    let entry = entry?;
                    let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                        continue;
                    };
                    names.push(name);
                }
                names.sort();
                for name in names {
                    if !component_match(part, &name) {
                        continue;
                    }
                    let child = if dir.is_empty() {
                        name.clone()
                    } else {
                        format!("{dir}/{name}")
                    };
                    let child_logical = logical_child(dir_logical, &name);
                    if !last {
                        let Some(resolved) = resolve_path_below(root, &child, true, false)? else {
                            continue;
                        };
                        if !root.join(&resolved).is_dir() {
                            continue;
                        }
                        next.push((resolved, child_logical));
                    } else {
                        next.push((child, child_logical));
                    }
                }
            } else {
                let child = if dir.is_empty() {
                    (*part).to_string()
                } else {
                    format!("{dir}/{part}")
                };
                let child_logical = logical_child(dir_logical, part);
                if let Some(resolved) = resolve_path_below(root, &child, !last, false)? {
                    if !last && !root.join(&resolved).is_dir() {
                        continue;
                    }
                    next.push((resolved, child_logical));
                }
            }
        }
        next.sort();
        next.dedup();
        current = next;
        if current.is_empty() {
            break;
        }
    }
    if current.is_empty() {
        return Err(BuildError::new(format!(
            "COPY source '{raw}' matched no files"
        )));
    }
    Ok(current)
}

fn collect_all(root: &Path, rel: &str, out: &mut Vec<String>, depth: u32) -> Result<()> {
    if depth > 64 {
        return Err(BuildError::new("COPY source tree is too deep"));
    }
    let dir = if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let meta = fs::symlink_metadata(&dir)?;
    if !meta.is_dir() {
        out.push(rel.to_string());
        return Ok(());
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str().map(str::to_string) {
            names.push(name);
        }
    }
    names.sort();
    for name in names {
        let child = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        let meta = fs::symlink_metadata(root.join(&child))?;
        out.push(child.clone());
        if meta.is_dir() {
            collect_all(root, &child, out, depth + 1)?;
        }
    }
    Ok(())
}

fn collect_dirs_including_root(
    root: &Path,
    rel: &str,
    out: &mut Vec<String>,
    depth: u32,
) -> Result<()> {
    if depth > 64 {
        return Err(BuildError::new("COPY source tree is too deep"));
    }
    let dir = if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => out.push(rel.to_string()),
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str().map(str::to_string) {
            names.push(name);
        }
    }
    names.sort();
    for name in names {
        let child = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        let meta = fs::symlink_metadata(root.join(&child))?;
        if meta.is_dir() {
            collect_dirs_including_root(root, &child, out, depth + 1)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn emit_source(
    writer: &mut TarWriter<HashingWriter<std::fs::File>>,
    links: &mut LinkTracker,
    root: &Path,
    rel: &str,
    logical_rel: &str,
    dest: &str,
    mode: &CopyMode,
    ids: IdMap2,
    emitted: &mut usize,
    seen: &mut BTreeMap<String, bool>,
    depth: u32,
) -> Result<()> {
    if depth > 256 {
        return Err(BuildError::new("COPY source tree is too deep"));
    }
    let source = if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let ignore_rel = if logical_rel.is_empty() {
        rel
    } else {
        logical_rel
    };
    if mode.context
        && !rel.is_empty()
        && let Some(ignore) = &mode.ignore
        && ignore.excluded(Path::new(ignore_rel))
    {
        let is_dir = fs::symlink_metadata(&source).is_ok_and(|m| m.is_dir());
        if is_dir && ignore.has_includes() {
            let mut names = Vec::new();
            for entry in fs::read_dir(&source)? {
                let entry = entry?;
                if let Some(name) = entry.file_name().to_str().map(str::to_string) {
                    names.push(name);
                }
            }
            names.sort();
            for name in names {
                let child_rel = if rel.is_empty() {
                    name.clone()
                } else {
                    format!("{rel}/{name}")
                };
                let child_dest = join_dest(dest, &name)?;
                let child_logical = logical_child(ignore_rel, &name);
                emit_source(
                    writer,
                    links,
                    root,
                    &child_rel,
                    &child_logical,
                    &child_dest,
                    mode,
                    ids,
                    emitted,
                    seen,
                    depth + 1,
                )?;
            }
        }
        return Ok(());
    }
    let meta = fs::symlink_metadata(&source)
        .map_err(|e| BuildError::new(format!("inspect COPY source /{rel}: {e}")))?;
    let owner = match mode.owner {
        Some(owner) => owner,
        None if mode.preserve_owner && ids.uids > 1 && ids.gids > 1 => {
            (u64::from(meta.uid()), u64::from(meta.gid()))
        }
        None => (0, 0),
    };
    if dest.is_empty() && !meta.is_dir() {
        return Err(BuildError::new(
            "a file cannot be copied to the image root directly",
        ));
    }
    let is_dir = meta.is_dir();
    if !dest.is_empty() {
        match seen.get(dest).copied() {
            Some(false) => {
                // A later source owns this path with a non-directory. Do not
                // emit this entry or descend into an overwritten directory.
                return Ok(());
            }
            Some(true) => {
                // A later directory already owns the metadata for this path;
                // keep merging files from this earlier directory below it.
            }
            None => {
                let final_mode = mode.mode;
                if is_dir {
                    // For a directory copied into an existing destination directory,
                    // preserve its metadata while merging its contents.
                    layer::append_fs_entry(
                        writer,
                        &source,
                        dest,
                        owner,
                        mode.mode.or(Some(meta.mode() & 0o7777)),
                        links,
                        ids,
                    )?;
                } else {
                    layer::append_fs_entry(writer, &source, dest, owner, final_mode, links, ids)?;
                }
                *emitted += 1;
                seen.insert(dest.to_string(), is_dir);
            }
        }
    }
    if meta.is_dir() {
        let mut names = Vec::new();
        for entry in fs::read_dir(&source)? {
            let entry = entry?;
            if let Some(name) = entry.file_name().to_str().map(str::to_string) {
                names.push(name);
            }
        }
        names.sort();
        for name in names {
            let child_rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            let child_dest = join_dest(dest, &name)?;
            let child_logical = logical_child(ignore_rel, &name);
            emit_source(
                writer,
                links,
                root,
                &child_rel,
                &child_logical,
                &child_dest,
                mode,
                ids,
                emitted,
                seen,
                depth + 1,
            )?;
        }
    }
    Ok(())
}

pub fn join_dest(parent: &str, child: &str) -> Result<String> {
    let parent = parent.trim_start_matches('/').trim_end_matches('/');
    let child = child.trim_start_matches('/');
    if child.is_empty()
        || child
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
    {
        return Err(BuildError::new(format!(
            "invalid image destination path '{child}'"
        )));
    }
    if parent.is_empty() {
        Ok(child.to_string())
    } else {
        Ok(format!("{parent}/{child}"))
    }
}

pub fn filename_of(rel: &str) -> Result<&str> {
    if rel.is_empty() {
        return Err(BuildError::new("COPY root directory has no filename"));
    }
    let name = rel.rsplit('/').next().unwrap_or(rel);
    if name.is_empty() || name == "." || name == ".." {
        return Err(BuildError::new(format!("invalid COPY source path '{rel}'")));
    }
    Ok(name)
}

pub fn validate_image_dest(dest: &str) -> Result<String> {
    let mut out = Vec::new();
    for part in dest.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if out.pop().is_none() {
                    return Err(BuildError::new(format!(
                        "destination path '{dest}' escapes the image root"
                    )));
                }
            }
            other => {
                if other.starts_with(".wh.") {
                    return Err(BuildError::new(format!(
                        "destination path component '{other}' is reserved"
                    )));
                }
                out.push(other);
            }
        }
    }
    Ok(out.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_globs_in_stable_order_and_rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src/nested")).unwrap();
        fs::write(dir.path().join("src/a.rs"), b"a").unwrap();
        fs::write(dir.path().join("src/nested/b.rs"), b"b").unwrap();
        fs::write(dir.path().join("other.txt"), b"c").unwrap();
        assert_eq!(
            expand_sources(dir.path(), &["src/*.rs".into()]).unwrap(),
            vec!["src/a.rs"]
        );
        assert_eq!(
            expand_sources(dir.path(), &["**/*.rs".into()]).unwrap(),
            vec!["src/a.rs", "src/nested/b.rs"]
        );
        assert!(expand_sources(dir.path(), &["../escape".into()]).is_err());
        assert!(expand_sources(dir.path(), &["missing".into()]).is_err());
        assert_eq!(
            expand_sources(dir.path(), &[".".into()]).unwrap(),
            vec![String::new()]
        );
    }

    #[test]
    fn validates_destination_paths() {
        assert_eq!(validate_image_dest("app/../etc/./x").unwrap(), "etc/x");
        assert!(validate_image_dest("../../escape").is_err());
        assert!(validate_image_dest("app/.wh.evil").is_err());
        assert_eq!(join_dest("app", "index.js").unwrap(), "app/index.js");
    }
}
