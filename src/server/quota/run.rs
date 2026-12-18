//! Finding a provider's CLI and running it once, within bounds.
//!
//! A daemon started over ssh or from a macOS GUI has a thin `PATH`, so the
//! programs are looked up in the environment a new pane's shell would have.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdout, Command};
use tokio::time::{timeout, timeout_at, Instant};

use super::{Provider, Reading};
use crate::protocol::QuotaError;

/// What a run may use before it is ended.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub time: Duration,
    pub output: usize,
    /// How long a CLI gets to end by itself once its stdin is closed.
    pub grace: Duration,
}

pub const CLI_LIMITS: Limits = Limits {
    time: Duration::from_secs(20),
    output: 2 * 1024 * 1024,
    grace: Duration::from_secs(1),
};

pub const SHELL_LIMITS: Limits = Limits {
    time: Duration::from_secs(5),
    output: 2 * 1024 * 1024,
    grace: Duration::ZERO,
};

/// Variables by which an agent's children recognise that they run inside it.
/// A server started from an agent's pane or tool call carries them, and a CLI
/// that sees them may behave as a nested run.
const AGENT_MARKERS: &[&str] = &[
    "AI_AGENT",
    "CLAUDECODE",
    "CLAUDE_CODE_CHILD_NOTES_DIR",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_SSE_PORT",
    "CLAUDE_CODE_STARTER_READS_FOLDER_SETTINGS",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "CODEX_SANDBOX",
    "CODEX_SANDBOX_NETWORK_DISABLED",
    "CODEX_THREAD_ID",
];

/// The variables taken from the shell. Nothing else of its environment is kept.
const FROM_SHELL: [&str; 3] = ["PATH", "CLAUDE_CONFIG_DIR", "CODEX_HOME"];

/// The environment the CLIs run in.
#[derive(Clone, PartialEq, Eq)]
pub struct CliEnv(Vec<(OsString, OsString)>);

impl CliEnv {
    /// The server's own environment, without what would make a CLI believe it
    /// runs inside a pane or inside another agent.
    pub fn of_server() -> Self {
        Self::without_markers(base_env())
    }

    fn without_markers(vars: Vec<(OsString, OsString)>) -> Self {
        Self(
            vars.into_iter()
                .filter(|(k, _)| {
                    let k = k.as_bytes();
                    !(k == b"REMUX"
                        || k.starts_with(b"REMUX_")
                        || AGENT_MARKERS.iter().any(|m| m.as_bytes() == k))
                })
                .collect(),
        )
    }

    pub fn get(&self, key: &str) -> Option<OsString> {
        self.0
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    }

    fn set(&mut self, key: &str, value: Option<OsString>) {
        self.0.retain(|(k, _)| k != key);
        if let Some(value) = value {
            self.0.push((key.into(), value));
        }
    }

    /// What a new pane's shell `shell` would see. `None` when the shell gives
    /// no answer in time.
    pub async fn of_shell(shell: &OsStr, limits: Limits) -> Option<Self> {
        let mut env = Self::of_server();
        let vars = ask_shell(shell, &env, limits).await?;
        for (key, value) in FROM_SHELL.into_iter().zip(vars) {
            // A shell without a `PATH` still finds programs, through a default
            // it does not export.
            if key != "PATH" || value.is_some() {
                env.set(key, value);
            }
        }
        Some(env)
    }
}

fn base_env() -> Vec<(OsString, OsString)> {
    let vars = std::env::vars_os();
    // As in `Pty::spawn`: a test must not run the developer's rc files.
    #[cfg(test)]
    let vars = vars
        .filter(|(k, _)| crate::paths::sandbox::pane_inherits(k))
        .chain(
            crate::paths::sandbox::pane_env()
                .into_iter()
                .map(|(k, v)| (k.into(), v.into())),
        );
    vars.collect()
}

/// The markers are assembled by `printf`, so an rc file that echoes the
/// command line does not produce them. Not every `env` has `-0`.
const ENV_SCRIPT: &str = "printf 'remux-env-%s:' begin; env -0 || env; printf 'remux-env-%s:' end";
const ENV_BEGIN: &[u8] = b"remux-env-begin:";
const ENV_END: &[u8] = b"remux-env-end:";

