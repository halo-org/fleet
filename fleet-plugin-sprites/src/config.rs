use crate::{
    Sprites, WorkspaceId, WorkspacesError, WorkspacesErrorKind,
    bindings::{
        exports::fleet::providers::setup::{
            self, ProcessAccess, RegistryAccess, RequiredAccess, RoleAccess, SkillAccess,
        },
        fleet::providers::configuration,
    },
};
use percent_encoding::{AsciiSet, CONTROLS};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// The home directory on each sprite.
pub const HOME: &str = "/home/sprite";
const REPOSITORY: &AsciiSet = &CONTROLS.add(b'%').add(b'/');

/// The provider config.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    /// API key connections offered in addition to Sprites.
    #[serde(default)]
    pub connections: BTreeMap<String, ConnectionConfig>,
    /// The Sprites API version. Omit for Sprites 1.
    #[serde(default)]
    pub api_beta: Option<String>,
    /// Recover disconnected piped commands on Sprites 2.
    #[serde(default)]
    pub reattach_piped: bool,
}

/// An API key connection declared in the provider config.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectionConfig {
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sprite: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repos: Option<Repos>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, Variable>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_gib: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_gib: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_ms: Option<i64>,
}

/// The repositories checked out in a workspace.
#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged, expecting = "a git URL or a list of git URLs")]
pub enum Repos {
    /// One repository whose worktree is the workspace directory.
    One(String),
    /// Repositories whose worktrees are named subdirectories of the workspace directory.
    Many(Vec<String>),
}

/// The value of an environment variable.
#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged, expecting = "a string or a connection reference")]
pub enum Variable {
    /// A literal value.
    Value(String),
    /// The credential of a connection declared in the provider config.
    Credential(Credential),
}

/// A reference to the credential of a connection.
#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Credential {
    pub connection: String,
}

impl ProviderConfig {
    pub fn load() -> Result<Self, String> {
        Self::parse(&configuration::get())
    }

    fn parse(config: &str) -> Result<Self, String> {
        let config: Self =
            serde_json::from_str(config).map_err(|error| format!("invalid config: {error}"))?;
        if config.connections.contains_key(crate::sprites::CONNECTION) {
            return Err(format!(
                "invalid config: connection {} is built in",
                crate::sprites::CONNECTION,
            ));
        }
        if let Some(version) = &config.api_beta
            && (version.is_empty() || !version.bytes().all(|byte| byte.is_ascii_graphic()))
        {
            return Err("invalid config: api_beta must be a version such as 2026-12-01".into());
        }
        if config.reattach_piped && config.api_beta.as_deref() != Some("2026-12-01") {
            return Err("invalid config: reattach_piped requires api_beta 2026-12-01".into());
        }
        Ok(config)
    }
}

impl setup::Guest for Sprites {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn schema() -> String {
        schema().to_string()
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn requirements() -> Result<RequiredAccess, String> {
        requirements(&configuration::get())
    }
}

fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "connections": {
                "type": "object",
                "title": "Connections",
                "description": "More API key connections by name. Their keys can be passed to workspaces through env. The name sprites is reserved.",
                "propertyNames": { "not": { "const": crate::sprites::CONNECTION } },
                "additionalProperties": {
                    "type": "object",
                    "properties": {
                        "title": { "type": "string", "title": "Title" },
                        "description": { "type": ["string", "null"], "title": "Description" },
                    },
                    "required": ["title"],
                    "additionalProperties": false,
                },
            },
            "api_beta": {
                "type": "string",
                "title": "Beta API",
                "description": "Uses this Sprites beta API version, such as 2026-12-01 for Sprites 2.",
                "pattern": "^[!-~]+$",
            },
            "reattach_piped": {
                "type": "boolean",
                "title": "Reattach piped commands",
                "description": "Try to resume the same exec after a disconnect for piped commands without a timeout. Requires api_beta 2026-12-01.",
                "default": false,
            },
        },
        "additionalProperties": false,
    })
}

