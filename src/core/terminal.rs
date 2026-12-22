use anyhow::Result;
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use vt100::Parser;

pub struct TerminalSession {
    pub pty_master: Box<dyn MasterPty + Send>,
    pub parser: Arc<Mutex<Parser>>,
    pub writer: Box<dyn Write + Send>,
    pub child: Box<dyn Child + Send + Sync>,
    exited: bool,
    output_version: Arc<AtomicU64>,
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
        
        let parser = Arc::new(Mutex::new(Parser::new(rows, cols, 1000)));
        let parser_clone = Arc::clone(&parser);
        let mut reader = pty_pair.master.try_clone_reader()?;
        let output_version = Arc::new(AtomicU64::new(0));
        let version_clone = Arc::clone(&output_version);

        thread::spawn(move || {
            let mut buffer = [0u8; 8192];
            while let Ok(n) = reader.read(&mut buffer) {
                if n == 0 { break; }
                let mut parser = parser_clone.lock().unwrap();
                parser.process(&buffer[..n]);
                version_clone.fetch_add(1, Ordering::Release);
            }
        });

        Ok(Self {
            pty_master: pty_pair.master,
            parser,
            writer,
            child,
            exited: false,
            output_version,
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
        parser.set_size(rows, cols);
        Ok(())
    }

    pub fn version(&self) -> u64 {
        self.output_version.load(Ordering::Acquire)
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

    pub fn kill(&mut self) -> Result<()> {
        if !self.exited {
            self.exited = true;
            self.child.kill()?;
        }
        Ok(())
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
        assert_eq!(session.parser.lock().unwrap().screen().size(), (5, 20));
        session.resize(12, 40)?;
        assert_eq!(session.parser.lock().unwrap().screen().size(), (12, 40));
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
