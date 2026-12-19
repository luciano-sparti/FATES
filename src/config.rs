use crate::error::Error;
use crate::health::{HealthCheckConfig, RestartPolicyConfig};
use crate::shell;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(untagged)]
pub enum DependencySpec {
    Simple(String),
    Detailed {
        name: String,
        #[serde(default)]
        condition: Option<String>,
    },
    Conditional(HashMap<String, String>),
}

impl DependencySpec {
    pub fn name(&self) -> String {
        match self {
            DependencySpec::Simple(s) => s.clone(),
            DependencySpec::Detailed { name, .. } => name.clone(),
            DependencySpec::Conditional(map) => map.keys().next().cloned().unwrap_or_default(),
        }
    }

    pub fn condition(&self) -> Option<String> {
        match self {
            DependencySpec::Simple(_) => None,
            DependencySpec::Detailed { condition, .. } => condition.clone(),
            DependencySpec::Conditional(map) => map.values().next().cloned(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(untagged)]
pub enum EnvFileSpec {
    Single(String),
    Multiple(Vec<String>),
}

impl EnvFileSpec {
    pub fn paths(&self) -> Vec<&str> {
        match self {
            EnvFileSpec::Single(p) => vec![p.as_str()],
            EnvFileSpec::Multiple(ps) => ps.iter().map(|s| s.as_str()).collect(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct Config {
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default, alias = "services")]
    pub groups: HashMap<String, GroupConfig>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct GroupConfig {
    #[serde(alias = "command")]
    pub cmd: String,
    pub cwd: Option<String>,
    #[serde(default, alias = "depends_on")]
    pub depends: Vec<DependencySpec>,
    /// Environment variables set for this group's process. Also consulted when
    /// expanding `$VAR` in `cmd` and `cwd`. Takes precedence over `env_file`.
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// One or more `.env` files loaded relative to the config file directory.
    #[serde(default)]
    pub env_file: Option<EnvFileSpec>,
    #[serde(default)]
    pub healthcheck: Option<HealthCheckConfig>,
    #[serde(default)]
    pub restart_policy: Option<RestartPolicyConfig>,
    #[serde(default)]
    pub stop_grace_period_ms: Option<u64>,
}

/// Validates that a group name cannot escape the state/log directory.
pub fn validate_group_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("Group name must not be empty.".to_string());
    }
    if name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.contains("..")
    {
        return Err(format!(
            "Group '{}': invalid name (must not contain path separators or '..').",
            name
        ));
    }
    Ok(())
}

/// Parses a `.env` file into key/value pairs. Supports blank lines, `#` comments,
/// optional `export ` prefixes, and matching surrounding single/double quotes.
pub fn parse_env_file(content: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let line = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let val = val.trim();
        let unquoted = if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
            || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
        {
            &val[1..val.len() - 1]
        } else {
            val
        };
        map.insert(key.to_string(), unquoted.to_string());
    }
    map
}

fn resolve_env_file_path(raw: &str, config_dir: &Path) -> PathBuf {
    let expanded = shell::expand_tilde(raw);
    let p = PathBuf::from(expanded);
    if p.is_absolute() {
        p
    } else {
        config_dir.join(p)
    }
}

impl GroupConfig {
    pub fn depends_names(&self) -> Vec<String> {
        self.depends
            .iter()
            .map(|d| d.name())
            .filter(|n| !n.is_empty())
            .collect()
    }

    pub fn requires_healthy(&self, dep_name: &str) -> bool {
        self.depends.iter().any(|d| {
            d.name() == dep_name
                && d.condition()
                    .map(|cond| cond.eq_ignore_ascii_case("healthy"))
                    .unwrap_or(false)
        })
    }

    /// Merges `env_file` entries (in declaration order) with inline `env:`,
    /// giving inline `env:` highest precedence over `env_file` and process env.
    pub fn resolved_env(&self, config_dir: &Path) -> Result<HashMap<String, String>, Error> {
        let mut merged = HashMap::new();
        if let Some(ref spec) = self.env_file {
            for raw_path in spec.paths() {
                let full_path = resolve_env_file_path(raw_path, config_dir);
                let content = fs::read_to_string(&full_path).map_err(|e| {
                    Error::command(format!(
                        "Failed to read env_file '{}': {}",
                        full_path.display(),
                        e
                    ))
                })?;
                merged.extend(parse_env_file(&content));
            }
        }
        for (k, v) in &self.env {
            merged.insert(k.clone(), v.clone());
        }
        Ok(merged)
    }
}

impl Config {
    pub fn load<P: AsRef<Path>>(path: P) -> Result<Self, Error> {
        let path = path.as_ref();
        if !path.exists() {
            return Ok(Config {
                version: None,
                groups: HashMap::new(),
            });
        }
        let content = fs::read_to_string(path).map_err(|e| {
            Error::command(format!("Failed to load config '{}': {}", path.display(), e))
        })?;
        let config: Config = serde_yaml_ng::from_str(&content).map_err(|e| {
            Error::command(format!(
                "Failed to parse config '{}': {}",
                path.display(),
                e
            ))
        })?;
        Ok(config)
    }

    /// Validate the config and return a list of human-readable errors.
    #[cfg(test)]
    pub fn validate(&self) -> Vec<String> {
        self.validate_with_dir(None)
    }

    /// Validate the config, optionally verifying relative `env_file` paths
    /// against `config_dir`.
    pub fn validate_with_dir(&self, config_dir: Option<&Path>) -> Vec<String> {
        let mut errors = Vec::new();
        let mut names: Vec<&String> = self.groups.keys().collect();
        names.sort();

        for name in &names {
            let group = &self.groups[*name];
            if let Err(e) = validate_group_name(name) {
                errors.push(e);
            }

            // Check cmd is not empty
            if group.cmd.trim().is_empty() {
                errors.push(format!("Group '{}': 'cmd' must not be empty.", name));
            }

            let dep_names = group.depends_names();

            // Check all dependencies exist
            for dep in &dep_names {
                if !self.groups.contains_key(dep) {
                    errors.push(format!(
                        "Group '{}': dependency '{}' is not defined in config.",
                        name, dep
                    ));
                }
            }

            // Check for self-dependency
            if dep_names.contains(name) {
                errors.push(format!("Group '{}': depends on itself.", name));
            }

            // Validate restart policy condition
            if let Some(ref rp) = group.restart_policy {
                let cond = rp.condition.to_lowercase();
                if !matches!(cond.as_str(), "always" | "on_failure" | "never") {
                    errors.push(format!(
                        "Group '{}': invalid restart_policy.condition '{}' (expected 'always', 'on_failure', or 'never').",
                        name, rp.condition
                    ));
                }
            }

            // Validate healthcheck settings
            if let Some(ref hc) = group.healthcheck {
                let has_probe = hc.tcp.as_deref().is_some_and(|s| !s.trim().is_empty())
                    || hc.http.as_deref().is_some_and(|s| !s.trim().is_empty())
                    || hc.exec_cmd.as_deref().is_some_and(|s| !s.trim().is_empty());
                if !has_probe {
                    errors.push(format!(
                        "Group '{}': healthcheck must specify at least one of 'tcp', 'http', or 'exec_cmd'.",
                        name
                    ));
                }
                if hc.interval_ms == 0 {
                    errors.push(format!(
                        "Group '{}': healthcheck.interval_ms must be greater than 0.",
                        name
                    ));
                }
                if hc.timeout_ms == 0 {
                    errors.push(format!(
                        "Group '{}': healthcheck.timeout_ms must be greater than 0.",
                        name
                    ));
                }
            }

            // Validate env_file paths when config_dir is known
            if let (Some(dir), Some(spec)) = (config_dir, &group.env_file) {
                for raw in spec.paths() {
                    let resolved = resolve_env_file_path(raw, dir);
                    if !resolved.exists() {
                        errors.push(format!(
                            "Group '{}': env_file '{}' does not exist.",
                            name,
                            resolved.display()
                        ));
                    }
                }
            }
        }

        // Detect multi-node dependency cycles using 3-color DFS
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Color {
            White,
            Gray,
            Black,
        }
        let mut color: HashMap<&str, Color> =
            names.iter().map(|n| (n.as_str(), Color::White)).collect();
        let mut stack: Vec<&str> = Vec::new();
        let mut reported_cycles: HashSet<String> = HashSet::new();

        fn dfs<'a>(
            node: &'a str,
            cfg: &'a Config,
            color: &mut HashMap<&'a str, Color>,
            stack: &mut Vec<&'a str>,
            reported: &mut HashSet<String>,
            errors: &mut Vec<String>,
        ) {
            color.insert(node, Color::Gray);
            stack.push(node);

            if let Some(group) = cfg.groups.get(node) {
                for dep in group.depends_names() {
                    if dep == node {
                        continue; // already reported as self-dependency
                    }
                    let Some((dep_key, _)) = cfg.groups.get_key_value(&dep) else {
                        continue;
                    };
                    let dep_str = dep_key.as_str();
                    match color.get(dep_str).copied().unwrap_or(Color::White) {
                        Color::White => dfs(dep_str, cfg, color, stack, reported, errors),
                        Color::Gray => {
                            if let Some(pos) = stack.iter().position(|&n| n == dep_str) {
                                let mut cycle: Vec<&str> = stack[pos..].to_vec();
                                cycle.push(dep_str);
                                let key = cycle.join(" -> ");
                                if reported.insert(key.clone()) {
                                    errors.push(format!("Dependency cycle detected: {}", key));
                                }
                            }
                        }
                        Color::Black => {}
                    }
                }
            }

            stack.pop();
            color.insert(node, Color::Black);
        }

        for name in &names {
            if color.get(name.as_str()) == Some(&Color::White) {
                dfs(
                    name.as_str(),
                    self,
                    &mut color,
                    &mut stack,
                    &mut reported_cycles,
                    &mut errors,
                );
            }
        }

        errors
    }

    /// Order the given group names so that dependencies come before their
    /// dependents (dependency-first). Names absent from the config are treated
    /// as independent. If the dependency graph contains a cycle, the leftover
    /// names are appended at the end in their original order.
    pub fn topological_order(&self, names: &[String]) -> Vec<String> {
        use std::collections::{HashMap, HashSet, VecDeque};

        let present: HashSet<String> = names.iter().cloned().collect();
        let mut indegree: HashMap<String, usize> = names.iter().cloned().map(|n| (n, 0)).collect();
        let mut dependents: HashMap<String, Vec<String>> = HashMap::new();

        for name in names {
            if let Some(group) = self.groups.get(name) {
                for dep in group.depends_names() {
                    if present.contains(&dep) && dep != *name {
                        *indegree.get_mut(name).unwrap() += 1;
                        dependents.entry(dep).or_default().push(name.clone());
                    }
                }
            }
        }

        let mut sorted_ready: Vec<String> = indegree
            .iter()
            .filter(|(_, deg)| **deg == 0)
            .map(|(n, _)| n.clone())
            .collect();
        sorted_ready.sort();
        let mut ready: VecDeque<String> = sorted_ready.into();

        let mut order = Vec::new();
        while let Some(name) = ready.pop_front() {
            order.push(name.clone());
            if let Some(ds) = dependents.get(&name) {
                let mut next_ready = Vec::new();
                for d in ds {
                    let deg = indegree.get_mut(d).unwrap();
                    *deg -= 1;
                    if *deg == 0 {
                        next_ready.push(d.clone());
                    }
                }
                next_ready.sort();
                for n in next_ready {
                    ready.push_back(n);
                }
            }
        }

        for name in names {
            if !order.contains(name) {
                order.push(name.clone());
            }
        }
        order
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_config(groups: &[(&str, &str, &[&str])]) -> Config {
        let mut map = HashMap::new();
        for (name, cmd, depends) in groups {
            map.insert(
                name.to_string(),
                GroupConfig {
                    cmd: cmd.to_string(),
                    cwd: None,
                    depends: depends
                        .iter()
                        .map(|s| DependencySpec::Simple(s.to_string()))
                        .collect(),
                    env: HashMap::new(),
                    env_file: None,
                    healthcheck: None,
                    restart_policy: None,
                    stop_grace_period_ms: None,
                },
            );
        }
        Config {
            version: None,
            groups: map,
        }
    }

    #[test]
    fn valid_config_has_no_errors() {
        let cfg = make_config(&[
            ("db", "postgres -D ~/data", &[]),
            ("web", "npm run dev", &["db"]),
            ("api", "uvicorn main:app", &["db"]),
        ]);
        assert!(
            cfg.validate().is_empty(),
            "Expected no errors for a valid config"
        );
    }

    #[test]
    fn empty_cmd_is_an_error() {
        let cfg = make_config(&[("broken", "   ", &[])]);
        let errors = cfg.validate();
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("'cmd' must not be empty"));
    }

    #[test]
    fn missing_dependency_is_an_error() {
        let cfg = make_config(&[("web", "npm run dev", &["db"])]);
        let errors = cfg.validate();
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("dependency 'db' is not defined"));
    }

    #[test]
    fn self_dependency_is_an_error() {
        let cfg = make_config(&[("web", "npm run dev", &["web"])]);
        let errors = cfg.validate();
        let self_dep_err = errors.iter().any(|e| e.contains("depends on itself"));
        assert!(
            self_dep_err,
            "Expected self-dependency error, got: {:?}",
            errors
        );
    }

    #[test]
    fn multi_node_cycle_is_an_error() {
        let cfg = make_config(&[
            ("a", "echo a", &["b"]),
            ("b", "echo b", &["c"]),
            ("c", "echo c", &["a"]),
        ]);
        let errors = cfg.validate();
        assert!(
            errors.iter().any(|e| e.contains("Dependency cycle")),
            "Expected multi-node cycle error, got: {:?}",
            errors
        );
    }

    #[test]
    fn invalid_restart_policy_and_empty_healthcheck_are_errors() {
        let yaml = r#"
groups:
  bad_rp:
    cmd: "sleep 1"
    restart_policy:
      condition: sometimes
  bad_hc:
    cmd: "sleep 1"
    healthcheck:
      interval_ms: 0
      timeout_ms: 0
"#;
        let cfg: Config = serde_yaml_ng::from_str(yaml).unwrap();
        let errors = cfg.validate();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("restart_policy.condition"))
        );
        assert!(
            errors
                .iter()
                .any(|e| e.contains("healthcheck must specify"))
        );
        assert!(errors.iter().any(|e| e.contains("interval_ms")));
        assert!(errors.iter().any(|e| e.contains("timeout_ms")));
    }

    #[test]
    fn unsafe_group_name_is_rejected() {
        let cfg = make_config(&[("../escape", "echo hi", &[])]);
        let errors = cfg.validate();
        assert!(
            errors.iter().any(|e| e.contains("invalid name")),
            "Expected invalid name error, got: {:?}",
            errors
        );
    }

    #[test]
    fn multiple_errors_are_all_reported() {
        let cfg = make_config(&[
            ("broken_cmd", "", &[]),
            ("missing_dep", "some-cmd", &["nonexistent"]),
        ]);
        let errors = cfg.validate();
        assert!(
            errors.len() >= 2,
            "Expected at least 2 errors, got: {:?}",
            errors
        );
    }

    #[test]
    fn topological_order_puts_dependencies_first() {
        let cfg = make_config(&[
            ("db", "postgres", &[]),
            ("api", "uvicorn", &["db"]),
            ("web", "npm", &["api"]),
        ]);
        let names = vec!["web".into(), "api".into(), "db".into()];
        let order = cfg.topological_order(&names);
        let pos = |n: &str| order.iter().position(|x| x == n).unwrap();
        assert!(pos("db") < pos("api"), "order: {:?}", order);
        assert!(pos("api") < pos("web"), "order: {:?}", order);
    }

    #[test]
    fn topological_order_keeps_every_name() {
        let cfg = make_config(&[("db", "postgres", &[]), ("web", "npm", &["db"])]);
        let names = vec!["web".into(), "db".into(), "extra".into()];
        let mut order = cfg.topological_order(&names);
        order.sort();
        let mut expected = names.clone();
        expected.sort();
        assert_eq!(order, expected);
    }

    #[test]
    fn topological_order_survives_cycles() {
        let cfg = make_config(&[("a", "x", &["b"]), ("b", "y", &["a"])]);
        let names = vec!["a".into(), "b".into()];
        let mut order = cfg.topological_order(&names);
        order.sort();
        assert_eq!(order, names);
    }

    #[test]
    fn parses_both_dependency_syntaxes_and_env_file() {
        let yaml = r#"
version: "2"
services:
  database:
    command: "postgres -D /data"
    env_file: ".env"
    healthcheck:
      tcp: "127.0.0.1:5432"
      interval_ms: 100
      retries: 3
    restart_policy:
      condition: on_failure
      max_retries: 3
  api:
    command: "uvicorn app:main"
    env_file:
      - ".env.base"
      - ".env.local"
    depends_on:
      - database: healthy
  worker:
    command: "celery worker"
    depends:
      - name: database
        condition: healthy
      - api
"#;
        let cfg: Config = serde_yaml_ng::from_str(yaml).unwrap();
        assert_eq!(cfg.version.as_deref(), Some("2"));
        assert!(cfg.validate().is_empty());

        let api = &cfg.groups["api"];
        assert_eq!(api.depends_names(), vec!["database"]);
        assert!(api.requires_healthy("database"));

        let worker = &cfg.groups["worker"];
        assert_eq!(worker.depends_names(), vec!["database", "api"]);
        assert!(worker.requires_healthy("database"));
        assert!(!worker.requires_healthy("api"));
    }

    #[test]
    fn parse_env_file_handles_comments_exports_and_quotes() {
        let content = r#"
# comment line
FOO=bar
export BAZ="hello world"
SINGLE='quoted val'
EMPTY=
"#;
        let parsed = parse_env_file(content);
        assert_eq!(parsed.get("FOO").map(String::as_str), Some("bar"));
        assert_eq!(parsed.get("BAZ").map(String::as_str), Some("hello world"));
        assert_eq!(parsed.get("SINGLE").map(String::as_str), Some("quoted val"));
        assert_eq!(parsed.get("EMPTY").map(String::as_str), Some(""));
    }
}
