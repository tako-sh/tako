//! Normalize the image-only subset without running a Compose provider on the server.
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::Path;

type Env = HashMap<String, String>;

pub(crate) fn normalize(mut model: Value, env: &Env) -> Result<Value, String> {
    for kind in ["networks", "volumes", "secrets", "configs"] {
        if model.get(kind).is_none() {
            model[kind] = json!({});
        }
        for (name, resource) in model[kind]
            .as_object_mut()
            .ok_or("Invalid Compose resources")?
        {
            identifier(name)?;
            if resource.is_null() {
                *resource = json!({});
            }
            if !resource.is_object() {
                return Err("Invalid Compose resource".into());
            }
            if let Some(content) = resource.get("content") {
                resource["content"] = json!(expand(text(content)?, env)?);
            }
            if let Some(labels) = resource.get("labels") {
                resource["labels"] = properties(labels, None)?;
            }
        }
    }
    let root = model.as_object_mut().ok_or("Invalid Compose model")?;
    let mut services = root.remove("services").ok_or("Compose has no services")?;
    for (name, service) in services
        .as_object_mut()
        .ok_or("Compose services must be a mapping")?
    {
        identifier(name)?;
        normalize_service(service, &mut model, env)
            .map_err(|e| format!("Compose service '{name}': {e}"))?;
    }
    model["services"] = services;
    Ok(model)
}

fn normalize_service(s: &mut Value, model: &mut Value, env: &Env) -> Result<(), String> {
    let image = text(&s["image"])?;
    if image.is_empty()
        || image.starts_with('-')
        || image.contains(['$', '\\'])
        || image.contains("://")
        || image.chars().any(char::is_whitespace)
    {
        return Err("expected a literal release image reference".into());
    }
    if s.get("env_file").is_some() {
        return Err("use environment instead of env_file for image releases".into());
    }
    if let Some(value) = s.get("environment") {
        s["environment"] = properties(value, Some(env))?;
    }
    if let Some(value) = s.get("labels") {
        s["labels"] = properties(value, None)?;
    }
    for key in ["command", "entrypoint"] {
        if let Some(command) = s[key].as_str() {
            s[key] = json!(shlex::split(command).ok_or("Invalid command quoting")?);
        }
    }
    // Compose expands values, never keys. App variables can only reach
    // environment and config content, never engine flags, labels or diagnostics.
    for (key, value) in s.as_object_mut().ok_or("Invalid service")? {
        if key != "environment" && !key.starts_with("x-") {
            literals(value)?;
        }
    }
    for key in ["networks", "depends_on"] {
        if s[key].is_array() {
            let mut map = Map::new();
            for entry in array(&s[key])? {
                map.insert(text(entry)?.to_owned(), json!({}));
            }
            s[key] = Value::Object(map);
        }
        if key == "networks" && (s[key].is_null() || s[key].as_object().is_some_and(Map::is_empty))
        {
            s[key] = json!({"default":{}});
        }
        if let Some(options) = s.get_mut(key) {
            for (name, value) in options
                .as_object_mut()
                .ok_or("Invalid service references")?
            {
                identifier(name)?;
                if value.is_null() {
                    *value = json!({});
                }
                if key == "networks" {
                    keys(value, &["aliases"])?;
                    if name == "default" && model["networks"].get(name).is_none() {
                        model["networks"][name] = json!({});
                    }
                    require_resource(model, key, name)?;
                    for alias in array(&value["aliases"])? {
                        identifier(text(alias)?)?;
                    }
                } else {
                    keys(value, &["condition", "restart", "required"])?;
                    if !value["condition"].is_null() {
                        text(&value["condition"])?;
                    }
                }
            }
        }
    }
    for key in ["volumes", "configs", "secrets", "ports"] {
        if let Some(list) = s.get_mut(key) {
            for entry in list.as_array_mut().ok_or("Expected a list")? {
                if key == "ports" {
                    if !entry.is_object() {
                        let port = scalar(entry)?;
                        let target = port.rsplit(':').next().unwrap_or_default();
                        let (target, protocol) = target.split_once('/').unwrap_or((target, "tcp"));
                        *entry = json!({"target":target,"protocol":protocol});
                    }
                    if scalar(&entry["target"])?
                        .parse::<u16>()
                        .ok()
                        .is_none_or(|v| v == 0)
                    {
                        return Err("Invalid target port".into());
                    }
                    continue;
                }
                if let Some(short) = entry.as_str() {
                    *entry = if key == "volumes" {
                        let parts = short.split(':').collect::<Vec<_>>();
                        match parts.as_slice() {
                            [source, target] | [source, target, "rw" | "ro"] => {
                                json!({"type":"volume","source":source,"target":target,"read_only":parts.last()==Some(&"ro")})
                            }
                            _ => return Err("Declare named volumes as name:/target[:ro]".into()),
                        }
                    } else {
                        json!({"source":short})
                    };
                }
                if key == "volumes" {
                    keys(
                        entry,
                        &["type", "source", "target", "read_only", "volume", "tmpfs"],
                    )?;
                    target(text(&entry["target"])?)?;
                    if entry["type"] == "tmpfs" {
                        continue;
                    }
                    if entry["type"] != "volume" {
                        return Err("Only named volumes and tmpfs are supported".into());
                    }
                } else {
                    keys(entry, &["source", "target", "uid", "gid", "mode"])?;
                }
                let source = text(&entry["source"])?;
                identifier(source)?;
                require_resource(model, key, source)?;
                if key != "volumes" {
                    let dest = entry.get("target").map(text).transpose()?.unwrap_or(source);
                    let path = if dest.starts_with('/') {
                        dest.to_owned()
                    } else if key == "secrets" {
                        format!("/run/secrets/{dest}")
                    } else {
                        format!("/{dest}")
                    };
                    target(&path)?;
                    entry["target"] = json!(path);
                }
            }
        }
    }
    if let Some(tmpfs) = s["tmpfs"].as_str() {
        s["tmpfs"] = json!([tmpfs]);
    }
    for tmpfs in array(&s["tmpfs"])? {
        target(text(tmpfs)?.split(':').next().unwrap_or_default())?;
    }
    if let Some(scale) = s.get("scale")
        && scale.as_u64().is_none()
    {
        return Err("Expected integer scale".into());
    }
    if let Some(replicas) = s.pointer("/deploy/replicas")
        && replicas.as_u64().is_none()
    {
        return Err("Expected integer deploy.replicas".into());
    }
    Ok(())
}