async fn ask_shell(
    shell: &OsStr,
    env: &CliEnv,
    limits: Limits,
) -> Option<[Option<OsString>; FROM_SHELL.len()]> {
    let mut cmd = command(Path::new(shell), &["-l", "-i", "-c", ENV_SCRIPT], env);
    // An rc file that starts remux when it is not inside remux must not do so
    // here.
    cmd.env("REMUX", "1")
        .env("REMUX_SESSION", "remux-quota")
        .env("REMUX_PANE", "0")
        .stdin(Stdio::null());
    let mut output = ShellOutput::default();
    run(cmd, &[], limits, |chunk| output.push(chunk).map(Ok))
        .await
        .ok()
}

/// Collects the shell's output until the environment block is complete.
#[derive(Default)]
struct ShellOutput {
    seen: Vec<u8>,
    /// Where the block starts, once its marker was seen.
    begin: Option<usize>,
    /// Where the search for the next marker goes on. Everything before it was
    /// searched, so a noisy shell is not read again for each chunk.
    searched: usize,
}

impl ShellOutput {
    fn push(&mut self, chunk: &[u8]) -> Option<[Option<OsString>; FROM_SHELL.len()]> {
        self.seen.extend_from_slice(chunk);
        let begin = match self.begin {
            Some(begin) => begin,
            None => {
                let begin = self.next(ENV_BEGIN)? + ENV_BEGIN.len();
                self.searched = begin;
                *self.begin.insert(begin)
            }
        };
        let end = self.next(ENV_END)?;
        Some(shell_vars(&self.seen[begin..end]))
    }

    /// Where `marker` starts. When it is not there yet, the next search starts
    /// where a marker cut off by the end of the output would.
    fn next(&mut self, marker: &[u8]) -> Option<usize> {
        let found = find(&self.seen[self.searched..], marker).map(|at| self.searched + at);
        if found.is_none() {
            let tail = self.seen.len().saturating_sub(marker.len() - 1);
            self.searched = self.searched.max(tail);
        }
        found
    }
}

