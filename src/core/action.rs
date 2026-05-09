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

    pub fn format_command(template: &str, selected: &[PathBuf], args: &[String]) -> String {
        let mut cmd = template.to_string();
        
        let paths_str = selected.iter()
            .map(|p| format!("\"{}\"", p.display()))
            .collect::<Vec<_>>()
            .join(" ");
        
        cmd = regex::Regex::new(r"\{0\}").unwrap().replace_all(&cmd, &paths_str).to_string();
        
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
        let result = ActionRunner::format_command(template, &selected, &args);
        assert_eq!(result, "cp \"a.txt\" \"b.txt\" /tmp");
    }
}
