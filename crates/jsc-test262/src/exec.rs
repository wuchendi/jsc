//! Process execution: runs one program under jsc with a timeout, and fans a
//! batch of work out over a std-only worker pool.
//!
//! Each program is written to its own file under a scratch directory; jsc's
//! stdout and stderr go to sibling files (not pipes, so a chatty child can
//! never deadlock the runner). All three files are removed after the run.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::outcome::Status;

/// Upper bound of the `try_wait` polling interval.
const MAX_POLL: Duration = Duration::from_millis(20);

/// How one run ended and what it printed (both streams lossily decoded).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    /// Exit status.
    pub status: Status,
    /// Captured stdout.
    pub stdout: String,
    /// Captured stderr.
    pub stderr: String,
}

/// Runs `jsc <args>` with `program` written to `<dir>/<name>.js`, whose path
/// `args` gets, and returns how it ended plus its output. The child is killed
/// and reaped after `timeout`.
pub fn run(
    jsc: &Path,
    dir: &Path,
    name: &str,
    program: &str,
    args: impl FnOnce(&Path) -> Vec<OsString>,
    timeout: Duration,
) -> io::Result<Output> {
    let src = dir.join(format!("{name}.js"));
    let out = dir.join(format!("{name}.stdout"));
    let err = dir.join(format!("{name}.stderr"));
    fs::write(&src, program)?;
    let result = spawn_and_wait(jsc, &args(&src), &out, &err, timeout);
    let read = |p: &Path| fs::read(p).map(|b| String::from_utf8_lossy(&b).into_owned());
    let (stdout, stderr) = (read(&out), read(&err));
    for p in [&src, &out, &err] {
        let _ = fs::remove_file(p);
    }
    Ok(Output {
        status: result?,
        stdout: stdout?,
        stderr: stderr?,
    })
}

fn spawn_and_wait(
    jsc: &Path,
    args: &[OsString],
    out: &Path,
    err: &Path,
    timeout: Duration,
) -> io::Result<Status> {
    let mut child = Command::new(jsc)
        .args(args)
        .env("JSC_NO_CACHE", "1")
        .stdin(Stdio::null())
        .stdout(File::create(out)?)
        .stderr(File::create(err)?)
        .spawn()?;
    let start = Instant::now();
    let mut poll = Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.code().map_or(Status::Signaled, Status::Exited));
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            child.wait()?;
            return Ok(Status::TimedOut);
        }
        thread::sleep(poll);
        poll = (poll * 2).min(MAX_POLL);
    }
}

/// Applies `f(index, item)` to every item on `jobs` worker threads (at least
/// one) and returns the results in input order.
pub fn pool<T, R, F>(items: &[T], jobs: usize, f: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(usize, &T) -> R + Sync,
{
    let next = AtomicUsize::new(0);
    let mut indexed: Vec<(usize, R)> = thread::scope(|s| {
        let workers: Vec<_> = (0..jobs.clamp(1, items.len().max(1)))
            .map(|_| {
                s.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(i) else { break };
                        done.push((i, f(i, item)));
                    }
                    done
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .collect()
    });
    indexed.sort_by_key(|(i, _)| *i);
    indexed.into_iter().map(|(_, r)| r).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn file(path: &Path) -> Vec<OsString> {
        vec![path.into()]
    }

    fn scratch(tag: &str) -> io::Result<PathBuf> {
        let dir =
            std::env::temp_dir().join(format!("jsc-test262-exec-{tag}-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[test]
    fn exit_codes_and_output() -> io::Result<()> {
        let dir = scratch("codes")?;
        let sh = Path::new("/bin/sh");
        let long = Duration::from_secs(10);
        let ok = run(sh, &dir, "a", "exit 0", file, long)?;
        let fail = run(
            sh,
            &dir,
            "b",
            "echo out; echo 'Error: Uncaught x' >&2; exit 3",
            file,
            long,
        )?;
        let sig = run(sh, &dir, "c", "kill -9 $$", file, long)?;
        let left = fs::read_dir(&dir)?.count();
        fs::remove_dir_all(&dir)?;
        let output = |status, stdout: &str, stderr: &str| Output {
            status,
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
        };
        assert_eq!(ok, output(Status::Exited(0), "", ""));
        assert_eq!(
            fail,
            output(Status::Exited(3), "out\n", "Error: Uncaught x\n")
        );
        assert_eq!(sig.status, Status::Signaled);
        assert_eq!(left, 0, "scratch files must be removed");
        Ok(())
    }

    #[test]
    fn timeout_kills() -> io::Result<()> {
        let dir = scratch("timeout")?;
        let start = Instant::now();
        let r = run(
            Path::new("/bin/sh"),
            &dir,
            "t",
            "sleep 5",
            file,
            Duration::from_millis(100),
        );
        fs::remove_dir_all(&dir)?;
        assert_eq!(r?.status, Status::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(4));
        Ok(())
    }

    #[test]
    fn missing_binary_is_error() -> io::Result<()> {
        let dir = scratch("missing")?;
        let r = run(
            Path::new("/nonexistent/jsc"),
            &dir,
            "m",
            "",
            file,
            Duration::from_secs(1),
        );
        let left = fs::read_dir(&dir)?.count();
        fs::remove_dir_all(&dir)?;
        assert!(r.is_err());
        assert_eq!(left, 0);
        Ok(())
    }

    #[test]
    fn pool_preserves_order() {
        let items: Vec<usize> = (0..100).collect();
        for jobs in [0, 1, 7, 500] {
            let out = pool(&items, jobs, |i, x| (i, x * 2));
            assert_eq!(out, items.iter().map(|x| (*x, x * 2)).collect::<Vec<_>>());
        }
        assert_eq!(pool(&Vec::<u8>::new(), 4, |_, x| *x), Vec::<u8>::new());
    }
}
