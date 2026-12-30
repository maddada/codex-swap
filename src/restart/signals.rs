//! A supervisor stands where Codex itself used to, so what ends it must reach Codex.
//!
//! WHY: closing a terminal or stopping a session sends SIGHUP or SIGTERM to the process that was
//! started, which is the supervisor. Its default action ended it at once, and the kernel then
//! killed Codex (`PR_SET_PDEATHSIG`) in the middle of whatever it was writing. Both signals now go
//! on to Codex, which gets `GRACE` to finish. Ctrl-C and Ctrl-\ reach Codex from the terminal, so
//! the supervisor only has to outlive them.
use anyhow::{Context, Result};
use std::{
    fs::File,
    io,
    os::fd::{AsRawFd, FromRawFd, RawFd},
    process::{Child, ExitStatus},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    time::{Duration, Instant},
};

/// How long Codex has after the first signal before it is killed.
const GRACE: Duration = Duration::from_secs(5);
const PASSED_ON: [i32; 2] = [libc::SIGHUP, libc::SIGTERM];
const OUTLIVED: [i32; 2] = [libc::SIGINT, libc::SIGQUIT];

/// Where the handler writes a signal's number, -1 while no supervisor waits.
static PIPE: AtomicI32 = AtomicI32::new(-1);
/// Whether one of `PASSED_ON` came. A switch signals Codex itself and never the launcher, so any
/// that comes here means the end, also when Codex is just being moved to another account.
static ASKED_TO_END: AtomicBool = AtomicBool::new(false);

pub(super) fn asked_to_end() -> bool {
    ASKED_TO_END.load(Ordering::Relaxed)
}

extern "C" fn note(signal: i32) {
    ASKED_TO_END.store(true, Ordering::Relaxed);
    let fd = PIPE.load(Ordering::Relaxed);
    if fd >= 0 {
        unsafe {
            let errno = *libc::__errno_location();
            libc::write(fd, (&(signal as u8) as *const u8).cast(), 1);
            *libc::__errno_location() = errno;
        }
    }
}

extern "C" fn outlive(_: i32) {}

/// Holds both signals from before Codex starts until it has ended. A handler is not inherited, so
/// Codex starts with the usual ones; a signal the launcher was told to ignore stays ignored.
pub(super) struct Held {
    read: File,
    _write: File,
    before: Vec<(i32, libc::sigaction)>,
}

impl Held {
    pub(super) fn new() -> Result<Self> {
        let mut fds: [RawFd; 2] = [0; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err(io::Error::last_os_error()).context("prepare terminal supervisor signals");
        }
        let (read, write) = unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) };
        PIPE.store(write.as_raw_fd(), Ordering::Relaxed);
        let mut held = Self {
            read,
            _write: write,
            before: Vec::new(),
        };
        for (signals, handler) in [
            (PASSED_ON, note as extern "C" fn(i32)),
            (OUTLIVED, outlive as extern "C" fn(i32)),
        ] {
            for signal in signals {
                held.take(signal, handler)?;
            }
        }
        Ok(held)
    }

    fn take(&mut self, signal: i32, handler: extern "C" fn(i32)) -> Result<()> {
        unsafe {
            let mut before = std::mem::zeroed::<libc::sigaction>();
            if libc::sigaction(signal, std::ptr::null(), &mut before) != 0 {
                return Err(io::Error::last_os_error()).context("read a signal's action");
            }
            if before.sa_sigaction == libc::SIG_IGN {
                return Ok(());
            }
            let mut action = std::mem::zeroed::<libc::sigaction>();
            action.sa_sigaction = handler as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error()).context("hold a signal for Codex");
            }
            self.before.push((signal, before));
        }
        Ok(())
    }

    /// Waits for Codex, passing on what arrives, or arrived since `new`.
    pub(super) fn wait(&self, child: &mut Child) -> io::Result<ExitStatus> {
        let pid = child.id();
        // Whether Codex was reaped: its number may belong to another process from then on.
        let ended = Mutex::new(false);
        let send = |signal: i32| {
            let ended = ended.lock().unwrap_or_else(|e| e.into_inner());
            if !*ended {
                unsafe { libc::kill(pid as i32, signal) };
            }
            *ended
        };
        let mut done = [0; 2];
        if unsafe { libc::pipe2(done.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return child.wait();
        }
        let (done, finish) = unsafe { (File::from_raw_fd(done[0]), File::from_raw_fd(done[1])) };
        std::thread::scope(|scope| {
            scope.spawn(|| pass_on(self.read.as_raw_fd(), done.as_raw_fd(), &send));
            let status = wait_unreaped(pid).and_then(|()| {
                let mut ended = ended.lock().unwrap_or_else(|e| e.into_inner());
                *ended = true;
                child.wait()
            });
            drop(finish);
            status
        })
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        for (signal, before) in self.before.drain(..) {
            unsafe { libc::sigaction(signal, &before, std::ptr::null_mut()) };
        }
        PIPE.store(-1, Ordering::Relaxed);
    }
}

/// Returns once `pid` ended, leaving its number taken until `Child::wait` reaps it.
fn wait_unreaped(pid: u32) -> io::Result<()> {
    loop {
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
        let options = libc::WEXITED | libc::WNOWAIT;
        if unsafe { libc::waitid(libc::P_PID, pid, info.as_mut_ptr(), options) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Sends every signal noted in `signals` on, and SIGKILL once `GRACE` is over, until `done` closes.
fn pass_on(signals: RawFd, done: RawFd, send: &dyn Fn(i32) -> bool) {
    let mut until: Option<Instant> = None;
    loop {
        let left = until.map(|until| until.saturating_duration_since(Instant::now()));
        if left == Some(Duration::ZERO) {
            send(libc::SIGKILL);
            return;
        }
        let watch = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut fds = [watch(signals), watch(done)];
        let timeout = left.map_or(-1, |left| left.as_millis() as i32 + 1);
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
        if ready < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return;
        }
        if ready <= 0 {
            continue;
        }
        if fds[1].revents != 0 {
            return;
        }
        let mut noted = [0u8; 16];
        let read = unsafe { libc::read(signals, noted.as_mut_ptr().cast(), noted.len()) };
        for signal in noted.iter().take(read.max(0) as usize) {
            if send(i32::from(*signal)) {
                return;
            }
            until.get_or_insert_with(|| Instant::now() + GRACE);
        }
    }
}
