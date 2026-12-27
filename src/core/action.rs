use std::path::PathBuf;

use anyhow::{anyhow, bail, Context, Result};

use crate::core::ssh::shell_quote;
use crate::core::StorageLocation;

pub struct ActionRunner;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Placeholder {
    index: usize,
    hint: Option<String>,
    location: Option<LocationPlaceholder>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LocationPlaceholder {
    SourceUri,
    SourcePath,
    DestinationUri,
    DestinationPath,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShellContext {
    Single,
    Double,
    AnsiC,
    Backtick,
    Param { brace_depth: usize },
    CmdSubst { paren_depth: usize },
}

impl ShellContext {
    fn label(self) -> &'static str {
        match self {
            ShellContext::Single => "single quotes",
            ShellContext::Double => "double quotes",
            ShellContext::AnsiC => "ANSI-C quotes",
            ShellContext::Backtick => "backticks",
            ShellContext::Param { .. } => "parameter expansion",
            ShellContext::CmdSubst { .. } => "command substitution",
        }
    }
}

fn parse_placeholder(template: &str, start: usize) -> Option<(usize, Placeholder)> {
    let rest = template.get(start + 1..)?;
    for (name, location) in [
        ("source.uri}", LocationPlaceholder::SourceUri),
        ("source.path}", LocationPlaceholder::SourcePath),
        ("destination.uri}", LocationPlaceholder::DestinationUri),
        ("destination.path}", LocationPlaceholder::DestinationPath),
    ] {
        if rest.starts_with(name) {
            return Some((
                start + 1 + name.len(),
                Placeholder {
                    index: usize::MAX,
                    hint: None,
                    location: Some(location),
                },
            ));
        }
    }
    if rest.starts_with('}') {
        return Some((
            start + 2,
            Placeholder {
                index: 0,
                hint: None,
                location: None,
            },
        ));
    }
    let bytes = rest.as_bytes();
    let mut digits = 0usize;
    while digits < bytes.len() && bytes[digits].is_ascii_digit() {
        digits += 1;
    }
    if digits == 0 {
        return None;
    }
    let index = rest[..digits].parse::<usize>().ok()?;
    let after = &rest[digits..];
    let (consumed, hint) = if after.starts_with('}') {
        (digits + 1, None)
    } else {
        let after_colon = after.strip_prefix(':')?;
        let close = after_colon.find('}')?;
        (
            digits + 1 + close + 1,
            Some(after_colon[..close].to_string()),
        )
    };
    Some((
        start + 1 + consumed,
        Placeholder {
            index,
            hint,
            location: None,
        },
    ))
}

fn is_word_boundary(ch: Option<char>) -> bool {
    match ch {
        None => true,
        Some(c) => c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')' | '<' | '>'),
    }
}

fn placeholder_is_standalone(template: &str, start: usize, end: usize) -> bool {
    let prev = template[..start].chars().next_back();
    let next = template[end..].chars().next();
    let escaped_previous = prev.is_some_and(|ch| {
        let before = start - ch.len_utf8();
        template[..before]
            .bytes()
            .rev()
            .take_while(|byte| *byte == b'\\')
            .count()
            % 2
            != 0
    });
    is_word_boundary(prev) && !escaped_previous && is_word_boundary(next)
}

