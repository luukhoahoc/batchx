//! Runs one verify shell command: output captured, the whole process tree killed after a timeout,
//! and nothing left running when batchx itself is signalled.

use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT_ENV: &str = "BATCHX_VERIFY_TIMEOUT_SECS";
const DEFAULT_TIMEOUT_SECS: u64 = 600;
/// Output kept in memory. The report shows the last lines only, so a runaway command cannot grow it.
const KEEP_BYTES: usize = 1 << 20;
/// How long to wait for output once the shell has exited: a command it left running in the
/// background can hold the pipe open for as long as it lives.
const DRAIN: Duration = Duration::from_millis(500);

pub struct Outcome {
    pub exit: Option<i32>,
    pub output: Vec<u8>,
    /// Lines that fell off the front of `output` once it outgrew `KEEP_BYTES`.
    pub dropped_lines: usize,
    /// The limit that was hit, when the command was killed for running too long.
    pub timed_out: Option<Duration>,
}

fn timeout() -> Option<Duration> {
    let secs = std::env::var(TIMEOUT_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_TIMEOUT_SECS);
    (secs > 0).then(|| Duration::from_secs(secs))
}

/// Runs `script` with `sh -c` in `root`, stdin closed, stdout and stderr (the script merges them) captured.
pub fn run(root: &Path, script: &str) -> io::Result<Outcome> {
    let mut command = Command::new("sh");
    command.arg("-c").arg(script);
    capture(root, command)
}

/// Runs `argv[0]` with the rest as its arguments and no shell, so nothing in them is expanded or split.
pub fn run_argv(root: &Path, argv: &[String]) -> io::Result<Outcome> {
    let Some((program, args)) = argv.split_first() else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty argv"));
    };
    let mut command = Command::new(program);
    command.args(args);
    capture(root, command)
}

/// Starts `command` in `root` and collects its output until it exits, times out, or batchx is signalled.
fn capture(root: &Path, mut command: Command) -> io::Result<Outcome> {
    // One pipe carries stdout and stderr, as `exec 2>&1` does in the shell form, so their order holds.
    let (reader, writer) = io::pipe()?;
    command
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn()?;
    // The parent's copies of the write end must close, or the reader never sees end of file.
    drop(command);
    #[cfg(unix)]
    let _guard = group::enter(child.id());

    let mut pipe = reader;
    let sink = Arc::new(Mutex::new((Vec::<u8>::new(), 0usize)));
    let writer = Arc::clone(&sink);
    let (done, drained) = mpsc::channel();
    thread::spawn(move || {
        let mut chunk = [0u8; 16 * 1024];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let (buf, dropped) = &mut *writer.lock().unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.len() > 2 * KEEP_BYTES {
                        let cut = buf.len() - KEEP_BYTES;
                        *dropped += buf[..cut].iter().filter(|b| **b == b'\n').count();
                        buf.drain(..cut);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let _ = done.send(());
    });

    let limit = timeout();
    let started = Instant::now();
    let mut nap = Duration::from_millis(1);
    let mut timed_out = None;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                kill(&mut child);
                let _ = child.wait();
                return Err(e);
            }
        }
        if let Some(limit) = limit.filter(|l| started.elapsed() >= *l) {
            kill(&mut child);
            timed_out = Some(limit);
            break child.wait()?;
        }
        thread::sleep(nap);
        nap = (nap * 2).min(Duration::from_millis(50));
    };
    let _ = drained.recv_timeout(DRAIN);
    let (output, dropped_lines) = std::mem::take(&mut *sink.lock().unwrap());
    Ok(Outcome {
        exit: status.code(),
        output,
        dropped_lines,
        timed_out,
    })
}

fn kill(child: &mut Child) {
    #[cfg(unix)]
    group::kill(child.id());
    let _ = child.kill();
}

/// The verify command runs in its own process group so a timeout, Ctrl-C or SIGTERM reaches
/// everything it started, not only the shell.
#[cfg(unix)]
mod group {
    use std::sync::atomic::{AtomicI32, Ordering};

    const SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
    /// Process group of the running verify command, 0 when there is none.
    static ACTIVE: AtomicI32 = AtomicI32::new(0);

    extern "C" fn forward(sig: libc::c_int) {
        let group = ACTIVE.load(Ordering::Relaxed);
        // SAFETY: kill, signal and raise are async-signal-safe and take plain integers.
        unsafe {
            if group > 1 {
                libc::kill(-group, sig);
            }
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
    }

    /// Restores the signal handlers that were in place before `enter`.
    pub struct Guard([libc::sighandler_t; SIGNALS.len()]);

    pub fn enter(pid: u32) -> Guard {
        ACTIVE.store(i32::try_from(pid).unwrap_or(0), Ordering::Relaxed);
        let handler = forward as extern "C" fn(libc::c_int) as libc::sighandler_t;
        let mut previous = [libc::SIG_DFL; SIGNALS.len()];
        for (slot, sig) in previous.iter_mut().zip(SIGNALS) {
            // SAFETY: the handler only calls async-signal-safe functions.
            *slot = unsafe { libc::signal(sig, handler) };
            if *slot == libc::SIG_IGN {
                // A signal the caller ignores (a background job) stays ignored.
                // SAFETY: restoring the disposition that was just replaced.
                unsafe { libc::signal(sig, libc::SIG_IGN) };
            }
        }
        Guard(previous)
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            ACTIVE.store(0, Ordering::Relaxed);
            for (previous, sig) in self.0.iter().zip(SIGNALS) {
                // SAFETY: restoring a disposition returned by `signal`.
                unsafe { libc::signal(sig, *previous) };
            }
        }
    }

    pub fn kill(pid: u32) {
        if let Ok(pid) = i32::try_from(pid) {
            if pid > 1 {
                // SAFETY: a negative pid signals the group `pid`, which `process_group(0)` created.
                unsafe { libc::kill(-pid, libc::SIGKILL) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdout_and_stderr_arrive_in_one_stream_in_order() {
        let out = run(Path::new("."), "echo one; echo two >&2; echo three").unwrap();
        assert_eq!(String::from_utf8_lossy(&out.output), "one\ntwo\nthree\n");
        assert_eq!(out.exit, Some(0));
    }
}
