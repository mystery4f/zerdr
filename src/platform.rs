//! Platform services: terminal raw mode, console signals, and executable checks.

use std::path::Path;
use std::time::Duration;

use crate::error::{Error, Result};

pub(crate) fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        std::fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    }
    #[cfg(windows)]
    {
        std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
    }
}

pub(crate) struct TerminalReader {
    stdin: std::io::Stdin,
    #[cfg(unix)]
    saved: Option<nix::sys::termios::Termios>,
    #[cfg(windows)]
    saved: Option<u32>,
    polling: bool,
}

impl TerminalReader {
    #[cfg(unix)]
    pub(crate) fn enter() -> Result<Self> {
        use std::io::IsTerminal;
        use std::os::fd::AsFd;

        use nix::sys::termios::{self, SetArg};

        let stdin = std::io::stdin();
        if !stdin.is_terminal() {
            return Ok(Self {
                stdin,
                saved: None,
                polling: false,
            });
        }
        let saved = termios::tcgetattr(stdin.as_fd()).map_err(|error| {
            Error::User(format!("failed to read the terminal attributes: {error}"))
        })?;
        let mut raw = saved.clone();
        termios::cfmakeraw(&mut raw);
        termios::tcsetattr(stdin.as_fd(), SetArg::TCSANOW, &raw).map_err(|error| {
            Error::User(format!(
                "failed to switch the terminal to raw mode: {error}"
            ))
        })?;
        Ok(Self {
            stdin,
            saved: Some(saved),
            polling: true,
        })
    }

    #[cfg(windows)]
    pub(crate) fn enter() -> Result<Self> {
        use std::io::IsTerminal;
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::System::Console::{
            ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT, ENABLE_QUICK_EDIT_MODE,
            ENABLE_VIRTUAL_TERMINAL_INPUT, GetConsoleMode, SetConsoleMode,
        };

        let stdin = std::io::stdin();
        if !stdin.is_terminal() {
            return Ok(Self {
                stdin,
                saved: None,
                polling: false,
            });
        }
        let handle = stdin.as_raw_handle();
        let mut saved = 0u32;
        if unsafe { GetConsoleMode(handle, &mut saved) } == 0 {
            return Err(Error::User(format!(
                "failed to read the terminal attributes: {}",
                std::io::Error::last_os_error()
            )));
        }
        let raw = (saved
            & !(ENABLE_LINE_INPUT
                | ENABLE_ECHO_INPUT
                | ENABLE_PROCESSED_INPUT
                | ENABLE_QUICK_EDIT_MODE))
            | ENABLE_VIRTUAL_TERMINAL_INPUT;
        if unsafe { SetConsoleMode(handle, raw) } == 0 {
            return Err(Error::User(format!(
                "failed to switch the terminal to raw mode: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(Self {
            stdin,
            saved: Some(saved),
            polling: true,
        })
    }

    pub(crate) fn is_raw(&self) -> bool {
        self.saved.is_some()
    }

    pub(crate) fn flush_pending_input(&self) {
        use std::io::IsTerminal;

        if !self.stdin.is_terminal() {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsFd;

            use nix::sys::termios::{self, FlushArg};

            let _ = termios::tcflush(self.stdin.as_fd(), FlushArg::TCIFLUSH);
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;

            use windows_sys::Win32::System::Console::FlushConsoleInputBuffer;

            let _ = unsafe { FlushConsoleInputBuffer(self.stdin.as_raw_handle()) };
        }
    }

    pub(crate) fn restore(&mut self) {
        #[cfg(unix)]
        if let Some(saved) = self.saved.take() {
            use std::os::fd::AsFd;

            use nix::sys::termios::{self, SetArg};

            let _ = termios::tcsetattr(self.stdin.as_fd(), SetArg::TCSANOW, &saved);
            self.polling = false;
        }
        #[cfg(windows)]
        if let Some(saved) = self.saved.take() {
            use std::os::windows::io::AsRawHandle;

            use windows_sys::Win32::System::Console::SetConsoleMode;

            let _ = unsafe { SetConsoleMode(self.stdin.as_raw_handle(), saved) };
            self.polling = false;
        }
    }

    #[cfg(unix)]
    pub(crate) fn woken(&mut self, interval: Duration) -> Result<Option<Vec<u8>>> {
        use std::os::fd::AsFd;

        use nix::errno::Errno;
        use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

        if !self.polling {
            std::thread::sleep(interval);
            return Ok(None);
        }
        let timeout = PollTimeout::try_from(interval).unwrap_or(PollTimeout::MAX);
        let mut fds = [PollFd::new(self.stdin.as_fd(), PollFlags::POLLIN)];
        match poll(&mut fds, timeout) {
            Ok(0) | Err(Errno::EINTR) => return Ok(None),
            Ok(_) => {}
            Err(error) => {
                return Err(Error::User(format!(
                    "failed to wait for the thread terminal: {error}"
                )));
            }
        }
        let readable = fds[0]
            .revents()
            .is_some_and(|events| events.contains(PollFlags::POLLIN));
        if !readable {
            self.polling = false;
            return Ok(None);
        }
        let mut buffer = [0u8; 512];
        match nix::unistd::read(self.stdin.as_fd(), &mut buffer) {
            Ok(0) => {
                self.polling = false;
                Ok(None)
            }
            Ok(count) => Ok(Some(buffer[..count].to_vec())),
            Err(Errno::EINTR | Errno::EAGAIN) => Ok(None),
            Err(error) => Err(Error::User(format!(
                "failed to read the thread terminal: {error}"
            ))),
        }
    }

    #[cfg(windows)]
    pub(crate) fn woken(&mut self, interval: Duration) -> Result<Option<Vec<u8>>> {
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Console::ReadConsoleW;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;

        if !self.polling {
            std::thread::sleep(interval);
            return Ok(None);
        }
        let handle = self.stdin.as_raw_handle();
        let milliseconds = u32::try_from(interval.as_millis()).unwrap_or(u32::MAX);
        if unsafe { WaitForSingleObject(handle, milliseconds) } != WAIT_OBJECT_0 {
            return Ok(None);
        }
        let mut wide = [0u16; 256];
        let mut count = 0u32;
        if unsafe {
            ReadConsoleW(
                handle,
                wide.as_mut_ptr().cast(),
                wide.len() as u32,
                &mut count,
                std::ptr::null(),
            )
        } == 0
        {
            self.polling = false;
            return Ok(None);
        }
        if count == 0 {
            self.polling = false;
            return Ok(None);
        }
        let text = String::from_utf16_lossy(&wide[..count as usize]);
        Ok(Some(text.into_bytes()))
    }
}

#[cfg(unix)]
pub(crate) struct Signals {
    inner: signal_hook::iterator::Signals,
}

#[cfg(unix)]
impl Signals {
    pub(crate) fn new() -> Result<Self> {
        use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM};

        let inner = signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGHUP])
            .map_err(|error| Error::User(format!("failed to register signal handlers: {error}")))?;
        Ok(Self { inner })
    }

    pub(crate) fn has_pending(&mut self) -> bool {
        self.inner.pending().next().is_some()
    }
}