fn render_template<F>(template: &str, bulk: bool, mut replacement: F) -> Result<String>
where
    F: FnMut(&Placeholder) -> Result<String>,
{
    let mut out = String::with_capacity(template.len().saturating_add(32));
    let mut stack: Vec<ShellContext> = Vec::new();
    let mut chars = template.char_indices().peekable();

    while let Some((idx, ch)) = chars.next() {
        if stack.is_empty() {
            match ch {
                '\\' => {
                    out.push(ch);
                    if let Some((_, next)) = chars.next() {
                        out.push(next);
                    }
                    continue;
                }
                '\'' => {
                    out.push(ch);
                    stack.push(ShellContext::Single);
                    continue;
                }
                '"' => {
                    out.push(ch);
                    stack.push(ShellContext::Double);
                    continue;
                }
                '`' => {
                    out.push(ch);
                    stack.push(ShellContext::Backtick);
                    continue;
                }
                '$' => {
                    let next = template[idx + ch.len_utf8()..].chars().next();
                    match next {
                        Some('\'') => {
                            out.push('$');
                            out.push('\'');
                            if let Some((_, quote)) = chars.next() {
                                debug_assert_eq!(quote, '\'');
                            }
                            stack.push(ShellContext::AnsiC);
                        }
                        Some('{') => {
                            out.push('$');
                            stack.push(ShellContext::Param { brace_depth: 0 });
                        }
                        Some('(') => {
                            out.push('$');
                            stack.push(ShellContext::CmdSubst { paren_depth: 0 });
                        }
                        _ => out.push('$'),
                    }
                    continue;
                }
                '{' => {
                    if let Some((end, placeholder)) = parse_placeholder(template, idx) {
                        if placeholder.location.is_some()
                            && !placeholder_is_standalone(template, idx, end)
                        {
                            bail!("Location placeholders must be standalone shell words");
                        }
                        if placeholder.index == 0 && placeholder.hint.is_some() {
                            bail!(
                                "Invalid placeholder at byte {}: path placeholder only supports {{0}} or {{}}",
                                idx
                            );
                        }
                        if bulk
                            && placeholder.index == 0
                            && !placeholder_is_standalone(template, idx, end)
                        {
                            bail!(
                                "Bulk Shell Actions require a standalone {{0}}/{{}} placeholder; use bulk = false for per-file concatenation such as {{0}}.ext"
                            );
                        }
                        let value = replacement(&placeholder)?;
                        out.push_str(&value);
                        while let Some((next_idx, _)) = chars.peek().copied() {
                            if next_idx < end {
                                chars.next();
                            } else {
                                break;
                            }
                        }
                        continue;
                    }
                    out.push('{');
                    continue;
                }
                _ => {
                    out.push(ch);
                    continue;
                }
            }
        }

        if ch == '{' && parse_placeholder(template, idx).is_some() {
            let context = stack
                .last()
                .map(|ctx| ctx.label())
                .unwrap_or("shell expansion");
            bail!(
                    "Placeholders must appear unquoted in Shell Action templates (found inside {} at byte {})",
                    context,
                    idx
                );
        }

        let Some(top) = stack.last().copied() else {
            out.push(ch);
            continue;
        };
        match top {
            ShellContext::Single => {
                out.push(ch);
                if ch == '\'' {
                    stack.pop();
                }
            }
            ShellContext::Double => {
                if ch == '\\' {
                    out.push(ch);
                    if let Some((_, next)) = chars.next() {
                        out.push(next);
                    }
                } else {
                    out.push(ch);
                    if ch == '"' {
                        stack.pop();
                    }
                }
            }
            ShellContext::AnsiC => {
                if ch == '\\' {
                    out.push(ch);
                    if let Some((_, next)) = chars.next() {
                        out.push(next);
                    }
                } else {
                    out.push(ch);
                    if ch == '\'' {
                        stack.pop();
                    }
                }
            }
            ShellContext::Backtick => {
                if ch == '\\' {
                    out.push(ch);
                    if let Some((_, next)) = chars.next() {
                        out.push(next);
                    }
                } else {
                    out.push(ch);
                    if ch == '`' {
                        stack.pop();
                    }
                }
            }
            ShellContext::CmdSubst { .. } => match ch {
                '\\' => {
                    out.push(ch);
                    if let Some((_, next)) = chars.next() {
                        out.push(next);
                    }
                }
                '\'' => {
                    out.push(ch);
                    stack.push(ShellContext::Single);
                }
                '"' => {
                    out.push(ch);
                    stack.push(ShellContext::Double);
                }
                '`' => {
                    out.push(ch);
                    stack.push(ShellContext::Backtick);
                }
                '(' => {
                    out.push(ch);
                    if let Some(ShellContext::CmdSubst { paren_depth }) = stack.last_mut() {
                        *paren_depth += 1;
                    }
                }
                ')' => {
                    out.push(ch);
                    let closes = matches!(
                        stack.last(),
                        Some(ShellContext::CmdSubst { paren_depth: 1 })
                    );
                    if closes {
                        stack.pop();
                    } else if let Some(ShellContext::CmdSubst { paren_depth }) = stack.last_mut() {
                        *paren_depth = paren_depth.saturating_sub(1);
                    }
                }
                _ => out.push(ch),
            },
            ShellContext::Param { .. } => match ch {
                '\\' => {
                    out.push(ch);
                    if let Some((_, next)) = chars.next() {
                        out.push(next);
                    }
                }
                '{' => {
                    out.push(ch);
                    if let Some(ShellContext::Param { brace_depth }) = stack.last_mut() {
                        *brace_depth += 1;
                    }
                }
                '}' => {
                    out.push(ch);
                    let closes =
                        matches!(stack.last(), Some(ShellContext::Param { brace_depth: 1 }));
                    if closes {
                        stack.pop();
                    } else if let Some(ShellContext::Param { brace_depth }) = stack.last_mut() {
                        *brace_depth = brace_depth.saturating_sub(1);
                    }
                }
                _ => out.push(ch),
            },
        }
    }

    if let Some(context) = stack.last() {
        bail!(
            "Unterminated shell construct in Action template (missing closing {})",
            context.label()
        );
    }
    Ok(out)
}

