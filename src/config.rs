use crate::error::{AppError, Result};
use crate::history::provider::RootEnvironment;
use crate::search::mode::SearchMode;
use crossterm::event::{KeyCode, KeyModifiers};
use serde::Deserialize;
use serde::de::IgnoredAny;
use std::fs;
use std::path::{Path, PathBuf};

/// Defines the structure of the config.toml file.
/// Using `Option` allows distinguishing between a value being unset
/// vs. explicitly set to `false`.
#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct ConfigFile {
    /// Deprecated: global is now the default. Use `--local` flag or Tab toggle instead.
    /// Kept for backwards compatibility with existing config files.
    #[allow(dead_code)]
    pub global: Option<bool>,
    pub display: Option<DisplayConfig>,
    pub resume: Option<ResumeConfig>,
    pub keys: Option<KeysConfig>,
    pub tui: Option<TuiConfig>,
    pub search: Option<SearchConfig>,
    pub agent: Option<AgentConfig>,
    pub semantic: Option<SemanticConfig>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct SearchConfig {
    pub mode: Option<SearchMode>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct SemanticConfig {
    /// `0` turns indexing off. Unset means
    /// `DEFAULT_INTERACTIVE_EMBEDDING_SECONDS`.
    pub interactive_embedding_seconds: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum AgentScopeConfig {
    Global,
    Local,
}

#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    pub scope: Option<AgentScopeConfig>,
    pub mode: Option<SearchMode>,
    #[serde(default, deserialize_with = "deserialize_nonzero_option")]
    pub output_chars: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_nonzero_option")]
    pub top: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_nonzero_option")]
    pub within_top: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_nonzero_option")]
    pub hits_per_conversation: Option<usize>,
    #[serde(default)]
    pub exclude_projects: Vec<String>,
    /// `false` keeps the session `agent search` or `agent sessions` was
    /// launched from in its output. Unset means `true`.
    pub exclude_current_session: Option<bool>,
    pub tools: Option<bool>,
    pub tool_results: Option<bool>,
    pub thinking: Option<bool>,
    pub subagents: Option<bool>,
}

fn deserialize_nonzero_option<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<usize>::deserialize(deserializer)?;
    if value == Some(0) {
        return Err(serde::de::Error::custom("value must be greater than zero"));
    }
    Ok(value)
}

#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct TuiConfig {
    #[serde(default)]
    pub exclude_projects: Vec<String>,
    pub semantic_search: Option<bool>,
}

#[cfg(test)]
mod tests {
    #[test]
    fn pre_rename_config_is_copied_once_and_left_in_place() {
        let config_root = tempfile::tempdir().unwrap();
        let pre_rename_dir = config_root.path().join("claude-history");
        std::fs::create_dir_all(&pre_rename_dir).unwrap();
        std::fs::write(
            pre_rename_dir.join("config.toml"),
            "[display]
last = false
",
        )
        .unwrap();

        let copied_to = super::copy_pre_rename_config_in(config_root.path()).unwrap();

        let current = config_root.path().join("rearview").join("config.toml");
        assert_eq!(copied_to, Some(current.clone()));
        assert_eq!(
            std::fs::read_to_string(&current).unwrap(),
            "[display]
last = false
"
        );
        assert!(
            pre_rename_dir.join("config.toml").exists(),
            "upstream's claude-history may still read the original"
        );

        std::fs::write(
            &current,
            "[display]
last = true
",
        )
        .unwrap();
        assert_eq!(
            super::copy_pre_rename_config_in(config_root.path()).unwrap(),
            None
        );
        assert_eq!(
            std::fs::read_to_string(&current).unwrap(),
            "[display]
last = true
",
            "an existing rearview config is never overwritten"
        );
    }

    #[test]
    fn nothing_is_copied_without_pre_rename_config() {
        let config_root = tempfile::tempdir().unwrap();

        assert_eq!(
            super::copy_pre_rename_config_in(config_root.path()).unwrap(),
            None
        );
        assert!(!config_root.path().join("rearview").exists());
    }

