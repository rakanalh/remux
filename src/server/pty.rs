use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use anyhow::{Context, Result};
#[cfg(not(target_os = "linux"))]
use nix::fcntl::{fcntl, FcntlArg, FdFlag};
use nix::pty::Winsize;
use nix::sys::signal::{self, Signal};
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::{self, ForkResult, Pid};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::io::unix::AsyncFd;
use tokio::io::Interest;

use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;

/// Held from opening a pane's terminal until its shell is forked, where the
/// terminal cannot be opened close-on-exec in one call, and across every
/// other fork the server makes ([`spawn_child`]), so that no fork can land
/// between the open and the `FD_CLOEXEC` that follows it.
#[cfg(not(target_os = "linux"))]
pub(crate) static OPEN_TO_FORK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Spawn a helper program: the `ssh` of a link, a usage CLI, the shell asked
/// for its environment. Off Linux, under [`OPEN_TO_FORK`]: a fork between a
/// pane's terminal open and its `FD_CLOEXEC` would hand that terminal to the
/// child. `spawn` is synchronous, and nothing else is taken under the guard.
/// It returns once the child has run `exec`, so look the program up first: a
/// lookup must not make new panes wait.
pub(crate) fn spawn_child(
    cmd: &mut tokio::process::Command,
) -> std::io::Result<tokio::process::Child> {
    #[cfg(not(target_os = "linux"))]
    let _open_to_fork = OPEN_TO_FORK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cmd.spawn()
}

/// Both ends of a new terminal, `(master, slave)`, sized `winsize` and
/// close-on-exec from the moment they exist.
///
/// A descriptor without `FD_CLOEXEC` is inherited by every process the
/// server forks, and kept across its `exec`. Two panes are created
/// concurrently (`spawn_pane` runs per connection, without the `panes`
/// lock), so a pane whose shell was forked while another pane's terminal was
/// open but not yet marked kept that pane's master and slave for good: its
/// shell could type into the other pane and read it, outside every check the
/// server makes on what reaches a pane, and the other pane's shell never saw
/// its hangup. Linux opens both ends with `O_CLOEXEC` in the call that
/// creates them. Elsewhere `posix_openpt` refuses `O_CLOEXEC`, so the pair is
/// opened and marked under [`OPEN_TO_FORK`], which the caller holds until it
/// has forked.
#[cfg(target_os = "linux")]
fn open_pty_pair(winsize: &Winsize) -> Result<(OwnedFd, OwnedFd)> {
    use std::os::fd::FromRawFd;
    let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
    // SAFETY: posix_openpt takes only flags; a non-negative result is a new
    // descriptor this function owns from here on.
    let raw = unsafe { libc::posix_openpt(flags) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error()).context("posix_openpt failed");
    }
    // SAFETY: `raw` is a new descriptor nothing else owns.
    let master = unsafe { OwnedFd::from_raw_fd(raw) };
    // SAFETY: both take a valid master descriptor.
    if unsafe { libc::grantpt(master.as_raw_fd()) } != 0
        || unsafe { libc::unlockpt(master.as_raw_fd()) } != 0
    {
        return Err(std::io::Error::last_os_error()).context("unlocking the PTY failed");
    }
    // SAFETY: TIOCGPTPEER takes open flags and returns a new descriptor for
    // the slave of this master, or -1.
    let raw = unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCGPTPEER, flags) };
    let slave = if raw >= 0 {
        // SAFETY: as above, a new descriptor nothing else owns.
        unsafe { OwnedFd::from_raw_fd(raw) }
    } else {
        // Kernels before 4.13 have no TIOCGPTPEER: open the slave by name,
        // still close-on-exec in the open itself.
        let mut name = [0 as libc::c_char; 128];
        // SAFETY: `name` is writable for its length, which bounds the write.
        if unsafe { libc::ptsname_r(master.as_raw_fd(), name.as_mut_ptr(), name.len()) } != 0 {
            return Err(std::io::Error::last_os_error()).context("ptsname_r failed");
        }
        // SAFETY: ptsname_r wrote a NUL-terminated path into `name`.
        let raw = unsafe { libc::open(name.as_ptr(), flags) };
        if raw < 0 {
            return Err(std::io::Error::last_os_error()).context("opening the PTY slave failed");
        }
        // SAFETY: as above.
        unsafe { OwnedFd::from_raw_fd(raw) }
    };
    // SAFETY: TIOCSWINSZ reads one winsize from the pointer.
    if unsafe {
        libc::ioctl(
            slave.as_raw_fd(),
            libc::TIOCSWINSZ,
            winsize as *const Winsize,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error()).context("sizing the PTY failed");
    }
    Ok((master, slave))
}

/// See the Linux version. The caller holds [`OPEN_TO_FORK`].
#[cfg(not(target_os = "linux"))]
fn open_pty_pair(winsize: &Winsize) -> Result<(OwnedFd, OwnedFd)> {
    let nix::pty::OpenptyResult { master, slave } =
        nix::pty::openpty(winsize, None).context("failed to open PTY pair")?;
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))
            .context("failed to set FD_CLOEXEC on the PTY pair")?;
    }
    Ok((master, slave))
}

/// Bytes for a pane's writer.
pub struct WriteJob {
    pub data: Vec<u8>,
    /// Told `true` once every byte is written, and `false` when the job was
    /// cancelled or abandoned first. Dropped unanswered if the writer exits.
    pub done: Option<oneshot::Sender<bool>>,
    pub cancel: Option<Arc<WriteCancel>>,
    /// The pane's terminal, opened from the slave side, whose input queue is
    /// flushed before `data` is written. The writer does it rather than the
    /// caller because only the writer knows a cancelled job before this one
    /// has stopped: a flush any earlier leaves room for that job's tail.
    pub flush_first: Option<Arc<std::fs::File>>,
}

impl From<Vec<u8>> for WriteJob {
    fn from(data: Vec<u8>) -> Self {
        WriteJob {
            data,
            done: None,
            cancel: None,
            flush_first: None,
        }
    }
}

/// Stops a [`WriteJob`]'s remaining bytes. The writer checks it before each
/// write and while it waits for room in the queue, and marks it written once
/// the last byte of a job carrying it is.
#[derive(Debug, Default)]
pub struct WriteCancel {
    flag: AtomicBool,
    wake: Notify,
    written: AtomicBool,
}

impl WriteCancel {
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        // `notify_one` keeps the wake for a writer that is not waiting yet.
        self.wake.notify_one();
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// Whether the last job handed over with this was written whole. Read
    /// together with an empty input queue, it says the program read all of
    /// it, where an empty queue alone could mean the job is still waiting in
    /// the writer.
    pub fn is_written(&self) -> bool {
        self.written.load(Ordering::SeqCst)
    }

    /// A new job carrying this is about to go to the writer.
    pub fn pending(&self) {
        self.written.store(false, Ordering::SeqCst);
    }
}

/// Represents an allocated PTY with a running child process.
pub struct Pty {
    /// The master side of the PTY pair.
    pub master_fd: OwnedFd,
    /// The PID of the child process running in the PTY.
    pub child_pid: Pid,
    /// The slave's device number, which is the controlling terminal of every
    /// process in the pane that has not moved to another one. Read before the
    /// fork because both sides close the slave straight after it.
    pub slave_dev: Option<libc::dev_t>,
    /// The slave's path, read before the fork like `slave_dev`. The server
    /// reopens the slave by it to see whether the pane's program has read
    /// what the server typed: that queue is the slave's input queue, which
    /// the master cannot see.
    pub slave_path: Option<std::path::PathBuf>,
}

/// Who the pane about to be spawned IS, as the child is told it.
///
/// Exported into the child's environment as `REMUX_SESSION` and `REMUX_PANE`,
/// the pair that makes `remux split` possible from inside a pane -- the
/// `TMUX`/`TMUX_PANE` equivalent. Without them a process in a pane knows only
/// that it is in *some* remux (`REMUX=1`), which is not enough to ask the server
/// for anything.
///
/// Borrowed rather than owned because it is consumed entirely before the fork
/// and never outlives the call.
#[derive(Debug, Clone, Copy)]
pub struct PaneIdentity<'a> {
    /// The session the pane belongs to, by name -- the same name `remux attach`
    /// takes, which is what makes it a usable CLI argument.
    pub session: &'a str,
    /// The pane id the child should report as its own, normally the pane's own.
    ///
    /// A PARAMETER rather than the pane's id because it has not always been the
    /// same thing: an **aux pane** -- a PTY in no layout tree, which is what the
    /// old file-manager `files` plugin ran -- named the pane it was spawned FOR,
    /// since "split me" is meaningless for a pane that is in no layout. Aux
    /// panes are gone, but the parameter stays honest about being the CALLER's
    /// answer rather than a derived one.
    pub pane: u64,
}

impl Pty {
    /// Spawn a new PTY with the given dimensions, optional command and
    /// arguments, and optional working directory.
    ///
    /// If `command` is `None`, the shell from `$SHELL` is used, falling back
    /// to `/bin/sh`. If `cwd` is `Some`, the child process starts in that
    /// directory; otherwise it inherits the parent's working directory.
    ///
    /// `args` is the argument vector AFTER argv[0] -- `["-R", "/tmp/f"]` for
    /// `nvim -R /tmp/f`. It also decides how argv[0] itself is presented, and
    /// the two cases are genuinely different programs:
    ///
    /// * **Empty** (every pane shell): argv[0] is `-<basename>`, the
    ///   leading-dash LOGIN convention, exactly as before this parameter
    ///   existed.
    /// * **Non-empty** (the `files` plugin's editor): argv[0] is the plain
    ///   basename. A leading dash tells a SHELL to source its login files; to
    ///   `vim` it is an unrecognised program name, and there is no reason to
    ///   hand one to a program that was invoked to edit a file.
    ///
    /// `identity` names the pane to the child via `REMUX_SESSION`/`REMUX_PANE`.
    /// `None` leaves both UNSET, which is a real answer and not a missing one:
    /// a pane the server cannot attribute to a session has no session to name,
    /// and `remux split` refuses politely on an unset `$REMUX_SESSION` rather
    /// than guessing one.
    ///
    /// # Safety
    ///
    /// This function uses `fork()` internally, which is inherently unsafe in
    /// multi-threaded programs. It should be called early, before spawning
    /// other threads, or with careful consideration of the fork-safety
    /// implications.
    pub fn spawn(
        cols: u16,
        rows: u16,
        command: Option<&str>,
        args: &[String],
        cwd: Option<&std::path::Path>,
        identity: Option<PaneIdentity<'_>>,
    ) -> Result<Pty> {
        // `args` is COUNTED, never printed. `server.log` is plaintext and never
        // pruned, and the only user-supplied args that reach here come from
        // `remux split -- <command line>`, which is exactly where a connection
        // string or an API key lives. See `handle_client_message`'s summary
        // match for the rule this follows.
        log::debug!(
            "pty: spawn cols={}, rows={}, command={:?}, {} arg(s), cwd={:?}, identity={:?}",
            cols,
            rows,
            command,
            args.len(),
            cwd,
            identity
        );

        let exec = ChildExec::prepare(command, args, cwd, identity)?;

        let winsize = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };

