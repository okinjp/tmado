use anyhow::Result;
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use std::io::Write;
use std::num::NonZeroU16;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use vt100::Parser;

pub struct TerminalSession {
    pub pty_master: Box<dyn MasterPty + Send>,
    pub parser: Arc<Mutex<Parser>>,
    pub writer: Box<dyn Write + Send>,
    pub child: Box<dyn Child + Send + Sync>,
    exited: bool,
    output_version: Arc<AtomicU64>,
    output_done: Arc<AtomicBool>,
}

impl TerminalSession {
    pub fn new(command: &str, cwd: &std::path::Path, rows: u16, cols: u16) -> Result<Self> {
        let pty_system = native_pty_system();
        let pty_pair = pty_system.openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;

        let mut cmd = CommandBuilder::new("sh");
        cmd.args(["-c", command]);
        cmd.cwd(cwd);

        let child = pty_pair.slave.spawn_command(cmd)?;
        let writer = pty_pair.master.take_writer()?;

        let rows_nz = NonZeroU16::new(rows.max(1)).expect("rows is at least 1");
        let cols_nz = NonZeroU16::new(cols.max(1)).expect("cols is at least 1");
        let parser = Arc::new(Mutex::new(Parser::new(rows_nz, cols_nz, 1000)));
        let parser_clone = Arc::clone(&parser);
        let mut reader = pty_pair.master.try_clone_reader()?;
        let output_version = Arc::new(AtomicU64::new(0));
        let version_clone = Arc::clone(&output_version);
        let output_done = Arc::new(AtomicBool::new(false));
        let done_clone = Arc::clone(&output_done);

        thread::spawn(move || {
            let mut buffer = [0u8; 8192];
            while let Ok(n) = reader.read(&mut buffer) {
                if n == 0 {
                    break;
                }
                let mut parser = parser_clone.lock().unwrap();
                parser.process(&buffer[..n]);
                version_clone.fetch_add(1, Ordering::Release);
            }
            done_clone.store(true, Ordering::Release);
        });

        Ok(Self {
            pty_master: pty_pair.master,
            parser,
            writer,
            child,
            exited: false,
            output_version,
            output_done,
        })
    }

    pub fn resize(&self, rows: u16, cols: u16) -> Result<()> {
        self.pty_master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let mut parser = self.parser.lock().unwrap();
        parser.set_size(
            NonZeroU16::new(rows.max(1)).expect("rows is at least 1"),
            NonZeroU16::new(cols.max(1)).expect("cols is at least 1"),
        );
        Ok(())
    }

    pub fn version(&self) -> u64 {
        self.output_version.load(Ordering::Acquire)
    }

    pub fn output_finished(&self) -> bool {
        self.output_done.load(Ordering::Acquire)
    }

    pub fn send_input(&mut self, input: &[u8]) -> Result<()> {
        self.writer.write_all(input)?;
        self.writer.flush()?;
        Ok(())
    }

    pub fn check_exit(&mut self) -> Option<(bool, u32)> {
        match self.child.try_wait() {
            Ok(Some(status)) => {
                self.exited = true;
                Some((status.success(), status.exit_code()))
            }
            Ok(None) => None,
            Err(error) => {
                log::warn!("Failed to poll terminal child: {}", error);
                self.exited = true;
                Some((false, 1))
            }
        }
    }

    /// Return non-empty trailing lines of the terminal screen, capped by
    /// line count and byte size. Used only for in-memory task failure details.
    pub fn screen_tail(&self, max_lines: usize, max_bytes: usize) -> String {
        let parser = self.parser.lock().unwrap();
        let contents = parser.screen().contents();
        let mut lines: Vec<&str> = contents
            .lines()
            .map(|line| line.trim_end())
            .filter(|line| !line.trim().is_empty())
            .rev()
            .take(max_lines)
            .collect();
        lines.reverse();
        let joined = lines.join("\n");
        if joined.len() <= max_bytes {
            return joined;
        }
        let mut start = joined.len().saturating_sub(max_bytes);
        while start < joined.len() && !joined.is_char_boundary(start) {
            start += 1;
        }
        format!("…{}", &joined[start..])
    }

    pub fn kill(&mut self) -> Result<()> {
        if !self.exited {
            self.exited = true;
            #[cfg(unix)]
            if let Some(pid) = self.child.process_id() {
                unsafe {
                    libc::kill(-(pid as libc::pid_t), libc::SIGHUP);
                    libc::kill(-(pid as libc::pid_t), libc::SIGTERM);
                }
            }
            let _ = self.child.kill();
        }
        Ok(())
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        if !self.exited {
            let _ = self.child.kill();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_resize_updates_parser_size() -> Result<()> {
        let dir = tempdir()?;
        let session = TerminalSession::new("exec sleep 1", dir.path(), 5, 20)?;
        let size = session.parser.lock().unwrap().screen().size();
        assert_eq!((size.0.get(), size.1.get()), (5, 20));
        session.resize(12, 40)?;
        let size = session.parser.lock().unwrap().screen().size();
        assert_eq!((size.0.get(), size.1.get()), (12, 40));
        Ok(())
    }

    #[test]
    fn test_terminal_prompt_echo_suppression_and_screen_tail() -> Result<()> {
        let dir = tempdir()?;
        let mut session = TerminalSession::new(
            "stty -echo; printf 'Password: '; read pw; echo \"LEN:${#pw}\"",
            dir.path(),
            5,
            60,
        )?;
        std::thread::sleep(std::time::Duration::from_millis(150));
        session.send_input(b"secret\n")?;
        let mut found = false;
        for _ in 0..200 {
            {
                let parser = session.parser.lock().unwrap();
                if parser.screen().contents().contains("LEN:6") {
                    found = true;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(found, "prompt command did not finish");
        let contents = session.parser.lock().unwrap().screen().contents();
        assert!(contents.contains("Password:"));
        assert!(!contents.contains("secret"));
        let tail = session.screen_tail(10, 1024);
        assert!(tail.contains("LEN:6"));
        session.kill()?;
        Ok(())
    }
}