fn path_to_string(path: &std::path::Path) -> Result<String> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("Shell Actions require UTF-8 paths: {}", path.display()))
}

fn quoted_path(path: &std::path::Path) -> Result<String> {
    Ok(shell_quote(&path_to_string(path)?))
}

fn placeholder_value(placeholder: &Placeholder, args: &[String]) -> Result<String> {
    if placeholder.index == 0 {
        return Err(anyhow!(
            "Internal error: path placeholder passed to argument resolver"
        ));
    }
    let value = args
        .get(placeholder.index - 1)
        .ok_or_else(|| anyhow!("Missing value for placeholder {{{}}}", placeholder.index))?;
    Ok(shell_quote(value))
}

fn location_value(
    placeholder: LocationPlaceholder,
    sources: &[StorageLocation],
    destination: Option<&StorageLocation>,
    execution_backend: u64,
    separator: &str,
) -> Result<String> {
    let (locations, as_path): (Vec<&StorageLocation>, bool) = match placeholder {
        LocationPlaceholder::SourceUri => (sources.iter().collect(), false),
        LocationPlaceholder::SourcePath => (sources.iter().collect(), true),
        LocationPlaceholder::DestinationUri => (
            vec![destination.context("Destination location is required")?],
            false,
        ),
        LocationPlaceholder::DestinationPath => (
            vec![destination.context("Destination location is required")?],
            true,
        ),
    };
    locations
        .into_iter()
        .map(|location| {
            if as_path {
                if location.backend_instance_id != execution_backend {
                    bail!("Location path is not available in the action's execution context");
                }
                quoted_path(&location.path)
            } else {
                Ok(shell_quote(&location.uri))
            }
        })
        .collect::<Result<Vec<_>>>()
        .map(|values| values.join(separator))
}

impl ActionRunner {
    pub fn get_placeholders(template: &str) -> Vec<(usize, String)> {
        let mut placeholders = Vec::new();
        let re = regex::Regex::new(r"\{(\d+)(?::([^}]+))?\}").unwrap();
        for cap in re.captures_iter(template) {
            let Ok(idx) = cap[1].parse::<usize>() else {
                continue;
            };
            if idx > 0 {
                let hint = cap
                    .get(2)
                    .map(|m| m.as_str().to_string())
                    .unwrap_or_else(|| format!("Argument {}", idx));
                placeholders.push((idx, hint));
            }
        }
        placeholders.sort_by_key(|p| p.0);
        placeholders.dedup_by_key(|p| p.0);
        placeholders
    }

    pub fn validate_template(template: &str, bulk: bool) -> Result<()> {
        render_template(template, bulk, |_placeholder| Ok(String::new()))?;
        Ok(())
    }

    pub fn format_command(
        template: &str,
        selected: &[PathBuf],
        args: &[String],
        bulk: bool,
        separator: &str,
    ) -> Result<Vec<String>> {
        Self::format_command_inner(template, selected, args, bulk, separator, None, None, 0)
    }

    pub fn format_command_with_locations(
        template: &str,
        sources: &[StorageLocation],
        destination: Option<&StorageLocation>,
        execution_backend: u64,
        args: &[String],
        bulk: bool,
        separator: &str,
    ) -> Result<Vec<String>> {
        let paths: Vec<PathBuf> = sources.iter().map(|source| source.path.clone()).collect();
        Self::format_command_inner(
            template,
            &paths,
            args,
            bulk,
            separator,
            Some(sources),
            destination,
            execution_backend,
        )
    }