        // Held through the fork below, where the open cannot be atomic.
        #[cfg(not(target_os = "linux"))]
        let _open_to_fork = OPEN_TO_FORK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (master, slave) = open_pty_pair(&winsize)?;

        // A pane without a recorded slave only loses a diagnostic in sender
        // attribution, so a failed `fstat` does not refuse the spawn.
        let slave_dev = match nix::sys::stat::fstat(slave.as_raw_fd()) {
            Ok(st) => Some(st.st_rdev),
            Err(e) => {
                log::warn!("pty: fstat of the slave failed: {e}");
                None
            }
        };

        let slave_path = match nix::unistd::ttyname(&slave) {
            Ok(path) => Some(path),
            Err(e) => {
                log::warn!("pty: ttyname of the slave failed: {e}");
                None
            }
        };

        // SAFETY: the child runs `exec_child` alone, which makes only
        // async-signal-safe calls on data `exec` prepared above and never
        // returns. See `ChildExec` for why that matters.
        match unsafe { unistd::fork() }.context("fork failed")? {
            ForkResult::Child => unsafe { exec_child(&exec, slave.as_raw_fd()) },
            ForkResult::Parent { child } => {
                // -- Parent process --
                // Close the slave side; we only communicate through the master.
                drop(slave);

                log::debug!("pty: child process spawned with pid={}", child);

                Ok(Pty {
                    master_fd: master,
                    child_pid: child,
                    slave_dev,
                    slave_path,
                })
            }
        }
    }

    /// Read output from the PTY master asynchronously.
    ///
    /// Returns the bytes read, or an empty vec on EOF.
    pub async fn read_output(&self) -> Result<Vec<u8>> {
        let fd = self.master_fd.as_raw_fd();

        // Set non-blocking mode, required by AsyncFd.
        // SAFETY: The fd is valid as long as self.master_fd is alive.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }

        // A `BorrowedFd` rather than a bare `RawFd` in a wrapper: this genuinely
        // IS a borrow -- `&self` outlives the await -- and saying so in the type
        // is what makes it safe. The wrapper it replaced carried no lifetime, so
        // the compiler could not tell this legitimate borrow from the one in
        // `start_reader` that outlived its descriptor and cost a pane every byte
        // of its output. Dropping a `BorrowedFd` closes nothing, so the
        // `into_inner()` dance that used to guard each exit is gone too.
        //
        // SAFETY: `fd` comes from `self.master_fd`, which `&self` keeps alive
        // for the whole of this function.
        let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
        // SAFETY: the same `&self` borrow keeps `master_fd` open and unchanged
        // until this function returns, and `async_fd` is a local dropped first.
        let async_fd = unsafe { AsyncFd::register_with_interest(borrowed, Interest::READABLE) }
            .map_err(std::io::Error::from)
            .context("AsyncFd creation failed")?;

        let mut buf = vec![0u8; 4096];

        loop {
            let mut guard = async_fd
                .readable()
                .await
                .context("waiting for readable failed")?;

            match guard.try_io(|inner| {
                // SAFETY: The fd is valid for the lifetime of the Pty struct,
                // and we are reading into a properly sized buffer.
                let n = unsafe {
                    libc::read(
                        inner.as_raw_fd(),
                        buf.as_mut_ptr() as *mut libc::c_void,
                        buf.len(),
                    )
                };
                if n < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            }) {
                Ok(Ok(0)) => {
                    return Ok(Vec::new());
                }
                Ok(Ok(n)) => {
                    return Ok(buf[..n].to_vec());
                }
                Ok(Err(e)) => {
                    return Err(e).context("read from PTY master failed");
                }
                Err(_would_block) => {
                    // Spurious wakeup; try again.
                    continue;
                }
            }
        }
    }

    /// Write input bytes to the PTY master, synchronously.
    ///
    /// **Tests only, and the `cfg` is the enforcement rather than a convention.**
    /// This loop is written as if the descriptor were blocking, and it is not:
    /// [`start_reader`] sets `O_NONBLOCK` on a `try_clone`d master, a dup shares
    /// the open file description, so the flag lands on the pane's one and only
    /// master. The first `EAGAIN` -- the slave's input queue is a few KB and the
    /// program in the pane has not drained it -- therefore returned `Err` with
    /// the remainder SILENTLY DROPPED, and the daemon's callers logged the error
    /// and carried on without telling the client. That is the truncated (and,
    /// when the very first `write` was the one to block, vanished) paste.
    ///
    /// The daemon writes through [`start_writer`]'s queue instead. Compiling
    /// this away outside tests is what makes it impossible to reintroduce the
    /// bug by reaching for the obvious-looking method.
    ///
    /// The unit tests below keep it because they write a handful of bytes to a
    /// PTY nobody is reading yet, which never blocks -- and because several of
    /// them are plain `#[test]`s with no runtime to spawn a writer task on.
    #[cfg(test)]
    pub fn write_input(&self, data: &[u8]) -> Result<()> {
        let mut offset = 0;
        while offset < data.len() {
            let written = nix::unistd::write(&self.master_fd, &data[offset..])
                .context("write to PTY master failed")?;
            offset += written;
        }
        Ok(())
    }

    /// Resize the PTY to the given dimensions.
    ///
    /// This sends a `TIOCSWINSZ` ioctl to the master fd and then delivers
    /// `SIGWINCH` to the child process group so it can react to the new size.
    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        let winsize = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };

        // SAFETY: TIOCSWINSZ is a well-defined ioctl for setting window size.
        // The master fd is valid and the winsize struct is properly initialized.
        let ret = unsafe {
            libc::ioctl(
                self.master_fd.as_raw_fd(),
                libc::TIOCSWINSZ as libc::c_ulong,
                &winsize as *const Winsize,
            )
        };
        if ret == -1 {
            return Err(std::io::Error::last_os_error()).context("TIOCSWINSZ ioctl failed");
        }

        // Send SIGWINCH to the child process group so the shell re-reads the
        // terminal size.
        let _ = signal::killpg(self.child_pid, Signal::SIGWINCH);

        Ok(())
    }

    /// Check if the child process has exited without blocking.
    ///
    /// Returns `Some(exit_code)` if the child has exited, `None` if it is
    /// still running.
    pub fn try_wait(&self) -> Result<Option<i32>> {
        match waitpid(self.child_pid, Some(WaitPidFlag::WNOHANG)).context("waitpid failed")? {
            WaitStatus::Exited(_, code) => Ok(Some(code)),
            WaitStatus::Signaled(_, sig, _) => Ok(Some(128 + sig as i32)),
            WaitStatus::StillAlive => Ok(None),
            _ => Ok(None),
        }
    }
}

/// Everything a pane's child needs between `fork` and `exec`, built in the
/// parent.
///
/// The server is multi-threaded, and the child of a fork in a multi-threaded
/// process may only make async-signal-safe calls until it execs: a lock that
/// another thread held at the moment of the fork stays held for ever on the
/// child's side, because the thread that would release it does not exist
/// there. The locks in question are real and busy: std's environment lock,
/// which every `env::var` and every `Command` spawn in the server takes, the
/// allocator's and the logger's. A child that blocked on one never reached
/// `exec`, ran on with the server's signal handlers, so SIGTERM did nothing,
/// and held every descriptor the server had, its listening socket included,
/// so the next server refused to start.
///
/// So the parent builds argv, the environment, the paths `execvp` would try,
/// the working directory and every failure message here, and the child only
/// reads them.
///
/// It holds raw pointers into its own strings, so it is not `Send`: build it
/// on the thread that forks.
struct ChildExec {
    /// Where to `execve`, in order, as `execvp` searches: the command alone
    /// when it names a path, else each `PATH` entry joined to it.
    candidates: Vec<std::ffi::CString>,
    _argv: Vec<std::ffi::CString>,
    argv: Vec<*const libc::c_char>,
    /// For a candidate that is not an executable format (`ENOEXEC`): the same
    /// command run by `/bin/sh`, which is what `execvp` does with it.
    sh: std::ffi::CString,
    sh_argv: Vec<Vec<*const libc::c_char>>,
    _envp: Vec<std::ffi::CString>,
    envp: Vec<*const libc::c_char>,
    /// `Some` when a working directory was asked for. Its inner `None` is one
    /// that cannot be a C string, which fails like a directory that does not
    /// exist: the child falls back to `home`.
    cwd: Option<Option<std::ffi::CString>>,
    home: Option<std::ffi::CString>,
    /// Descriptors above stderr are closed below this when `close_range` is
    /// not available.
    fd_bound: libc::c_int,
    failure_prefix: Vec<u8>,
    failures: Vec<(i32, Vec<u8>)>,
}

impl ChildExec {
    fn prepare(
        command: Option<&str>,
        args: &[String],
        cwd: Option<&std::path::Path>,
        identity: Option<PaneIdentity<'_>>,
    ) -> Result<Self> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let c_args: Vec<CString> = args
            .iter()
            .map(|a| CString::new(a.as_str()))
            .collect::<std::result::Result<_, _>>()
            .context("an argument for the pane's command contains a NUL byte")?;

