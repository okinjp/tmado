use std::path::PathBuf;

pub struct ActionRunner;

impl ActionRunner {
    pub fn get_placeholders(template: &str) -> Vec<(usize, String)> {
        let mut placeholders = Vec::new();
        let re = regex::Regex::new(r"\{(\d+)(?::([^}]+))?\}").unwrap();
        for cap in re.captures_iter(template) {
            let idx = cap[1].parse::<usize>().unwrap();
            if idx > 0 {
                let hint = cap.get(2).map(|m| m.as_str().to_string()).unwrap_or_else(|| format!("Argument {}", idx));
                placeholders.push((idx, hint));
            }
        }
        placeholders.sort_by_key(|p| p.0);
        placeholders.dedup_by_key(|p| p.0);
        placeholders
    }

    pub fn format_command(template: &str, selected: &[PathBuf], args: &[String], bulk: bool, separator: &str) -> Vec<String> {
        if selected.is_empty() { return Vec::new(); }
        
        let mut commands = Vec::new();

        if bulk {
            // Bulk mode with safety chunking (to avoid ARG_MAX issues)
            // Limit to ~120KB per command string (conservative estimate)
            let max_len = 120_000;
            let mut current_chunk = Vec::new();
            let mut current_len = 0;

            for path in selected {
                let path_str = format!("\"{}\"", path.display());
                if !current_chunk.is_empty() && current_len + path_str.len() + separator.len() > max_len {
                    // Current chunk is full, format and push
                    commands.push(Self::format_single_bulk(template, &current_chunk, args, separator));
                    current_chunk.clear();
                    current_len = 0;
                }
                current_len += path_str.len() + separator.len();
                current_chunk.push(path);
            }
            if !current_chunk.is_empty() {
                commands.push(Self::format_single_bulk(template, &current_chunk, args, separator));
            }
        } else {
            // Individual mode (one command per file)
            for path in selected {
                let mut cmd = template.to_string();
                let path_str = format!("\"{}\"", path.display());
                
                // Replace {0} or {} with individual path
                cmd = regex::Regex::new(r"\{0\}|\{\}").unwrap().replace_all(&cmd, &path_str).to_string();
                
                // Replace positional arguments {1}, {2}, ...
                for (i, arg) in args.iter().enumerate() {
                    let pattern = format!(r"\{{{}(?::[^}}]+)?\}}", i + 1);
                    let re = regex::Regex::new(&pattern).unwrap();
                    cmd = re.replace_all(&cmd, arg).to_string();
                }
                commands.push(cmd);
            }
        }

        commands
    }

    fn format_single_bulk(template: &str, paths: &[&PathBuf], args: &[String], separator: &str) -> String {
        let mut cmd = template.to_string();
        
        let paths_str = paths.iter()
            .map(|p| format!("\"{}\"", p.display()))
            .collect::<Vec<_>>()
            .join(separator);
        
        cmd = regex::Regex::new(r"\{0\}|\{\}").unwrap().replace_all(&cmd, &paths_str).to_string();
        
        for (i, arg) in args.iter().enumerate() {
            let pattern = format!(r"\{{{}(?::[^}}]+)?\}}", i + 1);
            let re = regex::Regex::new(&pattern).unwrap();
            cmd = re.replace_all(&cmd, arg).to_string();
        }
        
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_action_runner_format() {
        let template = "cp {0} {1}";
        let selected = vec![PathBuf::from("a.txt"), PathBuf::from("b.txt")];
        let args = vec!["/tmp".to_string()];
        let results = ActionRunner::format_command(template, &selected, &args, true, " ");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0], "cp \"a.txt\" \"b.txt\" /tmp");
    }

    #[test]
    fn test_action_runner_non_bulk() {
        let template = "convert {0} {0}.webp";
        let selected = vec![PathBuf::from("a.png"), PathBuf::from("b.png")];
        let args = vec![];
        let results = ActionRunner::format_command(template, &selected, &args, false, " ");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0], "convert \"a.png\" \"a.png\".webp");
        assert_eq!(results[1], "convert \"b.png\" \"b.png\".webp");
    }
}
