/*
 * SPDX-FileCopyrightText: 2026 Copyright (c) Contributors to the Eclipse Foundation
 *
 * See the NOTICE file(s) distributed with this work for additional
 * information regarding copyright ownership.
 *
 * This program and the accompanying materials are made available under the
 * terms of the Apache License Version 2.0 which is available at
 * https://www.apache.org/licenses/LICENSE-2.0
 *
 * SPDX-License-Identifier: Apache-2.0
 */

use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use flxc1000_boot_state::{SUPERVISED_ENV, TRIAL_COMMITTED, TRIAL_ENV, TRIAL_READY};
use nix::sys::signal::{self, Signal};
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::{getpid, Pid};

static SHUTDOWN: AtomicI32 = AtomicI32::new(0);

extern "C" fn request_shutdown(signal: i32) {
    SHUTDOWN.store(signal, Ordering::Relaxed);
}

pub fn install_signal_handlers() -> nix::Result<()> {
    let action = signal::SigAction::new(
        signal::SigHandler::Handler(request_shutdown),
        signal::SaFlags::SA_RESTART,
        signal::SigSet::empty(),
    );
    for sig in [Signal::SIGTERM, Signal::SIGINT] {
        unsafe { signal::sigaction(sig, &action)? };
    }
    Ok(())
}

pub fn shutdown_requested() -> bool {
    SHUTDOWN.load(Ordering::Relaxed) != 0
}

struct Application(Child);

impl Application {
    fn group(&self) -> Pid {
        Pid::from_raw(self.0.id() as i32)
    }

    fn exited(&mut self) -> io::Result<bool> {
        if getpid().as_raw() != 1 {
            // Test processes must not collect children belonging to other tests.
            return self.0.try_wait().map(|status| status.is_some());
        }
        loop {
            // PID 1 also collects orphaned descendants and the optional sshd.
            match waitpid(Pid::from_raw(-1), Some(WaitPidFlag::WNOHANG))? {
                WaitStatus::StillAlive => return Ok(false),
                WaitStatus::Exited(pid, _) | WaitStatus::Signaled(pid, _, _)
                    if pid == self.group() =>
                {
                    return Ok(true)
                }
                _ => {}
            }
        }
    }
}

impl Drop for Application {
    fn drop(&mut self) {
        // Also stop helpers still in the application's process group. Wait for
        // the main child before allowing another app to use GPIO and sockets.
        let _ = signal::killpg(self.group(), Signal::SIGKILL);
        let _ = self.0.wait();
        if getpid().as_raw() == 1 {
            while matches!(
                waitpid(Pid::from_raw(-1), Some(WaitPidFlag::WNOHANG)),
                Ok(WaitStatus::Exited(..) | WaitStatus::Signaled(..))
            ) {}
        }
    }
}

/// A fresh socket pair binds readiness to this specific child and attempt.
/// The application may enter its diagnostic loop only after the commit reply.
pub fn run_application(
    command: &mut Command,
    trial: Option<Duration>,
    commit: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    command
        .process_group(0)
        .env(SUPERVISED_ENV, "1")
        .env_remove(TRIAL_ENV);
    let mut readiness = if trial.is_some() {
        let (parent, child) = UnixStream::pair()?;
        parent.set_nonblocking(true)?;
        command
            .stdin(Stdio::from(OwnedFd::from(child)))
            .env(TRIAL_ENV, "1");
        Some(parent)
    } else {
        command.stdin(Stdio::null());
        None
    };
    let spawned = command.spawn();
    // Drop the parent's copy of the child end, even on spawn failure.
    command.stdin(Stdio::null());
    let mut app = Application(spawned?);
    let deadline = trial.map(|timeout| Instant::now() + timeout);
    let mut commit = Some(commit);
    let mut shutdown_deadline = None;
    loop {
        if let Ok(sig) = Signal::try_from(SHUTDOWN.load(Ordering::Relaxed)) {
            readiness = None;
            let deadline = shutdown_deadline.get_or_insert_with(|| {
                let _ = signal::killpg(app.group(), sig);
                Instant::now() + Duration::from_secs(2)
            });
            if Instant::now() >= *deadline {
                return Ok(()); // Drop kills and waits for the child.
            }
        }
        if app.exited()? {
            return Ok(());
        }
        if let Some(channel) = readiness.as_mut() {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "trial readiness timed out",
                ));
            }
            let mut message = [0; 2];
            match channel.read(&mut message) {
                Ok(1) if message[0] == TRIAL_READY => {
                    if app.exited()? || shutdown_requested() {
                        return Ok(());
                    }
                    commit
                        .take()
                        .expect("only one readiness message is accepted")()?;
                    channel.write_all(&[TRIAL_COMMITTED])?;
                    readiness = None;
                }
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid trial readiness",
                    ))
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}