fn require_resource(model: &Value, kind: &str, name: &str) -> Result<(), String> {
    if model[kind].get(name).is_none() {
        return Err(format!("Undefined Compose {kind}.{name}"));
    }
    Ok(())
}

pub(crate) fn identifier(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 128
        || name.starts_with(['-', '.'])
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err("Invalid Compose name or alias".into());
    }
    Ok(())
}

pub(crate) fn target(path: &str) -> Result<(), String> {
    if !Path::new(path).is_absolute()
        || path.contains([',', ':', '\n', '\r', '\0'])
        || path
            .split('/')
            .skip(1)
            .any(|v| matches!(v, "" | "." | ".."))
    {
        return Err("Expected a clean absolute container mount path".into());
    }
    Ok(())
}

pub(crate) fn text(value: &Value) -> Result<&str, String> {
    value
        .as_str()
        .ok_or_else(|| "Expected a Compose string".into())
}
pub(crate) fn scalar(value: &Value) -> Result<String, String> {
    match value {
        Value::String(s) => Ok(s.clone()),
        Value::Number(_) | Value::Bool(_) => Ok(value.to_string()),
        _ => Err("Expected a Compose scalar".into()),
    }
}
pub(crate) fn array(value: &Value) -> Result<&[Value], String> {
    if value.is_null() {
        return Ok(&[]);
    }
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| "Expected a Compose list".into())
}
pub(crate) fn keys(value: &Value, allowed: &[&str]) -> Result<(), String> {
    for key in value
        .as_object()
        .ok_or("Expected a Compose mapping")?
        .keys()
    {
        if !allowed.contains(&key.as_str()) && !key.starts_with("x-") {
            return Err(format!("Unsupported Compose field '{key}'"));
        }
    }
    Ok(())
}