    #[test]
    fn failed_copy_names_both_files() {
        let config_root = tempfile::tempdir().unwrap();
        let pre_rename_dir = config_root.path().join("claude-history");
        std::fs::create_dir_all(&pre_rename_dir).unwrap();
        std::fs::write(pre_rename_dir.join("config.toml"), "").unwrap();
        // A file where the rearview config directory must go makes the copy fail.
        std::fs::write(config_root.path().join("rearview"), "").unwrap();

        let error = super::copy_pre_rename_config_in(config_root.path())
            .unwrap_err()
            .to_string();

        assert!(error.contains("claude-history"), "{error}");
        assert!(error.contains("rearview"), "{error}");
    }

    use super::*;

    #[test]
    fn config_without_tui_defaults_to_no_excluded_projects() {
        let config: ConfigFile = toml::from_str("").unwrap();
        assert!(config.tui.unwrap_or_default().exclude_projects.is_empty());
    }

    #[test]
    fn empty_tui_table_defaults_to_no_excluded_projects() {
        let config: ConfigFile = toml::from_str("[tui]\n").unwrap();
        assert!(config.tui.unwrap_or_default().exclude_projects.is_empty());
    }

    #[test]
    fn tui_exclude_projects_preserves_exact_strings() {
        let config: ConfigFile = toml::from_str(
            r#"
[tui]
exclude_projects = ["Hidden", "hidden", " spaced "]
"#,
        )
        .unwrap();

        assert_eq!(
            config.tui.unwrap().exclude_projects,
            vec!["Hidden", "hidden", " spaced "]
        );
    }

    #[test]
    fn tui_semantic_search_parses_default_mode() {
        let config: ConfigFile = toml::from_str(
            r#"
[tui]
semantic_search = true
"#,
        )
        .unwrap();

        assert_eq!(config.tui.unwrap().semantic_search, Some(true));
    }

    #[test]
    fn search_mode_parses_hybrid_mode() {
        let config: ConfigFile = toml::from_str(
            r#"
[search]
mode = "hybrid"
"#,
        )
        .unwrap();

        assert_eq!(config.search.unwrap().mode, Some(SearchMode::Hybrid));
    }

    #[test]
    fn search_mode_rejects_unknown_mode() {
        let err = toml::from_str::<ConfigFile>(
            r#"
[search]
mode = "vector"
"#,
        )
        .expect_err("unknown search mode should fail");

        assert!(err.to_string().contains("unknown variant"));
    }

    #[test]
    fn agent_settings_parse_independently_from_tui() {
        let config: ConfigFile = toml::from_str(
            r#"
[search]
mode = "lexical"

[tui]
semantic_search = true
exclude_projects = ["tui-only"]

[agent]
scope = "local"
mode = "hybrid"
output_chars = 9000
top = 12
within_top = 24
hits_per_conversation = 3
exclude_projects = ["agent-only"]
exclude_current_session = false
tools = true
tool_results = true
thinking = true
subagents = true
"#,
        )
        .unwrap();

        let agent = config.agent.unwrap();
        assert_eq!(agent.scope, Some(AgentScopeConfig::Local));
        assert_eq!(agent.mode, Some(SearchMode::Hybrid));
        assert_eq!(agent.output_chars, Some(9000));
        assert_eq!(agent.top, Some(12));
        assert_eq!(agent.within_top, Some(24));
        assert_eq!(agent.hits_per_conversation, Some(3));
        assert_eq!(agent.exclude_projects, vec!["agent-only"]);
        assert_eq!(agent.exclude_current_session, Some(false));
        assert_eq!(agent.tools, Some(true));
        assert_eq!(agent.tool_results, Some(true));
        assert_eq!(agent.thinking, Some(true));
        assert_eq!(agent.subagents, Some(true));
    }

    #[test]
    fn semantic_interactive_embedding_seconds_accepts_zero() {
        let config: ConfigFile =
            toml::from_str("[semantic]\ninteractive_embedding_seconds = 0\n").unwrap();

        assert_eq!(
            config.semantic.unwrap().interactive_embedding_seconds,
            Some(0)
        );
    }

    #[test]
    fn agent_counts_reject_zero() {
        let error = toml::from_str::<ConfigFile>("[agent]\noutput_chars = 0\n")
            .expect_err("zero output budget should fail");

        assert!(error.to_string().contains("greater than zero"));
    }

    #[test]
    fn parses_function_key_binding() {
        let binding = parse_key_binding("f2").unwrap();
        assert_eq!(binding.code, KeyCode::F(2));
        assert_eq!(binding.modifiers, KeyModifiers::NONE);
        assert_eq!(binding.short_label(), "F2");
        assert_eq!(binding.help_label(), "F2");
    }

