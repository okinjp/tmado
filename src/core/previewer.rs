use crate::core::ssh::shell_quote;
use crate::core::BackendKind;
use anyhow::{bail, Result};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub const DEFAULT_MAX_INPUT_BYTES: u64 = 16 * 1024 * 1024;
pub const DEFAULT_MAX_TEXT_BYTES: u64 = 256 * 1024;
pub const DEFAULT_MAX_TEXT_LINES: usize = 2000;
pub const DEFAULT_MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024;
pub const DEFAULT_TIMEOUT_MS: u64 = 5000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AutoLoadMode {
    #[default]
    None,
    Local,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PreviewerAutoLoad {
    #[default]
    Inherit,
    None,
    Local,
    All,
}

impl Serialize for PreviewerAutoLoad {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let value = match self {
            PreviewerAutoLoad::Inherit => "inherit",
            PreviewerAutoLoad::None => "none",
            PreviewerAutoLoad::Local => "local",
            PreviewerAutoLoad::All => "all",
        };
        serializer.serialize_str(value)
    }
}

impl<'de> Deserialize<'de> for PreviewerAutoLoad {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        match value.trim().to_ascii_lowercase().as_str() {
            "inherit" => Ok(PreviewerAutoLoad::Inherit),
            "none" => Ok(PreviewerAutoLoad::None),
            "local" => Ok(PreviewerAutoLoad::Local),
            "all" => Ok(PreviewerAutoLoad::All),
            other => Err(serde::de::Error::custom(format!(
                "invalid previewer auto_load '{}'; expected inherit, none, local, or all",
                other
            ))),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PreviewerOutput {
    #[default]
    Text,
    Image,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PreviewerTextFormat {
    #[default]
    Plain,
    Ansi,
}

fn default_previewer_input() -> String {
    "path".to_string()
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExternalPreviewConfig {
    #[serde(default)]
    pub allow_project_previewers: bool,
    #[serde(default)]
    pub auto_load: AutoLoadMode,
    #[serde(default = "default_max_input_bytes")]
    pub max_input_bytes: u64,
    #[serde(default = "default_max_text_bytes")]
    pub max_text_bytes: u64,
    #[serde(default = "default_max_text_lines")]
    pub max_text_lines: usize,
    #[serde(default = "default_max_image_bytes")]
    pub max_image_bytes: u64,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_max_input_bytes() -> u64 {
    DEFAULT_MAX_INPUT_BYTES
}
fn default_max_text_bytes() -> u64 {
    DEFAULT_MAX_TEXT_BYTES
}
fn default_max_text_lines() -> usize {
    DEFAULT_MAX_TEXT_LINES
}
fn default_max_image_bytes() -> u64 {
    DEFAULT_MAX_IMAGE_BYTES
}
fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

impl Default for ExternalPreviewConfig {
    fn default() -> Self {
        Self {
            allow_project_previewers: false,
            auto_load: AutoLoadMode::None,
            max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
            max_text_bytes: DEFAULT_MAX_TEXT_BYTES,
            max_text_lines: DEFAULT_MAX_TEXT_LINES,
            max_image_bytes: DEFAULT_MAX_IMAGE_BYTES,
            timeout_ms: DEFAULT_TIMEOUT_MS,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PreviewerConfig {
    #[serde(default)]
    pub name: String,
    #[serde(rename = "match", default)]
    pub match_patterns: Vec<String>,
    #[serde(default)]
    pub backends: Vec<String>,
    #[serde(default = "default_previewer_input")]
    pub input: String,
    #[serde(default)]
    pub output: PreviewerOutput,
    #[serde(default)]
    pub text_format: PreviewerTextFormat,
    #[serde(default)]
    pub syntax: Option<String>,
    #[serde(default)]
    pub auto_load: PreviewerAutoLoad,
    #[serde(default)]
    pub max_input_bytes: Option<u64>,
    #[serde(default)]
    pub max_text_bytes: Option<u64>,
    #[serde(default)]
    pub max_text_lines: Option<usize>,
    #[serde(default)]
    pub max_image_bytes: Option<u64>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub command: String,
}

impl Default for PreviewerConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            match_patterns: Vec::new(),
            backends: Vec::new(),
            input: default_previewer_input(),
            output: PreviewerOutput::Text,
            text_format: PreviewerTextFormat::Plain,
            syntax: None,
            auto_load: PreviewerAutoLoad::Inherit,
            max_input_bytes: None,
            max_text_bytes: None,
            max_text_lines: None,
            max_image_bytes: None,
            timeout_ms: None,
            command: String::new(),
        }
    }
}

impl PreviewerConfig {
    pub fn normalized_match_patterns(&self) -> Vec<String> {
        let mut patterns: Vec<String> = self
            .match_patterns
            .iter()
            .map(|pattern| pattern.trim().to_string())
            .filter(|pattern| !pattern.is_empty())
            .collect();
        patterns.sort();
        patterns.dedup();
        patterns
    }

    pub fn validation_error(&self) -> Option<String> {
        if self.name.trim().is_empty() {
            return Some("previewer name is empty".to_string());
        }
        if self.normalized_match_patterns().is_empty() {
            return Some(format!("previewer '{}' has an empty match list", self.name));
        }
        if self.input.trim() != "path" {
            return Some(format!(
                "previewer '{}' has unsupported input '{}' (only 'path' is supported)",
                self.name, self.input
            ));
        }
        for backend in &self.backends {
            if BackendKind::parse(backend).is_none() {
                return Some(format!(
                    "previewer '{}' has unknown backend '{}'",
                    self.name, backend
                ));
            }
        }
        if self.command.trim().is_empty() {
            return Some(format!("previewer '{}' has an empty command", self.name));
        }
        if let Err(error) = validate_previewer_template(&self.command) {
            return Some(format!("previewer '{}': {}", self.name, error));
        }
        None
    }

    pub fn effective_max_input_bytes(&self, base: &ExternalPreviewConfig) -> u64 {
        self.max_input_bytes.unwrap_or(base.max_input_bytes)
    }
    pub fn effective_max_text_bytes(&self, base: &ExternalPreviewConfig) -> u64 {
        self.max_text_bytes.unwrap_or(base.max_text_bytes)
    }
    pub fn effective_max_text_lines(&self, base: &ExternalPreviewConfig) -> usize {
        self.max_text_lines.unwrap_or(base.max_text_lines)
    }
    pub fn effective_max_image_bytes(&self, base: &ExternalPreviewConfig) -> u64 {
        self.max_image_bytes.unwrap_or(base.max_image_bytes)
    }
    pub fn effective_timeout_ms(&self, base: &ExternalPreviewConfig) -> u64 {
        self.timeout_ms.unwrap_or(base.timeout_ms)
    }
    pub fn backend_allowed(&self, backend: BackendKind) -> bool {
        self.backends.is_empty()
            || self
                .backends
                .iter()
                .filter_map(|value| BackendKind::parse(value))
                .any(|allowed| allowed == backend)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreviewerSource {
    Trusted(PathBuf),
    ProjectLocal(PathBuf),
}

impl PreviewerSource {
    pub fn is_project_local(&self) -> bool {
        matches!(self, PreviewerSource::ProjectLocal(_))
    }

    pub fn path(&self) -> &Path {
        match self {
            PreviewerSource::Trusted(path) | PreviewerSource::ProjectLocal(path) => path,
        }
    }

    pub fn label(&self) -> String {
        match self {
            PreviewerSource::Trusted(path) => format!("{}", path.display()),
            PreviewerSource::ProjectLocal(path) => {
                let text = path.display().to_string();
                if path.is_absolute() || text.starts_with("./") {
                    format!("{} (project-local)", text)
                } else {
                    format!("./{} (project-local)", text)
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct PreviewerRule {
    pub config: PreviewerConfig,
    pub source: PreviewerSource,
    pub fingerprint: [u8; 32],
}

impl PreviewerRule {
    pub fn matches_file(&self, path: &Path, backend: BackendKind) -> bool {
        if !self.config.backend_allowed(backend) {
            return false;
        }
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy())
            .unwrap_or_default();
        let path_text = path.to_string_lossy();
        self.config.match_patterns.iter().any(|pattern| {
            let pattern = pattern.trim();
            if pattern.contains('/') {
                glob_match(pattern, &path_text)
            } else {
                glob_match(pattern, &file_name)
            }
        })
    }
}

#[derive(Clone, Debug)]
pub struct MatchedPreviewer {
    pub rule: PreviewerRule,
    pub overrides_user: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct PreviewerRegistry {
    pub external: ExternalPreviewConfig,
    project_rules: Vec<PreviewerRule>,
    user_rules: Vec<PreviewerRule>,
    pub trusted_path: Option<PathBuf>,
    pub project_path: Option<PathBuf>,
    pub project_previewers_enabled: bool,
}

#[derive(Debug, Default, Deserialize)]
struct PreviewerFileConfig {
    #[serde(default)]
    preview: PreviewerFilePreviewSection,
    #[serde(default)]
    previewers: Vec<PreviewerConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct PreviewerFilePreviewSection {
    #[serde(default)]
    external: Option<ExternalPreviewConfig>,
}

impl PreviewerRegistry {
    pub fn load(
        explicit_config: Option<&Path>,
        user_config: Option<&Path>,
        project_config: Option<&Path>,
    ) -> Self {
        let trusted_path = explicit_config.map(Path::to_path_buf).or_else(|| {
            user_config
                .filter(|path| path.exists())
                .map(Path::to_path_buf)
        });
        Self::load_from_paths(
            trusted_path.as_deref(),
            project_config.filter(|path| path.exists()),
        )
    }

    pub fn load_from_paths(trusted_path: Option<&Path>, project_path: Option<&Path>) -> Self {
        let mut registry = Self::default();
        let mut external = ExternalPreviewConfig::default();
        if let Some(path) = trusted_path {
            registry.trusted_path = Some(path.to_path_buf());
            match read_previewer_file(path) {
                Ok(file) => {
                    if let Some(config) = file.preview.external {
                        external = config;
                    }
                    registry.user_rules = build_rules(
                        file.previewers,
                        PreviewerSource::Trusted(path.to_path_buf()),
                    );
                }
                Err(error) => {
                    log::warn!(
                        "Failed to load previewers from {}: {}",
                        path.display(),
                        error
                    );
                }
            }
        }
        registry.external = external;
        let project_is_same = project_path
            .zip(trusted_path)
            .map(|(project, trusted)| same_file(project, trusted))
            .unwrap_or(false);
        if registry.external.allow_project_previewers && !project_is_same {
            if let Some(path) = project_path {
                registry.project_path = Some(path.to_path_buf());
                match read_previewer_file(path) {
                    Ok(file) => {
                        registry.project_previewers_enabled = true;
                        registry.project_rules = build_rules(
                            file.previewers,
                            PreviewerSource::ProjectLocal(path.to_path_buf()),
                        );
                    }
                    Err(error) => {
                        log::warn!(
                            "Failed to load project-local previewers from {}: {}",
                            path.display(),
                            error
                        );
                    }
                }
            }
        }
        registry
    }

    #[cfg(test)]
    pub fn project_rules(&self) -> &[PreviewerRule] {
        &self.project_rules
    }
    #[cfg(test)]
    pub fn user_rules(&self) -> &[PreviewerRule] {
        &self.user_rules
    }

    pub fn match_for(&self, path: &Path, backend: BackendKind) -> Option<MatchedPreviewer> {
        let effective = self
            .project_rules
            .iter()
            .chain(self.user_rules.iter())
            .find(|rule| rule.matches_file(path, backend))
            .cloned()?;
        let user_winner = self
            .user_rules
            .iter()
            .find(|rule| rule.matches_file(path, backend));
        let overrides_user = if effective.source.is_project_local() {
            user_winner.and_then(|user| {
                if !previewer_content_eq(&effective.config, &user.config) {
                    Some(user.config.name.clone())
                } else {
                    None
                }
            })
        } else {
            None
        };
        Some(MatchedPreviewer {
            rule: effective,
            overrides_user,
        })
    }

    pub fn effective_auto_load(&self, matched: &MatchedPreviewer) -> AutoLoadMode {
        if matched.rule.source.is_project_local() {
            return AutoLoadMode::None;
        }
        match matched.rule.config.auto_load {
            PreviewerAutoLoad::Inherit => self.external.auto_load,
            PreviewerAutoLoad::None => AutoLoadMode::None,
            PreviewerAutoLoad::Local => AutoLoadMode::Local,
            PreviewerAutoLoad::All => AutoLoadMode::All,
        }
    }

    pub fn should_auto_run(&self, matched: &MatchedPreviewer, backend: BackendKind) -> bool {
        match self.effective_auto_load(matched) {
            AutoLoadMode::None => false,
            AutoLoadMode::Local => backend == BackendKind::Local,
            AutoLoadMode::All => true,
        }
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn read_previewer_file(path: &Path) -> Result<PreviewerFileConfig> {
    let content = std::fs::read_to_string(path)
        .map_err(|error| anyhow::anyhow!("{}: {}", path.display(), error))?;
    toml::from_str(&content).map_err(|error| anyhow::anyhow!("{}: {}", path.display(), error))
}

fn build_rules(configs: Vec<PreviewerConfig>, source: PreviewerSource) -> Vec<PreviewerRule> {
    let mut seen_matches = HashSet::new();
    let mut rules = Vec::new();
    for config in configs {
        if let Some(error) = config.validation_error() {
            log::warn!("Ignoring invalid previewer: {}", error);
            continue;
        }
        let match_key = config.normalized_match_patterns().join("\0");
        if !seen_matches.insert(match_key) {
            log::warn!(
                "Ignoring previewer '{}': duplicate match patterns in {}",
                config.name,
                source.path().display()
            );
            continue;
        }
        let fingerprint = previewer_fingerprint(&source, &config);
        rules.push(PreviewerRule {
            config,
            source: source.clone(),
            fingerprint,
        });
    }
    rules
}

fn previewer_fingerprint(source: &PreviewerSource, config: &PreviewerConfig) -> [u8; 32] {
    let mut normalized = config.clone();
    normalized.match_patterns = config.normalized_match_patterns();
    let source_kind = if source.is_project_local() {
        "project"
    } else {
        "trusted"
    };
    let mut hasher = blake3::Hasher::new();
    hasher.update(source_kind.as_bytes());
    hasher.update(b"\0");
    hasher.update(source.path().to_string_lossy().as_bytes());
    hasher.update(b"\0");
    if let Ok(serialized) = serde_json::to_string(&normalized) {
        hasher.update(serialized.as_bytes());
    }
    *hasher.finalize().as_bytes()
}

fn previewer_content_eq(a: &PreviewerConfig, b: &PreviewerConfig) -> bool {
    a.name == b.name
        && a.normalized_match_patterns() == b.normalized_match_patterns()
        && a.backends == b.backends
        && a.input == b.input
        && a.output == b.output
        && a.text_format == b.text_format
        && a.syntax == b.syntax
        && a.max_input_bytes == b.max_input_bytes
        && a.max_text_bytes == b.max_text_bytes
        && a.max_text_lines == b.max_text_lines
        && a.max_image_bytes == b.max_image_bytes
        && a.timeout_ms == b.timeout_ms
        && a.command == b.command
}

pub fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let mut dp = vec![vec![false; text.len() + 1]; pattern.len() + 1];
    dp[0][0] = true;
    for i in 1..=pattern.len() {
        if pattern[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=pattern.len() {
        for j in 1..=text.len() {
            dp[i][j] = match pattern[i - 1] {
                '*' => dp[i - 1][j] || dp[i][j - 1],
                '?' => dp[i - 1][j - 1],
                ch => ch == text[j - 1] && dp[i - 1][j - 1],
            };
        }
    }
    dp[pattern.len()][text.len()]
}

const PREVIEWER_PLACEHOLDERS: &[&str] = &[
    "input",
    "out",
    "width_px",
    "height_px",
    "name",
    "ext",
    "backend",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TemplateContext {
    Single,
    Double,
    AnsiC,
    Backtick,
    Param,
    CmdSubst,
}

impl TemplateContext {
    fn label(self) -> &'static str {
        match self {
            TemplateContext::Single => "single quotes",
            TemplateContext::Double => "double quotes",
            TemplateContext::AnsiC => "ANSI-C quotes",
            TemplateContext::Backtick => "backticks",
            TemplateContext::Param => "parameter expansion",
            TemplateContext::CmdSubst => "command substitution",
        }
    }
}

fn render_previewer_template<F>(template: &str, mut replacement: F) -> Result<String>
where
    F: FnMut(&str) -> Result<String>,
{
    let mut out = String::with_capacity(template.len() + 32);
    let chars: Vec<char> = template.chars().collect();
    let mut contexts: Vec<TemplateContext> = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if contexts.is_empty() {
            match ch {
                '\\' => {
                    out.push(ch);
                    if i + 1 < chars.len() {
                        i += 1;
                        out.push(chars[i]);
                    }
                    i += 1;
                    continue;
                }
                '\'' => {
                    out.push(ch);
                    contexts.push(TemplateContext::Single);
                    i += 1;
                    continue;
                }
                '"' => {
                    out.push(ch);
                    contexts.push(TemplateContext::Double);
                    i += 1;
                    continue;
                }
                '`' => {
                    out.push(ch);
                    contexts.push(TemplateContext::Backtick);
                    i += 1;
                    continue;
                }
                '$' => {
                    if i + 1 < chars.len() {
                        let next = chars[i + 1];
                        if next == '\'' {
                            out.push('$');
                            out.push('\'');
                            contexts.push(TemplateContext::AnsiC);
                            i += 2;
                            continue;
                        } else if next == '{' {
                            out.push('$');
                            contexts.push(TemplateContext::Param);
                            i += 2;
                            continue;
                        } else if next == '(' {
                            out.push('$');
                            contexts.push(TemplateContext::CmdSubst);
                            i += 2;
                            continue;
                        }
                    }
                    out.push('$');
                    i += 1;
                    continue;
                }
                '{' => {
                    if let Some(close_rel) = chars[i + 1..].iter().position(|c| *c == '}') {
                        let close = i + 1 + close_rel;
                        let name: String = chars[i + 1..close].iter().collect();
                        if PREVIEWER_PLACEHOLDERS.contains(&name.as_str()) {
                            let value = replacement(&name)?;
                            out.push_str(&shell_quote(&value));
                            i = close + 1;
                            continue;
                        }
                    }
                    out.push('{');
                    i += 1;
                    continue;
                }
                _ => {
                    out.push(ch);
                    i += 1;
                    continue;
                }
            }
        } else {
            match ch {
                '\'' if contexts.last() == Some(&TemplateContext::Single) => {
                    contexts.pop();
                    out.push(ch);
                    i += 1;
                }
                '"' if contexts.last() == Some(&TemplateContext::Double) => {
                    contexts.pop();
                    out.push(ch);
                    i += 1;
                }
                '`' if contexts.last() == Some(&TemplateContext::Backtick) => {
                    contexts.pop();
                    out.push(ch);
                    i += 1;
                }
                '}' if contexts.last() == Some(&TemplateContext::Param) => {
                    contexts.pop();
                    out.push(ch);
                    i += 1;
                }
                ')' if contexts.last() == Some(&TemplateContext::CmdSubst) => {
                    contexts.pop();
                    out.push(ch);
                    i += 1;
                }
                '{' => {
                    if let Some(close_rel) = chars[i + 1..].iter().position(|c| *c == '}') {
                        let close = i + 1 + close_rel;
                        let name: String = chars[i + 1..close].iter().collect();
                        if PREVIEWER_PLACEHOLDERS.contains(&name.as_str()) {
                            let context = *contexts.last().unwrap();
                            bail!(
                                "Previewer placeholder {{{}}} is not allowed inside {}",
                                name,
                                context.label()
                            );
                        }
                    }
                    out.push(ch);
                    i += 1;
                }
                _ => {
                    out.push(ch);
                    i += 1;
                }
            }
        }
    }
    Ok(out)
}

pub fn validate_previewer_template(template: &str) -> Result<()> {
    render_previewer_template(template, |_| Ok(String::new()))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn render_previewer_command(
    template: &str,
    input: &str,
    out_path: &str,
    width_px: u32,
    height_px: u32,
    name: &str,
    ext: &str,
    backend: &str,
) -> Result<String> {
    render_previewer_template(template, |placeholder| {
        let value = match placeholder {
            "input" => input.to_string(),
            "out" => out_path.to_string(),
            "width_px" => width_px.to_string(),
            "height_px" => height_px.to_string(),
            "name" => name.to_string(),
            "ext" => ext.to_string(),
            "backend" => backend.to_string(),
            _ => bail!("Unknown previewer placeholder {{{}}}", placeholder),
        };
        Ok(value)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(name: &str, patterns: &[&str], command: &str) -> PreviewerConfig {
        PreviewerConfig {
            name: name.to_string(),
            match_patterns: patterns.iter().map(|p| p.to_string()).collect(),
            command: command.to_string(),
            ..PreviewerConfig::default()
        }
    }

    #[test]
    fn test_glob_match_and_backend_filter() {
        assert!(glob_match("*.pdf", "report.pdf"));
        assert!(glob_match("*", "anything"));
        assert!(glob_match("*.md", "readme.md"));
        assert!(!glob_match("*.md", "readme.rs"));
        assert!(glob_match("docs/*", "docs/file.txt"));
        assert!(glob_match("a?c", "abc"));
        let mut config = cfg("pdf", &["*.pdf"], "echo {input}");
        config.backends = vec!["local".to_string()];
        let rule = PreviewerRule {
            config,
            source: PreviewerSource::Trusted(PathBuf::from("test.toml")),
            fingerprint: [0; 32],
        };
        assert!(rule.matches_file(Path::new("/tmp/a.pdf"), BackendKind::Local));
        assert!(!rule.matches_file(Path::new("/tmp/a.pdf"), BackendKind::Rclone));
    }

    #[test]
    fn test_template_validation_quoting_and_quoted_placeholder_rejection() {
        let rendered = render_previewer_command(
            "tool {input} {out} --width {width_px}",
            "/tmp/a b.pdf",
            "/tmp/out.png",
            800,
            600,
            "a b.pdf",
            "pdf",
            "local",
        )
        .unwrap();
        assert!(rendered.contains("'/tmp/a b.pdf'"));
        assert!(rendered.contains("'/tmp/out.png'"));
        assert!(rendered.contains("'800'"));
        assert!(validate_previewer_template("tool \"{input}\"").is_err());
        assert!(validate_previewer_template("tool $(echo {input})").is_err());
        assert!(validate_previewer_template("tool '{input}'").is_err());
        assert!(validate_previewer_template("echo {other}").is_ok());
    }

    #[test]
    fn test_avif_external_previewer_example_is_valid() {
        let mut config = cfg(
            "avif",
            &["*.avif", "*.AVIF"],
            "magick avif:{input} png:{out}",
        );
        config.output = PreviewerOutput::Image;
        config.timeout_ms = Some(15000);
        assert_eq!(config.validation_error(), None);
    }

    #[test]
    fn test_registry_trust_priority_override_and_auto_modes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let user_path = dir.path().join("config.toml");
        let project_path = dir.path().join("tmado.toml");
        std::fs::write(
            &user_path,
            r#"
[preview.external]
allow_project_previewers = false
auto_load = "local"

[[previewers]]
name = "pdf"
match = ["*.pdf"]
command = "user {input}"

[[previewers]]
name = "md"
match = ["*.md"]
command = "md {input}"
"#,
        )?;
        std::fs::write(
            &project_path,
            r#"
[preview.external]
allow_project_previewers = true
auto_load = "all"

[[previewers]]
name = "project-pdf"
match = ["*.pdf"]
command = "project {input}"

[[previewers]]
name = "txt"
match = ["*.txt"]
command = "txt {input}"
"#,
        )?;
        let mut registry =
            PreviewerRegistry::load_from_paths(Some(&user_path), Some(&project_path));
        assert!(!registry.external.allow_project_previewers);
        assert_eq!(registry.external.auto_load, AutoLoadMode::Local);
        assert!(!registry.project_previewers_enabled);
        assert_eq!(registry.project_rules().len(), 0);
        let matched = registry
            .match_for(Path::new("file.pdf"), BackendKind::Local)
            .unwrap();
        assert_eq!(matched.rule.config.name, "pdf");
        assert!(matched.overrides_user.is_none());
        assert_eq!(registry.effective_auto_load(&matched), AutoLoadMode::Local);

        let mut config = std::fs::read_to_string(&user_path)?;
        config = config.replace(
            "allow_project_previewers = false",
            "allow_project_previewers = true",
        );
        std::fs::write(&user_path, config)?;
        registry = PreviewerRegistry::load_from_paths(Some(&user_path), Some(&project_path));
        // Project-local [preview.external] must not change trusted settings.
        assert!(registry.external.allow_project_previewers);
        assert_eq!(registry.external.auto_load, AutoLoadMode::Local);
        assert!(registry.project_previewers_enabled);
        assert_eq!(registry.project_rules().len(), 2);
        let matched = registry
            .match_for(Path::new("file.pdf"), BackendKind::Local)
            .unwrap();
        assert_eq!(matched.rule.config.name, "project-pdf");
        assert_eq!(matched.overrides_user.as_deref(), Some("pdf"));
        assert_eq!(registry.effective_auto_load(&matched), AutoLoadMode::None);
        assert!(!registry.should_auto_run(&matched, BackendKind::Local));

        let matched_txt = registry
            .match_for(Path::new("note.txt"), BackendKind::Local)
            .unwrap();
        assert_eq!(matched_txt.rule.config.name, "txt");
        assert!(matched_txt.overrides_user.is_none());

        let matched_md = registry
            .match_for(Path::new("note.md"), BackendKind::Rclone)
            .unwrap();
        assert_eq!(matched_md.rule.config.name, "md");
        assert_eq!(
            registry.effective_auto_load(&matched_md),
            AutoLoadMode::Local
        );
        assert!(!registry.should_auto_run(&matched_md, BackendKind::Rclone));
        Ok(())
    }

    #[test]
    fn test_duplicate_match_validation_and_project_extra_auto() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let user_path = dir.path().join("config.toml");
        let project_path = dir.path().join("tmado.toml");
        std::fs::write(
            &user_path,
            r#"
[preview.external]
allow_project_previewers = true
auto_load = "all"

[[previewers]]
name = "one"
match = ["*.txt"]
command = "one {input}"

[[previewers]]
name = "two"
match = ["*.txt"]
command = "two {input}"
"#,
        )?;
        std::fs::write(
            &project_path,
            r#"
[[previewers]]
name = "local"
match = ["*"]
command = "local {input}"
auto_load = "all"
"#,
        )?;
        let registry = PreviewerRegistry::load_from_paths(Some(&user_path), Some(&project_path));
        assert_eq!(registry.user_rules().len(), 1);
        let matched = registry
            .match_for(Path::new("x.bin"), BackendKind::Local)
            .unwrap();
        assert_eq!(matched.rule.config.name, "local");
        assert_eq!(registry.effective_auto_load(&matched), AutoLoadMode::None);
        Ok(())
    }
}