    fn format_command_inner(
        template: &str,
        selected: &[PathBuf],
        args: &[String],
        bulk: bool,
        separator: &str,
        locations: Option<&[StorageLocation]>,
        destination: Option<&StorageLocation>,
        execution_backend: u64,
    ) -> Result<Vec<String>> {
        if selected.is_empty() {
            return Ok(Vec::new());
        }

        let mut commands = Vec::new();
        if bulk {
            // Bulk mode with safety chunking (to avoid ARG_MAX issues).
            let max_len = 120_000usize;
            let mut current_chunk: Vec<PathBuf> = Vec::new();
            let mut location_chunk: Vec<StorageLocation> = Vec::new();
            let mut current_len = 0usize;

            for (index, path) in selected.iter().enumerate() {
                let quoted = quoted_path(path)?;
                let needed = quoted.len().saturating_add(separator.len());
                if !current_chunk.is_empty() && current_len.saturating_add(needed) > max_len {
                    commands.push(Self::format_bulk_chunk(
                        template,
                        &current_chunk,
                        args,
                        separator,
                        locations.map(|_| location_chunk.as_slice()),
                        destination,
                        execution_backend,
                    )?);
                    current_chunk.clear();
                    location_chunk.clear();
                    current_len = 0;
                }
                current_len = current_len.saturating_add(needed);
                current_chunk.push(path.clone());
                if let Some(locations) = locations {
                    location_chunk.push(locations[index].clone());
                }
            }
            if !current_chunk.is_empty() {
                commands.push(Self::format_bulk_chunk(
                    template,
                    &current_chunk,
                    args,
                    separator,
                    locations.map(|_| location_chunk.as_slice()),
                    destination,
                    execution_backend,
                )?);
            }
        } else {
            for (index, path) in selected.iter().enumerate() {
                let quoted = quoted_path(path)?;
                let cmd = render_template(template, false, |placeholder| {
                    if let Some(location) = placeholder.location {
                        location_value(
                            location,
                            locations
                                .context("Location placeholders require backend context")?
                                .get(index..=index)
                                .context("Missing source location")?,
                            destination,
                            execution_backend,
                            separator,
                        )
                    } else if placeholder.index == 0 {
                        Ok(quoted.clone())
                    } else {
                        placeholder_value(placeholder, args)
                    }
                })?;
                commands.push(cmd);
            }
        }
        Ok(commands)
    }

    fn format_bulk_chunk(
        template: &str,
        chunk: &[PathBuf],
        args: &[String],
        separator: &str,
        locations: Option<&[StorageLocation]>,
        destination: Option<&StorageLocation>,
        execution_backend: u64,
    ) -> Result<String> {
        let joined = chunk
            .iter()
            .map(|path| quoted_path(path))
            .collect::<Result<Vec<_>>>()?
            .join(separator);
        render_template(template, true, |placeholder| {
            if let Some(location) = placeholder.location {
                location_value(
                    location,
                    locations.context("Location placeholders require backend context")?,
                    destination,
                    execution_backend,
                    separator,
                )
            } else if placeholder.index == 0 {
                Ok(joined.clone())
            } else {
                placeholder_value(placeholder, args)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn location_placeholders_keep_context_and_shell_word_boundaries() -> Result<()> {
        let source = StorageLocation {
            backend_instance_id: 7,
            path: "/src/a ' b".into(),
            uri: "ssh://one/src/a%20%27%20b".into(),
        };
        let destination = StorageLocation {
            backend_instance_id: 8,
            path: "/dst".into(),
            uri: "ssh://two/dst".into(),
        };
        let commands = ActionRunner::format_command_with_locations(
            "cmd {0} {source.path} {source.uri} {destination.uri}",
            std::slice::from_ref(&source),
            Some(&destination),
            7,
            &[],
            false,
            " ",
        )?;
        assert_eq!(
            commands[0],
            "cmd '/src/a '\\'' b' '/src/a '\\'' b' 'ssh://one/src/a%20%27%20b' 'ssh://two/dst'"
        );
        assert!(ActionRunner::format_command_with_locations(
            "cmd {destination.path}",
            std::slice::from_ref(&source),
            Some(&destination),
            7,
            &[],
            false,
            " "
        )
        .is_err());
        assert!(ActionRunner::format_command_with_locations(
            "cmd \"{source.uri}\"",
            std::slice::from_ref(&source),
            Some(&destination),
            7,
            &[],
            false,
            " "
        )
        .is_err());
        assert!(ActionRunner::format_command_with_locations(
            "cmd prefix{source.uri}",
            &[source],
            Some(&destination),
            7,
            &[],
            false,
            " "
        )
        .is_err());
        Ok(())
    }

    #[test]
    fn location_placeholder_rejects_escaped_word_boundaries() {
        for template in [r"cmd prefix\ {source.uri}", r"cmd x\;{destination.uri}"] {
            assert!(ActionRunner::validate_template(template, false).is_err());
        }
        assert!(ActionRunner::validate_template(r"cmd prefix\\ {source.uri}", false).is_ok());
    }

    #[test]
    fn test_action_runner_format() -> Result<()> {
        let template = "cp {0} {1:destination}";
        let selected = vec![PathBuf::from("a.txt"), PathBuf::from("b file.txt")];
        let args = vec!["/tmp/out dir".to_string()];
        let results = ActionRunner::format_command(template, &selected, &args, true, " ")?;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0], "cp 'a.txt' 'b file.txt' '/tmp/out dir'");
        Ok(())
    }

    #[test]
    fn test_action_runner_non_bulk() -> Result<()> {
        let template = "convert {0} {0}.webp";
        let selected = vec![PathBuf::from("a b.png"), PathBuf::from("c'd.png")];
        let results = ActionRunner::format_command(template, &selected, &[], false, " ")?;
        assert_eq!(results.len(), 2);
        assert_eq!(results[0], "convert 'a b.png' 'a b.png'.webp");
        assert_eq!(results[1], "convert 'c'\\''d.png' 'c'\\''d.png'.webp");
        Ok(())
    }

    #[test]
    fn test_shell_metacharacters_are_quoted_as_data() -> Result<()> {
        let raw_path = "x\"; touch /tmp/tmado_pwned; $(id) `id` $HOME\n.png";
        let raw_arg = "arg'; rm -rf / #";
        let template = "printf '%s|%s' {0} {1:value}";
        let args = vec![raw_arg.to_string()];
        let commands =
            ActionRunner::format_command(template, &[PathBuf::from(raw_path)], &args, false, " ")?;
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(&commands[0])
            .output()?;
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout)?,
            format!("{}|{}", raw_path, raw_arg)
        );
        Ok(())
    }