    #[test]
    fn applies_rename_key_config() {
        let keys = KeyBindings::from_config(Some(KeysConfig {
            rename: Some(parse_key_binding("alt+r").unwrap()),
            ..Default::default()
        }));

        assert!(keys.rename.matches(KeyCode::Char('r'), KeyModifiers::ALT));
    }

    #[test]
    fn config_setting_menu_keys_loads_and_keeps_its_rename_key() {
        let config: ConfigFile = toml::from_str(
            "[keys]\nresume = \"ctrl+r\"\nfork = \"ctrl+f\"\ndelete = \"ctrl+x\"\nrename = \"alt+r\"\n",
        )
        .unwrap();

        let keys = KeyBindings::from_config(config.keys);

        assert!(keys.rename.matches(KeyCode::Char('r'), KeyModifiers::ALT));
    }
}

#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct DisplayConfig {
    pub no_tools: Option<bool>,
    pub last: Option<bool>,
    /// Deprecated: timestamps now always use hybrid relative/absolute format.
    /// Kept for backwards compatibility with existing config files.
    #[allow(dead_code)]
    pub relative_time: Option<bool>,
    pub show_thinking: Option<bool>,
    pub plain: Option<bool>,
    pub pager: Option<bool>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct ResumeConfig {
    pub default_args: Option<Vec<String>>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct KeysConfig {
    pub rename: Option<KeyBinding>,
    /// Settings from earlier versions, ignored: resume, fork and delete are in
    /// the `Ctrl+X` actions menu, which has no key settings. They stay
    /// declared because `deny_unknown_fields` would reject a config that sets
    /// them.
    #[allow(dead_code)]
    resume: Option<IgnoredAny>,
    #[allow(dead_code)]
    fork: Option<IgnoredAny>,
    #[allow(dead_code)]
    delete: Option<IgnoredAny>,
}

#[derive(Debug, Clone, Copy)]
pub struct KeyBinding {
    pub code: KeyCode,
    pub modifiers: KeyModifiers,
}

impl KeyBinding {
    pub fn matches(&self, code: KeyCode, modifiers: KeyModifiers) -> bool {
        self.code == code && self.modifiers == modifiers
    }

    /// Format for status bar display (e.g. "^F", "M-F", "F2")
    pub fn short_label(&self) -> String {
        self.format_label("^", "M-")
    }

    /// Format for help overlay (e.g. "Ctrl+F", "Alt+F", "F2")
    pub fn help_label(&self) -> String {
        self.format_label("Ctrl+", "Alt+")
    }

    fn format_label(&self, ctrl_prefix: &str, alt_prefix: &str) -> String {
        let prefix = if self.modifiers.contains(KeyModifiers::CONTROL) {
            ctrl_prefix
        } else if self.modifiers.contains(KeyModifiers::ALT) {
            alt_prefix
        } else {
            ""
        };
        match self.code {
            KeyCode::Char(c) => format!("{}{}", prefix, c.to_ascii_uppercase()),
            KeyCode::F(n) if self.modifiers.is_empty() => format!("F{}", n),
            _ => String::new(),
        }
    }
}

impl<'de> Deserialize<'de> for KeyBinding {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        parse_key_binding(&s).map_err(serde::de::Error::custom)
    }
}

fn parse_key_code(key: &str) -> std::result::Result<KeyCode, String> {
    match key.to_lowercase().as_str() {
        k if k.len() == 1 => Ok(KeyCode::Char(k.chars().next().unwrap())),
        k if k.starts_with('f') => {
            let number = k[1..]
                .parse::<u8>()
                .map_err(|_| format!("Unknown key: {key}"))?;
            if (1..=12).contains(&number) {
                Ok(KeyCode::F(number))
            } else {
                Err(format!("Unknown key: {key}"))
            }
        }
        _ => Err(format!("Unknown key: {key}")),
    }
}

