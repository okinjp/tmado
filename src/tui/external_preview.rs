use crate::core::previewer::{
    render_previewer_command, ExternalPreviewConfig, PreviewerOutput, PreviewerRule,
    PreviewerTextFormat,
};
use crate::core::{BackendKind, FileMetadata, StorageBackend};
use crate::tui::events::{BackendEvent, PreviewData, PreviewStage, TuiEvent};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub struct TempPreviewDir {
    path: PathBuf,
}

/// Remove stale preview temp directories left by crashed/exited processes.
/// Called at startup and best-effort; active directories from current processes
/// are kept (recent directories without a dead owner PID).
pub fn cleanup_stale_preview_temps() {
    let base = preview_temp_base();
    let Ok(entries) = std::fs::read_dir(&base) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let pid = name
            .strip_prefix("run-")
            .and_then(|rest| rest.split('-').next())
            .and_then(|pid| pid.parse::<u32>().ok());
        let is_stale = if let Some(pid) = pid {
            #[cfg(unix)]
            {
                let alive = unsafe { libc::kill(pid as libc::pid_t, 0) == 0 };
                !alive
            }
            #[cfg(not(unix))]
            {
                let _ = pid;
                false
            }
        } else {
            false
        } || entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| now.duration_since(modified).ok())
            .map(|age| age > Duration::from_secs(24 * 60 * 60))
            .unwrap_or(false);
        if is_stale {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

impl TempPreviewDir {
    pub fn new() -> std::io::Result<Self> {
        let base = preview_temp_base();
        std::fs::create_dir_all(&base)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700));
        }
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = base.join(format!("run-{}-{}", std::process::id(), sequence));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700));
        }
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempPreviewDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn preview_temp_base() -> PathBuf {
    let xdg = std::env::var("XDG_CACHE_HOME").ok();
    let home = std::env::var("HOME").ok();
    crate::core::paths::cache_dir_from(xdg.as_deref(), home.as_deref())
        .map(|dir| dir.join("preview-tmp"))
        .unwrap_or_else(|| std::env::temp_dir().join("tmado-preview-tmp"))
}

pub fn create_private_file(path: &Path) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?;
    Ok(())
}

fn send_stage(
    tx: &tokio::sync::mpsc::Sender<TuiEvent>,
    request_id: u64,
    path: &Path,
    stage: PreviewStage,
) {
    let _ = tx.try_send(TuiEvent::Backend(BackendEvent::PreviewStage {
        request_id,
        path: path.to_path_buf(),
        stage,
    }));
}

async fn send_failure(
    tx: &tokio::sync::mpsc::Sender<TuiEvent>,
    request_id: u64,
    path: &Path,
    error: String,
) {
    let _ = tx
        .send(TuiEvent::Backend(BackendEvent::ExternalPreviewFailed {
            request_id,
            path: path.to_path_buf(),
            error,
        }))
        .await;
}

fn sanitize_plain_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\n' | '\r' => out.push(ch),
            '\t' => out.push_str("    "),
            ch if ch.is_control() => {}
            ch => out.push(ch),
        }
    }
    out
}

fn apply_text_limits(mut text: String, max_lines: usize, truncated_bytes: bool) -> String {
    let mut truncated_lines = false;
    if max_lines > 0 {
        let mut count = 0usize;
        let mut cut = None;
        for (idx, ch) in text.char_indices() {
            if ch == '\n' {
                count += 1;
                if count >= max_lines {
                    cut = Some(idx);
                    break;
                }
            }
        }
        if let Some(cut) = cut {
            text.truncate(cut);
            truncated_lines = true;
        }
    }
    if truncated_bytes || truncated_lines {
        if !text.ends_with('\n') && !text.is_empty() {
            text.push('\n');
        }
        text.push_str("... (truncated)");
    }
    text
}

fn normalize_syntax(syntax: Option<String>) -> Option<String> {
    match syntax.as_deref().map(str::trim) {
        None | Some("") | Some("auto") => None,
        Some("none") => Some("none".to_string()),
        Some(name) => Some(name.to_string()),
    }
}

#[derive(Clone, Debug, Default)]
struct AnsiState {
    fg: Option<Color>,
    bg: Option<Color>,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    reverse: bool,
}

