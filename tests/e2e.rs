use anyhow::Result;
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use vt100::Parser;

struct TuiSession {
    child: Option<Box<dyn Child + Send + Sync>>,
    writer: Option<Box<dyn Write + Send>>,
    master: Option<Box<dyn MasterPty + Send>>,
    parser: Arc<Mutex<Parser>>,
    raw: Arc<Mutex<Vec<u8>>>,
    reader_thread: Option<thread::JoinHandle<()>>,
    root: TempDir,
}

impl TuiSession {
    fn spawn(root: TempDir, cwd: &Path, config_toml: Option<&str>) -> Result<Self> {
        let home = root.path().join("home");
        let xdg_config = root.path().join("xdg_config");
        let xdg_cache = root.path().join("xdg_cache");
        let xdg_state = root.path().join("xdg_state");
        fs::create_dir_all(&home)?;
        fs::create_dir_all(cwd)?;
        if let Some(config) = config_toml {
            fs::write(cwd.join("tmado.toml"), config)?;
        }

        let pty_system = native_pty_system();
        let pair = pty_system.openpty(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_tmado"));
        cmd.args(["-y", "--path", "."]);
        cmd.cwd(cwd);
        cmd.env("HOME", &home);
        cmd.env("XDG_CONFIG_HOME", &xdg_config);
        cmd.env("XDG_CACHE_HOME", &xdg_cache);
        cmd.env("XDG_STATE_HOME", &xdg_state);
        cmd.env("TERM", "screen-256color");
        cmd.env_remove("TERM_PROGRAM");
        cmd.env_remove("LC_TERMINAL");
        cmd.env_remove("WEZTERM_EXECUTABLE");
        cmd.env_remove("WEZTERM_PANE");
        cmd.env_remove("TMUX");
        cmd.env_remove("TMADO_NO_CONFIG_SAMPLE");
        let child = pair.slave.spawn_command(cmd)?;
        drop(pair.slave);

        let writer = pair.master.take_writer()?;
        let mut reader = pair.master.try_clone_reader()?;
        let parser = Arc::new(Mutex::new(Parser::new(30, 100, 0)));
        let raw = Arc::new(Mutex::new(Vec::new()));
        let parser_clone = Arc::clone(&parser);
        let raw_clone = Arc::clone(&raw);
        let reader_thread = thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        parser_clone.lock().unwrap().process(&buf[..n]);
                        raw_clone.lock().unwrap().extend_from_slice(&buf[..n]);
                    }
                }
            }
        });

        Ok(Self {
            child: Some(child),
            writer: Some(writer),
            master: Some(pair.master),
            parser,
            raw,
            reader_thread: Some(reader_thread),
            root,
        })
    }

    fn root_path(&self) -> &Path {
        self.root.path()
    }

    fn screen_text(&self) -> String {
        self.parser.lock().unwrap().screen().contents()
    }

    fn raw_output(&self) -> Vec<u8> {
        self.raw.lock().unwrap().clone()
    }

    fn send(&mut self, bytes: &[u8]) -> Result<()> {
        let writer = self.writer.as_mut().expect("pty writer closed");
        writer.write_all(bytes)?;
        writer.flush()?;
        Ok(())
    }

    fn wait_for<F>(&self, timeout: Duration, predicate: F) -> Result<String>
    where
        F: Fn(&str) -> bool,
    {
        let start = Instant::now();
        loop {
            let text = self.screen_text();
            if predicate(&text) {
                return Ok(text);
            }
            if start.elapsed() > timeout {
                anyhow::bail!("timed out waiting for screen condition. Screen:\n{}", text);
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn wait_for_raw<F>(&self, timeout: Duration, predicate: F) -> Result<()>
    where
        F: Fn(&[u8]) -> bool,
    {
        let start = Instant::now();
        loop {
            if predicate(&self.raw_output()) {
                return Ok(());
            }
            if start.elapsed() > timeout {
                anyhow::bail!("timed out waiting for raw output condition");
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn wait_exit(&mut self, timeout: Duration) -> Result<()> {
        let start = Instant::now();
        if let Some(child) = self.child.as_mut() {
            loop {
                if let Some(status) = child.try_wait()? {
                    if !status.success() {
                        anyhow::bail!("tmado exited with failure: {:?}", status);
                    }
                    return Ok(());
                }
                if start.elapsed() > timeout {
                    anyhow::bail!("timed out waiting for tmado exit");
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
        Ok(())
    }
}

impl Drop for TuiSession {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.writer.take();
        self.master.take();
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("visual")
        .join(name)
}

#[test]
fn e2e_startup_navigation_and_text_preview() -> Result<()> {
    let root = tempfile::tempdir()?;
    let cwd = root.path().join("cwd");
    fs::create_dir_all(&cwd)?;
    fs::write(cwd.join("a_first.txt"), "first preview content")?;
    fs::write(cwd.join("b_second.txt"), "second preview content")?;

    let mut session = TuiSession::spawn(root, &cwd, None)?;
    session.wait_for(Duration::from_secs(5), |s| {
        s.contains("Files") && s.contains("a_first.txt") && s.contains("first preview content")
    })?;
    session.send(b"\x1b[B")?;
    session.wait_for(Duration::from_secs(5), |s| {
        s.contains("second preview content")
    })?;
    session.send(b"q")?;
    session.wait_exit(Duration::from_secs(3))?;
    Ok(())
}

#[test]
fn e2e_copy_to_explicit_tab_destination_name() -> Result<()> {
    let root = tempfile::tempdir()?;
    let cwd = root.path().join("cwd");
    fs::create_dir_all(cwd.join("z_dest"))?;
    fs::write(cwd.join("a_source.txt"), b"transfer contents")?;
    let config = r#"
show_current = false
show_dotdot = false

[[actions]]
name = "Copy"
operation = "copy"
recursive = true
"#;
    let mut session = TuiSession::spawn(root, &cwd, Some(config))?;
    session.wait_for(Duration::from_secs(5), |s| s.contains("transfer contents"))?;
    session.send(b"a")?;
    session.wait_for(Duration::from_secs(5), |s| s.contains("Actions"))?;
    session.send(b"\x1b[F\r")?;
    session.wait_for(Duration::from_secs(5), |s| s.contains("destination"))?;
    session.send(b"tab://1/z_dest/renamed.txt\r\r")?;

    let target = cwd.join("z_dest/renamed.txt");
    let start = Instant::now();
    loop {
        if fs::read(&target).ok().as_deref() == Some(b"transfer contents") {
            break;
        }
        if start.elapsed() > Duration::from_secs(5) {
            anyhow::bail!("copy did not finish. Screen:\n{}", session.screen_text());
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(fs::read(cwd.join("a_source.txt"))?, b"transfer contents");
    Ok(())
}

#[cfg(unix)]
#[test]
fn e2e_recursive_copy_resolves_conflicts_without_overwriting_symlinks() -> Result<()> {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir()?;
    let cwd = root.path().join("cwd");
    let source = cwd.join("a_source");
    let destination = cwd.join("z_dest/a_source");
    fs::create_dir_all(&source)?;
    fs::create_dir_all(&destination)?;
    fs::write(source.join("a.txt"), b"new-a")?;
    fs::write(source.join("b.txt"), b"new-b")?;
    fs::write(source.join("link.txt"), b"new-link")?;
    fs::write(destination.join("a.txt"), b"old-a")?;
    fs::write(destination.join("b.txt"), b"old-b")?;
    let sentinel = root.path().join("sentinel");
    fs::write(&sentinel, b"preserve")?;
    symlink(&sentinel, destination.join("link.txt"))?;
    let config = r#"
show_current = false
show_dotdot = false

[[actions]]
name = "Copy"
operation = "copy"
recursive = true
"#;
    let mut session = TuiSession::spawn(root, &cwd, Some(config))?;
    session.wait_for(Duration::from_secs(5), |s| s.contains("a_source"))?;
    session.send(b"a")?;
    session.wait_for(Duration::from_secs(5), |s| s.contains("Actions"))?;
    session.send(b"\x1b[F\r")?;
    session.wait_for(Duration::from_secs(5), |s| s.contains("destination"))?;
    session.send(b"tab://1/z_dest\r\r")?;
    session.wait_for(Duration::from_secs(5), |s| s.contains("needs conflict"))?;
    session.send(b"t")?;
    session.wait_for(Duration::from_secs(5), |s| s.contains("Tasks"))?;
    session.send(b"\r")?;
    let screen = session.wait_for(Duration::from_secs(5), |s| {
        s.contains("Transfer conflicts") && s.contains("/a_source/a.txt")
    })?;
    let row = screen
        .lines()
        .position(|line| line.contains("[ ]") && line.contains("/a_source/a.txt"))
        .ok_or_else(|| anyhow::anyhow!("conflict row not visible:\n{screen}"))?
        + 1;
    session.send(b"S")?;
    session.send(format!("\x1b[<0;4;{row}M\x1b[<0;4;{row}m").as_bytes())?;
    session.send(b"o\r")?;

    let start = Instant::now();
    loop {
        if fs::read(destination.join("a.txt")).ok().as_deref() == Some(b"new-a")
            && fs::read(destination.join("b (copy).txt")).ok().as_deref() == Some(b"new-b")
            && fs::read(destination.join("link (copy).txt"))
                .ok()
                .as_deref()
                == Some(b"new-link")
        {
            break;
        }
        if start.elapsed() > Duration::from_secs(5) {
            anyhow::bail!(
                "conflict copy did not finish. Screen:\n{}",
                session.screen_text()
            );
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(fs::read(destination.join("b.txt"))?, b"old-b");
    assert!(fs::symlink_metadata(destination.join("link.txt"))?
        .file_type()
        .is_symlink());
    assert_eq!(fs::read(sentinel)?, b"preserve");
    Ok(())
}

#[test]
fn e2e_syntax_highlighting_emits_colors() -> Result<()> {
    let root = tempfile::tempdir()?;
    let cwd = root.path().join("cwd");
    fs::create_dir_all(&cwd)?;
    fs::write(
        cwd.join("a_code.rs"),
        "// sample\nfn main() { let x = \"hello\"; println!(\"{}\", 42); }\n",
    )?;

    let session = TuiSession::spawn(root, &cwd, None)?;
    let text = session.wait_for(Duration::from_secs(5), |s| {
        s.contains("fn main") && s.contains("hello")
    })?;
    assert!(
        text.contains("Preview: a_code.rs"),
        "title missing: {}",
        text
    );
    session.wait_for_raw(Duration::from_secs(5), |raw| {
        raw.windows(5).any(|window| window == b"38;2;")
    })?;
    Ok(())
}

#[test]
fn e2e_image_preview_protocols_and_zoom_guide() -> Result<()> {
    let cases = ["halfblocks", "sixel", "kitty", "iterm2"];
    for protocol in cases {
        let root = tempfile::tempdir()?;
        let cwd = root.path().join("cwd");
        fs::create_dir_all(&cwd)?;
        fs::copy(fixture("generated_color_bars.png"), cwd.join("a.png"))?;
        let config = format!("[preview]\nprotocol = \"{}\"\n", protocol);
        let mut session = TuiSession::spawn(root, &cwd, Some(&config))?;
        session.wait_for(Duration::from_secs(5), |s| {
            s.contains("Preview: a.png") && s.contains("100%")
        })?;
        match protocol {
            "halfblocks" => {
                session.wait_for(Duration::from_secs(5), |s| {
                    s.contains('▀') || s.contains('▄')
                })?;
            }
            "sixel" => {
                session.wait_for_raw(Duration::from_secs(5), |raw| {
                    raw.windows(2).any(|window| window == b"\x1bP")
                })?;
            }
            "kitty" => {
                session.wait_for_raw(Duration::from_secs(5), |raw| {
                    raw.windows(3).any(|window| window == b"\x1b_G")
                })?;
            }
            "iterm2" => {
                session.wait_for_raw(Duration::from_secs(5), |raw| {
                    raw.windows(19)
                        .any(|window| window == b"\x1b]1337;File=inline=")
                })?;
            }
            _ => {}
        }

        if protocol == "halfblocks" {
            session.send(b"\t")?;
            session.send(b"z")?;
            session.wait_for(Duration::from_secs(5), |s| s.contains("110%"))?;
            session.send(b"h")?;
            session.wait_for(Duration::from_secs(5), |s| s.contains("Preview (Image)"))?;
            session.send(b"h")?;
            session.wait_for(Duration::from_secs(5), |s| !s.contains("Preview (Image)"))?;
            // Return focus from Preview to Explorer before quitting.
            session.send(b"\t")?;
            session.wait_for(Duration::from_secs(5), |s| s.contains("[Arrows] Nav"))?;
        }
        session.send(b"q")?;
        session.wait_exit(Duration::from_secs(3))?;
    }
    Ok(())
}

#[test]
fn e2e_archive_preview() -> Result<()> {
    let root = tempfile::tempdir()?;
    let cwd = root.path().join("cwd");
    fs::create_dir_all(&cwd)?;
    {
        let file = fs::File::create(cwd.join("a_archive.zip"))?;
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip.start_file("docs/readme.txt", options)?;
        zip.write_all(b"hello archive")?;
        zip.start_file("src/main.rs", options)?;
        zip.write_all(b"fn main() {}")?;
        zip.finish()?;
    }

    let session = TuiSession::spawn(root, &cwd, None)?;
    session.wait_for(Duration::from_secs(5), |s| {
        s.contains("docs/readme.txt") && s.contains("src/main.rs")
    })?;
    Ok(())
}

#[test]
fn e2e_compressed_tar_previews() -> Result<()> {
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_path("docs/inside.txt")?;
    header.set_size(5);
    header.set_cksum();
    builder.append(&header, b"hello".as_slice())?;
    builder.finish()?;
    let tar = builder.into_inner()?;

    for extension in ["tar.zst", "tar.xz", "tar.bz2"] {
        let compressed = match extension {
            "tar.zst" => zstd::stream::encode_all(tar.as_slice(), 0)?,
            "tar.xz" => {
                let mut writer =
                    lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(6))?;
                writer.write_all(&tar)?;
                writer.finish()?
            }
            _ => {
                let mut writer =
                    bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
                writer.write_all(&tar)?;
                writer.finish()?
            }
        };
        let root = tempfile::tempdir()?;
        let cwd = root.path().join("cwd");
        fs::create_dir_all(&cwd)?;
        fs::write(cwd.join(format!("archive.{extension}")), compressed)?;
        let session = TuiSession::spawn(root, &cwd, None)?;
        session.wait_for(Duration::from_secs(5), |s| s.contains("docs/inside.txt"))?;
    }
    Ok(())
}

#[test]
fn e2e_external_previewer_overrides_and_falls_back_to_compressed_tar() -> Result<()> {
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_path("builtin-entry.txt")?;
    header.set_size(5);
    header.set_cksum();
    builder.append(&header, b"hello".as_slice())?;
    builder.finish()?;
    let compressed = zstd::stream::encode_all(builder.into_inner()?.as_slice(), 0)?;

    for (command, expected) in [
        ("printf external-rule", "external-rule"),
        ("false", "builtin-entry.txt"),
    ] {
        let root = tempfile::tempdir()?;
        let cwd = root.path().join("cwd");
        fs::create_dir_all(&cwd)?;
        fs::write(cwd.join("archive.tar.zst"), &compressed)?;
        let config_dir = root.path().join("xdg_config/tmado");
        fs::create_dir_all(&config_dir)?;
        fs::write(
            config_dir.join("config.toml"),
            format!(
                "[preview.external]\nauto_load = \"local\"\n\
                 [[previewers]]\nname = \"archive\"\nmatch = [\"*.tar.zst\"]\n\
                 output = \"text\"\ncommand = \"{command}\"\n"
            ),
        )?;
        let session = TuiSession::spawn(root, &cwd, None)?;
        session.wait_for(Duration::from_secs(5), |s| s.contains(expected))?;
    }
    Ok(())
}

#[test]
fn e2e_hot_reload_adds_new_file() -> Result<()> {
    let root = tempfile::tempdir()?;
    let cwd = root.path().join("cwd");
    fs::create_dir_all(&cwd)?;
    fs::write(cwd.join("a_base.txt"), "base\n")?;

    let session = TuiSession::spawn(root, &cwd, None)?;
    session.wait_for(Duration::from_secs(5), |s| s.contains("a_base.txt"))?;
    fs::write(cwd.join("b_new.txt"), "new\n")?;
    session.wait_for(Duration::from_secs(5), |s| s.contains("b_new.txt"))?;
    Ok(())
}

#[test]
fn e2e_search_task_flow() -> Result<()> {
    let root = tempfile::tempdir()?;
    let cwd = root.path().join("cwd");
    fs::create_dir_all(&cwd)?;
    fs::write(cwd.join("a_match.txt"), "needle content")?;
    fs::write(cwd.join("b_other.txt"), "other content")?;

    let mut session = TuiSession::spawn(root, &cwd, None)?;
    session.wait_for(Duration::from_secs(5), |s| s.contains("a_match.txt"))?;
    session.send(b"s")?;
    session.wait_for(Duration::from_secs(5), |s| s.contains("Search Keyword"))?;
    for ch in "needle".bytes() {
        session.send(&[ch])?;
    }
    session.send(b"\r")?;
    // Keyword search is asynchronous; poll by pressing 'r' (jump to last
    // result) until the result view appears.
    let start = Instant::now();
    loop {
        if session.screen_text().contains("Search Results") {
            break;
        }
        session.send(b"r")?;
        if start.elapsed() > Duration::from_secs(5) {
            anyhow::bail!(
                "timed out waiting for search result view. Screen:\n{}",
                session.screen_text()
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
    session.wait_for(Duration::from_secs(5), |s| {
        s.contains("Search Results") && s.contains("a_match.txt")
    })?;
    Ok(())
}

#[test]
fn e2e_mouse_selection_and_context_menu() -> Result<()> {
    let root = tempfile::tempdir()?;
    let cwd = root.path().join("cwd");
    fs::create_dir_all(&cwd)?;
    fs::write(cwd.join("a_first.txt"), "AAA")?;
    fs::write(cwd.join("b_second.txt"), "BBB")?;

    let mut session = TuiSession::spawn(root, &cwd, None)?;
    let screen = session.wait_for(Duration::from_secs(5), |s| {
        s.contains("AAA") && s.contains("b_second.txt")
    })?;
    let row = screen
        .lines()
        .position(|line| {
            line.chars()
                .take(40)
                .collect::<String>()
                .contains("b_second.txt")
        })
        .ok_or_else(|| anyhow::anyhow!("second file not visible in list"))?
        + 1;
    session.send(format!("\x1b[<0;4;{row}M\x1b[<0;4;{row}m").as_bytes())?;
    session.wait_for(Duration::from_secs(5), |s| s.contains("BBB"))?;
    session.send(format!("\x1b[<2;4;{row}M\x1b[<2;4;{row}m").as_bytes())?;
    session.wait_for(Duration::from_secs(5), |s| s.contains("Actions"))?;
    Ok(())
}

#[test]
fn e2e_isolated_cache_and_config_paths() -> Result<()> {
    let root = tempfile::tempdir()?;
    let cwd = root.path().join("cwd");
    fs::create_dir_all(&cwd)?;
    fs::write(cwd.join("a.txt"), "hello")?;

    let session = TuiSession::spawn(root, &cwd, None)?;
    session.wait_for(Duration::from_secs(5), |s| s.contains("Files"))?;
    let root = session.root_path();
    assert!(
        root.join("xdg_cache/tmado/cache.db").is_file(),
        "cache DB should be created under XDG_CACHE_HOME"
    );
    assert!(
        root.join("xdg_config/tmado/config.toml").is_file(),
        "first-run config sample should be created under XDG_CONFIG_HOME"
    );
    assert!(
        !root.join("home/.cache/tmado/cache.db").exists(),
        "cache DB must not be created under HOME when XDG_CACHE_HOME is set"
    );
    assert!(
        !cwd.join("cache.db").exists(),
        "cache DB must not be created in the current directory"
    );
    assert!(
        !cwd.join("tmado.toml").exists(),
        "first-run config sample must go to XDG_CONFIG_HOME, not the current directory"
    );
    Ok(())
}
