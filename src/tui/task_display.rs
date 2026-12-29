use unicode_width::UnicodeWidthStr;

use crate::core::duplicate::SmartMarkCriterion;
use crate::tui::tasks::{TaskKind, TaskProgress, TaskRecord};
use crate::tui::ui::{progress_bar, truncate_end_width};

fn smart_mark_criterion_label(criterion: SmartMarkCriterion) -> &'static str {
    match criterion {
        SmartMarkCriterion::KeepNewest => "newest",
        SmartMarkCriterion::KeepOldest => "oldest",
        SmartMarkCriterion::KeepLongestPath => "longest path",
        SmartMarkCriterion::KeepShortestPath => "shortest path",
    }
}

pub fn compact_task_title(task: &TaskRecord) -> String {
    match &task.kind {
        TaskKind::DuplicateSearch { .. } => "Duplicate Search".to_string(),
        TaskKind::KeywordSearch { query, .. } => {
            let query = truncate_end_width(query, 18);
            format!("Search \"{}\"", query)
        }
        TaskKind::DeleteFiles { targets, .. } => format!("Delete {} files", targets.len()),
        TaskKind::SmartMark { groups, criterion } => format!(
            "Smart Mark {} ({} groups, {})",
            groups.iter().map(Vec::len).sum::<usize>(),
            groups.len(),
            smart_mark_criterion_label(*criterion)
        ),
        TaskKind::Terminal { .. } => "Terminal".to_string(),
        TaskKind::Action { name, .. } => name.clone(),
        TaskKind::BulkAction { name, .. } => format!("Bulk: {}", name),
        TaskKind::FileOperation {
            operation,
            privileged,
            ..
        } => {
            let label = match operation.as_str() {
                "copy" => "Copy",
                "move" => "Move",
                "rename" => "Rename",
                "mkdir" => "Mkdir",
                "delete" => "Delete",
                "chmod" => "Chmod",
                "chown" => "Chown",
                other => other,
            };
            if *privileged {
                format!("{} (sudo)", label)
            } else {
                label.to_string()
            }
        }
    }
}

pub fn compact_progress(task: &TaskRecord, max_width: usize) -> String {
    let Some(progress) = &task.progress else {
        return String::new();
    };
    compact_progress_parts(progress, max_width)
}

pub fn compact_progress_parts(progress: &TaskProgress, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if progress.total > 0 {
        let pct =
            (progress.current.min(progress.total) as f64 / progress.total as f64 * 100.0).round();
        let full = format!(
            "[{}] {:.0}% ({}/{})",
            progress_bar(progress.current, progress.total, 6),
            pct,
            progress.current,
            progress.total
        );
        if full.width() <= max_width {
            return full;
        }
        let medium = format!("{:.0}% ({}/{})", pct, progress.current, progress.total);
        if medium.width() <= max_width {
            return medium;
        }
        let short = format!("{}/{}", progress.current, progress.total);
        if short.width() <= max_width {
            return short;
        }
        return truncate_end_width(&short, max_width);
    }
    let phase = progress.phase.trim();
    if phase.is_empty() {
        String::new()
    } else {
        truncate_end_width(phase, max_width)
    }
}

pub fn summarize_command(command: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let mut tokens = command.split_whitespace();
    let Some(first) = tokens.next() else {
        return String::new();
    };
    // Skip simple leading VAR=value assignments for display purposes.
    let mut token = first;
    while token.contains('=') && !token.starts_with('-') {
        match tokens.next() {
            Some(next) => token = next,
            None => break,
        }
    }
    let token = token
        .trim_matches(|c| c == '"' || c == '\'')
        .trim_end_matches(';');
    let base = token
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(token);
    let has_more = tokens.next().is_some();
    let summary = if has_more {
        format!("{} …", base)
    } else {
        base.to_string()
    };
    if summary.width() <= max_width {
        summary
    } else {
        truncate_end_width(&summary, max_width)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::BackendOperationKind;
    use crate::tui::tasks::TaskKind;

    #[test]
    fn test_summarize_command() {
        assert_eq!(
            summarize_command("/usr/bin/magick \"a b.png\" \"c.png\"", 20),
            "magick …"
        );
        assert_eq!(summarize_command("true", 10), "true");
        assert_eq!(summarize_command("", 10), "");
        assert_eq!(summarize_command("FOO=1 /bin/echo hi", 10), "echo …");
        // Unicode width aware truncation.
        let s = summarize_command("命令abcdefghijk", 4);
        assert!(s.width() <= 4);
    }

    #[test]
    fn test_compact_progress_variants() {
        let progress = TaskProgress {
            phase: "Executing: very long command --with path".into(),
            current: 2,
            total: 5,
            message: "Executing: very long command --with path".into(),
        };
        assert_eq!(compact_progress_parts(&progress, 40), "[██░░░░] 40% (2/5)");
        assert_eq!(compact_progress_parts(&progress, 12), "40% (2/5)");
        assert!(compact_progress_parts(&progress, 3).width() <= 3);
        let no_total = TaskProgress {
            phase: "Hashing files".into(),
            current: 1,
            total: 0,
            message: "Hashing files with a long tail".into(),
        };
        assert_eq!(compact_progress_parts(&no_total, 20), "Hashing files");
        let file_op = TaskRecord {
            id: 1,
            kind: TaskKind::FileOperation {
                operation: BackendOperationKind::Copy,
                sources: vec![],
                destination: None,
                args: Default::default(),
                privileged: false,
                pty_path: None,
            },
            description: "Copy: 1 item(s)".into(),
            cwd: std::path::PathBuf::from("."),
            origin_tab: None,
            origin_location: None,
            origin_context: None,
            status: crate::tui::tasks::TaskStatus::Running,
            progress: Some(progress),
            result: None,
            result_message: None,
            failure: None,
            timestamp: chrono::Local::now(),
            finished_at: None,
            cancel_token: None,
        };
        assert_eq!(compact_task_title(&file_op), "Copy");
        assert_eq!(compact_progress(&file_op, 40), "[██░░░░] 40% (2/5)");
    }
}