impl AnsiState {
    fn style(&self) -> Style {
        let mut style = Style::default();
        if let Some(fg) = self.fg {
            style = style.fg(fg);
        }
        if let Some(bg) = self.bg {
            style = style.bg(bg);
        }
        let mut modifiers = Modifier::empty();
        if self.bold {
            modifiers |= Modifier::BOLD;
        }
        if self.dim {
            modifiers |= Modifier::DIM;
        }
        if self.italic {
            modifiers |= Modifier::ITALIC;
        }
        if self.underline {
            modifiers |= Modifier::UNDERLINED;
        }
        if self.reverse {
            modifiers |= Modifier::REVERSED;
        }
        if !modifiers.is_empty() {
            style = style.add_modifier(modifiers);
        }
        style
    }

    fn apply_sgr(&mut self, params: &[i32]) {
        let params = if params.is_empty() { &[0][..] } else { params };
        let mut index = 0usize;
        while index < params.len() {
            let param = params[index];
            match param {
                0 => *self = Self::default(),
                1 => self.bold = true,
                2 => self.dim = true,
                3 => self.italic = true,
                4 => self.underline = true,
                7 => self.reverse = true,
                22 => {
                    self.bold = false;
                    self.dim = false;
                }
                23 => self.italic = false,
                24 => self.underline = false,
                27 => self.reverse = false,
                30..=37 => self.fg = Some(ansi_color(param - 30)),
                39 => self.fg = None,
                40..=47 => self.bg = Some(ansi_color(param - 40)),
                49 => self.bg = None,
                90..=97 => self.fg = Some(ansi_bright_color(param - 90)),
                100..=107 => self.bg = Some(ansi_bright_color(param - 100)),
                38 | 48 => {
                    let is_fg = param == 38;
                    if let Some(next) = params.get(index + 1).copied() {
                        match next {
                            5 => {
                                if let Some(color_idx) = params.get(index + 2).copied() {
                                    let color = Color::Indexed(color_idx.clamp(0, 255) as u8);
                                    if is_fg {
                                        self.fg = Some(color);
                                    } else {
                                        self.bg = Some(color);
                                    }
                                    index += 2;
                                }
                            }
                            2 => {
                                if let (Some(r), Some(g), Some(b)) = (
                                    params.get(index + 2).copied(),
                                    params.get(index + 3).copied(),
                                    params.get(index + 4).copied(),
                                ) {
                                    let color = Color::Rgb(
                                        r.clamp(0, 255) as u8,
                                        g.clamp(0, 255) as u8,
                                        b.clamp(0, 255) as u8,
                                    );
                                    if is_fg {
                                        self.fg = Some(color);
                                    } else {
                                        self.bg = Some(color);
                                    }
                                    index += 4;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            index += 1;
        }
    }
}

fn ansi_color(index: i32) -> Color {
    match index {
        0 => Color::Black,
        1 => Color::Red,
        2 => Color::Green,
        3 => Color::Yellow,
        4 => Color::Blue,
        5 => Color::Magenta,
        6 => Color::Cyan,
        _ => Color::Gray,
    }
}

fn ansi_bright_color(index: i32) -> Color {
    match index {
        0 => Color::DarkGray,
        1 => Color::LightRed,
        2 => Color::LightGreen,
        3 => Color::LightYellow,
        4 => Color::LightBlue,
        5 => Color::LightMagenta,
        6 => Color::LightCyan,
        _ => Color::White,
    }
}

const MAX_ANSI_SPANS: usize = 10_000;

/// Convert a whitelisted subset of ANSI SGR output to styled ratatui lines.
/// All non-SGR escape sequences and control characters are stripped.
pub fn parse_ansi_text(input: &str) -> Vec<Line<'static>> {
    let mut state = AnsiState::default();
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0usize;
    let flush_text = |current: &mut String, state: &AnsiState, spans: &mut Vec<Span<'static>>| {
        if current.is_empty() || spans.len() >= MAX_ANSI_SPANS {
            return;
        }
        spans.push(Span::styled(std::mem::take(current), state.style()));
    };
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\x1b' {
            flush_text(&mut current, &state, &mut spans);
            if i + 1 >= chars.len() {
                break;
            }
            match chars[i + 1] {
                '[' => {
                    let mut j = i + 2;
                    while j < chars.len() && chars[j].len_utf8() == 1 && (chars[j] as u32) < 0x40 {
                        j += 1;
                    }
                    if j >= chars.len() {
                        break;
                    }
                    let final_char = chars[j];
                    if final_char == 'm' {
                        let param_text: String = chars[i + 2..j].iter().collect();
                        let trimmed = param_text.trim();
                        if trimmed.len() <= 64 {
                            let params: Vec<i32> = trimmed
                                .split(';')
                                .filter_map(|part| part.parse::<i32>().ok())
                                .collect();
                            state.apply_sgr(&params);
                        }
                    }
                    i = j + 1;
                    continue;
                }
                ']' => {
                    // OSC: skip until BEL or ST (ESC \)
                    let mut j = i + 2;
                    while j < chars.len() {
                        if chars[j] == '\x07' {
                            j += 1;
                            break;
                        }
                        if chars[j] == '\x1b' && j + 1 < chars.len() && chars[j + 1] == '\\' {
                            j += 2;
                            break;
                        }
                        j += 1;
                    }
                    i = j;
                    continue;
                }
                'P' | 'X' | '^' | '_' => {
                    let mut j = i + 2;
                    while j < chars.len() {
                        if chars[j] == '\x1b' && j + 1 < chars.len() && chars[j + 1] == '\\' {
                            j += 2;
                            break;
                        }
                        j += 1;
                    }
                    i = j;
                    continue;
                }
                _ => {
                    i += 2;
                    continue;
                }
            }
        }
        match ch {
            '\n' => {
                flush_text(&mut current, &state, &mut spans);
                lines.push(Line::from(std::mem::take(&mut spans)));
                i += 1;
            }
            '\r' => {
                i += 1;
            }
            '\t' => {
                current.push_str("    ");
                i += 1;
            }
            ch if ch.is_control() => {
                i += 1;
            }
            ch => {
                current.push(ch);
                i += 1;
            }
        }
    }
    if !current.is_empty() || spans.is_empty() {
        flush_text(&mut current, &state, &mut spans);
    }
    if !spans.is_empty() || lines.is_empty() {
        lines.push(Line::from(spans));
    }
    lines
}

async fn read_limited<R: AsyncRead + Unpin>(mut reader: R, max_bytes: usize) -> (Vec<u8>, bool) {
    let mut output = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if output.len() < max_bytes {
                    let take = (max_bytes - output.len()).min(n);
                    output.extend_from_slice(&buf[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
        }
    }
    (output, truncated)
}

async fn terminate_child(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_external_preview(
    request_id: u64,
    path: PathBuf,
    rule: PreviewerRule,
    backend: Arc<dyn StorageBackend>,
    config: ExternalPreviewConfig,
    max_pixels: u64,
    max_dimension: u32,
    width_px: u32,
    height_px: u32,
    tx: tokio::sync::mpsc::Sender<TuiEvent>,
    cancel: CancellationToken,
) {
    if let Err(error) = execute_external_preview_inner(
        request_id,
        &path,
        &rule,
        backend,
        &config,
        max_pixels,
        max_dimension,
        width_px,
        height_px,
        &tx,
        &cancel,
    )
    .await
    {
        if !cancel.is_cancelled() {
            send_failure(&tx, request_id, &path, error.to_string()).await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_external_preview_inner(
    request_id: u64,
    path: &Path,
    rule: &PreviewerRule,
    backend: Arc<dyn StorageBackend>,
    config: &ExternalPreviewConfig,
    max_pixels: u64,
    max_dimension: u32,
    width_px: u32,
    height_px: u32,
    tx: &tokio::sync::mpsc::Sender<TuiEvent>,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let meta = backend
        .get_metadata(&path.to_path_buf())
        .await
        .or_else(|_| {
            Ok::<FileMetadata, anyhow::Error>(FileMetadata {
                path: path.to_path_buf(),
                display_name: None,
                size: 0,
                is_dir: false,
                is_symlink: false,
                modified: None,
                hash: None,
            })
        })?;
    if meta.is_dir {
        anyhow::bail!("External previewer cannot preview a directory");
    }
    let max_input = rule.config.effective_max_input_bytes(config);
    if max_input > 0 && meta.size > max_input {
        anyhow::bail!(
            "File too large for external preview ({} > {} bytes)",
            meta.size,
            max_input
        );
    }
    send_stage(
        tx,
        request_id,
        path,
        PreviewStage::LoadingInput {
            downloaded: 0,
            total: meta.size,
        },
    );
    let temp_dir = TempPreviewDir::new()?;
    let out_path = temp_dir.path().join("out");
    let input_string = if backend.kind() == BackendKind::Local {
        send_stage(
            tx,
            request_id,
            path,
            PreviewStage::LoadingInput {
                downloaded: meta.size,
                total: meta.size,
            },
        );
        path.to_string_lossy().to_string()
    } else {
        let input_path = temp_dir.path().join("input");
        create_private_file(&input_path)?;
        let tx_progress = tx.clone();
        let path_progress = path.to_path_buf();
        let last_sent = Arc::new(AtomicU64::new(0));
        let total = meta.size;
        let progress = Arc::new(
            move |downloaded: u64, reported_total: u64, _message: String| {
                let total = if reported_total > 0 {
                    reported_total
                } else {
                    total
                };
                let previous = last_sent.load(Ordering::Relaxed);
                if downloaded == total || downloaded.saturating_sub(previous) >= 256 * 1024 {
                    last_sent.store(downloaded, Ordering::Relaxed);
                    let _ = tx_progress.try_send(TuiEvent::Backend(BackendEvent::PreviewStage {
                        request_id,
                        path: path_progress.clone(),
                        stage: PreviewStage::LoadingInput { downloaded, total },
                    }));
                }
            },
        );
        backend
            .copy_to_local_file(
                &path.to_path_buf(),
                &input_path,
                max_input,
                cancel,
                Some(progress),
            )
            .await?;
        input_path.to_string_lossy().to_string()
    };
    if cancel.is_cancelled() {
        return Ok(());
    }
    send_stage(
        tx,
        request_id,
        path,
        PreviewStage::Converting {
            previewer: rule.config.name.clone(),
        },
    );
    let name = path
        .file_name()
        .map(|v| v.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|v| v.to_string_lossy().to_string())
        .unwrap_or_default();
    let command = render_previewer_command(
        &rule.config.command,
        &input_string,
        &out_path.to_string_lossy(),
        width_px,
        height_px,
        &name,
        &ext,
        backend.kind().as_str(),
    )?;
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(&command)
        .current_dir(temp_dir.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .env_clear();
    // Minimal environment: keep PATH/locale/terminal basics, point temp files
    // into the dedicated private directory.
    for key in ["PATH", "LANG", "LC_ALL", "TERM"] {
        if let Ok(value) = std::env::var(key) {
            cmd.env(key, value);
        }
    }
    cmd.env("TMPDIR", temp_dir.path());
    #[cfg(unix)]
    {
        unsafe {
            cmd.pre_exec(|| {
                libc::setpgid(0, 0);
                libc::umask(0o077);
                Ok(())
            });
        }
    }
    let mut child = cmd
        .spawn()
        .map_err(|error| anyhow::anyhow!("Failed to run previewer: {}", error))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("Previewer stdout unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow::anyhow!("Previewer stderr unavailable"))?;
    let max_output = if rule.config.output == PreviewerOutput::Text {
        rule.config.effective_max_text_bytes(config) as usize
    } else {
        16 * 1024
    };
    let stdout_task = tokio::spawn(read_limited(stdout, max_output));
    let stderr_task = tokio::spawn(read_limited(stderr, 8192));
    let timeout_ms = rule.config.effective_timeout_ms(config).max(1);
    let status_result = tokio::select! {
        _ = cancel.cancelled() => {
            terminate_child(&mut child).await;
            let _ = stdout_task.await;
            let _ = stderr_task.await;
            return Ok(());
        }
        _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => {
            terminate_child(&mut child).await;
            let _ = stdout_task.await;
            let _ = stderr_task.await;
            anyhow::bail!("Previewer timed out after {}ms", timeout_ms);
        }
        status = child.wait() => status,
    };
    let (stdout_bytes, stdout_truncated) = stdout_task.await.unwrap_or_default();
    let (stderr_bytes, _) = stderr_task.await.unwrap_or_default();
    let status = status_result.map_err(|error| anyhow::anyhow!("Previewer failed: {}", error))?;
    if !status.success() {
        let stderr_text = sanitize_plain_text(&String::from_utf8_lossy(&stderr_bytes));
        anyhow::bail!(
            "Previewer exited with {}: {}",
            status.code().unwrap_or(-1),
            stderr_text.trim()
        );
    }
    if cancel.is_cancelled() {
        return Ok(());
    }
    let data = match rule.config.output {
        PreviewerOutput::Text => match rule.config.text_format {
            PreviewerTextFormat::Ansi => {
                let raw = String::from_utf8_lossy(&stdout_bytes).to_string();
                let content = apply_text_limits(
                    raw,
                    rule.config.effective_max_text_lines(config),
                    stdout_truncated,
                );
                PreviewData::StyledText(parse_ansi_text(&content))
            }
            PreviewerTextFormat::Plain => {
                let raw = sanitize_plain_text(&String::from_utf8_lossy(&stdout_bytes));
                let content = apply_text_limits(
                    raw,
                    rule.config.effective_max_text_lines(config),
                    stdout_truncated,
                );
                PreviewData::ExternalText {
                    content,
                    syntax: normalize_syntax(rule.config.syntax.clone()),
                }
            }
        },
        PreviewerOutput::Image => {
            let metadata = std::fs::metadata(&out_path).map_err(|error| {
                anyhow::anyhow!("Previewer did not create output image: {}", error)
            })?;
            let max_image = rule.config.effective_max_image_bytes(config);
            if max_image > 0 && metadata.len() > max_image {
                anyhow::bail!(
                    "Previewer image too large ({} > {} bytes)",
                    metadata.len(),
                    max_image
                );
            }
            let bytes = std::fs::read(&out_path)?;
            send_stage(tx, request_id, path, PreviewStage::DecodingImage);
            let decoded = tokio::task::spawn_blocking(move || {
                crate::tui::preview_service::decode_image_bytes(&bytes, max_pixels, max_dimension)
            })
            .await
            .map_err(|error| anyhow::anyhow!("Image decode task failed: {}", error))?
            .map_err(|error| anyhow::anyhow!(error))?;
            PreviewData::Image(decoded)
        }
    };
    if !cancel.is_cancelled() {
        let _ = tx
            .send(TuiEvent::Backend(BackendEvent::PreviewLoaded {
                request_id,
                path: path.to_path_buf(),
                data,
            }))
            .await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_ansi_text_allows_sgr_and_strips_other_sequences() {
        let input = "\x1b[1;31mred\x1b[0m normal \x1b]0;title\x07\x1b[2J\x1b[38;5;200mindexed\x1b[38;2;1;2;3mrgb\nline2";
        let lines = parse_ansi_text(input);
        assert_eq!(lines.len(), 2);
        let first = format!("{:?}", lines[0]);
        assert!(first.contains("red"));
        assert!(first.contains("normal"));
        assert!(first.contains("indexed"));
        assert!(first.contains("rgb"));
        assert!(!first.contains("title"));
        assert!(!first.contains('\x1b'));
        assert_eq!(lines[1].to_string(), "line2");
    }

    #[test]
    fn test_sanitize_and_limits() {
        let text = sanitize_plain_text("a\u{0007}b\tc\nline2\nline3");
        assert_eq!(text, "ab    c\nline2\nline3");
        let limited = apply_text_limits(text, 2, false);
        assert!(limited.ends_with("... (truncated)"));
        assert!(limited.contains("line2"));
        assert!(!limited.contains("line3"));
    }

    fn test_rule(
        command: &str,
        output: PreviewerOutput,
        format: PreviewerTextFormat,
    ) -> PreviewerRule {
        use crate::core::previewer::{PreviewerConfig, PreviewerSource};
        PreviewerRule {
            config: PreviewerConfig {
                name: "test".to_string(),
                match_patterns: vec!["*".to_string()],
                command: command.to_string(),
                output,
                text_format: format,
                ..PreviewerConfig::default()
            },
            source: PreviewerSource::Trusted(PathBuf::from("test.toml")),
            fingerprint: [0; 32],
        }
    }

    async fn run_external(
        rule: PreviewerRule,
        config: ExternalPreviewConfig,
    ) -> (Vec<PreviewData>, Option<String>) {
        use crate::core::local::LocalBackend;
        use crate::core::StorageBackend;
        use crate::tui::events::TuiEvent;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.txt");
        std::fs::write(&file, "hello").unwrap();
        let backend: Arc<dyn StorageBackend> = Arc::new(LocalBackend);
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let cancel = CancellationToken::new();
        tokio::spawn(execute_external_preview(
            1,
            file.clone(),
            rule,
            backend,
            config,
            1_000_000,
            4096,
            640,
            480,
            tx,
            cancel,
        ));
        let mut data = Vec::new();
        let mut failure = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(TuiEvent::Backend(BackendEvent::PreviewLoaded { data: d, .. }))) => {
                    data.push(d);
                    break;
                }
                Ok(Some(TuiEvent::Backend(BackendEvent::ExternalPreviewFailed {
                    error, ..
                }))) => {
                    failure = Some(error);
                    break;
                }
                Ok(Some(_)) => {}
                _ => break,
            }
        }
        (data, failure)
    }

    #[tokio::test]
    async fn test_external_ansi_text_is_parsed_not_sanitized_away() {
        let rule = test_rule(
            "printf '\\033[31mred\\033[0m plain'",
            PreviewerOutput::Text,
            PreviewerTextFormat::Ansi,
        );
        let (data, failure) = run_external(rule, ExternalPreviewConfig::default()).await;
        assert!(failure.is_none(), "unexpected failure: {:?}", failure);
        assert_eq!(data.len(), 1);
        match &data[0] {
            PreviewData::StyledText(lines) => {
                let spans = &lines[0].spans;
                assert_eq!(spans[0].content, "red");
                assert_eq!(spans[0].style.fg, Some(Color::Red));
                assert!(spans.iter().any(|span| span.content.contains("plain")));
            }
            other => panic!("expected styled text, got {:?}", other),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancellation_kills_previewer_process_group() {
        use crate::core::local::LocalBackend;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.txt");
        std::fs::write(&file, "hello").unwrap();
        let shell_marker = dir.path().join("shell.pid");
        let child_marker = dir.path().join("child.pid");
        let command = format!(
            "echo $$ > '{}'; sleep 30 & echo $! > '{}'; wait",
            shell_marker.display(),
            child_marker.display()
        );
        let rule = test_rule(&command, PreviewerOutput::Text, PreviewerTextFormat::Plain);
        let backend: Arc<dyn StorageBackend> = Arc::new(LocalBackend);
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let task = tokio::spawn(execute_external_preview(
            1,
            file,
            rule,
            backend,
            ExternalPreviewConfig::default(),
            1_000_000,
            4096,
            640,
            480,
            tx,
            token,
        ));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let (shell_pid, child_pid) = loop {
            let read_pid = |path: &Path| -> Option<i32> {
                std::fs::read_to_string(path)
                    .ok()
                    .and_then(|text| text.trim().parse::<i32>().ok())
            };
            if let (Some(shell), Some(child)) = (read_pid(&shell_marker), read_pid(&child_marker)) {
                break (shell, child);
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "previewer process group did not start"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("previewer cancellation hung")
            .expect("preview task panicked");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        for pid in [shell_pid, child_pid] {
            loop {
                if unsafe { libc::kill(pid, 0) } != 0 {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                    }
                    panic!("previewer process {pid} survived cancellation");
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

    #[tokio::test]
    async fn test_external_timeout_reports_failure() {
        let rule = test_rule("sleep 2", PreviewerOutput::Text, PreviewerTextFormat::Plain);
        let config = ExternalPreviewConfig {
            timeout_ms: 80,
            ..Default::default()
        };
        let started = std::time::Instant::now();
        let (data, failure) = run_external(rule, config).await;
        assert!(data.is_empty());
        assert!(failure.unwrap_or_default().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