        let shell = match command {
            Some(cmd) => cmd.to_string(),
            #[cfg(not(test))]
            None => std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string()),
            // A unit test never runs the user's own shell, which would source
            // the user's rc files. See `paths::sandbox::pane_env`.
            #[cfg(test)]
            None => "/bin/sh".to_string(),
        };

        // Spawn the shell as a LOGIN shell. By convention, a shell
        // treats itself as a login shell when its argv[0] begins with a
        // leading dash (e.g. "-zsh"). This is what tmux/screen and
        // login(1) do, and it ensures login-only init files such as
        // ~/.zprofile, ~/.zlogin and ~/.bash_profile are sourced.
        // We still exec the real binary at the shell's path, but present its
        // argv[0] as "-<basename>".
        //
        // Only when there are no ARGUMENTS, though, and the two halves
        // of that fail in opposite and equally quiet ways -- which is
        // why this comment is here and must not be tidied away as
        // restating the code:
        //
        // * a dash-prefixed `vim` is a program name `vim` does not
        //   recognise, so the pane dies with an error nobody expects;
        // * a shell WITHOUT the dash starts perfectly and silently
        //   stops sourcing `~/.zprofile`, `~/.zlogin` and
        //   `~/.bash_profile`. Nothing fails. The user's PATH is just
        //   quietly different in remux than everywhere else, months
        //   after anyone would connect that to this line.
        let shell_basename = std::path::Path::new(&shell)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(shell.as_str());
        let argv0 = if c_args.is_empty() {
            format!("-{shell_basename}")
        } else {
            shell_basename.to_string()
        };
        let mut argv_owned =
            vec![CString::new(argv0).context("the pane's command contains a NUL byte")?];
        argv_owned.extend(c_args);
        let argv = nul_terminated(&argv_owned);

        // `execvp`'s search, decided here: a name with a `/` is used as it
        // is, anything else is tried in each `PATH` entry, an empty entry
        // meaning the working directory, with the C library's default `PATH`
        // when there is none.
        let candidates: Vec<CString> = if shell.is_empty() || shell.contains('\0') {
            Vec::new()
        } else if shell.contains('/') {
            vec![CString::new(shell.as_str()).context("the pane's command contains a NUL byte")?]
        } else {
            let path =
                std::env::var_os("PATH").unwrap_or_else(|| std::ffi::OsString::from(DEFAULT_PATH));
            path.as_bytes()
                .split(|&b| b == b':')
                .filter_map(|dir| {
                    let mut full = dir.to_vec();
                    if !full.is_empty() {
                        full.push(b'/');
                    }
                    full.extend_from_slice(shell.as_bytes());
                    CString::new(full).ok()
                })
                .collect()
        };
        let sh = CString::new("/bin/sh").context("building /bin/sh")?;
        let sh_argv = candidates
            .iter()
            .map(|candidate| {
                let mut v = vec![sh.as_ptr(), candidate.as_ptr()];
                v.extend(argv_owned[1..].iter().map(|a| a.as_ptr()));
                v.push(std::ptr::null());
                v
            })
            .collect();

        // The parent's environment with the pane's own variables set over it,
        // exactly as the child used to `set_var` them: TERM to match the
        // escape sequences Remux generates; REMUX=1 so a `remux` launched in
        // the pane knows it is nested (tmux's $TMUX, zellij's $ZELLIJ); and
        // REMUX_SESSION/REMUX_PANE, which say WHICH remux and are what lets a
        // script ask the server for a split. Those two are left as inherited,
        // not set to "", when there is no identity: `remux split` tells "not
        // in a pane" from "in a pane" by their PRESENCE.
        let mut vars: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os().collect();
        // Under test the child starts from a short allow-list rather than the
        // whole environment, so that no inherited variable can make its shell
        // run the user's code. See `paths::sandbox::pane_inherits`.
        #[cfg(test)]
        vars.retain(|(k, _)| crate::paths::sandbox::pane_inherits(k));
        let mut set = |key: &str, value: &str| {
            let value = std::ffi::OsString::from(value);
            match vars.iter_mut().find(|(k, _)| k == key) {
                Some((_, v)) => *v = value,
                None => vars.push((key.into(), value)),
            }
        };
        set("TERM", "xterm-256color");
        set("REMUX", "1");
        if let Some(id) = identity {
            set("REMUX_SESSION", id.session);
            set("REMUX_PANE", &id.pane.to_string());
        }
        // Last, so that under test the sandbox values win over anything set
        // above or inherited.
        #[cfg(test)]
        for (key, value) in crate::paths::sandbox::pane_env() {
            set(key, &value);
        }
        let envp_owned: Vec<CString> = vars
            .iter()
            .filter_map(|(k, v)| {
                let mut entry = k.as_bytes().to_vec();
                entry.push(b'=');
                entry.extend_from_slice(v.as_bytes());
                CString::new(entry).ok()
            })
            .collect();
        let envp = nul_terminated(&envp_owned);

        // The requested directory, falling back to $HOME when it cannot be
        // entered.
        let cwd = cwd.map(|dir| CString::new(dir.as_os_str().as_bytes()).ok());
        #[cfg(not(test))]
        let home = std::env::var("HOME")
            .ok()
            .and_then(|h| CString::new(h).ok());
        #[cfg(test)]
        let home = CString::new(crate::paths::sandbox::home().into_os_string().as_bytes()).ok();

        let fd_bound = {
            // SAFETY: `getrlimit` only writes the struct it is given.
            let mut lim = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            let got = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } == 0;
            if got && lim.rlim_cur != libc::RLIM_INFINITY {
                lim.rlim_cur.min(FD_BOUND_CAP as libc::rlim_t) as libc::c_int
            } else {
                FD_BOUND_CAP
            }
        };

        // Deliberately NOT a panic when the exec fails. This is a forked
        // child, so unwinding runs the parent's hooks in a process that shares
        // its memory image, and the user would read a Rust backtrace in the
        // pane instead of the name of the program that could not be started.
        let failure_prefix = format!("remux: cannot run {shell:?}: ").into_bytes();
        let failures = [
            libc::ENOENT,
            libc::EACCES,
            libc::ENOEXEC,
            libc::ENOTDIR,
            libc::ELOOP,
            libc::ENAMETOOLONG,
            libc::E2BIG,
            libc::ENOMEM,
            libc::ETXTBSY,
            libc::EISDIR,
            libc::EPERM,
            libc::EIO,
            libc::EINVAL,
        ]
        .into_iter()
        .map(|code| {
            let mut msg = failure_prefix.clone();
            msg.extend_from_slice(
                std::io::Error::from_raw_os_error(code)
                    .to_string()
                    .as_bytes(),
            );
            msg.extend_from_slice(b"\r\n");
            (code, msg)
        })
        .collect();

        Ok(ChildExec {
            candidates,
            _argv: argv_owned,
            argv,
            sh,
            sh_argv,
            _envp: envp_owned,
            envp,
            cwd,
            home,
            fd_bound,
            failure_prefix,
            failures,
        })
    }
}

/// The C library's `PATH` when there is none, which `execvp` would search.
#[cfg(target_os = "macos")]
const DEFAULT_PATH: &str = "/usr/bin:/bin";
#[cfg(not(target_os = "macos"))]
const DEFAULT_PATH: &str = "/bin:/usr/bin";

/// The most descriptors the child closes one by one, when it cannot close
/// them all at once. A descriptor numbered above it would survive into the
/// pane. Descriptors are allocated lowest-free, so one gets that high only
/// with that many open at once, or by a `dup2` to a high number, and remux
/// does neither.
const FD_BOUND_CAP: libc::c_int = 65536;

/// `strings` as a NUL-terminated array of pointers into them, for `execve`.
fn nul_terminated(strings: &[std::ffi::CString]) -> Vec<*const libc::c_char> {
    let mut ptrs: Vec<_> = strings.iter().map(|s| s.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    ptrs
}

/// The pane's side of the fork: it makes the slave its controlling terminal
/// and its stdio, drops everything else it inherited, and execs.
///
/// # Safety
///
/// Called only in the child of `fork`, with `slave` open. Every call in here
/// is async-signal-safe and nothing allocates: see [`ChildExec`].
unsafe fn exec_child(exec: &ChildExec, slave: std::os::fd::RawFd) -> ! {
    if libc::setsid() == -1 || libc::ioctl(slave, libc::TIOCSCTTY as libc::c_ulong, 0) == -1 {
        libc::_exit(1);
    }
    for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        // `dup2` clears `FD_CLOEXEC` on the descriptor it creates, except
        // when the slave ALREADY is one of 0, 1 or 2: `dup2(fd, fd)` changes
        // nothing, so the flag set before the fork would survive and `exec`
        // would close the pane's own terminal. Clearing it keeps the pane's
        // stdio working whatever number the slave was given.
        if libc::dup2(slave, fd) == -1 || libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
            libc::_exit(1);
        }
    }
    // Everything else the child inherited is the server's: its listening
    // socket, its clients' sockets, other panes' masters. `FD_CLOEXEC` covers
    // them only on a platform that sets it atomically, which macOS does not
    // for an accepted socket.
    close_from(3, exec.fd_bound);
    // The server's handlers, and the signals it blocks, are the server's:
    // `exec` resets a handler but keeps an ignored signal and the mask, and
    // the program in the pane should start as a terminal's would.
    reset_signals();

    if let Some(dir) = &exec.cwd {
        let entered = dir.as_ref().is_some_and(|d| libc::chdir(d.as_ptr()) == 0);
        if !entered {
            if let Some(home) = &exec.home {
                libc::chdir(home.as_ptr());
            }
        }
    }

    // `execvp`'s rules, which it does not promise to follow without
    // allocating: an error that says this candidate is not the program moves
    // on to the next one, EACCES is remembered and wins over a later
    // ENOENT, ENOEXEC runs the file with /bin/sh, and anything else ends
    // the search.
    let mut err = libc::ENOENT;
    let mut denied = false;
    let mut searched_all = true;
    for (i, path) in exec.candidates.iter().enumerate() {
        libc::execve(path.as_ptr(), exec.argv.as_ptr(), exec.envp.as_ptr());
        err = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::ENOENT);
        match err {
            libc::ENOEXEC => {
                libc::execve(
                    exec.sh.as_ptr(),
                    exec.sh_argv[i].as_ptr(),
                    exec.envp.as_ptr(),
                );
                err = std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::ENOENT);
                searched_all = false;
                break;
            }
            libc::EACCES => denied = true,
            libc::ENOENT | libc::ENOTDIR | libc::ESTALE | libc::ENODEV | libc::ETIMEDOUT => {}
            _ => {
                searched_all = false;
                break;
            }
        }
    }
    if searched_all && denied {
        err = libc::EACCES;
    }
    write_failure(exec, err);
    libc::_exit(127) // 127 = "command not found", as a shell reports it
}

