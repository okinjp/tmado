//! A controlling terminal for an SSH process whose protocol uses pipes.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::unix::AsyncFd;
use tokio::process::{Child, Command};

/// The child runs in its own session. The PTY is its controlling terminal,
/// while stdin and stdout remain available for the binary SFTP protocol.
pub(crate) struct SshPtyProcess {
    pub child: Child,
    pub master: Arc<AsyncFd<OwnedFd>>,
}

impl SshPtyProcess {
    pub fn spawn(mut command: Command) -> io::Result<Self> {
        let mut master = -1;
        let mut slave = -1;
        // BSD/macOS declares termp/winp as *mut; null_mut() also coerces to
        // *const on platforms such as Linux.
        if unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        } == -1
        {
            return Err(io::Error::last_os_error());
        }
        let master = unsafe { OwnedFd::from_raw_fd(master) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave) };
        set_flags(
            master.as_raw_fd(),
            libc::F_GETFL,
            libc::F_SETFL,
            libc::O_NONBLOCK,
        )?;
        set_flags(
            master.as_raw_fd(),
            libc::F_GETFD,
            libc::F_SETFD,
            libc::FD_CLOEXEC,
        )?;
        set_flags(
            slave.as_raw_fd(),
            libc::F_GETFD,
            libc::F_SETFD,
            libc::FD_CLOEXEC,
        )?;
        let slave_fd = slave.as_raw_fd();
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(slave.try_clone()?))
            .kill_on_drop(true);
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        // This fresh PTY master has never been registered with a reactor.
        let master = unsafe { AsyncFd::register(master)? };
        let child = command.spawn()?;
        Ok(Self {
            child,
            master: Arc::new(master),
        })
    }

    pub async fn kill(&mut self) {
        self.kill_group();
        let _ = self.child.kill().await;
    }

    fn kill_group(&self) {
        if let Some(pid) = self.child.id() {
            unsafe {
                libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
        }
    }
}

impl Drop for SshPtyProcess {
    fn drop(&mut self) {
        // The child's PID cannot be reused while it remains unreaped. Killing
        // the private process group also stops ProxyJump helpers on cancellation.
        self.kill_group();
    }
}

fn set_flags(
    fd: libc::c_int,
    get: libc::c_int,
    set: libc::c_int,
    flags: libc::c_int,
) -> io::Result<()> {
    let current = unsafe { libc::fcntl(fd, get) };
    if current == -1 || unsafe { libc::fcntl(fd, set, current | flags) } == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) async fn read_master(master: &AsyncFd<OwnedFd>, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        let mut ready = master.readable().await?;
        match ready.try_io(|fd| {
            let n =
                unsafe { libc::read(fd.get_ref().as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        }) {
            Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
            Ok(result) => return result,
            Err(_) => continue,
        }
    }
}

pub(crate) async fn write_master(master: &AsyncFd<OwnedFd>, bytes: &[u8]) -> io::Result<()> {
    let mut written = 0;
    while written < bytes.len() {
        let mut ready = master.writable().await?;
        match ready.try_io(|fd| {
            let n = unsafe {
                libc::write(
                    fd.get_ref().as_raw_fd(),
                    bytes[written..].as_ptr().cast(),
                    bytes.len() - written,
                )
            };
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        }) {
            Ok(Ok(0)) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(Ok(n)) => written += n,
            Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
            Ok(Err(error)) => return Err(error),
            Err(_) => continue,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::{timeout, Duration};

    #[tokio::test]
    async fn prompt_uses_controlling_terminal_and_protocol_uses_pipe() -> io::Result<()> {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "IFS= read -r request; [ \"$request\" = 'client-init' ] || exit 1; \
             stty -echo </dev/tty; printf 'Password: ' >/dev/tty; \
             IFS= read -r answer </dev/tty; \
             if [ \"$answer\" = 'test-secret' ]; then printf 'protocol-ok'; fi",
        ]);
        let mut process = SshPtyProcess::spawn(command)?;
        process
            .child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"client-init\n")
            .await?;
        let mut prompt = [0; 128];
        let n = timeout(
            Duration::from_secs(5),
            read_master(&process.master, &mut prompt),
        )
        .await??;
        assert_eq!(&prompt[..n], b"Password: ");
        write_master(&process.master, b"test-secret\n").await?;
        let mut protocol = Vec::new();
        timeout(
            Duration::from_secs(5),
            process
                .child
                .stdout
                .as_mut()
                .unwrap()
                .read_to_end(&mut protocol),
        )
        .await??;
        assert_eq!(protocol, b"protocol-ok");
        assert!(process.child.wait().await?.success());
        match timeout(
            Duration::from_secs(5),
            read_master(&process.master, &mut prompt),
        )
        .await?
        {
            Ok(n) => assert!(!prompt[..n]
                .windows(b"test-secret".len())
                .any(|s| s == b"test-secret")),
            Err(error) if error.raw_os_error() == Some(libc::EIO) => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    #[tokio::test]
    async fn dropping_process_stops_its_process_group() -> io::Result<()> {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 60 & printf ready >&2; wait"]);
        let mut process = SshPtyProcess::spawn(command)?;
        let mut stdout = process.child.stdout.take().unwrap();
        let mut prompt = [0; 32];
        let n = timeout(
            Duration::from_secs(5),
            read_master(&process.master, &mut prompt),
        )
        .await??;
        assert_eq!(&prompt[..n], b"ready");
        drop(process);
        let mut output = Vec::new();
        timeout(Duration::from_secs(5), stdout.read_to_end(&mut output)).await??;
        assert!(output.is_empty());
        Ok(())
    }
}