fn properties(value: &Value, env: Option<&Env>) -> Result<Value, String> {
    let mut output = json!({});
    let mut insert = |key: &str, value: Option<String>| -> Result<(), String> {
        if key.is_empty() || key.contains(['=', '\n', '\r', '\0']) {
            return Err("Invalid Compose property name".into());
        }
        let result = match (value, env) {
            (Some(v), Some(env)) => expand(&v, env)?,
            (None, Some(env)) => match env.get(key) {
                Some(v) => v.clone(),
                None => return Ok(()),
            },
            (v, None) => v.unwrap_or_default(),
        };
        output[key] = json!(result);
        Ok(())
    };
    if let Some(map) = value.as_object() {
        for (key, v) in map {
            insert(key, if v.is_null() { None } else { Some(scalar(v)?) })?;
        }
    } else {
        for v in array(value)? {
            let item = text(v)?;
            let (key, value) = item
                .split_once('=')
                .map(|(k, v)| (k, Some(v.to_owned())))
                .unwrap_or((item, None));
            insert(key, value)?;
        }
    }
    Ok(output)
}

fn literals(value: &mut Value) -> Result<(), String> {
    match value {
        Value::String(v) => {
            let mut chars = v.chars().peekable();
            while let Some(ch) = chars.next() {
                if ch == '$'
                    && chars.next_if_eq(&'$').is_none()
                    && chars
                        .peek()
                        .is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, '_' | '{'))
                {
                    return Err("Use Compose interpolation in environment or config content only, or escape literal dollars as $$".into());
                }
            }
            *v = v.replace("$$", "$");
        }
        Value::Array(a) => {
            for v in a {
                literals(v)?;
            }
        }
        Value::Object(o) => {
            for v in o.values_mut() {
                literals(v)?;
            }
        }
        _ => (),
    }
    Ok(())
}

// Expand source once. Never reinterpret '$' in a decrypted value, or include
// custom error text (which could itself contain a secret) in diagnostics.
fn expand(mut input: &str, env: &Env) -> Result<String, String> {
    let mut out = String::new();
    while let Some((before, tail)) = input.split_once('$') {
        out.push_str(before);
        if let Some(rest) = tail.strip_prefix('$') {
            out.push('$');
            input = rest;
            continue;
        }
        let body = tail.strip_prefix('{').unwrap_or(tail);
        let key = &body[..body
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count()];
        if key.is_empty() || key.as_bytes()[0].is_ascii_digit() {
            if tail.starts_with('{') {
                return Err("Invalid Compose interpolation".into());
            }
            out.push('$');
            input = tail;
            continue;
        }
        input = &body[key.len()..];
        let mut value = env.get(key).map(String::as_str);
        if tail.starts_with('{') {
            let (operation, rest) = input
                .split_once('}')
                .ok_or("Unclosed Compose interpolation")?;
            input = rest;
            let op = if let Some(op) = operation.strip_prefix(':') {
                value = value.filter(|v| !v.is_empty());
                op
            } else {
                operation
            };
            if !op.is_empty() {
                if op.contains('$') {
                    return Err("Nested Compose interpolation is unsupported".into());
                }
                match op.as_bytes()[0] {
                    b'-' => value = value.or(Some(&op[1..])),
                    b'+' => value = value.map(|_| &op[1..]),
                    b'?' if value.is_none() => {
                        return Err(format!("Missing required Compose variable '{key}'"));
                    }
                    b'?' => (),
                    _ => return Err("Invalid Compose interpolation operator".into()),
                }
            }
        }
        out.push_str(value.unwrap_or_default());
        if out.len() > 512 * 1024 {
            return Err("Compose environment value exceeds 512 KiB".into());
        }
    }
    out.push_str(input);
    Ok(out)
}