/// Close every descriptor from `low` up. Linux's `close_range` does it in one
/// call; elsewhere, or on a kernel without it, one at a time below `bound`.
unsafe fn close_from(low: libc::c_int, bound: libc::c_int) {
    #[cfg(target_os = "linux")]
    if libc::syscall(
        libc::SYS_close_range,
        low as libc::c_uint,
        libc::c_uint::MAX,
        0,
    ) == 0
    {
        return;
    }
    for fd in low..bound {
        libc::close(fd);
    }
}

/// Every signal back to its default action, and none blocked.
unsafe fn reset_signals() {
    #[cfg(target_os = "linux")]
    const NSIG: libc::c_int = 65;
    #[cfg(not(target_os = "linux"))]
    const NSIG: libc::c_int = 32;
    let mut action: libc::sigaction = std::mem::zeroed();
    action.sa_sigaction = libc::SIG_DFL;
    libc::sigemptyset(&mut action.sa_mask);
    for sig in 1..NSIG {
        if sig != libc::SIGKILL && sig != libc::SIGSTOP {
            libc::sigaction(sig, &action, std::ptr::null_mut());
        }
    }
    let mut none: libc::sigset_t = std::mem::zeroed();
    libc::sigemptyset(&mut none);
    libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
}

/// The failure message for `err` on stderr, which is the pane here, from
/// the ones `ChildExec` formatted, or its prefix and the bare error number.
unsafe fn write_failure(exec: &ChildExec, err: i32) {
    let write = |bytes: &[u8]| {
        libc::write(libc::STDERR_FILENO, bytes.as_ptr().cast(), bytes.len());
    };
    if let Some((_, msg)) = exec.failures.iter().find(|(code, _)| *code == err) {
        write(msg);
        return;
    }
    let mut digits = [0u8; 12];
    let mut at = digits.len();
    let mut n = err.unsigned_abs();
    loop {
        at -= 1;
        digits[at] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    write(&exec.failure_prefix);
    write(b"os error ");
    write(&digits[at..]);
    write(b"\r\n");
}

impl Drop for Pty {
    fn drop(&mut self) {
        // Best-effort kill of the child process.
        let _ = signal::kill(self.child_pid, Signal::SIGHUP);
        // ...and then get out of the way. The signalled child needs a moment to
        // die before its status can be collected, and this `Drop` is reached
        // from `reap_panes` with the daemon's `panes` lock held: waiting here
        // blocks a runtime thread while that lock is held. The file-manager
        // sidebar panel closes a pane and opens another on every directory
        // change, so that would put a stall under a lock on a routine user
        // action -- harder to attribute later than the zombies it fixes.
        //
        // Nothing is shared with the spawned closure but the pid. That pid is
        // not necessarily ours to collect, and it is not a race we need to win:
        // see `reap_child`, which explains why another waiter getting there
        // first is the expected case rather than a problem.
        //
        // Two properties of `spawn_blocking` worth knowing, both read out of
        // tokio 1.50.0 rather than assumed:
        //
        // - On a runtime that has begun shutting down, the closure is NEVER
        //   RUN. `blocking::pool::spawn_task` shuts the task down and returns
        //   `SpawnError::ShuttingDown`, and the caller deliberately hands back a
        //   `JoinHandle` that never resolves ("Compat: do not panic here"). So
        //   the reap is LOST, not deferred -- and the `Err(_)` arm below does
        //   not cover it, because `Handle::try_current()` still succeeds while a
        //   runtime is shutting down. Harmless only because the process is on
        //   its way out and init reparents and reaps every zombie it leaves.
        // - `spawn_blocking` PANICS on `SpawnError::NoThreads`, i.e. when the OS
        //   refuses a new thread and none is free. Remote, but a panic inside a
        //   `Drop` that is itself running during an unwind aborts the process.
        let pid = self.child_pid;
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn_blocking(move || reap_child(pid));
            }
            // No runtime at all: nothing left to stall, so wait inline. Blocking
            // briefly is fine here; leaking is not.
            Err(_) => reap_child(pid),
        }
    }
}

/// How long [`reap_child`] waits for a signalled child before escalating, and
/// again before giving up.
///
/// 20ms is the WORST case, not the usual one: the loop polls at 1ms and returns
/// the instant the child is collected, so a shell exiting on SIGHUP costs 1-3ms.
/// Only a child that survives both SIGHUP and SIGKILL -- uninterruptible sleep --
/// pays the full bound.
///
/// It is bounded at all because of where this can run. On the normal path that
/// is a blocking-pool thread, which must not be parked for ever on a child that
/// will not die; on the no-runtime fallback it is `Drop` itself, which the
/// daemon reaches holding the `panes` lock, and a `Drop` that can hang is worth
/// nothing at all.
const REAP_WAIT: std::time::Duration = std::time::Duration::from_millis(20);
const REAP_POLL: std::time::Duration = std::time::Duration::from_millis(1);

