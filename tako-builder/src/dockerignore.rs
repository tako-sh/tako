use std::path::Path;

use crate::{BuildError, Result};

#[derive(Clone, Debug)]
struct Rule {
    parts: Vec<String>,
    include: bool,
}

#[derive(Clone, Debug, Default)]
pub struct DockerIgnore {
    rules: Vec<Rule>,
    has_includes: bool,
}

impl DockerIgnore {
    pub fn parse(text: &str) -> Result<Self> {
        let mut rules = Vec::new();
        let mut has_includes = false;
        for (idx, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (include, pattern) = match line.strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            if pattern.is_empty() {
                return Err(BuildError::new(format!(
                    ".dockerignore line {}: empty pattern",
                    idx + 1
                )));
            }
            let pattern = pattern.replace('\\', "/");
            let pattern = pattern.trim_start_matches('/').trim_end_matches('/');
            if pattern.is_empty() || pattern == "." {
                continue;
            }
            let mut parts = Vec::new();
            for part in pattern.split('/') {
                match part {
                    "" | "." => continue,
                    ".." => {
                        return Err(BuildError::new(format!(
                            ".dockerignore line {}: parent path is not allowed",
                            idx + 1
                        )));
                    }
                    other => parts.push(other.to_string()),
                }
            }
            if parts.is_empty() {
                continue;
            }
            // Validate character classes early.
            for part in &parts {
                if part != "**" {
                    validate_component_pattern(part).map_err(|e| {
                        BuildError::new(format!(".dockerignore line {}: {e}", idx + 1))
                    })?;
                }
            }
            if include {
                has_includes = true;
            }
            rules.push(Rule { parts, include });
        }
        Ok(Self {
            rules,
            has_includes,
        })
    }

    pub fn has_includes(&self) -> bool {
        self.has_includes
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn excluded(&self, relative: &Path) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let Some(name) = relative.to_str() else {
            return false;
        };
        let name = name.trim_start_matches("./").trim_matches('/');
        if name.is_empty() || name == "." {
            return false;
        }
        let components: Vec<&str> = name.split('/').filter(|s| !s.is_empty()).collect();
        if components.is_empty() {
            return false;
        }
        let mut excluded = false;
        for rule in &self.rules {
            if pattern_matches(&rule.parts, &components) {
                excluded = !rule.include;
            }
        }
        excluded
    }
}

fn validate_component_pattern(pattern: &str) -> std::result::Result<(), String> {
    let bytes = pattern.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => {
                i += 1;
                if i < bytes.len() && (bytes[i] == b'^' || bytes[i] == b'!') {
                    i += 1;
                }
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == b']' {
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return Err(format!("unterminated character class in '{pattern}'"));
                }
                i += 1;
            }
            b']' => return Err(format!("unmatched ']' in '{pattern}'")),
            _ => i += 1,
        }
    }
    Ok(())
}

pub fn component_match(pattern: &str, name: &str) -> bool {
    let p = pattern.as_bytes();
    let n = name.as_bytes();
    let mut pi = 0usize;
    let mut ni = 0usize;
    let mut star: Option<usize> = None;
    let mut retry = 0usize;
    while ni < n.len() {
        if pi < p.len() {
            match p[pi] {
                b'*' => {
                    pi += 1;
                    star = Some(pi);
                    retry = ni;
                    continue;
                }
                b'?' => {
                    pi += 1;
                    ni += 1;
                    continue;
                }
                b'[' => {
                    if let Some((next_pi, hit)) = match_class(p, pi, n[ni]) {
                        if hit {
                            pi = next_pi;
                            ni += 1;
                            continue;
                        }
                    } else {
                        // Unmatched class never matches; treat literally.
                        if p[pi] == n[ni] {
                            pi += 1;
                            ni += 1;
                            continue;
                        }
                    }
                }
                c if c == n[ni] => {
                    pi += 1;
                    ni += 1;
                    continue;
                }
                _ => {}
            }
        }
        let Some(after_star) = star else {
            return false;
        };
        retry += 1;
        if retry > n.len() {
            return false;
        }
        ni = retry;
        pi = after_star;
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

fn match_class(pattern: &[u8], start: usize, ch: u8) -> Option<(usize, bool)> {
    let mut i = start + 1;
    if i >= pattern.len() {
        return None;
    }
    let negate = if pattern[i] == b'!' || pattern[i] == b'^' {
        i += 1;
        true
    } else {
        false
    };
    let mut hit = false;
    let mut first = true;
    while i < pattern.len() {
        if pattern[i] == b']' && !first {
            return Some((i + 1, hit != negate));
        }
        first = false;
        let lo = pattern[i];
        if i + 2 < pattern.len() && pattern[i + 1] == b'-' && pattern[i + 2] != b']' {
            let hi = pattern[i + 2];
            if ch >= lo && ch <= hi {
                hit = true;
            }
            i += 3;
        } else {
            if ch == lo {
                hit = true;
            }
            i += 1;
        }
    }
    None
}

fn pattern_matches(parts: &[String], name: &[&str]) -> bool {
    if parts.is_empty() {
        // A pattern matches a path and all of its descendants.
        return true;
    }
    if parts[0] == "**" {
        if parts.len() == 1 {
            return true;
        }
        for skip in 0..=name.len() {
            if pattern_matches(&parts[1..], &name[skip..]) {
                return true;
            }
        }
        return false;
    }
    if name.is_empty() {
        return false;
    }
    component_match(&parts[0], name[0]) && pattern_matches(&parts[1..], &name[1..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ignored(text: &str, paths: &[&str]) -> Vec<bool> {
        let matcher = DockerIgnore::parse(text).unwrap();
        paths
            .iter()
            .map(|p| matcher.excluded(Path::new(p)))
            .collect()
    }

    #[test]
    fn common_dockerignore_patterns_and_negations() {
        let rules = r#"
# comment
node_modules
**/*.log
!important.log
dist/
*.tmp
"#;
        assert_eq!(
            ignored(
                rules,
                &[
                    "src/main.rs",
                    "node_modules/foo/index.js",
                    "a/b/c.log",
                    "important.log",
                    "dist/a.js",
                    "root.tmp",
                    "sub/root.tmp",
                    ".env",
                ]
            ),
            vec![false, true, true, false, true, true, false, false]
        );
    }

    #[test]
    fn root_patterns_and_character_classes() {
        assert_eq!(
            ignored(
                "*.md\nfile[0-9].txt\n",
                &["README.md", "docs/README.md", "file3.txt", "filea.txt"]
            ),
            vec![true, false, true, false]
        );
        assert!(DockerIgnore::parse("../secret").is_err());
        assert!(DockerIgnore::parse("[unterminated").is_err());
    }

    #[test]
    fn component_matcher_handles_stars_and_ranges() {
        assert!(component_match("*.rs", "main.rs"));
        assert!(!component_match("*.rs", "main.py"));
        assert!(component_match("f[!0-9].txt", "fa.txt"));
        assert!(!component_match("f[!0-9].txt", "f3.txt"));
        assert!(component_match("a?c", "abc"));
    }
}
