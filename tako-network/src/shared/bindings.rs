//! Access follows a version of the value. The value and the complete binding
//! set share one encrypted record, so replicas never combine different versions.
use super::*;
use std::collections::BTreeSet;

/// Each project maps to all services (empty set) or an explicit allowlist.
/// A missing project never receives the secret.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretBindings(BTreeMap<String, BTreeSet<String>>);

pub fn secret_name(input: &str) -> Result<String, String> {
    if input.is_empty()
        || input.len() > 128
        || input.as_bytes()[0].is_ascii_digit()
        || !input
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(
            "Use 1–128 letters, digits or underscores. Start with a letter or underscore.".into(),
        );
    }
    let name = input.to_ascii_uppercase();
    if name.starts_with("TAKO_") {
        return Err("TAKO_ is reserved".into());
    }
    Ok(name)
}

pub fn project(scope: &ProjectEnv) -> &str {
    scope.as_str().split_once('/').unwrap().0
}
pub fn workspace_scope(scope: &ProjectEnv) -> ProjectEnv {
    format!("workspace/{}", scope.as_str().split_once('/').unwrap().1)
        .parse()
        .unwrap()
}

impl RecordKind {
    pub fn scope_for(self, scope: &ProjectEnv) -> ProjectEnv {
        if self == Self::WorkspaceSecret {
            workspace_scope(scope)
        } else {
            scope.clone()
        }
    }
}
impl SecretBindings {
    pub fn targets(&self) -> impl Iterator<Item = (&String, &BTreeSet<String>)> {
        self.0.iter()
    }
    pub fn services(&self, name: &str) -> Option<&BTreeSet<String>> {
        self.0.get(name)
    }
    pub fn validate(&self) -> RuntimeResult<()> {
        if self.0.len() > 1024
            || self.0.iter().any(|(p, s)| {
                format!("{p}/env").parse::<ProjectEnv>().is_err()
                    || s.len() > 1024
                    || s.iter().any(|v| {
                        v.is_empty()
                            || v.len() > 128
                            || !v.as_bytes()[0].is_ascii_alphanumeric()
                            || !v
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                    })
            })
        {
            return Err(RuntimeError::Invalid("secret bindings"));
        }
        Ok(())
    }
    pub fn bind(&mut self, project: &str, service: Option<&str>) -> Result<(), String> {
        let mut next = self.clone();
        if let Some(service) = service {
            if self.services(project).is_some_and(BTreeSet::is_empty) {
                return Err(format!(
                    "Already bound to all of {project}. Unbind the project first."
                ));
            }
            next.0
                .entry(project.to_string())
                .or_default()
                .insert(service.to_string());
        } else {
            next.0.insert(project.to_string(), BTreeSet::new());
        }
        next.validate().map_err(|e| e.to_string())?;
        *self = next;
        Ok(())
    }
    pub fn unbind(&mut self, project: &str, service: Option<&str>) -> Result<(), String> {
        let services = self
            .0
            .get_mut(project)
            .ok_or_else(|| format!("No binding for {project}"))?;
        if let Some(service) = service {
            if !services.remove(service) {
                return Err(format!("No service binding for {project}/{service}"));
            }
            if !services.is_empty() {
                return Ok(());
            }
        }
        self.0.remove(project);
        Ok(())
    }
    pub fn includes(&self, scope: &ProjectEnv) -> bool {
        self.0.contains_key(project(scope))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn secret_names_are_canonical() {
        assert_eq!(secret_name("_api_Key2").unwrap(), "_API_KEY2");
        for bad in ["", "1KEY", " api", "a b", "a-b", "a.b", "â", "tako_key"] {
            assert!(secret_name(bad).is_err())
        }
    }
    #[test]
    fn last_service_removal_doesnt_grant_project_access() {
        let mut b = SecretBindings::default();
        b.bind("shop", Some("web")).unwrap();
        b.bind("shop", Some("api")).unwrap();
        b.bind("tools", None).unwrap();
        assert!(b.bind("tools", Some("api")).is_err());
        b.unbind("shop", Some("web")).unwrap();
        assert_eq!(b.services("shop").unwrap().len(), 1);
        b.unbind("shop", Some("api")).unwrap();
        assert!(b.services("shop").is_none());
        assert!(b.services("tools").unwrap().is_empty());
    }
}
