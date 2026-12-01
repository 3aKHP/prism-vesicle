//! Windows-native feasibility check using a Job Object and a real descendant.
use std::{
    env,
    fs::{self, File, TryLockError},
    io,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use process_wrap::tokio::{CommandWrap, JobObject, KillOnDrop};

fn fixture_error(detail: &'static str) -> io::Error {
    io::Error::other(detail)
}

fn fixture_lock(root: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .open(root.join("descendant.lock"))
}

pub fn descendant(root: &Path) -> io::Result<()> {
    let lock = fixture_lock(root)?;
    lock.try_lock()
        .map_err(|_| fixture_error("descendant could not lock fixture"))?;
    File::create_new(root.join("descendant.ready"))?;
    // Exit even if the supervising test is interrupted.
    thread::sleep(Duration::from_secs(20));
    Ok(())
}

pub fn parent(root: &Path) -> io::Result<()> {
    let status = Command::new(env::current_exe()?)
        .arg("--fixture-descendant")
        .arg(root)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(fixture_error("descendant exited unexpectedly"))
    }
}

pub fn run() -> io::Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run_job())
}

async fn run_job() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    File::create_new(root.join("descendant.lock"))?;
    let child = &mut CommandWrap::with_new(env::current_exe()?, |command| {
        command
            .arg("--fixture-parent")
            .arg(root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
    })
    .wrap(KillOnDrop)
    .wrap(JobObject)
    .spawn()?;

    let started = Instant::now();
    while !fs::exists(root.join("descendant.ready"))? {
        if child.try_wait()?.is_some() || started.elapsed() > Duration::from_secs(5) {
            return Err(fixture_error("descendant did not reach fixture barrier"));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let lock = fixture_lock(root)?;
    match lock.try_lock() {
        Ok(()) => {
            return Err(fixture_error(
                "descendant must hold the lock before cancellation",
            ));
        }
        Err(TryLockError::WouldBlock) => (),
        Err(TryLockError::Error(err)) => return Err(err),
    }
    child.start_kill()?;
    // try_wait performs a zero-time completion-port read. The wrapper's
    // async wait can park a blocking task on the port past our deadline.
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            return Err(fixture_error("parent wait exceeded deadline"));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    if status.success() {
        return Err(fixture_error("parent unexpectedly completed successfully"));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => (),
            Err(TryLockError::WouldBlock) => {
                return Err(fixture_error("descendant survived job cancellation"));
            }
            Err(TryLockError::Error(err)) => return Err(err),
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    println!("Windows Job Object terminated parent and locked descendant.");
    Ok(())
}