fn parse_key_binding(s: &str) -> std::result::Result<KeyBinding, String> {
    let parts: Vec<&str> = s.split('+').map(str::trim).collect();
    match parts.as_slice() {
        [modifier, key] => {
            let modifiers = match modifier.to_lowercase().as_str() {
                "ctrl" | "control" => KeyModifiers::CONTROL,
                "alt" | "meta" => KeyModifiers::ALT,
                _ => return Err(format!("Unknown modifier: {modifier}")),
            };
            let code = parse_key_code(key)?;
            if matches!(code, KeyCode::F(_)) {
                return Err(format!("Function keys do not support modifiers: {s}"));
            }
            Ok(KeyBinding { code, modifiers })
        }
        [key] => {
            let code = parse_key_code(key)?;
            Ok(KeyBinding {
                code,
                modifiers: KeyModifiers::NONE,
            })
        }
        _ => Err(format!("Invalid key binding: {s}")),
    }
}

/// Resolved keybindings with defaults applied
#[derive(Debug, Clone, Copy)]
pub struct KeyBindings {
    pub rename: KeyBinding,
}

impl Default for KeyBindings {
    fn default() -> Self {
        Self {
            rename: KeyBinding {
                code: KeyCode::F(2),
                modifiers: KeyModifiers::NONE,
            },
        }
    }
}

impl KeyBindings {
    pub fn from_config(config: Option<KeysConfig>) -> Self {
        let defaults = Self::default();
        match config {
            None => defaults,
            Some(cfg) => Self {
                rename: cfg.rename.unwrap_or(defaults.rename),
            },
        }
    }
}

const CONFIG_DIR: &str = crate::APP_NAME;
const PRE_RENAME_CONFIG_DIR: &str = "claude-history";

/// Returns the path to the configuration file: ~/.config/rearview/config.toml
/// This path is used for all platforms.
fn get_config_path(environment: &RootEnvironment) -> Option<PathBuf> {
    Some(
        config_root(environment)?
            .join(CONFIG_DIR)
            .join("config.toml"),
    )
}

fn config_root(environment: &RootEnvironment) -> Option<PathBuf> {
    environment.home().map(|home| home.join(".config"))
}

/// Copies a `~/.config/claude-history/config.toml` written before the rename
/// to the rearview location, once: nothing happens when a rearview config
/// exists or no pre-rename one does. The pre-rename file is left in place for
/// an upstream `claude-history` that may still read it. A failed copy is an
/// error rather than a silent start with defaults.
pub fn migrate_pre_rename_config(environment: &RootEnvironment) -> Result<()> {
    let Some(config_root) = config_root(environment) else {
        return Ok(());
    };
    if let Some(copied_to) = copy_pre_rename_config_in(&config_root)? {
        eprintln!(
            "Copied ~/.config/{PRE_RENAME_CONFIG_DIR}/config.toml to {}",
            copied_to.display()
        );
    }
    Ok(())
}

fn copy_pre_rename_config_in(config_root: &Path) -> Result<Option<PathBuf>> {
    let current = config_root.join(CONFIG_DIR).join("config.toml");
    let pre_rename = config_root.join(PRE_RENAME_CONFIG_DIR).join("config.toml");
    if current.exists() || !pre_rename.exists() {
        return Ok(None);
    }
    fs::create_dir_all(config_root.join(CONFIG_DIR))
        .and_then(|()| fs::copy(&pre_rename, &current))
        .map_err(|e| {
            AppError::ConfigError(format!(
                "Failed to copy config file from '{}' to '{}': {}",
                pre_rename.display(),
                current.display(),
                e
            ))
        })?;
    Ok(Some(current))
}

/// Loads the configuration from the config file under `environment`'s home
/// directory.
///
/// Returns a default `ConfigFile` if the file or home directory doesn't exist.
/// Returns an error if the file exists but cannot be read or parsed.
pub fn load_config(environment: &RootEnvironment) -> Result<ConfigFile> {
    let config_path = match get_config_path(environment) {
        Some(path) => path,
        None => return Ok(ConfigFile::default()), // No home dir, so no config.
    };

    if !config_path.exists() {
        return Ok(ConfigFile::default()); // Config is optional.
    }

    let content = fs::read_to_string(&config_path).map_err(|e| {
        AppError::ConfigError(format!(
            "Failed to read config file at '{}': {}",
            config_path.display(),
            e
        ))
    })?;

    toml::from_str(&content).map_err(|e| {
        AppError::ConfigError(format!(
            "Failed to parse config file at '{}': {}",
            config_path.display(),
            e
        ))
    })
}