fn shell_vars(block: &[u8]) -> [Option<OsString>; FROM_SHELL.len()] {
    let separator = if block.contains(&0) { 0 } else { b'\n' };
    FROM_SHELL.map(|key| {
        block
            .split(|&b| b == separator)
            .find_map(|entry| {
                entry
                    .strip_prefix(key.as_bytes())?
                    .strip_prefix(b"=")
                    .filter(|value| !value.is_empty())
            })
            .map(|value| OsString::from_vec(value.to_vec()))
    })
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// The executable `name` in `path`. A relative entry is skipped, because it
/// would name a directory relative to wherever the server happens to run.
fn find_program(name: &str, path: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|p| {
            std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// Where `provider`'s program is, or `None` when it is not installed or was
/// never set up. Both CLIs create their config directory when it is missing,
/// so one is never run before the user has run it.
pub async fn locate(
    provider: &'static Provider,
    env: &CliEnv,
) -> Result<Option<PathBuf>, QuotaError> {
    let path = env.get("PATH").unwrap_or_default();
    let home = env.get("HOME").map(PathBuf::from);
    let dir_vars = env.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    // A plain thread: a `PATH` entry on a dead network mount blocks for ever,
    // and the runtime waits for its blocking pool when the server stops.
    std::thread::spawn(move || {
        let found = home
            .filter(|h| h.is_absolute())
            .filter(|h| (provider.config_dir)(h, &|key| dir_vars.get(key)).is_dir())
            .and_then(|_| find_program(provider.program, &path));
        let _ = tx.send(found);
    });
    match timeout(CLI_LIMITS.time, rx).await {
        Ok(Ok(found)) => Ok(found),
        Ok(Err(_)) => Err(QuotaError::Exited),
        Err(_) => Err(QuotaError::Timeout),
    }
}

/// Run `program` once and read one answer from it.
pub async fn query(
    provider: &Provider,
    program: &Path,
    env: &CliEnv,
    limits: Limits,
) -> Result<Reading, QuotaError> {
    let mut input = Vec::new();
    for request in provider.requests {
        input.extend_from_slice(request.as_bytes());
        input.push(b'\n');
    }
    let cmd = command(program, provider.args, env);
    let mut lines = Lines::default();
    run(cmd, &input, limits, |chunk| {
        lines.push(chunk, |line| {
            (provider.parse)(&String::from_utf8_lossy(line), SystemTime::now())
        })
    })
    .await
}

/// Splits output into lines as it arrives.
#[derive(Default)]
struct Lines {
    partial: Vec<u8>,
}

impl Lines {
    /// Offer each line `chunk` completes to `accept`, until it takes one.
    fn push<T>(&mut self, chunk: &[u8], mut accept: impl FnMut(&[u8]) -> Option<T>) -> Option<T> {
        let mut rest = chunk;
        while let Some(end) = rest.iter().position(|&b| b == b'\n') {
            self.partial.extend_from_slice(&rest[..end]);
            rest = &rest[end + 1..];
            let line = std::mem::take(&mut self.partial);
            if let Some(answer) = accept(&line) {
                return Some(answer);
            }
        }
        self.partial.extend_from_slice(rest);
        None
    }
}

fn command(program: &Path, args: &[&str], env: &CliEnv) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env_clear()
        .envs(env.0.iter().map(|(k, v)| (k, v)))
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    // SAFETY: the closure runs in the child between fork and exec, where only
    // async-signal-safe functions may be called. `setsid` is a bare syscall
    // wrapper and `Error::from_raw_os_error` does not allocate.
    unsafe {
        cmd.pre_exec(|| {
            nix::unistd::setsid()
                .map(|_| ())
                .map_err(|e| std::io::Error::from_raw_os_error(e as i32))
        });
    }
    cmd
}

/// A child that leads its own process group, whose whole group dies with it.
///
/// The group is what is killed, because `codex` is a wrapper with a native
/// child. It is killed before the leader is reaped: an unreaped leader keeps
/// its pid, so the group id cannot have passed to somebody else's processes.
struct Group {
    child: Child,
    /// `None` once the leader may have been reaped.
    pgid: Option<Pid>,
}

impl Group {
    fn spawn(mut cmd: Command) -> std::io::Result<Self> {
        let child = crate::server::pty::spawn_child(&mut cmd)?;
        let pgid = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .map(Pid::from_raw);
        Ok(Self { child, pgid })
    }

    fn kill(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            let _ = killpg(pgid, Signal::SIGKILL);
        }
    }

    async fn kill_and_reap(mut self) {
        self.kill();
        // A process that the kernel cannot end yet, such as one blocked on a
        // dead mount, must not hold the caller. tokio reaps it later.
        let _ = timeout(Duration::from_secs(5), self.child.wait()).await;
    }
}

/// The server can stop in the middle of a run, which drops the run's future.
impl Drop for Group {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Spawn `cmd`, write `input`, and hand its output to `accept` until that
/// returns an answer. On return no process of the run's group is left. One that
/// made a session of its own, such as an `ssh-agent` an rc file started, is out
/// of reach and stays.
async fn run<T>(
    cmd: Command,
    input: &[u8],
    limits: Limits,
    accept: impl FnMut(&[u8]) -> Option<Result<T, QuotaError>>,
) -> Result<T, QuotaError> {
    let deadline = Instant::now() + limits.time;
    let mut group = Group::spawn(cmd).map_err(|_| QuotaError::Exited)?;
    let stdin = group.child.stdin.take();
    let Some(mut stdout) = group.child.stdout.take() else {
        group.kill_and_reap().await;
        return Err(QuotaError::Exited);
    };

    // Held open until the answer is in: a closed stdin tells both CLIs to end.
    let exchange = async {
        let mut stdin = stdin;
        if let Some(stdin) = stdin.as_mut() {
            // A CLI that ended early refuses the write. Its output decides.
            let _ = stdin.write_all(input).await;
        }
        let answer = read_answer(&mut stdout, limits.output, accept).await;
        drop(stdin);
        answer
    };
    let answer = timeout_at(deadline, exchange)
        .await
        .unwrap_or(Err(QuotaError::Timeout));

    let _ = timeout(limits.grace, discard(&mut stdout)).await;
    group.kill_and_reap().await;
    answer
}

async fn read_answer<T>(
    stdout: &mut ChildStdout,
    max: usize,
    mut accept: impl FnMut(&[u8]) -> Option<Result<T, QuotaError>>,
) -> Result<T, QuotaError> {
    let mut buf = vec![0; 16 * 1024];
    let mut total = 0;
    loop {
        match stdout.read(&mut buf).await {
            Ok(0) | Err(_) => return Err(QuotaError::Exited),
            Ok(n) => {
                total += n;
                if let Some(answer) = accept(&buf[..n]) {
                    return answer;
                }
                if total > max {
                    return Err(QuotaError::Unreadable);
                }
            }
        }
    }
}

async fn discard(stdout: &mut ChildStdout) {
    let mut buf = [0; 4096];
    while matches!(stdout.read(&mut buf).await, Ok(n) if n > 0) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::quota::Window;

    fn parse(line: &str, _: SystemTime) -> Option<Result<Reading, QuotaError>> {
        let label = line.strip_prefix("answer ")?;
        Some(Ok(Reading::Limits {
            plan: None,
            windows: vec![Window {
                label: label.to_string(),
                used_percent: 1,
                resets_in: None,
            }],
        }))
    }

    fn dir_of(home: &Path, _: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
        home.join(".stub")
    }

    const STUB: Provider = Provider {
        name: "Stub",
        program: "stub",
        config_dir: dir_of,
        args: &[],
        requests: &["hello", "there"],
        parse,
    };

    fn limits(ms: u64) -> Limits {
        Limits {
            time: Duration::from_millis(ms),
            output: 64 * 1024,
            grace: Duration::from_millis(100),
        }
    }

    struct Outcome {
        answer: Result<Reading, QuotaError>,
        /// The pids the script wrote to `$PIDS`.
        pids: Vec<i32>,
        took: Duration,
    }

    /// Run `script` as the provider's program. `$PIDS` names a file for the
    /// pids of the processes it starts.
    async fn run_script(script: &str, limits: Limits) -> Outcome {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pids");
        let mut env = CliEnv::of_server();
        env.set("PIDS", Some(pid_file.clone().into()));
        let script = format!("echo $$ >> \"$PIDS\"\n{script}");
        // Run through `sh -c`, not as a file: a test thread that forks while
        // the script file is open for writing makes exec fail with ETXTBSY.
        let args: &'static [&'static str] = Box::leak(Box::new([
            "-c",
            Box::leak(script.into_boxed_str()) as &'static str,
        ]));
        let provider = Provider { args, ..STUB };
        let started = std::time::Instant::now();
        let answer = query(&provider, Path::new("/bin/sh"), &env, limits).await;
        let took = started.elapsed();
        let pids = std::fs::read_to_string(&pid_file)
            .unwrap_or_default()
            .lines()
            .map(|l| l.trim().parse().unwrap())
            .collect();
        Outcome { answer, pids, took }
    }

    /// Whether `pid` still runs. A zombie counts as gone: an orphan is reaped
    /// by whatever init the machine has, in its own time.
    fn runs(pid: i32) -> bool {
        if nix::sys::signal::kill(Pid::from_raw(pid), None).is_err() {
            return false;
        }
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => !stat
                .rsplit_once(')')
                .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
            Err(_) => !Path::new("/proc/self/stat").exists(),
        }
    }

    /// No process of the run is left, and the leader is reaped, not a zombie.
    fn assert_gone(out: &Outcome, expected: usize) {
        assert_eq!(out.pids.len(), expected, "the script recorded its pids");
        assert_eq!(
            nix::sys::signal::kill(Pid::from_raw(out.pids[0]), None),
            Err(nix::errno::Errno::ESRCH),
            "the leader is not reaped"
        );
        // SIGKILL is sent before the leader is reaped, but the kernel ends
        // the other members on their own CPUs.
        for _ in 0..200 {
            if !out.pids.iter().any(|&p| runs(p)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("a process of the run is still there: {:?}", out.pids);
    }

    fn label(answer: &Result<Reading, QuotaError>) -> &str {
        match answer {
            Ok(Reading::Limits { windows, .. }) => &windows[0].label,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn the_answer_is_read_past_other_lines() {
        let out = run_script(
            "read a; read b; echo noise; echo \"answer $a $b\"; cat >/dev/null",
            limits(10_000),
        )
        .await;
        assert_eq!(label(&out.answer), "hello there");
        assert_gone(&out, 1);
    }

    #[tokio::test]
    async fn a_silent_program_times_out_and_is_gone() {
        let out = run_script("exec sleep 300", limits(300)).await;
        assert_eq!(out.answer, Err(QuotaError::Timeout));
        assert!(out.took < Duration::from_secs(5), "{:?}", out.took);
        assert_gone(&out, 1);
    }

    #[tokio::test]
    async fn a_grandchild_that_ignores_sigterm_dies_with_the_group() {
        let out = run_script(
            "sh -c 'trap \"\" TERM HUP INT; echo $$ >> \"$PIDS\"; echo ready; \
             while :; do sleep 300; done' &\nread -r a; wait_for() { while [ $(wc -l < \"$PIDS\") -lt 2 ]; do sleep 0.01; done; }; \
             wait_for; echo 'answer x'; exit 0",
            limits(10_000),
        )
        .await;
        assert_eq!(label(&out.answer), "x");
        assert_gone(&out, 2);
    }

    #[tokio::test]
    async fn endless_output_is_cut_off() {
        let out = run_script("exec yes filler", limits(10_000)).await;
        assert_eq!(out.answer, Err(QuotaError::Unreadable));
        assert_gone(&out, 1);
    }

    #[tokio::test]
    async fn endless_output_without_a_line_end_is_cut_off() {
        let out = run_script("exec tr '\\0' x < /dev/zero", limits(10_000)).await;
        assert_eq!(out.answer, Err(QuotaError::Unreadable));
        assert_gone(&out, 1);
    }

    #[tokio::test]
    async fn a_program_that_ends_without_answering_is_exited() {
        let out = run_script("exit 3", limits(10_000)).await;
        assert_eq!(out.answer, Err(QuotaError::Exited));
        assert_gone(&out, 1);
    }

    #[tokio::test]
    async fn dropping_a_run_kills_its_group() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pids");
        let mut env = CliEnv::of_server();
        env.set("PIDS", Some(pid_file.clone().into()));
        let cmd = command(
            Path::new("/bin/sh"),
            &["-c", "sleep 300 & echo $! >> \"$PIDS\"; wait"],
            &env,
        );
        let task =
            tokio::spawn(
                async move { run(cmd, &[], limits(60_000), |_| None::<Result<(), _>>).await },
            );
        let pid: i32 = loop {
            if let Ok(pid) = std::fs::read_to_string(&pid_file)
                .unwrap_or_default()
                .trim()
                .parse()
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert!(runs(pid));
        task.abort();
        let _ = task.await;
        for _ in 0..200 {
            if !runs(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the background child outlived the dropped run");
    }

    #[tokio::test]
    async fn a_program_that_cannot_start_is_exited() {
        let answer = query(
            &STUB,
            Path::new("/nonexistent/stub"),
            &CliEnv::of_server(),
            limits(1000),
        )
        .await;
        assert_eq!(answer, Err(QuotaError::Exited));
    }

    /// What `/bin/sh` reports when `profile` is the user's `.profile`.
    async fn ask(profile: &str, time: Duration) -> Option<[Option<OsString>; 3]> {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join(".profile"), profile).unwrap();
        let mut env = CliEnv::of_server();
        env.set("HOME", Some(home.path().into()));
        let limits = Limits {
            time,
            ..SHELL_LIMITS
        };
        ask_shell(OsStr::new("/bin/sh"), &env, limits).await
    }

    #[tokio::test]
    async fn a_noisy_shell_still_reports_its_environment() {
        let got = ask(
            "echo welcome; echo PATH=/wrong; echo remux-env-end:\n\
             export PATH=\"/stub/bin:$PATH\" CODEX_HOME=/c CLAUDE_CONFIG_DIR=\n",
            Duration::from_secs(10),
        )
        .await
        .expect("an answer");
        assert!(got[0]
            .as_deref()
            .unwrap()
            .as_bytes()
            .starts_with(b"/stub/bin:"));
        assert_eq!(got[1], None);
        assert_eq!(got[2].as_deref(), Some(OsStr::new("/c")));
    }

    #[tokio::test]
    async fn the_shell_runs_as_inside_remux_and_without_input() {
        let got = ask(
            "if [ -n \"$REMUX\" ] && [ -n \"$REMUX_SESSION\" ] && [ -n \"$REMUX_PANE\" ] \
             && ! read -r x; then export CODEX_HOME=/seen; fi\n",
            Duration::from_secs(10),
        )
        .await
        .expect("an answer");
        assert_eq!(got[2].as_deref(), Some(OsStr::new("/seen")));
    }

    #[tokio::test]
    async fn a_shell_that_hangs_gives_no_answer() {
        let started = std::time::Instant::now();
        assert_eq!(ask("sleep 300\n", Duration::from_millis(300)).await, None);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn the_environment_block_is_read_with_either_separator() {
        let want = [Some("/a:/b".into()), None, Some("/c d".into())];
        for sep in ["\0", "\n"] {
            let out = format!(
                "junk remux-env-begin:MANPATH=/m{sep}PATH=/a:/b{sep}CLAUDE_CONFIG_DIR={sep}CODEX_HOME=/c d{sep}remux-env-end:"
            );
            assert_eq!(ShellOutput::default().push(out.as_bytes()).unwrap(), want);
            // A marker may be cut at any byte.
            let mut output = ShellOutput::default();
            let (last, rest) = out.as_bytes().split_last().unwrap();
            for byte in rest {
                assert_eq!(output.push(&[*byte]), None);
            }
            assert_eq!(output.push(&[*last]).unwrap(), want);
        }
        assert_eq!(
            ShellOutput::default().push(b"remux-env-begin:PATH=/a\0"),
            None
        );
    }

    #[test]
    fn a_noisy_shell_is_searched_once() {
        // Before and inside the block, where a different marker is looked for.
        for start in [&b""[..], ENV_BEGIN] {
            let started = std::time::Instant::now();
            let mut output = ShellOutput::default();
            assert_eq!(output.push(start), None);
            for _ in 0..SHELL_LIMITS.output / 64 {
                assert_eq!(output.push(&[b'x'; 64]), None);
                assert!(started.elapsed() < Duration::from_secs(5), "read again");
            }
        }
    }

    #[test]
    fn the_cli_environment_hides_the_pane_and_the_agent() {
        let kept = ["HOME", "REMUXED", "CLAUDE_CONFIG_DIR", "CODEX_HOME", "PATH"];
        let hidden = ["REMUX", "REMUX_SESSION", "REMUX_PANE"];
        let vars = hidden
            .iter()
            .chain(AGENT_MARKERS)
            .chain(&kept)
            .map(|k| (OsString::from(k), OsString::from("1")))
            .collect();
        let left: Vec<OsString> = CliEnv::without_markers(vars)
            .0
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(left, kept);
    }

    #[tokio::test]
    async fn a_program_is_located_only_when_it_was_set_up() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let mut env = CliEnv::of_server();
        env.set("HOME", Some(dir.path().into()));
        env.set(
            "PATH",
            Some(format!("relative:/nonexistent:{}", bin.display()).into()),
        );
        std::fs::create_dir(dir.path().join(".stub")).unwrap();
        assert_eq!(locate(&STUB, &env).await, Ok(None), "no program");
        let program = bin.join("stub");
        std::fs::write(&program, "").unwrap();
        assert_eq!(locate(&STUB, &env).await, Ok(None), "not executable");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(locate(&STUB, &env).await, Ok(Some(program)));
        std::fs::remove_dir(dir.path().join(".stub")).unwrap();
        assert_eq!(locate(&STUB, &env).await, Ok(None), "no config directory");
    }
}