fn requirements(config: &str) -> Result<RequiredAccess, String> {
    let config = ProviderConfig::parse(config)?;
    Ok(RequiredAccess {
        blobs: false,
        databases: false,
        http: vec![format!("https://{}", crate::sprites::AUTHORITY)],
        websockets: if config.api_beta.is_some() {
            vec![format!("wss://{}", crate::sprites::AUTHORITY)]
        } else {
            Vec::new()
        },
        filesystem: Vec::new(),
        process: ProcessAccess::None,
        workers: false,
        credentials: true,
        workspace: false,
        workspaces: false,
        roles: RoleAccess::None,
        skills: SkillAccess::None,
        agents: false,
        agent_tasks: false,
        inspection: false,
        tool_calls: false,
        tool_access: false,
        registry: RegistryAccess::None,
    })
}

impl Config {
    pub fn parse(parameters: &str) -> Result<Self, WorkspacesError> {
        let config: Self = serde_json::from_str(parameters).map_err(|error| {
            crate::error(WorkspacesErrorKind::InvalidConfiguration, error.to_string())
        })?;
        if let Some(sprite) = &config.sprite
            && (sprite.is_empty()
                || !sprite
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'))
        {
            return Err(crate::error(
                WorkspacesErrorKind::InvalidConfiguration,
                "sprite names may only contain lowercase letters, digits and hyphens",
            ));
        }
        match &config.repos {
            None => {}
            Some(Repos::One(url)) => {
                if let "" | "." | ".." = url.as_str() {
                    return Err(crate::error(
                        WorkspacesErrorKind::InvalidConfiguration,
                        "repos must contain git URLs",
                    ));
                }
            }
            Some(Repos::Many(urls)) => {
                if urls.is_empty() {
                    return Err(crate::error(
                        WorkspacesErrorKind::InvalidConfiguration,
                        "repos must not be empty",
                    ));
                }
                let mut names = BTreeSet::new();
                for url in urls {
                    let name = crate::config::name(url);
                    if let "" | "." | ".." = name {
                        return Err(crate::error(
                            WorkspacesErrorKind::InvalidConfiguration,
                            format!("repos must end with a repository name: {url}"),
                        ));
                    }
                    if !names.insert(name) {
                        return Err(crate::error(
                            WorkspacesErrorKind::InvalidConfiguration,
                            format!("repos must have distinct names: {name}"),
                        ));
                    }
                }
            }
        }
        for (name, variable) in &config.env {
            if !crate::exec::valid_name(name) {
                return Err(crate::error(
                    WorkspacesErrorKind::InvalidConfiguration,
                    format!("env names must be shell variable names: {name}"),
                ));
            }
            if let Variable::Value(value) = variable
                && value.contains('\0')
            {
                return Err(crate::error(
                    WorkspacesErrorKind::InvalidConfiguration,
                    format!("env values must not contain null bytes: {name}"),
                ));
            }
        }
        let ranges = [
            (
                "cpus",
                config.cpus.is_none_or(|cpus| (1..=16).contains(&cpus)),
                "from 1 to 16",
            ),
            (
                "memory_gib",
                config
                    .memory_gib
                    .is_none_or(|memory| (1..=32).contains(&memory)),
                "from 1 to 32",
            ),
            (
                "disk_gib",
                config
                    .disk_gib
                    .is_none_or(|disk| (1..=1024).contains(&disk)),
                "from 1 to 1024",
            ),
            (
                "idle_timeout_ms",
                config
                    .idle_timeout_ms
                    .is_none_or(|timeout| (10_000..=86_400_000).contains(&timeout)),
                "from 10000 to 86400000",
            ),
        ];
        if let Some((name, _, range)) = ranges.into_iter().find(|(_, valid, _)| !valid) {
            return Err(crate::error(
                WorkspacesErrorKind::InvalidConfiguration,
                format!("{name} must be {range}"),
            ));
        }
        Ok(config)
    }

    /// Checks that env only refers to connections declared in the provider config.
    pub fn check(&self, provider: &ProviderConfig) -> Result<(), WorkspacesError> {
        for (name, variable) in &self.env {
            if let Variable::Credential(Credential { connection }) = variable
                && !provider.connections.contains_key(connection)
            {
                return Err(crate::error(
                    WorkspacesErrorKind::InvalidConfiguration,
                    format!("env {name} refers to undeclared connection {connection}"),
                ));
            }
        }
        if provider.api_beta.is_none() && !self.settings().is_empty() {
            return Err(crate::error(
                WorkspacesErrorKind::InvalidConfiguration,
                "cpus, memory_gib, disk_gib and idle_timeout_ms require api_beta in the provider config",
            ));
        }
        Ok(())
    }

    /// Returns the Sprites config applied when the sprite is created.
    pub fn settings(&self) -> Map<String, Value> {
        [
            ("max_cpus", self.cpus.map(Value::from)),
            ("max_ram_gb", self.memory_gib.map(Value::from)),
            ("max_disk_gb", self.disk_gib.map(Value::from)),
            ("idle_timeout_ms", self.idle_timeout_ms.map(Value::from)),
        ]
        .into_iter()
        .filter_map(|(name, value)| Some((name.to_owned(), value?)))
        .collect()
    }

    /// Returns the name of the sprite hosting a workspace ID.
    pub fn sprite(&self, id: &WorkspaceId) -> String {
        self.sprite
            .clone()
            .unwrap_or_else(|| format!("fleet-{}", crate::hex(id)))
    }

    /// Returns the workspace directory of a workspace ID.
    pub fn directory(&self, id: &WorkspaceId) -> String {
        if self.repos.is_some() {
            format!("{HOME}/worktrees/{}", crate::hex(id))
        } else {
            HOME.to_owned()
        }
    }

    /// Returns the repository URLs and worktree directories of a workspace ID.
    pub fn worktrees(&self, id: &WorkspaceId) -> Vec<(&str, String)> {
        let directory = self.directory(id);
        match &self.repos {
            None => Vec::new(),
            Some(Repos::One(url)) => vec![(url.as_str(), directory)],
            Some(Repos::Many(urls)) => urls
                .iter()
                .map(|url| {
                    (
                        url.as_str(),
                        format!("{directory}/{}", crate::config::name(url)),
                    )
                })
                .collect(),
        }
    }
}

/// Returns the last path segment of a repository URL without `.git`.
fn name(url: &str) -> &str {
    let path = url.trim_end_matches('/');
    let name = path.rsplit(['/', ':']).next().unwrap_or(path);
    name.strip_suffix(".git").unwrap_or(name)
}

/// Returns the bare clone directory of a repository URL.
pub fn repository(url: &str) -> String {
    format!(
        "{HOME}/repos/{}",
        percent_encoding::utf8_percent_encode(url, REPOSITORY),
    )
}

pub fn path(directory: &str, path: &str) -> Result<String, WorkspacesError> {
    if path.contains('\0') {
        return Err(crate::error(
            WorkspacesErrorKind::InvalidConfiguration,
            "path must not contain null bytes",
        ));
    }
    Ok(if path.starts_with('/') {
        path.to_owned()
    } else if path.is_empty() {
        directory.to_owned()
    } else {
        format!("{directory}/{path}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: WorkspaceId = WorkspaceId {
        high: 0x0123_4567_89ab_cdef,
        low: 1,
    };

    #[test]
    fn provider_config_declares_connections() {
        let config = ProviderConfig::parse("{}").unwrap();
        assert!(config.connections.is_empty());
        assert_eq!(config.api_beta, None);

        let parameters = json!({
            "connections": {
                "github": {
                    "title": "GitHub",
                },
                "npm": {
                    "title": "npm",
                    "description": "Publishes packages.",
                },
            },
        })
        .to_string();
        let config = ProviderConfig::parse(&parameters).unwrap();
        assert_eq!(
            config.connections,
            BTreeMap::from([
                (
                    "github".into(),
                    ConnectionConfig {
                        title: "GitHub".into(),
                        description: None,
                    },
                ),
                (
                    "npm".into(),
                    ConnectionConfig {
                        title: "npm".into(),
                        description: Some("Publishes packages.".into()),
                    },
                ),
            ]),
        );
    }

    #[test]
    fn provider_config_rejects_invalid_connections() {
        let sprites = json!({
            "connections": {
                "sprites": {
                    "title": "Sprites",
                },
            },
        });
        let untitled = json!({
            "connections": {
                "github": {},
            },
        });
        let unknown = json!({
            "connection": {},
        });

        for config in [sprites, untitled, unknown] {
            ProviderConfig::parse(&config.to_string()).unwrap_err();
        }
    }

    #[test]
    fn provider_config_selects_a_beta_api() {
        let config = ProviderConfig::parse(r#"{"api_beta": "2026-12-01"}"#).unwrap();
        assert_eq!(config.api_beta.as_deref(), Some("2026-12-01"));

        for version in [r#""""#, r#""2026-12-01 ""#, r#""a\nb""#, "1"] {
            let error =
                ProviderConfig::parse(&format!(r#"{{"api_beta": {version}}}"#)).unwrap_err();
            assert!(error.starts_with("invalid config:"), "{error}");
        }
    }

    #[test]
    fn reattachment_requires_the_documented_exec_version() {
        let config = ProviderConfig::parse(r#"{"api_beta":"2026-12-01"}"#).unwrap();
        assert!(!config.reattach_piped);
        let enabled =
            ProviderConfig::parse(r#"{"api_beta":"2026-12-01","reattach_piped":true}"#).unwrap();
        assert!(enabled.reattach_piped);
        for config in [
            r#"{"reattach_piped":true}"#,
            r#"{"api_beta":"other","reattach_piped":true}"#,
        ] {
            assert!(ProviderConfig::parse(config).is_err());
        }
    }

    #[test]
    fn schema_describes_the_provider_config() {
        let schema = schema();

        assert_eq!(schema["type"], "object");
        let connections = &schema["properties"]["connections"];
        assert_eq!(
            connections["additionalProperties"]["required"],
            json!(["title"])
        );
        assert_eq!(schema["properties"]["api_beta"]["type"], "string");
        assert_eq!(schema["properties"]["reattach_piped"]["default"], false);
        assert_eq!(schema["properties"].as_object().unwrap().len(), 3);
    }

    #[test]
    fn requirements_name_the_sprites_api_and_credentials() {
        let access = requirements(r#"{"connections": {"github": {"title": "GitHub"}}}"#).unwrap();
        assert_eq!(access.http, ["https://api.sprites.dev"]);
        assert!(access.credentials && !access.blobs);
        assert_eq!(access.websockets, [] as [String; 0]);

        let beta = requirements(r#"{"api_beta": "2026-12-01"}"#).unwrap();
        assert_eq!(beta.http, access.http);
        assert_eq!(beta.websockets, ["wss://api.sprites.dev"]);

        let error =
            requirements(r#"{"connections": {"sprites": {"title": "Sprites"}}}"#).unwrap_err();
        assert_eq!(error, "invalid config: connection sprites is built in");
    }

    #[test]
    fn parse_accepts_optional_fields() {
        let config = Config::parse("{}").unwrap();
        assert_eq!(
            config,
            Config {
                sprite: None,
                setup: None,
                repos: None,
                env: BTreeMap::new(),
                cpus: None,
                memory_gib: None,
                disk_gib: None,
                idle_timeout_ms: None,
            },
        );

        let parameters = json!({
            "sprite": "dev-1",
            "setup": "apt-get install -y ripgrep",
            "repos": "https://github.com/halo-org/fleet.git",
        })
        .to_string();
        let config = Config::parse(&parameters).unwrap();
        assert_eq!(config.sprite.as_deref(), Some("dev-1"));
        assert_eq!(config.setup.as_deref(), Some("apt-get install -y ripgrep"));
        assert_eq!(
            config.repos,
            Some(Repos::One("https://github.com/halo-org/fleet.git".into())),
        );

        let parameters = json!({
            "repos": ["https://github.com/halo-org/fleet.git", "git@github.com:a/b"],
        })
        .to_string();
        let config = Config::parse(&parameters).unwrap();
        assert_eq!(
            config.repos,
            Some(Repos::Many(vec![
                "https://github.com/halo-org/fleet.git".into(),
                "git@github.com:a/b".into(),
            ])),
        );

        let parameters = json!({
            "env": {
                "GH_TOKEN": {"connection": "github"},
                "_NAME": "'$(a\nb)\"",
            },
        })
        .to_string();
        let config = Config::parse(&parameters).unwrap();
        assert_eq!(
            config.env,
            BTreeMap::from([
                (
                    "GH_TOKEN".into(),
                    Variable::Credential(Credential {
                        connection: "github".into(),
                    }),
                ),
                ("_NAME".into(), Variable::Value("'$(a\nb)\"".into())),
            ]),
        );
    }

    #[test]
    fn config_stores_connection_references() {
        let parameters = json!({
            "env": {
                "GH_TOKEN": {"connection": "github"},
                "NAME": "value",
            },
        });
        let config = Config::parse(&parameters.to_string()).unwrap();

        let stored = serde_json::to_string_pretty(&config).unwrap();

        assert_eq!(
            stored,
            r#"{
  "env": {
    "GH_TOKEN": {
      "connection": "github"
    },
    "NAME": "value"
  }
}"#,
        );
        assert_eq!(Config::parse(&stored).unwrap(), config);
    }

    #[test]
    fn check_rejects_undeclared_connections() {
        let provider =
            ProviderConfig::parse(r#"{"connections": {"github": {"title": "GitHub"}}}"#).unwrap();
        let declared = Config::parse(r#"{"env": {"GH_TOKEN": {"connection": "github"}}}"#).unwrap();
        let undeclared = Config::parse(r#"{"env": {"TOKEN": {"connection": "gitlab"}}}"#).unwrap();

        declared.check(&provider).unwrap();
        let error = undeclared.check(&provider).unwrap_err();

        assert!(matches!(
            error.kind,
            WorkspacesErrorKind::InvalidConfiguration
        ));
        assert_eq!(
            error.message,
            "env TOKEN refers to undeclared connection gitlab"
        );
    }

    #[test]
    fn parse_rejects_invalid_fields() {
        let unknown = json!({
            "cwd": "/project",
        });
        let sprite = json!({
            "sprite": "Dev/1",
        });
        let repo = json!({
            "repo": "https://github.com/halo-org/fleet.git",
        });
        let dots = json!({
            "repos": "..",
        });
        let empty = json!({
            "repos": [],
        });
        let unnamed = json!({
            "repos": ["https://github.com/a/.git"],
        });
        let duplicate = json!({
            "repos": ["https://github.com/a/fleet.git", "https://github.com/b/fleet"],
        });
        let name = json!({
            "env": {"GIT-TOKEN": "a"},
        });
        let digit = json!({
            "env": {"1TOKEN": "a"},
        });
        let nul = json!({
            "env": {"TOKEN": "a\0"},
        });
        let number = json!({
            "env": {"TOKEN": 1},
        });
        let reference = json!({
            "env": {"TOKEN": {"connection": "github", "field": "token"}},
        });

        for parameters in [
            unknown, sprite, repo, dots, empty, unnamed, duplicate, name, digit, nul, number,
            reference,
        ] {
            let error = Config::parse(&parameters.to_string()).unwrap_err();

            assert!(matches!(
                error.kind,
                WorkspacesErrorKind::InvalidConfiguration
            ));
        }
    }

    #[test]
    fn settings_configure_new_sprites() {
        let parameters = json!({
            "cpus": 2,
            "memory_gib": 4,
            "disk_gib": 20,
            "idle_timeout_ms": 600_000,
        });
        let config = Config::parse(&parameters.to_string()).unwrap();

        let settings = serde_json::to_string_pretty(&config.settings()).unwrap();

        assert_eq!(
            settings,
            r#"{
  "idle_timeout_ms": 600000,
  "max_cpus": 2,
  "max_disk_gb": 20,
  "max_ram_gb": 4
}"#,
        );
        assert!(Config::parse("{}").unwrap().settings().is_empty());
    }

    #[test]
    fn parse_rejects_settings_out_of_range() {
        let cases = [
            (json!({"cpus": -1}), "cpus must be from 1 to 16"),
            (json!({"cpus": 17}), "cpus must be from 1 to 16"),
            (json!({"memory_gib": 0}), "memory_gib must be from 1 to 32"),
            (json!({"memory_gib": 33}), "memory_gib must be from 1 to 32"),
            (json!({"disk_gib": 1025}), "disk_gib must be from 1 to 1024"),
            (
                json!({"idle_timeout_ms": 9999}),
                "idle_timeout_ms must be from 10000 to 86400000",
            ),
        ];

        for (parameters, message) in cases {
            let error = Config::parse(&parameters.to_string()).unwrap_err();

            assert!(matches!(
                error.kind,
                WorkspacesErrorKind::InvalidConfiguration
            ));
            assert_eq!(error.message, message);
        }
        Config::parse(
            r#"{"cpus": 16, "memory_gib": 32, "disk_gib": 1, "idle_timeout_ms": 86400000}"#,
        )
        .unwrap();
    }

    #[test]
    fn check_rejects_settings_without_a_beta_api() {
        let stable = ProviderConfig::parse("{}").unwrap();
        let beta = ProviderConfig::parse(r#"{"api_beta": "2026-12-01"}"#).unwrap();
        let config = Config::parse(r#"{"cpus": 4}"#).unwrap();

        config.check(&beta).unwrap();
        let error = config.check(&stable).unwrap_err();

        assert!(matches!(
            error.kind,
            WorkspacesErrorKind::InvalidConfiguration
        ));
        assert_eq!(
            error.message,
            "cpus, memory_gib, disk_gib and idle_timeout_ms require api_beta in the provider config",
        );
    }

    #[test]
    fn sprite_defaults_to_one_per_workspace_id() {
        let config = Config::parse("{}").unwrap();
        assert_eq!(config.sprite(&ID), "fleet-0123456789abcdef0000000000000001");

        let config = Config::parse(r#"{"sprite": "dev"}"#).unwrap();
        assert_eq!(config.sprite(&ID), "dev");
    }

    #[test]
    fn directory_is_the_worktree_of_one_repo() {
        let config = Config::parse("{}").unwrap();
        assert_eq!(config.directory(&ID), "/home/sprite");
        assert_eq!(config.worktrees(&ID), []);

        let config = Config::parse(r#"{"repos": "https://github.com/halo-org/fleet"}"#).unwrap();
        assert_eq!(
            config.directory(&ID),
            "/home/sprite/worktrees/0123456789abcdef0000000000000001",
        );
        assert_eq!(
            config.worktrees(&ID),
            [(
                "https://github.com/halo-org/fleet",
                "/home/sprite/worktrees/0123456789abcdef0000000000000001".to_owned(),
            )],
        );
    }

    #[test]
    fn directory_contains_a_worktree_of_each_listed_repo() {
        let parameters = json!({
            "repos": ["https://github.com/halo-org/fleet.git", "git@github.com:halo-org/fleet-web/"],
        })
        .to_string();
        let config = Config::parse(&parameters).unwrap();

        assert_eq!(
            config.directory(&ID),
            "/home/sprite/worktrees/0123456789abcdef0000000000000001",
        );
        assert_eq!(
            config.worktrees(&ID),
            [
                (
                    "https://github.com/halo-org/fleet.git",
                    "/home/sprite/worktrees/0123456789abcdef0000000000000001/fleet".to_owned(),
                ),
                (
                    "git@github.com:halo-org/fleet-web/",
                    "/home/sprite/worktrees/0123456789abcdef0000000000000001/fleet-web".to_owned(),
                ),
            ],
        );
    }

    #[test]
    fn repository_encodes_the_url_in_one_directory() {
        assert_eq!(
            repository("https://github.com/halo-org/fleet.git"),
            "/home/sprite/repos/https:%2F%2Fgithub.com%2Fhalo-org%2Ffleet.git",
        );
        assert_eq!(
            repository("git@github.com:a/b%2F"),
            "/home/sprite/repos/git@github.com:a%2Fb%252F",
        );
    }

    #[test]
    fn path_joins_relative_paths_to_the_directory() {
        assert_eq!(path("/home/sprite", "").unwrap(), "/home/sprite");
        assert_eq!(
            path("/home/sprite", "src/main.rs").unwrap(),
            "/home/sprite/src/main.rs",
        );
        assert_eq!(
            path("/home/sprite", "../file").unwrap(),
            "/home/sprite/../file"
        );
        assert_eq!(path("/home/sprite", "/etc/hosts").unwrap(), "/etc/hosts");
    }

    #[test]
    fn path_rejects_null_bytes() {
        let error = path("/home/sprite", "file\0").unwrap_err();

        assert!(matches!(
            error.kind,
            WorkspacesErrorKind::InvalidConfiguration
        ));
    }
}