#[cfg(windows)]
pub(crate) struct Signals;

#[cfg(windows)]
impl Signals {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self)
    }

    pub(crate) fn has_pending(&mut self) -> bool {
        false
    }
}

#[cfg(unix)]
pub(crate) struct SignalForwarder {
    handle: signal_hook::iterator::Handle,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl SignalForwarder {
    pub(crate) fn new(child_pid: u32) -> Result<Self> {
        use nix::sys::signal::{Signal, kill};
        use nix::unistd::Pid;
        use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM};

        let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGHUP])
            .map_err(|error| Error::User(format!("failed to register signal handlers: {error}")))?;
        let handle = signals.handle();
        let thread = std::thread::spawn(move || {
            for signal in signals.forever() {
                if let Ok(signal) = Signal::try_from(signal) {
                    let _ = kill(Pid::from_raw(child_pid as i32), signal);
                }
            }
        });
        Ok(Self {
            handle,
            thread: Some(thread),
        })
    }
}

#[cfg(unix)]
impl Drop for SignalForwarder {
    fn drop(&mut self) {
        self.handle.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(windows)]
static CONSOLE_CTRL_HANDLERS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(windows)]
unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> i32 {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};

    // The console broadcasts Ctrl+C to every process attached to it, so the child
    // Herdr client sees it on its own. Returning handled keeps zerdr alive to observe
    // the child exit instead of dying first.
    if matches!(ctrl_type, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
        1
    } else {
        0
    }
}

#[cfg(windows)]
pub(crate) struct SignalForwarder;

#[cfg(windows)]
impl SignalForwarder {
    pub(crate) fn new(_child_pid: u32) -> Result<Self> {
        use std::sync::atomic::Ordering;

        use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

        if CONSOLE_CTRL_HANDLERS.fetch_add(1, Ordering::SeqCst) == 0
            && unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), 1) } == 0
        {
            CONSOLE_CTRL_HANDLERS.fetch_sub(1, Ordering::SeqCst);
            return Err(Error::User(format!(
                "failed to register console control handlers: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(Self)
    }
}

#[cfg(windows)]
impl Drop for SignalForwarder {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;

        use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

        if CONSOLE_CTRL_HANDLERS.fetch_sub(1, Ordering::SeqCst) == 1 {
            unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), 0) };
        }
    }
}