    #[test]
    fn test_bulk_rejects_concatenated_path_placeholder() {
        let err = ActionRunner::format_command(
            "convert {0} {0}.webp",
            &[PathBuf::from("a.png")],
            &[],
            true,
            " ",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("standalone {0}"));
    }

    #[test]
    fn test_bulk_allows_concatenated_argument_placeholder() -> Result<()> {
        let commands = ActionRunner::format_command(
            "echo --out={1:name} {0}",
            &[PathBuf::from("a b.txt"), PathBuf::from("c.txt")],
            &["out'file".to_string()],
            true,
            " ",
        )?;
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0], "echo --out='out'\\''file' 'a b.txt' 'c.txt'");
        Ok(())
    }

    #[test]
    fn test_quoted_or_substituted_placeholders_are_rejected() {
        for template in [
            "echo \"{0}\"",
            "echo '{0}'",
            "echo $(echo {0})",
            "echo `echo {0}`",
            "echo ${1}",
            "echo $'x{0}'",
            "echo {0:label}",
        ] {
            assert!(
                ActionRunner::format_command(
                    template,
                    &[PathBuf::from("a.txt")],
                    &["b".to_string()],
                    false,
                    " ",
                )
                .is_err(),
                "template should be rejected: {}",
                template
            );
        }
    }

    #[test]
    fn test_static_quoted_shell_syntax_is_allowed() -> Result<()> {
        let commands = ActionRunner::format_command(
            "sh -c 'set -C; : > \"$1\"' sh {1:file name}",
            &[PathBuf::from("ignored")],
            &["a b.txt".to_string()],
            false,
            " ",
        )?;
        assert_eq!(commands[0], "sh -c 'set -C; : > \"$1\"' sh 'a b.txt'");
        Ok(())
    }

    #[test]
    fn test_missing_argument_and_non_utf8_path_are_errors() {
        assert!(ActionRunner::format_command(
            "echo {1:value}",
            &[PathBuf::from("a.txt")],
            &[],
            false,
            " ",
        )
        .is_err());

        #[cfg(unix)]
        {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt;
            let path = PathBuf::from(OsString::from_vec(vec![b'a', 0xff, b'b']));
            let err = ActionRunner::format_command("echo {0}", &[path], &[], false, " ")
                .unwrap_err()
                .to_string();
            assert!(err.contains("UTF-8"));
        }
    }

    #[test]
    fn test_validate_template_matches_format_rules() {
        assert!(ActionRunner::validate_template("tar -czf {0}.tar.gz -- {0}", false).is_ok());
        assert!(ActionRunner::validate_template("tar -czf {0}.tar.gz -- {0}", true).is_err());
        assert!(ActionRunner::validate_template("tar -czf out.tgz -- {0}", true).is_ok());
        assert!(ActionRunner::validate_template("echo \"{0}\"", false).is_err());
    }

    #[test]
    fn test_get_placeholders_ignores_oversized_indices() {
        assert!(ActionRunner::get_placeholders("{999999999999999999999999999999}").is_empty());
        assert_eq!(
            ActionRunner::get_placeholders("echo {2:second} {1}").len(),
            2
        );
    }
}