/// Wait for an already-signalled child so it does not linger as a zombie.
///
/// A single `waitpid(WNOHANG)` right after the signal is not enough, and that is
/// what this replaced: the child has not exited yet at that instant, so the wait
/// reports `StillAlive`, the child dies a moment later, and nothing ever collects
/// its status. Every pane closed while its shell was still running left a
/// `<defunct>` entry behind for the life of the server -- which the file-manager
/// sidebar panel turns from a curiosity into a real leak, since it kills and
/// respawns its pane every time the focused pane's directory changes.
///
/// Always the SPECIFIC pid, never `waitpid(-1, ..)`: a wildcard reaper would
/// steal children that other code is waiting for.
///
/// **This is not the only waiter, and usually not the winning one.**
/// [`reap_panes`] calls [`Pty::try_wait`] on the same pid immediately before
/// dropping the `Pty`, to read the exit code -- and on the commonest path of all
/// (the PTY channel disconnected *because* the child died) that call collects it
/// and frees the pid before this ever runs. `ECHILD` is therefore SUCCESS, and it
/// is matched explicitly rather than swept up with every other errno, so that a
/// genuine failure is logged instead of silently reading as "reaped".
///
/// [`reap_panes`]: crate::server::daemon
fn reap_child(pid: Pid) {
    for stage in 0..2 {
        let deadline = std::time::Instant::now() + REAP_WAIT;
        loop {
            match waitpid(pid, Some(WaitPidFlag::WNOHANG)) {
                // Still running: keep polling until this stage's deadline.
                Ok(WaitStatus::StillAlive) => {}
                // Collected here.
                Ok(_) => return,
                // Already collected elsewhere -- see the note above.
                Err(nix::errno::Errno::ECHILD) => return,
                Err(e) => {
                    log::warn!("pty: waitpid({pid}) failed: {e}");
                    return;
                }
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(REAP_POLL);
        }
        // SIGHUP was declined (or arrived while the child was blocked on a
        // signal-ignoring path); escalate once.
        if stage == 0 {
            let _ = signal::kill(pid, Signal::SIGKILL);
        }
    }
    log::warn!("pty: child {pid} did not exit after SIGKILL; leaving it unreaped");
}

/// How long a PTY task waits for a readiness event before asking the descriptor
/// directly.
///
/// The reader and the writer both normally wait on the reactor and are woken the
/// moment the master is ready. On macOS that cannot be relied on. Tokio's
/// `AsyncFd` is kqueue there, and tmux's `osdep-darwin.c` disables both kqueue and
/// poll on the grounds that they "don't work on anything except socket file
/// descriptors". The observed symptom: a pane created from the session manager
/// while nobody was attached stayed blank for 4.7 hours on a user's Mac, with its
/// shell's prompt already written to the master, and bytes started flowing 1ms
/// after the first keystroke was WRITTEN to that same descriptor.
///
/// One second is a compromise between the two ways this can be wrong. Shorter
/// costs a syscall per pane per interval for ever on the platforms where readiness
/// works perfectly; longer is how long a pane can stay blank on the platform where
/// it does not.
const READINESS_FALLBACK: std::time::Duration = std::time::Duration::from_secs(1);

/// What one direct read of a PTY master found.
#[derive(Debug)]
enum FallbackRead {
    /// Bytes were waiting although no readiness event ever arrived.
    Data(usize),
    /// The slave side is closed and the pane's child is gone.
    Eof,
    /// Nothing was waiting, which is the answer whenever readiness works.
    WouldBlock,
    Failed(std::io::Error),
}

/// Read a PTY master directly, without going through the reactor.
///
/// Called only from the reader task and only after [`READINESS_FALLBACK`] passed
/// with no readiness event, so there is still exactly one reader of the
/// descriptor and no interleaving to reason about.
///
/// A partial read is not drained here. One read per interval is enough to unstick
/// a pane whose readiness never arrives, and draining in a loop would put an
/// unbounded read loop on a path that runs against every idle pane.
fn fallback_read(fd: BorrowedFd<'_>, buf: &mut [u8]) -> FallbackRead {
    // SAFETY: `fd` is an open descriptor borrowed for this call, and `buf` is a
    // slice whose length bounds the read.
    let n = unsafe {
        libc::read(
            fd.as_raw_fd(),
            buf.as_mut_ptr() as *mut libc::c_void,
            buf.len(),
        )
    };
    if n > 0 {
        return FallbackRead::Data(n as usize);
    }
    if n == 0 {
        return FallbackRead::Eof;
    }
    let err = std::io::Error::last_os_error();
    // `ErrorKind` rather than a match on `EAGAIN` and `EWOULDBLOCK`: the two are
    // the same value on Linux, so listing both is an unreachable pattern there.
    if err.kind() == std::io::ErrorKind::WouldBlock {
        FallbackRead::WouldBlock
    } else {
        FallbackRead::Failed(err)
    }
}

/// Spawn a background tokio task that continuously reads from the PTY master
/// and sends output chunks through a channel.
///
/// Returns the task handle and the receiving end of the channel.
///
/// Takes an **owned** descriptor -- give it a `dup` of the master, not the
/// master itself -- and closes it when the task ends. There is no safety
/// contract left for the caller to honour, and that is the point: this used to
/// ask the caller to keep a borrowed fd alive for the task's lifetime, nobody
/// could, and the fd number was reissued to the next PTY while this task's epoll
/// registration still held it. See the comment on `AsyncFd` below.
/// One read from a PTY master.
#[derive(Debug)]
pub struct PtyChunk {
    pub data: Vec<u8>,
    /// The terminal's foreground process group when the reader woke for these
    /// bytes, before it read them. `None` when it could not be read.
    ///
    /// Sampled here, and not when the daemon processes the bytes, because a
    /// program that writes its title and exits has usually handed the
    /// terminal back to the shell by the time the daemon gets to them, and a
    /// later sample would attribute the program's title to the shell.
    pub foreground: Option<i32>,
    pub sampled_at: std::time::Instant,
    /// The foreground group again, read after these bytes, and only when they
    /// hold a title (`OSC 0` / `OSC 2`). A reader that woke for earlier bytes,
    /// such as the echo of a command line, can read the command's title in the
    /// same read while the command is still running, and this is what sees it.
    pub foreground_after: Option<i32>,
}

/// Whether `data` holds the start of an `OSC 0` or `OSC 2` title.
fn holds_title(data: &[u8]) -> bool {
    data.windows(4).any(|w| w == b"\x1b]0;" || w == b"\x1b]2;")
}

fn make_chunk(
    data: &[u8],
    foreground: Option<i32>,
    sampled_at: std::time::Instant,
    fd: BorrowedFd<'_>,
) -> PtyChunk {
    let foreground_after = if holds_title(data) {
        foreground_of(fd).0
    } else {
        None
    };
    PtyChunk {
        data: data.to_vec(),
        foreground,
        sampled_at,
        foreground_after,
    }
}

/// The foreground process group of the terminal on `fd`, and when it was read.
pub(crate) fn foreground_of(fd: BorrowedFd<'_>) -> (Option<i32>, std::time::Instant) {
    let fg = nix::unistd::tcgetpgrp(fd).ok().map(|p| p.as_raw());
    (fg, std::time::Instant::now())
}

pub fn start_reader(master_fd: OwnedFd) -> (JoinHandle<()>, mpsc::UnboundedReceiver<PtyChunk>) {
    let raw = master_fd.as_raw_fd();
    log::debug!("pty: start_reader watching fd={raw}");

    // Set the fd to non-blocking mode, which is required by AsyncFd.
    // SAFETY: `master_fd` owns a valid descriptor for the whole call.
    unsafe {
        let flags = libc::fcntl(raw, libc::F_GETFL);
        libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }

    let (tx, rx) = mpsc::unbounded_channel();

    let handle = tokio::spawn(async move {
        let mut buf = vec![0u8; 4096];

        // The task OWNS its descriptor -- a `dup` of the master the caller made
        // for it -- and this is load-bearing, not tidiness.
        //
        // It used to borrow the raw fd. The task then outlived the descriptor:
        // when the pane's `Pty` was dropped the fd was closed, the kernel
        // silently dropped it from the epoll set, and `readable()` parked here
        // forever instead of erroring. The next PTY opened got the SAME fd
        // NUMBER back (descriptors are handed out lowest-free-first), and its
        // reader's registration collided with the parked one's: readiness for
        // the new pane went nowhere and the pane never produced a single byte.
        // Reproduced exactly: fd 13, reused twice, and a file-manager panel
        // that painted blank forever after its second re-target.
        //
        // Owning it closes the hole at the root: `AsyncFd` deregisters before it
        // drops the inner descriptor, so the fd NUMBER cannot be reissued while
        // any registration for it still exists.
        // SAFETY: `async_fd` owns `master_fd`, so the descriptor stays open and
        // unchanged until the `AsyncFd` itself is dropped.
        let async_fd =
            match unsafe { AsyncFd::register_with_interest(master_fd, Interest::READABLE) } {
                Ok(fd) => fd,
                Err(e) => {
                    log::error!("start_reader: failed to create AsyncFd: {e}");
                    return;
                }
            };

        // Once per task, not once per occurrence. The fallback fires on a timer, so
        // an unconditional warning would write a line per pane per second for the
        // life of the server and rotate useful lines out of `server.log`.
        let mut warned_fallback = false;

        loop {
            let mut guard =
                match tokio::time::timeout(READINESS_FALLBACK, async_fd.readable()).await {
                    Ok(Ok(g)) => g,
                    Ok(Err(e)) => {
                        log::error!("start_reader: readable() failed: {e}");
                        break;
                    }
                    Err(_elapsed) => {
                        let (foreground, sampled_at) = foreground_of(async_fd.get_ref().as_fd());
                        match fallback_read(async_fd.get_ref().as_fd(), &mut buf) {
                            FallbackRead::Data(n) => {
                                if !warned_fallback {
                                    warned_fallback = true;
                                    log::warn!(
                                        "pty: reader fallback delivered {n} bytes on fd={raw} \
                                     without a readiness event"
                                    );
                                }
                                let chunk = make_chunk(
                                    &buf[..n],
                                    foreground,
                                    sampled_at,
                                    async_fd.get_ref().as_fd(),
                                );
                                if tx.send(chunk).is_err() {
                                    break; // Receiver dropped
                                }
                            }
                            FallbackRead::Eof => break,
                            FallbackRead::WouldBlock => {}
                            FallbackRead::Failed(e) => {
                                log::error!("start_reader: read error: {e}");
                                break;
                            }
                        }
                        continue;
                    }
                };

            let (foreground, sampled_at) = foreground_of(async_fd.get_ref().as_fd());
            match guard.try_io(|inner| {
                // SAFETY: The fd is valid (caller guarantees it) and we read
                // into a properly sized buffer.
                let n = unsafe {
                    libc::read(
                        inner.as_raw_fd(),
                        buf.as_mut_ptr() as *mut libc::c_void,
                        buf.len(),
                    )
                };
                if n < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            }) {
                Ok(Ok(0)) => break, // EOF
                Ok(Ok(n)) => {
                    let chunk = make_chunk(
                        &buf[..n],
                        foreground,
                        sampled_at,
                        async_fd.get_ref().as_fd(),
                    );
                    if tx.send(chunk).is_err() {
                        break; // Receiver dropped
                    }
                }
                Ok(Err(e)) => {
                    log::error!("start_reader: read error: {e}");
                    break;
                }
                Err(_would_block) => {
                    continue; // Spurious wakeup
                }
            }
        }

        // `async_fd` drops here: it deregisters from the reactor FIRST and only
        // then closes the descriptor it owns, which is the ordering that makes
        // the fd number safe to reissue. Nothing to do by hand -- the previous
        // `into_inner()` here existed to stop it closing a fd it did not own.
    });

    (handle, rx)
}

/// Spawn a background tokio task that writes queued buffers to the PTY master,
/// and return the task handle with the sending end of its queue.
///
/// The mirror image of [`start_reader`], and it exists for the same reason that
/// one does: the master is `O_NONBLOCK`, so a write can only be finished by
/// waiting for the descriptor to become writable again, and the daemon has
/// nowhere to wait. Every daemon write goes through here -- user input, `View`
/// cell input, `SendKey`, and the DA/DSR replies the emulator owes an
/// application. **One queue for all of them**, because they share a single
/// byte stream: a second path would let a terminal-query reply overtake the
/// keystrokes typed before it.
///
/// Takes an **owned** descriptor -- give it a `dup` of the master, not the
/// master itself. `AsyncFd` deregisters from the reactor before closing what it
/// owns, which is the ordering that keeps the fd NUMBER from being reissued to
/// the next PTY while a registration for it still exists; see the long comment
/// in [`start_reader`] for the pane-loses-all-output bug that cost.
///
/// The queue is **unbounded**, matching [`start_reader`] and tmux's own
/// unbounded buffering of pane input. The consequence is worth naming: a pane
/// whose program never reads its input QUEUES rather than drops, so memory
/// grows with what is typed at it, and a large buffer ahead of a smaller one
/// blocks it (head-of-line). Both are inherent to preserving the byte stream --
/// the alternative to waiting is discarding, which is the bug this replaced.
///
/// A [`WriteJob`] can ask to be told when its last byte is written, and be
/// cancelled between writes. The server needs both to type a message: bytes
/// still waiting here are invisible to the terminal's input queue, so "the
/// queue is empty" means "the program read it" only once the writer is done,
/// and a flush of the queue is useless while the writer can refill it.
pub fn start_writer(master_fd: OwnedFd) -> (JoinHandle<()>, mpsc::UnboundedSender<WriteJob>) {
    let raw = master_fd.as_raw_fd();
    log::debug!("pty: start_writer watching fd={raw}");

    // Set non-blocking mode, which `AsyncFd` requires. Already true in practice
    // (the reader's dup shares the open file description), but this task must
    // not depend on another one having run first.
    // SAFETY: `master_fd` owns a valid descriptor for the whole call.
    unsafe {
        let flags = libc::fcntl(raw, libc::F_GETFL);
        libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }

    let (tx, mut rx) = mpsc::unbounded_channel::<WriteJob>();

    let handle = tokio::spawn(async move {
        // SAFETY: `async_fd` owns `master_fd`, so the descriptor stays open and
        // unchanged until the `AsyncFd` itself is dropped.
        let async_fd =
            match unsafe { AsyncFd::register_with_interest(master_fd, Interest::WRITABLE) } {
                Ok(fd) => fd,
                Err(e) => {
                    log::error!("start_writer: failed to create AsyncFd: {e}");
                    return;
                }
            };

        // See the reader: once per task, because the fallback runs on a timer.
        let mut warned_fallback = false;

        while let Some(WriteJob {
            data: buf,
            done,
            cancel,
            flush_first,
        }) = rx.recv().await
        {
            if let Some(slave) = flush_first {
                if let Err(e) =
                    nix::sys::termios::tcflush(&*slave, nix::sys::termios::FlushArg::TCIFLUSH)
                {
                    log::warn!("pty: flushing fd={raw}'s input queue failed: {e}");
                }
            }
            let mut offset = 0;
            while offset < buf.len() {
                if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                    break;
                }
                let writable = tokio::time::timeout(READINESS_FALLBACK, async_fd.writable());
                // A cancel wakes a write parked on a full queue at once, rather
                // than after the fallback: its caller waits for this before it
                // flushes the queue, and the flush is what would wake us.
                let ready = match &cancel {
                    Some(cancel) => tokio::select! {
                        ready = writable => Some(ready),
                        _ = cancel.wake.notified() => None,
                    },
                    None => Some(writable.await),
                };
                let Some(ready) = ready else {
                    break;
                };
                let mut guard = match ready {
                    Ok(Ok(g)) => g,
                    Ok(Err(e)) => {
                        log::error!("start_writer: writable() failed: {e}");
                        return;
                    }
                    Err(_elapsed) => {
                        // The same readiness hazard the reader guards against, on
                        // the other direction of the same descriptor: attempt the
                        // pending write rather than wait for an event that may
                        // never come.
                        match nix::unistd::write(async_fd.get_ref(), &buf[offset..]) {
                            // A write of nothing at all on a slice the loop
                            // condition keeps non-empty. Abandoned rather than
                            // retried, matching what the readiness path does with
                            // the same answer: retrying is the one way this arm
                            // could loop for the life of the pane.
                            Ok(0) => {
                                log::warn!(
                                    "start_writer: fd={raw} fallback wrote nothing of {} \
                                     remaining byte(s)",
                                    buf.len() - offset
                                );
                                break;
                            }
                            Ok(n) => {
                                if !warned_fallback {
                                    warned_fallback = true;
                                    log::warn!(
                                        "pty: writer fallback wrote {n} byte(s) on fd={raw} \
                                         without a readiness event"
                                    );
                                }
                                offset += n;
                            }
                            Err(nix::errno::Errno::EAGAIN) => {}
                            Err(e @ (nix::errno::Errno::EIO | nix::errno::Errno::EBADF)) => {
                                log::debug!("start_writer: fd={raw} closed while writing ({e})");
                                return;
                            }
                            Err(e) => {
                                log::warn!(
                                    "start_writer: fd={raw} write failed after {offset} of {} \
                                     byte(s): {e}",
                                    buf.len()
                                );
                                break;
                            }
                        }
                        continue;
                    }
                };

                match guard.try_io(|inner| {
                    nix::unistd::write(inner.get_ref(), &buf[offset..])
                        .map_err(std::io::Error::from)
                        .and_then(|n| {
                            if n == 0 {
                                // A short write of nothing at all on a non-empty
                                // buffer. `try_io` only clears readiness for
                                // `WouldBlock`, so looping on this would spin the
                                // executor; report it as the error `write_all`
                                // reports and let the arm below abandon the
                                // buffer.
                                Err(std::io::Error::from(std::io::ErrorKind::WriteZero))
                            } else {
                                Ok(n)
                            }
                        })
                }) {
                    Ok(Ok(n)) => offset += n,
                    Ok(Err(e))
                        if matches!(e.raw_os_error(), Some(libc::EIO) | Some(libc::EBADF)) =>
                    {
                        // The child is gone (`EIO` on a master whose slave has
                        // closed) or the descriptor was pulled from under us.
                        // Expected at pane close, so `debug!` -- the pane's
                        // reader reaches EOF at the same moment and the reap
                        // path reports the exit properly.
                        log::debug!("start_writer: fd={raw} closed while writing ({e})");
                        return;
                    }
                    Ok(Err(e)) => {
                        // Abandon this buffer but keep the task: a later write
                        // may well succeed, and exiting here would silently make
                        // the pane unwritable for the rest of its life. Bytes,
                        // never their content -- see CLAUDE.md's logging rules.
                        log::warn!(
                            "start_writer: fd={raw} write failed after {offset} of {} byte(s): {e}",
                            buf.len()
                        );
                        break;
                    }
                    Err(_would_block) => continue,
                }
            }
            if offset == buf.len() {
                if let Some(cancel) = &cancel {
                    cancel.written.store(true, Ordering::SeqCst);
                }
            }
            if let Some(done) = done {
                let _ = done.send(offset == buf.len());
            }
        }

        // The senders are gone: the pane's `PaneData` was dropped. `async_fd`
        // drops here, deregistering before it closes the descriptor it owns.
        log::debug!("pty: start_writer for fd={raw} finished");
    });

    (handle, tx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::fcntl::{fcntl, FcntlArg, FdFlag};

    /// A pipe whose kernel buffer is shrunk to one page and that nobody reads:
    /// a sink the writer really parks on, which a pty in raw mode is not (on
    /// Linux its input buffers a within-cap message whole). Linux-only for
    /// `F_SETPIPE_SZ`.
    #[cfg(target_os = "linux")]
    fn small_pipe() -> (OwnedFd, OwnedFd) {
        let (read, write) = unistd::pipe().expect("pipe");
        fcntl(write.as_raw_fd(), FcntlArg::F_SETPIPE_SZ(4096)).expect("F_SETPIPE_SZ");
        fcntl(
            read.as_raw_fd(),
            FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK),
        )
        .expect("O_NONBLOCK on the read end");
        (read, write)
    }

    /// Every byte waiting in the pipe, without blocking.
    #[cfg(target_os = "linux")]
    fn drain(read: &OwnedFd) -> usize {
        let mut total = 0;
        let mut buf = [0u8; 8192];
        while let Ok(n) = unistd::read(read.as_raw_fd(), &mut buf) {
            if n == 0 {
                break;
            }
            total += n;
        }
        total
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_cancelled_write_stops_before_its_tail_reaches_the_sink() {
        let (read, write) = small_pipe();
        let (_writer, tx) = start_writer(write);
        let cancel = Arc::new(WriteCancel::default());
        let (done, written) = oneshot::channel();
        tx.send(WriteJob {
            data: vec![b'x'; 64 * 1024],
            done: Some(done),
            cancel: Some(Arc::clone(&cancel)),
            flush_first: None,
        })
        .expect("writer task is gone");

        // Long enough for the writer to fill the page and park on it.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        cancel.cancel();
        let answer = tokio::time::timeout(std::time::Duration::from_secs(2), written)
            .await
            .expect("the writer did not stop promptly after the cancel");
        assert_eq!(
            answer,
            Ok(false),
            "a cancelled write must report not written"
        );

        let before = drain(&read);
        assert!(
            before < 64 * 1024 / 4,
            "{before} of 65536 bytes reached the sink: the cancel did not stop the tail"
        );
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(drain(&read), 0, "the writer wrote after it was cancelled");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_tracked_write_that_completes_reports_written() {
        let (read, write) = small_pipe();
        let (_writer, tx) = start_writer(write);
        let (done, written) = oneshot::channel();
        tx.send(WriteJob {
            data: vec![b'y'; 100],
            done: Some(done),
            cancel: Some(Arc::new(WriteCancel::default())),
            flush_first: None,
        })
        .expect("writer task is gone");
        let answer = tokio::time::timeout(std::time::Duration::from_secs(2), written)
            .await
            .expect("the writer never reported");
        assert_eq!(answer, Ok(true));
        assert_eq!(drain(&read), 100);
    }

    /// A pane's child is forked from a server whose other threads read the
    /// environment all the time (the savers' paths, `socket_path`, every
    /// `Command` spawn). Each read holds std's environment lock, and a child
    /// forked while one is held inherits the lock held by a thread that does
    /// not exist on its side, so anything in the child that takes it waits
    /// for ever, before `exec`, still holding every descriptor the server had.
    #[test]
    fn a_child_forked_while_other_threads_read_the_environment_reaches_exec() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let stop = Arc::new(AtomicBool::new(false));
        let readers: Vec<_> = (0..2)
            .map(|_| {
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        std::hint::black_box(std::env::vars_os().count());
                    }
                })
            })
            .collect();
        let mut stuck = None;
        for attempt in 0..100 {
            let pty = Pty::spawn(80, 24, Some("/bin/true"), &[], None, None)
                .expect("failed to spawn PTY");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let exited = loop {
                if pty.try_wait().expect("try_wait failed").is_some() {
                    break true;
                }
                if std::time::Instant::now() >= deadline {
                    break false;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            };
            if !exited {
                stuck = Some(attempt);
                let _ = signal::kill(pty.child_pid, Signal::SIGKILL);
                let _ = nix::sys::wait::waitpid(pty.child_pid, None);
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        for reader in readers {
            reader.join().unwrap();
        }
        assert_eq!(
            stuck, None,
            "a child had not reached exec 5 s after its fork"
        );
    }

    /// Run a pane to its end: everything it wrote to its terminal, and its
    /// exit code, or `None` if it was still running after 10 s.
    fn run_pane(
        command: &str,
        args: &[&str],
        cwd: Option<&std::path::Path>,
        identity: Option<PaneIdentity<'_>>,
    ) -> (String, Option<i32>) {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let pty =
            Pty::spawn(80, 24, Some(command), &args, cwd, identity).expect("failed to spawn PTY");
        let master = pty.master_fd.as_raw_fd();
        let flags = fcntl(master, FcntlArg::F_GETFL).expect("F_GETFL failed");
        fcntl(
            master,
            FcntlArg::F_SETFL(
                nix::fcntl::OFlag::from_bits_truncate(flags) | nix::fcntl::OFlag::O_NONBLOCK,
            ),
        )
        .expect("F_SETFL failed");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        let mut status = None;
        let mut drained_after_exit = 0;
        while std::time::Instant::now() < deadline && drained_after_exit < 20 {
            if let Ok(n) = nix::unistd::read(master, &mut buf) {
                out.extend_from_slice(&buf[..n]);
            }
            if status.is_none() {
                status = pty.try_wait().expect("try_wait failed");
            } else {
                drained_after_exit += 1;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        (String::from_utf8_lossy(&out).into_owned(), status)
    }

    /// What a pane's program sees, now that the child no longer edits its
    /// own environment: the environment and directory the parent prepared,
    /// a PATH lookup for a bare command name, no signal left ignored, and
    /// only its terminal open.
    #[test]
    fn a_pane_starts_with_its_variables_its_directory_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let script = "printf 'T=%s R=%s S=%s P=%s D=%s\\n' \"$TERM\" \"$REMUX\" \
                      \"$REMUX_SESSION\" \"$REMUX_PANE\" \"$(pwd -P)\"; \
                      grep '^SigIgn' /proc/self/status; ls /proc/self/fd | tr '\\n' ' '; echo";
        let (out, status) = run_pane(
            "sh",
            &["-c", script],
            Some(dir.path()),
            Some(PaneIdentity {
                session: "main",
                pane: 7,
            }),
        );
        assert_eq!(status, Some(0), "{out}");
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        assert!(
            out.contains(&format!(
                "T=xterm-256color R=1 S=main P=7 D={}",
                cwd.display()
            )),
            "{out}"
        );
        // A SIGPIPE the server ignores stayed ignored through `exec`, so a
        // pane's `yes | head` ran on after `head` had gone.
        if cfg!(target_os = "linux") {
            assert!(out.contains("SigIgn:\t0000000000000000"), "{out}");
            // `ls` sees its own directory handle besides the terminal.
            let fds: Vec<&str> = out
                .lines()
                .last()
                .unwrap_or("")
                .split_whitespace()
                .collect();
            assert!(fds.len() <= 4, "only the terminal, and ls's own: {out}");
        }
    }

    /// The child searches for the program itself rather than through
    /// `execvp`: a command that is nowhere, by path or by name, says so in
    /// the pane and exits 127, as a shell does.
    #[test]
    fn a_command_that_does_not_exist_is_named_in_the_pane() {
        for command in ["/nonexistent/x", "no-such-cmd-xyz"] {
            let (out, status) = run_pane(command, &[], None, None);
            assert!(
                out.contains(&format!(
                    "remux: cannot run {command:?}: No such file or directory"
                )),
                "{command}: {out}"
            );
            assert_eq!(status, Some(127), "{command}: {out}");
        }
    }

    /// An executable file in no format the kernel runs (ENOEXEC) is run by
    /// /bin/sh with the file and the pane's arguments, as `execvp` does.
    #[test]
    fn a_script_without_a_shebang_is_run_by_sh_with_its_arguments() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("noshebang");
        std::fs::write(&script, "printf 'ENOEXEC_RAN:%s\\n' \"$1\"\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (out, status) = run_pane(script.to_str().unwrap(), &["alpha"], None, None);
        assert!(out.contains("ENOEXEC_RAN:alpha"), "{out}");
        assert_eq!(status, Some(0), "{out}");
    }

    /// A file found but not executable is EACCES, reported as such.
    #[test]
    fn a_file_that_is_not_executable_is_refused_permission() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("plain");
        std::fs::write(&file, "echo never\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (out, status) = run_pane(file.to_str().unwrap(), &[], None, None);
        assert!(out.contains("Permission denied"), "{out}");
        assert_eq!(status, Some(127), "{out}");
    }

    #[test]
    fn spawn_and_exit() {
        // Spawn a shell that immediately exits.
        let pty =
            Pty::spawn(80, 24, Some("/bin/sh"), &[], None, None).expect("failed to spawn PTY");
        pty.write_input(b"exit\n").expect("write_input failed");

        // Keep draining the master while waiting. On macOS a session leader
        // cannot finish exiting while its output (the echo and "logout") sits
        // unread in the master, so a test that only polls `try_wait` never sees
        // the exit. The server's reader drains the master in the same way.
        let master = pty.master_fd.as_raw_fd();
        let flags = fcntl(master, FcntlArg::F_GETFL).expect("F_GETFL failed");
        fcntl(
            master,
            FcntlArg::F_SETFL(
                nix::fcntl::OFlag::from_bits_truncate(flags) | nix::fcntl::OFlag::O_NONBLOCK,
            ),
        )
        .expect("F_SETFL failed");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut buf = [0u8; 4096];
        let status = loop {
            let _ = nix::unistd::read(master, &mut buf);
            if let Some(status) = pty.try_wait().expect("try_wait failed") {
                break Some(status);
            }
            if std::time::Instant::now() >= deadline {
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(status.is_some(), "child should have exited");
    }

    /// The pane's master must not survive an `exec`, or the NEXT pane's shell
    /// inherits it and the pane it belongs to can never be hung up. Asserted on
    /// the flag rather than on a child's fd table so it holds on every platform
    /// the server builds for, not only the ones with `/proc`.
    #[test]
    fn the_pty_master_is_close_on_exec() {
        let pty =
            Pty::spawn(80, 24, Some("/bin/sh"), &[], None, None).expect("failed to spawn PTY");
        let flags = fcntl(pty.master_fd.as_raw_fd(), FcntlArg::F_GETFD).expect("F_GETFD failed");
        assert!(
            FdFlag::from_bits_truncate(flags).contains(FdFlag::FD_CLOEXEC),
            "the PTY master is inheritable across exec (F_GETFD = {flags:#x})"
        );
    }

    #[test]
    fn pty_records_its_slave_device() {
        let pty =
            Pty::spawn(80, 24, Some("/bin/sh"), &[], None, None).expect("failed to spawn PTY");
        let dev = pty.slave_dev.expect("the slave device was not recorded");
        let pty_majors = if cfg!(target_os = "macos") {
            16..=16
        } else {
            136..=143
        };
        assert!(
            pty_majors.contains(&crate::server::identity::Tty::from_dev_t(dev).major),
            "the slave is not a pty: {dev:#x}"
        );
        pty.write_input(b"exit\n").unwrap();
    }

    #[test]
    fn resize_does_not_error() {
        let pty =
            Pty::spawn(80, 24, Some("/bin/sh"), &[], None, None).expect("failed to spawn PTY");
        pty.resize(120, 40).expect("resize should not fail");
        pty.write_input(b"exit\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    #[tokio::test]
    async fn read_output_returns_data() {
        let pty =
            Pty::spawn(80, 24, Some("/bin/sh"), &[], None, None).expect("failed to spawn PTY");
        pty.write_input(b"echo hello\n").expect("write failed");

        // Give the shell a moment to produce output.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let data = pty.read_output().await.expect("read_output failed");
        assert!(!data.is_empty(), "should have read some output");

        pty.write_input(b"exit\n").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    #[test]
    fn a_read_holds_a_title_only_for_osc_0_or_2() {
        assert!(holds_title(b"x\x1b]2;t\x07"));
        assert!(holds_title(b"\x1b]0;t\x1b\\"));
        assert!(!holds_title(b"\x1b]1;icon\x07\x1b]52;c;YQ==\x07"));
    }

    #[tokio::test]
    async fn start_reader_receives_output() {
        let pty =
            Pty::spawn(80, 24, Some("/bin/sh"), &[], None, None).expect("failed to spawn PTY");

        let (_handle, mut rx) = start_reader(pty.master_fd.try_clone().unwrap());

        pty.write_input(b"echo test_marker\n")
            .expect("write failed");

        // Collect output for a short while.
        let mut collected = Vec::new();
        let timeout = tokio::time::sleep(std::time::Duration::from_secs(2));
        tokio::pin!(timeout);

        loop {
            tokio::select! {
                data = rx.recv() => {
                    match data {
                        Some(d) => {
                            collected.extend_from_slice(&d.data);
                            let output = String::from_utf8_lossy(&collected);
                            if output.contains("test_marker") {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                _ = &mut timeout => break,
            }
        }

        let output = String::from_utf8_lossy(&collected);
        assert!(
            output.contains("test_marker"),
            "expected 'test_marker' in output, got: {output}"
        );

        pty.write_input(b"exit\n").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    #[tokio::test]
    async fn spawns_login_shell() {
        // A login shell has an argv[0] that begins with a leading dash, so
        // `$0` inside the shell reports "-sh" rather than "/bin/sh" or "sh".
        // The sentinel is split across a shell string concatenation
        // ("AR""GV0=") so the assembled token "ARGV0=" appears only in the
        // shell's actual output, never in the (terminal-echoed) command line.
        let pty =
            Pty::spawn(80, 24, Some("/bin/sh"), &[], None, None).expect("failed to spawn PTY");

        let (_handle, mut rx) = start_reader(pty.master_fd.try_clone().unwrap());

        pty.write_input(b"echo \"AR\"\"GV0=$0\"\n")
            .expect("write failed");

        let mut collected = Vec::new();
        let mut argv0: Option<String> = None;
        let timeout = tokio::time::sleep(std::time::Duration::from_secs(2));
        tokio::pin!(timeout);

        loop {
            tokio::select! {
                data = rx.recv() => {
                    match data {
                        Some(d) => {
                            collected.extend_from_slice(&d.data);
                            let output = String::from_utf8_lossy(&collected);
                            if let Some(start) = output.find("ARGV0=") {
                                let rest = &output[start + "ARGV0=".len()..];
                                if let Some(end) = rest.find(['\r', '\n']) {
                                    argv0 = Some(rest[..end].to_string());
                                    break;
                                }
                            }
                        }
                        None => break,
                    }
                }
                _ = &mut timeout => break,
            }
        }

        pty.write_input(b"exit\n").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let argv0 = argv0.unwrap_or_else(|| {
            panic!(
                "did not observe $0 output; got: {}",
                String::from_utf8_lossy(&collected)
            )
        });
        assert!(
            argv0.starts_with('-'),
            "expected a login shell (argv[0] beginning with '-'), got $0={argv0:?}"
        );
    }

    /// A PTY pair with no child, and a non-blocking master, which is the state
    /// [`fallback_read`] is always called in.
    struct IdlePair {
        master: OwnedFd,
        slave: OwnedFd,
    }

    /// A terminal opened as `Pty::spawn` opens one, so a pane shell forked by
    /// a parallel test does not keep this slave open.
    fn idle_pair() -> IdlePair {
        #[cfg(not(target_os = "linux"))]
        let _open_to_fork = OPEN_TO_FORK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (master, slave) = open_pty_pair(&Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        })
        .expect("opening a PTY pair failed");
        let pair = IdlePair { master, slave };
        let raw = pair.master.as_raw_fd();
        // SAFETY: `pair.master` owns a valid descriptor for the whole test.
        unsafe {
            let flags = libc::fcntl(raw, libc::F_GETFL);
            libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        pair
    }

    /// The case the fallback exists for: bytes are waiting on the master and no
    /// readiness event is involved at all.
    #[test]
    fn the_fallback_read_delivers_bytes_waiting_on_the_master() {
        let pair = idle_pair();
        nix::unistd::write(&pair.slave, b"probe").expect("write to slave failed");
        let mut buf = [0u8; 64];
        match fallback_read(pair.master.as_fd(), &mut buf) {
            FallbackRead::Data(n) => assert_eq!(&buf[..n], b"probe"),
            other => panic!("expected the waiting bytes, got {other:?}"),
        }
    }

    /// Every idle pane takes this branch once per interval, so it must be the
    /// cheap "nothing here" answer and not an error the reader would break on.
    #[test]
    fn the_fallback_read_reports_would_block_on_an_idle_master() {
        let pair = idle_pair();
        let mut buf = [0u8; 64];
        match fallback_read(pair.master.as_fd(), &mut buf) {
            FallbackRead::WouldBlock => {}
            other => panic!("expected WouldBlock on an idle master, got {other:?}"),
        }
    }

    /// Wait, up to five seconds, for `master` to report its slave gone. Dropping
    /// the slave closes this test's descriptor, but a pane shell that another
    /// test in this process forks at that moment holds a copy of it until the
    /// child execs. Until the last copy closes the slave is open, and the
    /// master reads as idle.
    fn wait_for_hangup(master: BorrowedFd<'_>) {
        let mut pfd = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for a descriptor the caller keeps open.
        unsafe { libc::poll(&mut pfd, 1, 5000) };
    }

    /// Both ends of a pane's terminal exist close-on-exec, read back from the
    /// descriptors themselves: `F_GETFD`, and on Linux the open flags the
    /// kernel reports in `/proc/self/fdinfo`.
    #[test]
    fn both_ends_of_a_new_terminal_are_close_on_exec() {
        #[cfg(not(target_os = "linux"))]
        let _open_to_fork = OPEN_TO_FORK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (master, slave) = open_pty_pair(&Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        })
        .expect("opening a PTY pair failed");
        for (end, fd) in [("master", master.as_raw_fd()), ("slave", slave.as_raw_fd())] {
            let flags = fcntl(fd, FcntlArg::F_GETFD).expect("F_GETFD failed");
            assert!(
                FdFlag::from_bits_truncate(flags).contains(FdFlag::FD_CLOEXEC),
                "the {end} is not close-on-exec"
            );
            #[cfg(target_os = "linux")]
            {
                let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).unwrap();
                let open_flags = info
                    .lines()
                    .find_map(|l| l.strip_prefix("flags:"))
                    .map(|v| i64::from_str_radix(v.trim(), 8).unwrap())
                    .expect("no flags line in fdinfo");
                assert_ne!(
                    open_flags & i64::from(libc::O_CLOEXEC),
                    0,
                    "the {end} was not opened O_CLOEXEC: {info}"
                );
            }
        }
    }

    /// A closed slave must reach an arm the reader BREAKS on, and which arm that
    /// is depends on the platform: Linux answers `EIO` rather than a zero-length
    /// read. Both are accepted because both end the reader.
    #[test]
    fn the_fallback_read_reports_the_slave_closing() {
        let pair = idle_pair();
        drop(pair.slave);
        wait_for_hangup(pair.master.as_fd());
        let mut buf = [0u8; 64];
        match fallback_read(pair.master.as_fd(), &mut buf) {
            FallbackRead::Eof => {}
            FallbackRead::Failed(e) if e.raw_os_error() == Some(libc::EIO) => {}
            other => panic!("expected EOF or EIO once the slave closed, got {other:?}"),
        }
    }

    /// Read the value of a `KEY=value` sentinel line out of a PTY.
    ///
    /// Deliberately NOT used by `spawns_login_shell` above. That test is the
    /// regression witness for the behaviour that existed before `args` did, and
    /// a witness rewritten in the same change that could have broken it is not
    /// a witness. It keeps its own loop; everything new goes through here.
    async fn sentinel(pty: &Pty, input: Option<&[u8]>, key: &str) -> Option<String> {
        let (_handle, mut rx) = start_reader(pty.master_fd.try_clone().unwrap());
        if let Some(bytes) = input {
            pty.write_input(bytes).expect("write failed");
        }
        let mut collected = Vec::new();
        let timeout = tokio::time::sleep(std::time::Duration::from_secs(3));
        tokio::pin!(timeout);
        loop {
            tokio::select! {
                data = rx.recv() => match data {
                    Some(d) => {
                        collected.extend_from_slice(&d.data);
                        let output = String::from_utf8_lossy(&collected);
                        if let Some(start) = output.find(key) {
                            let rest = &output[start + key.len()..];
                            if let Some(end) = rest.find(['\r', '\n']) {
                                return Some(rest[..end].to_string());
                            }
                        }
                    }
                    None => return None,
                },
                _ = &mut timeout => return None,
            }
        }
    }

    /// The `args` parameter must be invisible to every caller that does not use
    /// it, and this is the exact shape of "invisible": an empty `args` still
    /// produces the leading-dash login argv[0].
    ///
    /// Pinned to the FULL string rather than `starts_with('-')`, so a change
    /// that produced `-/bin/sh` -- a plausible near-miss, and one no shell
    /// treats as a login shell -- is caught too. Every pane in the program goes
    /// through this path.
    #[tokio::test]
    async fn empty_args_still_spawn_a_dash_prefixed_login_shell() {
        let pty =
            Pty::spawn(80, 24, Some("/bin/sh"), &[], None, None).expect("failed to spawn PTY");
        // The sentinel is split across a shell concatenation so the assembled
        // token appears only in the shell's OUTPUT, never in the command line
        // the terminal echoes back.
        let argv0 = sentinel(&pty, Some(b"echo \"AR\"\"GV0=$0\"\n"), "ARGV0=")
            .await
            .expect("did not observe $0 output");
        pty.write_input(b"exit\n").unwrap();
        assert_eq!(
            argv0.trim(),
            "-sh",
            "an empty `args` must reproduce the pre-`args` login argv[0] exactly"
        );
    }

    /// A buffer far larger than the PTY's input queue reaches the program in the
    /// pane WHOLE.
    ///
    /// The witness for the paste-truncation bug at this level. `write_input` --
    /// which every daemon path used to call -- fails this outright: Linux's pty
    /// input queue is a few KB, the first `write` past it returns `EAGAIN` on
    /// the non-blocking master, and its loop returns `Err` having silently
    /// abandoned the tail.
    ///
    /// The receiver is `cat > file`, so the assertion is on what the CHILD wrote
    /// out, not on anything this process can arrange. Compared by CONTENT: a
    /// writer that resumed at the wrong offset keeps the length a size check
    /// would accept.
    #[tokio::test]
    async fn start_writer_delivers_a_buffer_larger_than_the_pty_input_queue() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let out = std::env::temp_dir().join(format!("remux-writer-{}-{nanos}", std::process::id()));
        let args = vec!["-c".to_string(), format!("cat > {}", out.display())];
        let pty =
            Pty::spawn(80, 24, Some("/bin/sh"), &args, None, None).expect("failed to spawn PTY");

        // Drain the master's OUTPUT side for the whole test. The line discipline
        // ECHOES everything written here, and with nobody reading that back the
        // output queue fills, `cat` blocks writing the echo, stops reading its
        // input, and the writer parks for ever on a queue nothing empties. That
        // deadlock is a property of the test rig, not of the code under test.
        let (_reader, mut rx) = start_reader(pty.master_fd.try_clone().unwrap());
        tokio::spawn(async move { while rx.recv().await.is_some() {} });

        let (_writer, tx) = start_writer(pty.master_fd.try_clone().unwrap());

        // 64-byte lines, deliberately: the pty is in CANONICAL mode, whose line
        // buffer truncates any single line past 4095 bytes -- which would look
        // exactly like the dropped tail this test exists to catch, from a cause
        // that has nothing to do with the writer.
        let payload: Vec<u8> = (0..500)
            .map(|n| format!("line{n:06}-{}\n", "x".repeat(52)))
            .collect::<String>()
            .into_bytes();
        tx.send(payload.clone().into())
            .expect("writer task is gone");
        tx.send(vec![4].into()).expect("writer task is gone"); // Ctrl-D ends `cat`

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut got = Vec::new();
        while std::time::Instant::now() < deadline {
            got = std::fs::read(&out).unwrap_or_default();
            if got.len() >= payload.len() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let _ = std::fs::remove_file(&out);

        assert_eq!(
            got.len(),
            payload.len(),
            "the pane received {} of {} bytes",
            got.len(),
            payload.len()
        );
        assert!(got == payload, "the bytes arrived, but not in order");
    }

    /// The complement, and the case the `files` panel needs: a command given
    /// arguments RECEIVES them, and loses the login dash.
    ///
    /// One line proves both. `sh -c <script>` reaches the shell only through
    /// `args`, so an argv that dropped them would leave an interactive shell
    /// printing nothing at all and the sentinel would never appear; and `$0`
    /// inside `-c` is the argv[0] this function chose, so the value that comes
    /// back is what says whether the dash was applied.
    #[tokio::test]
    async fn an_argv_d_command_receives_its_arguments_and_loses_the_login_dash() {
        // Nothing is written to this PTY, so nothing is echoed and the sentinel
        // needs no concatenation trick: it can only reach the output by being
        // printed.
        let args = vec!["-c".to_string(), "echo ARGV0=$0".to_string()];
        let pty =
            Pty::spawn(80, 24, Some("/bin/sh"), &args, None, None).expect("failed to spawn PTY");
        let argv0 = sentinel(&pty, None, "ARGV0=")
            .await
            .expect("the script never ran, so its arguments never reached exec");
        assert_eq!(
            argv0.trim(),
            "sh",
            "a program invoked with arguments is not a login shell"
        );
    }
}
