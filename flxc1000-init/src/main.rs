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

// This binary is Linux-only (PID 1 init for RPi4 initramfs).
// It will not compile on macOS — cross-compile with:
//   cargo zigbuild --target aarch64-unknown-linux-musl --release -p flxc1000-init
use std::process::Command;
use std::time::{Duration, Instant};

use flxc1000_boot_state::{
    set_boot_mode, write_atomically, AppSlot, BootState, RollbackReason, UpdateStatus,
    BOOT_STATE_PATH,
};

fn consume_bootloader_request(contents: &str) -> std::io::Result<Option<String>> {
    let state = BootState::parse(contents)?;

    if !state.bootloader_requested {
        return Ok(None);
    }

    Ok(Some(set_boot_mode(contents, false)?))
}

#[cfg(target_os = "linux")]
fn persist_consumed_request(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    write_atomically(path, contents)
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
enum HandoffOutcome {
    StartBootloader,
    RestartActive(AppSlot),
    ContinueNormalStartup(BootState),
    Unsafe,
}

#[cfg(target_os = "linux")]
fn handle_bootloader_handoff(
    path: &std::path::Path,
    mut persist: impl FnMut(&std::path::Path, &str) -> std::io::Result<()>,
) -> HandoffOutcome {
    use std::fs::read_to_string;

    let original = match read_to_string(path) {
        Ok(contents) => contents,
        Err(e) => {
            eprintln!("[init] Failed to read boot state: {e}");
            return HandoffOutcome::Unsafe;
        }
    };

    let original_state = match BootState::parse(&original) {
        Ok(state) => state,
        Err(e) => {
            eprintln!("[init] Invalid boot state: {e}");
            return HandoffOutcome::Unsafe;
        }
    };

    let expected = match consume_bootloader_request(&original) {
        Ok(Some(updated)) => updated,
        Ok(None) => {
            return HandoffOutcome::ContinueNormalStartup(original_state);
        }
        Err(e) => {
            eprintln!("[init] Invalid boot state: {e}");
            return HandoffOutcome::Unsafe;
        }
    };

    match persist(path, &expected) {
        Ok(()) => return HandoffOutcome::StartBootloader,
        Err(e) => eprintln!("[init] Failed to persist bootloader handoff: {e}"),
    }

    match read_to_string(path) {
        Ok(actual) if actual == expected => {
            eprintln!(
                "[init] Updated boot state is visible, but power-loss durability is unconfirmed"
            );
            return HandoffOutcome::StartBootloader;
        }
        Ok(actual) if actual == original => {}
        Ok(_) => {
            eprintln!("[init] Unexpected boot state after handoff failure");
            return HandoffOutcome::Unsafe;
        }
        Err(e) => {
            eprintln!("[init] Could not read back boot state after handoff failure: {e}");
            return HandoffOutcome::Unsafe;
        }
    }

    // The original validated request is still present. Try to cancel it once.
    // Restart only after the write succeeds and exact read-back confirms the request is cleared.
    if let Err(e) = persist(path, &expected) {
        eprintln!("[init] Failed to persist update cancellation: {e}");
        return HandoffOutcome::Unsafe;
    }

    match read_to_string(path) {
        Ok(actual) if actual == expected => HandoffOutcome::RestartActive(original_state.active),
        Ok(_) => {
            eprintln!("[init] Boot state did not match the expected cancellation");
            HandoffOutcome::Unsafe
        }
        Err(e) => {
            eprintln!("[init] Could not verify update cancellation: {e}");
            HandoffOutcome::Unsafe
        }
    }
}

fn check_existing_mount(
    mountinfo: &str,
    device: &str,
    target: &str,
    fstype: &str,
) -> Result<bool, String> {
    let mut found = false;

    for line in mountinfo.lines() {
        let Some((before, after)) = line.split_once(" - ") else {
            return Err("Malformed mountinfo entry".to_string());
        };

        let fields: Vec<&str> = before.split_whitespace().collect();
        let details: Vec<&str> = after.split_whitespace().collect();

        if fields.len() < 6 || details.len() < 3 {
            return Err("Incomplete mountinfo entry".to_string());
        }

        let mounted_target = fields[4];
        let mounted_fstype = details[0];
        let mounted_device = details[1];

        if mounted_target == target {
            if found {
                return Err(format!("Multiple mounts detected at {}", target));
            }

            found = true;

            if mounted_device != device || mounted_fstype != fstype {
                return Err(format!(
                    "Unexpected mount at {}: {} ({})",
                    target, mounted_device, mounted_fstype
                ));
            }
        }
    }

    Ok(found)
}

#[cfg(target_os = "linux")]
mod supervision;

fn apply_candidate_result(state: &mut BootState, reason: RollbackReason) {
    if let Some(candidate) = state.candidate {
        if reason == RollbackReason::None && state.trial_started {
            state.active = candidate;
            state.last_update = UpdateStatus::Success;
        } else if reason != RollbackReason::None {
            state.last_update = UpdateStatus::Rollback;
        } else {
            return;
        }

        state.replace_candidate(None);
        state.rollback_reason = reason;
    }
}

#[cfg(target_os = "linux")]
fn usable_binary(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.symlink_metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

fn start_trial(state: &BootState, binary_usable: bool) -> Result<BootState, RollbackReason> {
    if state.trial_started {
        return Err(RollbackReason::TrialInterrupted);
    }
    if !binary_usable {
        return Err(RollbackReason::MissingBinary);
    }
    let mut trial = state.clone();
    trial.trial_started = true;
    Ok(trial)
}

#[cfg(target_os = "linux")]
fn execute_trial(
    state: &mut BootState,
    command: &mut Command,
    timeout: Duration,
    mut persist: impl FnMut(&BootState) -> std::io::Result<()>,
) -> std::io::Result<()> {
    persist(state)?;
    supervision::run_application(command, Some(timeout), || {
        let mut confirmed = state.clone();
        apply_candidate_result(&mut confirmed, RollbackReason::None);
        persist(&confirmed)?;
        *state = confirmed;
        Ok(())
    })
}

fn trial_failure(result: std::io::Result<()>) -> RollbackReason {
    match result {
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
            RollbackReason::ReadinessTimeout
        }
        _ => RollbackReason::StartupFailed,
    }
}

#[cfg(target_os = "linux")]
fn recover_boot_state(
    state_path: &std::path::Path,
    app_directory: &std::path::Path,
    validate_application: impl FnOnce(&std::path::Path) -> bool,
) -> std::io::Result<()> {
    use std::fs;
    use std::io::{Error, ErrorKind};

    let invalid = |message| Error::new(ErrorKind::InvalidData, message);

    let (legacy_state, bootloader_requested) = match fs::read_to_string(state_path) {
        Ok(contents) => {
            if BootState::parse(&contents).is_ok() {
                return Ok(());
            }

            match contents.trim() {
                "app_valid" => (true, false),
                "boot_requested" => (true, true),
                "" => (false, false),
                _ => return Err(invalid("unrecognized boot state")),
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => (false, false),
        Err(error) => return Err(error),
    };

    let v1_path = app_directory.join("flxc1000-app-v1");
    let v2_path = app_directory.join("flxc1000-app-v2");
    let legacy_path = app_directory.join("flxc1000-app");

    let occupied = |path| match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    };
    let v1_exists = occupied(&v1_path)?;
    let v2_exists = occupied(&v2_path)?;
    let legacy_exists = occupied(&legacy_path)?;

    let (active, binary_path, migrate_legacy) =
        match (legacy_state, v1_exists, v2_exists, legacy_exists) {
            (true, false, false, true) => (AppSlot::V1, &legacy_path, true),
            (_, true, false, false) => (AppSlot::V1, &v1_path, false),
            (false, false, true, false) => (AppSlot::V2, &v2_path, false),
            _ => {
                return Err(invalid(
                    "cannot determine an unambiguous active application slot",
                ));
            }
        };

    if !binary_path.is_file() || !validate_application(binary_path) {
        return Err(invalid("recovery application failed validation"));
    }

    fs::File::open(binary_path)?.sync_all()?;

    if migrate_legacy {
        fs::rename(&legacy_path, &v1_path)?;
    }

    fs::File::open(app_directory)?.sync_all()?;

    let mut state = BootState::initial();
    state.active = active;
    state.bootloader_requested = bootloader_requested;
    state.write_to_path(state_path)?;

    eprintln!("[init] Recovered boot state with active slot {active:?}");

    Ok(())
}

#[cfg(target_os = "linux")]
fn hold_on_unsafe_boot_state() -> ! {
    eprintln!("[init] FATAL: boot state cannot be verified; refusing to continue");

    loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

#[cfg(target_os = "linux")]
fn main() {
    use nix::mount::{mount, MsFlags};
    use nix::unistd::{execve, getpid};
    use std::ffi::CString;
    use std::fs;
    use std::path::Path;

    const DATA_PARTITION: &str = "/dev/mmcblk0p3";
    const DATA_MOUNT: &str = "/data";
    const APP_PARTITION: &str = "/dev/mmcblk0p2";
    const APP_MOUNT: &str = "/app";
    const BOOT_BINARY: &str = "/boot/flxc1000-boot";
    const MMC_TIMEOUT: Duration = Duration::from_secs(10);

    fn mount_pseudo_fs() {
        let _ = fs::create_dir_all("/proc");
        let _ = mount(
            Some("proc"),
            "/proc",
            Some("proc"),
            MsFlags::MS_NOEXEC | MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
            None::<&str>,
        );

        let _ = fs::create_dir_all("/sys");
        let _ = mount(
            Some("sysfs"),
            "/sys",
            Some("sysfs"),
            MsFlags::MS_NOEXEC | MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
            None::<&str>,
        );

        let _ = fs::create_dir_all("/dev");
        let _ = mount(
            Some("devtmpfs"),
            "/dev",
            Some("devtmpfs"),
            MsFlags::empty(),
            None::<&str>,
        );
    }

    fn mount_partition(device: &str, target: &str, fstype: &str) -> Result<(), String> {
        let mountinfo = fs::read_to_string("/proc/self/mountinfo")
            .map_err(|e| format!("Failed to read mountinfo: {}", e))?;

        if check_existing_mount(&mountinfo, device, target, fstype)? {
            eprintln!("[init] {} already mounted correctly at {}", device, target);
            return Ok(());
        }

        fs::create_dir_all(target)
            .map_err(|e| format!("Failed to create mount point {}: {}", target, e))?;
        mount(
            Some(device),
            target,
            Some(fstype),
            MsFlags::empty(),
            None::<&str>,
        )
        .map_err(|e| format!("mount {} -> {}: {}", device, target, e))
    }

    fn wait_for_mmc_partitions() -> bool {
        let deadline = Instant::now() + MMC_TIMEOUT;
        while Instant::now() < deadline {
            if Path::new(APP_PARTITION).exists() && Path::new(DATA_PARTITION).exists() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }

    fn exec_binary(path: &str) -> ! {
        let c_path = CString::new(path).expect("invalid path");
        let argv = [c_path.clone()];
        let env: Vec<CString> = vec![
            CString::new("PATH=/bin:/sbin").unwrap(),
            CString::new("HOME=/").unwrap(),
        ];
        match execve(&c_path, &argv, &env) {
            Ok(infallible) => match infallible {},
            Err(e) => {
                eprintln!("[init] execve({}) failed: {}", path, e);
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(60));
                }
            }
        }
    }

    // Older confirmed applications exec /init after persisting ECUReset.
    if getpid().as_raw() != 1 {
        return;
    }
    eprintln!("[init] flxc1000-init starting as PID 1");

    mount_pseudo_fs();

    // MMC probing is asynchronous, and this initramfs starts before the
    // card partitions necessarily appear in /dev.
    if !wait_for_mmc_partitions() {
        eprintln!("[init] MMC partitions did not appear — falling back to boot");
        exec_binary(BOOT_BINARY);
    }

    if let Err(e) = mount_partition(DATA_PARTITION, DATA_MOUNT, "ext4") {
        eprintln!("[init] Failed to mount /data: {} — falling back to boot", e);
        exec_binary(BOOT_BINARY);
    }

    if let Err(e) = mount_partition(APP_PARTITION, APP_MOUNT, "ext4") {
        eprintln!("[init] Failed to mount /app: {} — falling back to boot", e);
        exec_binary(BOOT_BINARY);
    }

    if let Err(e) = recover_boot_state(
        Path::new(BOOT_STATE_PATH),
        Path::new(APP_MOUNT),
        usable_binary,
    ) {
        eprintln!("[init] Boot state recovery failed: {e}");
        exec_binary(BOOT_BINARY);
    }

    let state_path = Path::new(BOOT_STATE_PATH);
    let (mut boot_state, skip_trial) =
        match handle_bootloader_handoff(state_path, persist_consumed_request) {
            HandoffOutcome::StartBootloader | HandoffOutcome::Unsafe => exec_binary(BOOT_BINARY),
            HandoffOutcome::RestartActive(slot) => {
                eprintln!("[init] Update handoff cancelled; restarting {slot:?}");
                (
                    BootState::read().unwrap_or_else(|_| exec_binary(BOOT_BINARY)),
                    true,
                )
            }
            HandoffOutcome::ContinueNormalStartup(state) => (state, false),
        };
    if let Err(error) = supervision::install_signal_handlers() {
        eprintln!("[init] Failed to install supervision signal handlers: {error}");
        exec_binary(BOOT_BINARY);
    }

    fn application_command(path: &str) -> Command {
        let mut command = Command::new(path);
        command
            .env_clear()
            .env("PATH", "/bin:/sbin")
            .env("HOME", "/");
        command
    }

    fn power_off_if_requested() {
        if supervision::shutdown_requested() {
            nix::unistd::sync();
            let result = nix::sys::reboot::reboot(nix::sys::reboot::RebootMode::RB_POWER_OFF);
            eprintln!("[init] Power off failed: {result:?}");
            hold_on_unsafe_boot_state();
        }
    }

    fn run_confirmed(mut slot: AppSlot, state_path: &Path) -> ! {
        loop {
            let active = slot.binary_path();
            power_off_if_requested();
            if !usable_binary(Path::new(active)) {
                eprintln!("[init] No usable active application at {active}");
                exec_binary(BOOT_BINARY);
            }
            let result =
                supervision::run_application(&mut application_command(active), None, || Ok(()));
            power_off_if_requested();
            match handle_bootloader_handoff(state_path, persist_consumed_request) {
                HandoffOutcome::RestartActive(confirmed) => slot = confirmed,
                HandoffOutcome::StartBootloader | HandoffOutcome::Unsafe => {
                    exec_binary(BOOT_BINARY)
                }
                HandoffOutcome::ContinueNormalStartup(_) => {
                    eprintln!(
                        "[init] Confirmed application stopped ({result:?}); entering bootloader"
                    );
                    exec_binary(BOOT_BINARY);
                }
            }
        }
    }

    if let Some(candidate) = boot_state.candidate.filter(|_| !skip_trial) {
        let binary = candidate.binary_path();
        let reason = match start_trial(&boot_state, usable_binary(Path::new(binary))) {
            Err(reason) => reason,
            Ok(mut trial) => {
                let expected_trial = trial.clone();
                let mut expected_promotion = expected_trial.clone();
                apply_candidate_result(&mut expected_promotion, RollbackReason::None);
                let result = execute_trial(
                    &mut trial,
                    &mut application_command(binary),
                    Duration::from_secs(20),
                    |next| {
                        if !next.trial_started && BootState::read()? != expected_trial {
                            return Err(std::io::Error::other("boot state changed during trial"));
                        }
                        next.write()
                    },
                );
                power_off_if_requested();
                match handle_bootloader_handoff(state_path, persist_consumed_request) {
                    HandoffOutcome::StartBootloader | HandoffOutcome::Unsafe => {
                        exec_binary(BOOT_BINARY)
                    }
                    HandoffOutcome::RestartActive(slot) => run_confirmed(slot, state_path),
                    HandoffOutcome::ContinueNormalStartup(ref observed)
                        if [&boot_state, &expected_trial, &expected_promotion]
                            .contains(&observed) => {}
                    HandoffOutcome::ContinueNormalStartup(_) => {
                        eprintln!(
                            "[init] Boot state changed unexpectedly; refusing to overwrite it"
                        );
                        exec_binary(BOOT_BINARY);
                    }
                }
                if trial.candidate.is_none() {
                    eprintln!(
                        "[init] Confirmed application stopped ({result:?}); entering bootloader"
                    );
                    exec_binary(BOOT_BINARY);
                }
                eprintln!("[init] Candidate did not complete trial ({result:?})");
                trial_failure(result)
            }
        };
        apply_candidate_result(&mut boot_state, reason);
        if let Err(error) = boot_state.write() {
            eprintln!("[init] Could not persist rollback: {error}");
            exec_binary(BOOT_BINARY);
        }
    }

    run_confirmed(boot_state.active, state_path);
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("flxc1000-init is Linux-only. Cross-compile with:");
    eprintln!("  cargo zigbuild --target aarch64-unknown-linux-musl --release -p flxc1000-init");
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_boot_state_parsing() {
        let state = BootState::parse("active=V2\ncandidate=V1\nmode=application").unwrap();

        // Simulate failed candidate validation
        assert_eq!(state.active, AppSlot::V2);
        assert_eq!(state.candidate, Some(AppSlot::V1));
        assert!(!state.bootloader_requested);
    }

    #[test]
    fn test_succesful_update_state() {
        let mut state = BootState::parse("active=V2\ncandidate=V1\nmode=application").unwrap();

        state = start_trial(&state, true).unwrap();
        apply_candidate_result(&mut state, RollbackReason::None);

        assert_eq!(state.active, AppSlot::V1);
        assert_eq!(state.candidate, None);
        assert!(!state.bootloader_requested);
    }

    #[test]
    fn test_rollback_state() {
        let mut state = BootState::parse("active=V2\ncandidate=V1\nmode=application\n").unwrap();

        apply_candidate_result(&mut state, RollbackReason::StartupFailed);

        assert_eq!(state.active, AppSlot::V2);
        assert_eq!(state.candidate, None);
        assert!(!state.bootloader_requested);
    }

    #[test]
    fn test_boot_state_serialization() {
        let state = BootState::parse("active=V2\ncandidate=none\nmode=application\n").unwrap();

        assert_eq!(
            state.to_text(),
            "active=V2\ncandidate=none\nmode=application\nlast_update=unknown\nrollback_reason=none\n"
        );
    }

    #[test]
    fn test_v1_to_v2_success() {
        let mut state = BootState::parse("active=V1\ncandidate=V2\nmode=application\n").unwrap();

        state = start_trial(&state, true).unwrap();
        apply_candidate_result(&mut state, RollbackReason::None);

        assert_eq!(state.active, AppSlot::V2);
        assert_eq!(state.candidate, None);
        assert!(!state.bootloader_requested);
    }

    #[test]
    fn test_v1_to_v2_rollback() {
        let mut state = BootState::parse("active=V1\ncandidate=V2\nmode=application\n").unwrap();

        apply_candidate_result(&mut state, RollbackReason::StartupFailed);

        assert_eq!(state.active, AppSlot::V1);
        assert_eq!(state.candidate, None);
        assert!(!state.bootloader_requested);
    }

    #[test]
    fn test_legacy_boot_state_defaults_to_no_diagnostics() {
        let state = BootState::parse("active=V2\ncandidate=V1\nmode=bootloader\n").unwrap();

        assert_eq!(state.active, AppSlot::V2);
        assert_eq!(state.candidate, Some(AppSlot::V1));
        assert!(state.bootloader_requested);
        assert_eq!(state.last_update, UpdateStatus::Unknown);
        assert_eq!(state.rollback_reason, RollbackReason::None);
    }

    #[test]
    fn test_update_status_persistence() {
        let mut state = BootState::parse("active=V1\ncandidate=V2\nmode=application\n").unwrap();
        state = start_trial(&state, true).unwrap();
        apply_candidate_result(&mut state, RollbackReason::None);

        let restored = BootState::parse(&state.to_text()).unwrap();
        assert_eq!(restored.active, AppSlot::V2);
        assert_eq!(restored.candidate, None);
        assert_eq!(restored.last_update, UpdateStatus::Success);
        assert_eq!(restored.rollback_reason, RollbackReason::None);
    }

    #[test]
    fn test_rollback_reason_persistence() {
        for reason in [
            RollbackReason::MissingBinary,
            RollbackReason::StartupFailed,
            RollbackReason::TrialInterrupted,
            RollbackReason::ReadinessTimeout,
        ] {
            let mut state =
                BootState::parse("active=V1\ncandidate=V2\nmode=application\n").unwrap();
            apply_candidate_result(&mut state, reason);

            let restored = BootState::parse(&state.to_text()).unwrap();
            assert_eq!(restored.active, AppSlot::V1);
            assert_eq!(restored.candidate, None);
            assert_eq!(restored.last_update, UpdateStatus::Rollback);
            assert_eq!(restored.rollback_reason, reason);
        }
    }

    #[test]
    fn test_rollback_reason_cleared_after_success() {
        let mut state = BootState::parse(
            "active=V1\ncandidate=V2\nmode=application\nlast_update=rollback\nrollback_reason=startup_failed\n",
        ).unwrap();
        assert_eq!(state.rollback_reason, RollbackReason::StartupFailed);

        state = start_trial(&state, true).unwrap();
        apply_candidate_result(&mut state, RollbackReason::None);

        let restored = BootState::parse(&state.to_text()).unwrap();
        assert_eq!(restored.active, AppSlot::V2);
        assert_eq!(restored.last_update, UpdateStatus::Success);
        assert_eq!(restored.rollback_reason, RollbackReason::None);
    }

    #[test]
    fn test_existing_mount_matches() {
        let mountinfo = "36 25 179:3 / /data rw,relatime - ext4 /dev/mmcblk0p3 rw\n";

        let result = check_existing_mount(mountinfo, "/dev/mmcblk0p3", "/data", "ext4");

        assert_eq!(result.unwrap(), true);
    }

    #[test]
    fn test_existing_mount_not_found() {
        let mountinfo = "36 25 179:3 / /other rw,relatime - ext4 /dev/mmcblk0p3 rw\n";

        let result = check_existing_mount(mountinfo, "/dev/mmcblk0p3", "/data", "ext4");

        assert_eq!(result.unwrap(), false);
    }

    #[test]
    fn test_existing_mount_wrong_device() {
        let mountinfo = "36 25 179:2 / /data rw,relatime - ext4 /dev/mmcblk0p2 rw\n";

        let result = check_existing_mount(mountinfo, "/dev/mmcblk0p3", "/data", "ext4");

        assert!(result.is_err());
    }

    #[test]
    fn test_existing_mount_wrong_filesystem() {
        let mountinfo = "36 25 179:3 / /data rw,relatime - vfat /dev/mmcblk0p3 rw\n";

        let result = check_existing_mount(mountinfo, "/dev/mmcblk0p3", "/data", "ext4");

        assert!(result.is_err());
    }

    #[test]
    fn test_existing_mount_duplicate_target() {
        let mountinfo = concat!(
            "36 25 179:3 / /data rw,relatime - ext4 /dev/mmcblk0p3 rw\n",
            "42 36 179:3 / /data rw,relatime - ext4 /dev/mmcblk0p3 rw\n"
        );

        let result = check_existing_mount(mountinfo, "/dev/mmcblk0p3", "/data", "ext4");

        assert!(result.is_err());
    }

    #[test]
    fn test_consume_bootloader_request_lf() {
        let before = "active=V2\ncandidate=V1\nmode=bootloader\n";
        let expected = "active=V2\ncandidate=V1\nmode=application\n";

        let result = consume_bootloader_request(before).unwrap();

        assert_eq!(result.as_deref(), Some(expected));
    }

    #[test]
    fn test_consume_bootloader_request() {
        let before =
            "note=mode=bootloader\r\nactive=V2\r\ncandidate=V1\r\nmode=bootloader\r\nextra=keep";
        let expected =
            "note=mode=bootloader\r\nactive=V2\r\ncandidate=V1\r\nmode=application\r\nextra=keep";

        let result = consume_bootloader_request(before).unwrap();

        assert_eq!(result.as_deref(), Some(expected));
    }

    #[test]
    fn test_no_bootloader_request() {
        let state = "active=V1\ncandidate=none\nmode=application\n";

        let result = consume_bootloader_request(state).unwrap();

        assert_eq!(result, None);
    }

    #[test]
    fn test_consume_bootloader_request_rejects_invalid_state() {
        for state in [
            "",
            "active=V2\nmode=bootloader\n",
            "active=V3\ncandidate=none\nmode=bootloader\n",
            "active=V2\ncandidate=V3\nmode=bootloader\n",
            "active=V2\ncandidate=V2\nmode=bootloader\n",
            "active=V2\ncandidate=none\n",
            "active=V2\ncandidate=none\nmode=recovery\n",
            "active=V2\nactive=V1\ncandidate=none\nmode=bootloader\n",
            "active=V2\ncandidate=none\ncandidate=V1\nmode=bootloader\n",
            "active=V2\ncandidate=none\nmode=bootloader\nmode=application\n",
        ] {
            let error = consume_bootloader_request(state).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{state:?}");
        }
    }

    #[cfg(target_os = "linux")]
    mod handoff {
        use super::*;
        use std::{fs, io, path::PathBuf};

        const ORIGINAL: &str = "active=V1\ncandidate=V2\nmode=bootloader\n";
        const EXPECTED: &str = "active=V1\ncandidate=V2\nmode=application\n";

        fn test_path(name: &str) -> PathBuf {
            std::env::temp_dir().join(format!("flxc-handoff-{}-{name}", std::process::id()))
        }

        fn write_error() -> io::Result<()> {
            Err(io::Error::other("simulated persistence failure"))
        }

        #[test]
        fn normal_startup_does_not_write() {
            let path = test_path("normal");
            fs::write(&path, EXPECTED).unwrap();
            let outcome = handle_bootloader_handoff(&path, |_, _| panic!("unexpected write"));
            assert!(
                matches!(outcome, HandoffOutcome::ContinueNormalStartup(state)
                if state.active == AppSlot::V1 && state.candidate == Some(AppSlot::V2))
            );
            fs::remove_file(path).unwrap();
        }

        #[test]
        fn successful_handoff() {
            let path = test_path("success");
            fs::write(&path, ORIGINAL).unwrap();
            let outcome = handle_bootloader_handoff(&path, persist_consumed_request);
            assert!(matches!(outcome, HandoffOutcome::StartBootloader));
            assert_eq!(fs::read_to_string(&path).unwrap(), EXPECTED);
            fs::remove_file(path).unwrap();
        }

        #[test]
        fn visible_handoff_after_error_does_not_retry() {
            let path = test_path("visible");
            fs::write(&path, ORIGINAL).unwrap();
            let mut writes = 0;
            let outcome = handle_bootloader_handoff(&path, |path, contents| {
                writes += 1;
                persist_consumed_request(path, contents).unwrap();
                write_error()
            });
            assert!(matches!(outcome, HandoffOutcome::StartBootloader));
            assert_eq!(writes, 1);
            assert_eq!(fs::read_to_string(&path).unwrap(), EXPECTED);
            fs::remove_file(path).unwrap();
        }

        #[test]
        fn verified_cancellation_restarts_original_slot() {
            for active in [AppSlot::V1, AppSlot::V2] {
                let path = test_path(active.as_str());
                let candidate = if active == AppSlot::V1 { "V2" } else { "V1" };
                let fields = format!(
                    "active={}\ncandidate={candidate}\nextra=keep\n",
                    active.as_str()
                );
                fs::write(&path, format!("{fields}mode=bootloader\n")).unwrap();
                let mut writes = 0;
                let outcome = handle_bootloader_handoff(&path, |path, contents| {
                    writes += 1;
                    if writes == 1 {
                        return write_error();
                    }
                    persist_consumed_request(path, contents)
                });
                assert!(matches!(outcome, HandoffOutcome::RestartActive(slot) if slot == active));
                assert_eq!(writes, 2);
                assert_eq!(
                    fs::read_to_string(&path).unwrap(),
                    format!("{fields}mode=application\n")
                );
                fs::remove_file(path).unwrap();
            }
        }

        #[test]
        fn failed_or_unverified_cancellation_is_unsafe() {
            let path = test_path("failed-cancel");
            for failure in 0..3 {
                fs::write(&path, ORIGINAL).unwrap();
                let mut writes = 0;
                let outcome = handle_bootloader_handoff(&path, |path, contents| {
                    writes += 1;
                    match (writes, failure) {
                        (2, 1) => Ok(()), // Writer reports success but state did not change.
                        (2, 2) => {
                            persist_consumed_request(path, contents).unwrap();
                            write_error()
                        }
                        _ => write_error(),
                    }
                });
                assert!(matches!(outcome, HandoffOutcome::Unsafe));
                assert_eq!(writes, 2);
            }
            fs::remove_file(path).unwrap();
        }

        #[test]
        fn unexpected_read_back_does_not_retry() {
            let path = test_path("unexpected");
            for unreadable in [false, true] {
                fs::write(&path, ORIGINAL).unwrap();
                let mut writes = 0;
                let outcome = handle_bootloader_handoff(&path, |path, _| {
                    writes += 1;
                    if unreadable {
                        fs::remove_file(path).unwrap();
                    } else {
                        fs::write(path, "active=INVALID\n").unwrap();
                    }
                    write_error()
                });
                assert!(matches!(outcome, HandoffOutcome::Unsafe));
                assert_eq!(writes, 1);
            }
        }

        #[test]
        fn missing_unreadable_or_malformed_state_does_not_write() {
            let path = test_path("invalid");
            let _ = fs::remove_file(&path);
            let check = || {
                assert!(matches!(
                    handle_bootloader_handoff(&path, |_, _| panic!("unexpected write")),
                    HandoffOutcome::Unsafe
                ));
            };
            check();
            fs::write(&path, [0xff]).unwrap();
            check();
            fs::write(&path, "candidate=none\nmode=bootloader\n").unwrap();
            check();
            fs::remove_file(path).unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_persist_consumed_request() {
        use std::fs;
        use std::time::{SystemTime, UNIX_EPOCH};

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory =
            std::env::temp_dir().join(format!("flxc1000-handoff-{}-{unique}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("boot_state");
        let original = "active=V2\ncandidate=V1\nmode=bootloader\nextra=keep\n";
        fs::write(&path, original).unwrap();

        let updated = consume_bootloader_request(original)
            .unwrap()
            .expect("bootloader request should be present");
        persist_consumed_request(&path, &updated).unwrap();

        let saved = fs::read_to_string(&path).unwrap();
        assert_eq!(saved, updated);
        assert!(saved.contains("mode=application"));
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
        fs::remove_dir_all(&directory).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_candidate_confirmation_commits_running_child() {
        let mut state = pending_trial();
        let mut writes = Vec::new();
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            "printf R >&0; test \"$(dd bs=1 count=1 2>/dev/null)\" = C",
        ]);
        execute_trial(&mut state, &mut command, Duration::from_secs(3), |state| {
            writes.push(state.clone());
            Ok(())
        })
        .unwrap();
        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0].active, AppSlot::V1);
        assert!(writes[0].trial_started);
        assert_eq!(writes[1].active, AppSlot::V2);
        assert!(!writes[1].trial_started);
        assert_eq!(writes[1], state);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_candidate_exit_after_old_window_rolls_back() {
        let mut state = pending_trial();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 2.1; exit 1"]);
        let result = execute_trial(&mut state, &mut command, Duration::from_secs(8), |state| {
            assert!(state.trial_started);
            Ok(())
        });
        apply_candidate_result(&mut state, trial_failure(result));
        assert_eq!(state.active, AppSlot::V1);
        assert_eq!(state.rollback_reason, RollbackReason::StartupFailed);
    }

    #[cfg(target_os = "linux")]
    #[test]

    fn test_candidate_cannot_be_executed() {
        let mut state = pending_trial();
        let result = execute_trial(
            &mut state,
            &mut Command::new("/dev/null"),
            Duration::from_secs(1),
            |_| Ok(()),
        );
        assert!(result.is_err());
        apply_candidate_result(&mut state, trial_failure(result));
        assert_eq!(state.active, AppSlot::V1);
        assert_eq!(state.rollback_reason, RollbackReason::StartupFailed);
    }

    fn pending_trial() -> BootState {
        start_trial(
            &BootState::parse("active=V1\ncandidate=V2\nmode=application\n").unwrap(),
            true,
        )
        .unwrap()
    }

    #[test]
    fn test_attempt_limit_after_reload() {
        let mut state = BootState::parse(&pending_trial().to_text()).unwrap();
        let reason = start_trial(&state, true).unwrap_err();
        apply_candidate_result(&mut state, reason);
        assert_eq!(state.rollback_reason, RollbackReason::TrialInterrupted);
        assert_eq!(state.active, AppSlot::V1);
        assert!(!state.trial_started);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn missing_and_non_executable_candidate_roll_back_without_trial() {
        use std::{fs, time::SystemTime};
        let directory = std::env::temp_dir().join(format!(
            "flxc-invalid-candidate-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&directory).unwrap();
        let candidate = directory.join("candidate");
        for exists in [false, true] {
            if exists {
                fs::write(&candidate, b"not executable").unwrap();
            }
            let mut state = BootState::initial();
            state.replace_candidate(Some(AppSlot::V2));
            let reason = start_trial(&state, usable_binary(&candidate)).unwrap_err();
            apply_candidate_result(&mut state, reason);
            assert_eq!(state.active, AppSlot::V1);
            assert_eq!(state.candidate, None);
            assert_eq!(state.rollback_reason, RollbackReason::MissingBinary);
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_confirmed_trial_can_request_bootloader_after_ack() {
        use std::{fs, time::SystemTime};

        let directory = std::env::temp_dir().join(format!(
            "flxc-trial-reset-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("boot_state");
        let mut trial = pending_trial();
        let mut command = Command::new("/bin/sh");
        // Model the app's post-ack mode-only write, followed by its reset exit.
        command.args(["-ec", "printf R >&0; test \"$(dd bs=1 count=1 2>/dev/null)\" = C; sed s/mode=application/mode=bootloader/ \"$1\" > \"$1.new\"; mv \"$1.new\" \"$1\"", "trial-reset"]).arg(&path);
        execute_trial(&mut trial, &mut command, Duration::from_secs(3), |state| {
            state.write_to_path(&path)
        })
        .unwrap();
        assert!(matches!(
            handle_bootloader_handoff(&path, persist_consumed_request),
            HandoffOutcome::StartBootloader
        ));
        assert_eq!(BootState::read_from_path(&path).unwrap(), trial);
        assert_eq!(trial.last_update, UpdateStatus::Success);
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_timeout_and_invalid_readiness() {
        for (script, expected) in [
            ("exec sleep 10", std::io::ErrorKind::TimedOut),
            (
                "printf X >&0; exec sleep 10",
                std::io::ErrorKind::InvalidData,
            ),
            (
                "printf RR >&0; exec sleep 10",
                std::io::ErrorKind::InvalidData,
            ),
        ] {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]);
            let mut state = pending_trial();
            let result = execute_trial(
                &mut state,
                &mut command,
                Duration::from_millis(500),
                |state| {
                    assert!(state.trial_started);
                    Ok(())
                },
            );
            assert_eq!(result.unwrap_err().kind(), expected);
            assert_eq!(state.active, AppSlot::V1);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_persistence_failure_prevents_trial_or_commit() {
        for fail_first in [true, false] {
            let mut state = pending_trial();
            let mut command = Command::new("/bin/sh");
            command.args(["-c", "printf R >&0; exec sleep 10"]);
            let mut writes = 0;
            let error = execute_trial(&mut state, &mut command, Duration::from_secs(3), |_| {
                writes += 1;
                if writes == 1 && !fail_first {
                    Ok(())
                } else {
                    Err(std::io::Error::other("injected persistence failure"))
                }
            })
            .unwrap_err();
            assert_eq!(error.to_string(), "injected persistence failure");
            assert_eq!(writes, if fail_first { 1 } else { 2 });
            assert_eq!(state, pending_trial());
        }
    }

    #[test]
    fn test_consume_request_preserves_diagnostics() {
        let original = "active=V2\r\ncandidate=V1\r\nmode=bootloader\r\nlast_update=rollback\r\nrollback_reason=startup_failed\r\nextra=keep";

        let expected = "active=V2\r\ncandidate=V1\r\nmode=application\r\nlast_update=rollback\r\nrollback_reason=startup_failed\r\nextra=keep";

        let updated = consume_bootloader_request(original).unwrap().unwrap();

        assert_eq!(updated, expected);

        let state = BootState::parse(&updated).unwrap();

        assert_eq!(state.active, AppSlot::V2);
        assert_eq!(state.candidate, Some(AppSlot::V1));
        assert_eq!(state.last_update, UpdateStatus::Rollback);
        assert_eq!(state.rollback_reason, RollbackReason::StartupFailed);
        assert!(!state.bootloader_requested);
    }

    #[test]
    fn test_consume_request_rejects_invalid_diagnostics() {
        for contents in [
            "active=V1\ncandidate=none\nmode=bootloader\nlast_update=invalid\n",
            "active=V1\ncandidate=none\nmode=bootloader\nrollback_reason=invalid\n",
            "active=V1\ncandidate=none\nmode=application\nlast_update=invalid\n",
            "active=V1\ncandidate=none\nmode=application\nrollback_reason=invalid\n",
        ] {
            let error = consume_bootloader_request(contents).unwrap_err();

            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_normal_startup_preserves_diagnostics() {
        use std::fs;

        let path = std::env::temp_dir().join(format!(
            "flxc1000-init-normal-diagnostics-{}",
            std::process::id()
        ));

        let contents = "active=V2\ncandidate=none\nmode=application\nlast_update=rollback\nrollback_reason=missing_binary\n";

        fs::write(&path, contents).unwrap();

        let outcome = handle_bootloader_handoff(&path, |_, _| {
            panic!("Normal startup must not write boot state");
        });

        match outcome {
            HandoffOutcome::ContinueNormalStartup(state) => {
                assert_eq!(state.active, AppSlot::V2);
                assert_eq!(state.candidate, None);
                assert_eq!(state.last_update, UpdateStatus::Rollback);
                assert_eq!(state.rollback_reason, RollbackReason::MissingBinary);
                assert!(!state.bootloader_requested);
            }
            other => panic!("Unexpected handoff outcome: {other:?}"),
        }

        assert_eq!(fs::read_to_string(&path).unwrap(), contents);

        fs::remove_file(&path).unwrap();
    }

    #[cfg(target_os = "linux")]
    mod recovery {
        use super::*;
        use std::fs;
        use std::io::ErrorKind;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering};

        static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

        fn create_test_directory() -> PathBuf {
            loop {
                let counter = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);

                let path = std::env::temp_dir().join(format!(
                    "flxc1000-recovery-{}-{}",
                    std::process::id(),
                    counter,
                ));

                match fs::create_dir(&path) {
                    Ok(()) => return path,
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                        continue;
                    }
                    Err(error) => {
                        panic!("Failed to create test directory: {error}");
                    }
                }
            }
        }

        #[test]
        fn test_recovery_preserves_valid_state() {
            let directory = create_test_directory();
            let state_path = directory.join("boot_state");

            let original = "active=V2\ncandidate=V1\nmode=bootloader\nlast_update=rollback\nrollback_reason=startup_failed\n";

            fs::write(&state_path, original).unwrap();

            recover_boot_state(&state_path, &directory, |_| {
                panic!("Valid state must not require recovery");
            })
            .unwrap();

            assert_eq!(fs::read_to_string(&state_path).unwrap(), original);

            fs::remove_dir_all(&directory).unwrap();
        }

        #[test]
        fn test_recovery_migrates_legacy_application() {
            let directory = create_test_directory();
            let state_path = directory.join("boot_state");

            let legacy_path = directory.join("flxc1000-app");
            let v1_path = directory.join("flxc1000-app-v1");

            fs::write(&state_path, "app_valid\n").unwrap();
            fs::write(&legacy_path, b"legacy application").unwrap();

            recover_boot_state(&state_path, &directory, |path| {
                assert_eq!(path, legacy_path.as_path());
                true
            })
            .unwrap();

            let state = BootState::read_from_path(&state_path).unwrap();

            assert_eq!(state, BootState::initial());
            assert!(!legacy_path.exists());
            assert_eq!(fs::read(&v1_path).unwrap(), b"legacy application");

            fs::remove_dir_all(&directory).unwrap();
        }

        #[test]
        fn test_recovery_legacy_state_with_v1_binary() {
            let directory = create_test_directory();
            let state_path = directory.join("boot_state");

            fs::write(&state_path, "app_valid").unwrap();
            fs::write(directory.join("flxc1000-app-v1"), b"v1").unwrap();

            recover_boot_state(&state_path, &directory, |_| true).unwrap();

            assert_eq!(
                BootState::read_from_path(&state_path).unwrap(),
                BootState::initial()
            );

            fs::remove_dir_all(&directory).unwrap();
        }

        #[test]
        fn test_recovery_missing_state_with_v1() {
            let directory = create_test_directory();
            let state_path = directory.join("boot_state");

            fs::write(directory.join("flxc1000-app-v1"), b"v1").unwrap();

            recover_boot_state(&state_path, &directory, |_| true).unwrap();

            assert_eq!(
                BootState::read_from_path(&state_path).unwrap(),
                BootState::initial()
            );

            fs::remove_dir_all(&directory).unwrap();
        }

        #[test]
        fn test_recovery_missing_state_with_v2() {
            let directory = create_test_directory();
            let state_path = directory.join("boot_state");

            fs::write(directory.join("flxc1000-app-v2"), b"v2").unwrap();

            recover_boot_state(&state_path, &directory, |_| true).unwrap();

            let state = BootState::read_from_path(&state_path).unwrap();

            assert_eq!(state.active, AppSlot::V2);
            assert_eq!(state.candidate, None);
            assert!(!state.bootloader_requested);

            fs::remove_dir_all(&directory).unwrap();
        }

        #[test]
        fn test_recovery_empty_state() {
            let directory = create_test_directory();
            let state_path = directory.join("boot_state");

            fs::write(&state_path, "").unwrap();
            fs::write(directory.join("flxc1000-app-v2"), b"v2").unwrap();

            recover_boot_state(&state_path, &directory, |_| true).unwrap();

            let state = BootState::read_from_path(&state_path).unwrap();

            assert_eq!(state.active, AppSlot::V2);

            fs::remove_dir_all(&directory).unwrap();
        }

        #[test]
        fn test_recovery_rejects_ambiguous_slots() {
            let directory = create_test_directory();
            let state_path = directory.join("boot_state");

            fs::write(directory.join("flxc1000-app-v1"), b"v1").unwrap();
            fs::write(directory.join("flxc1000-app-v2"), b"v2").unwrap();

            let error = recover_boot_state(&state_path, &directory, |_| {
                panic!("Ambiguous state must not select a binary")
            })
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert!(!state_path.exists());

            fs::remove_dir_all(&directory).unwrap();
        }

        #[test]
        fn test_recovery_rejects_missing_binaries() {
            let directory = create_test_directory();
            let state_path = directory.join("boot_state");

            let error = recover_boot_state(&state_path, &directory, |_| {
                panic!("No application is available")
            })
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert!(!state_path.exists());

            fs::remove_dir_all(&directory).unwrap();
        }

        #[test]
        fn test_recovery_preserves_corrupted_state() {
            let directory = create_test_directory();
            let state_path = directory.join("boot_state");

            let original = "active=INVALID\ncandidate=none\nmode=application\n";

            fs::write(&state_path, original).unwrap();
            fs::write(directory.join("flxc1000-app-v1"), b"v1").unwrap();

            let error = recover_boot_state(&state_path, &directory, |_| {
                panic!("Corrupted state must not be overwritten")
            })
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(fs::read_to_string(&state_path).unwrap(), original);

            fs::remove_dir_all(&directory).unwrap();
        }

        #[test]
        fn test_recovery_rejects_failed_application_validation() {
            let directory = create_test_directory();
            let state_path = directory.join("boot_state");

            let legacy_path = directory.join("flxc1000-app");

            fs::write(&state_path, "app_valid").unwrap();
            fs::write(&legacy_path, b"invalid application").unwrap();

            let error = recover_boot_state(&state_path, &directory, |_| false).unwrap_err();

            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert!(legacy_path.exists());
            assert!(!directory.join("flxc1000-app-v1").exists());

            assert_eq!(fs::read_to_string(&state_path).unwrap(), "app_valid");

            fs::remove_dir_all(&directory).unwrap();
        }

        #[test]
        fn test_recovery_legacy_bootloader_request() {
            let directory = create_test_directory();
            let state_path = directory.join("boot_state");
            let v1_path = directory.join("flxc1000-app-v1");

            fs::write(&state_path, "boot_requested\n").unwrap();
            fs::write(&v1_path, b"v1").unwrap();

            recover_boot_state(&state_path, &directory, |_| true).unwrap();

            let state = BootState::read_from_path(&state_path).unwrap();

            assert_eq!(state.active, AppSlot::V1);
            assert_eq!(state.candidate, None);
            assert!(state.bootloader_requested);

            let outcome = handle_bootloader_handoff(&state_path, persist_consumed_request);

            assert!(matches!(outcome, HandoffOutcome::StartBootloader));

            let restored = BootState::read_from_path(&state_path).unwrap();

            assert!(!restored.bootloader_requested);
            assert_eq!(restored.active, AppSlot::V1);

            fs::remove_dir_all(&directory).unwrap();
        }

        #[test]
        fn test_recovery_resumes_interrupted_legacy_migration() {
            let directory = create_test_directory();
            let state_path = directory.join("boot_state");

            let legacy_path = directory.join("flxc1000-app");
            let v1_path = directory.join("flxc1000-app-v1");

            fs::write(&state_path, "app_valid\n").unwrap();
            fs::write(&legacy_path, b"legacy application").unwrap();

            // Simulate interruption after renaming the application
            // but before persisting the modern BootState.
            fs::rename(&legacy_path, &v1_path).unwrap();

            recover_boot_state(&state_path, &directory, |path| {
                assert_eq!(path, v1_path.as_path());
                true
            })
            .unwrap();

            let state = BootState::read_from_path(&state_path).unwrap();

            assert_eq!(state, BootState::initial());
            assert!(!legacy_path.exists());
            assert!(v1_path.is_file());

            fs::remove_dir_all(&directory).unwrap();
        }

        #[test]
        fn test_recovery_rejects_ambiguous_legacy_request() {
            let directory = create_test_directory();
            let state_path = directory.join("boot_state");

            fs::write(&state_path, "boot_requested\n").unwrap();

            fs::write(directory.join("flxc1000-app-v1"), b"v1").unwrap();

            fs::write(directory.join("flxc1000-app-v2"), b"v2").unwrap();

            let error = recover_boot_state(&state_path, &directory, |_| {
                panic!("Ambiguous state must not select a slot")
            })
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::InvalidData);

            assert_eq!(fs::read_to_string(&state_path).unwrap(), "boot_requested\n");

            fs::remove_dir_all(&directory).unwrap();
        }

        #[test]
        fn test_recovery_rejects_unreadable_state() {
            let directory = create_test_directory();
            let state_path = directory.join("boot_state");

            fs::write(&state_path, [0xff]).unwrap();

            fs::write(directory.join("flxc1000-app-v1"), b"v1").unwrap();

            let error = recover_boot_state(&state_path, &directory, |_| {
                panic!("Unreadable state must not be overwritten")
            })
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(fs::read(&state_path).unwrap(), vec![0xff]);

            fs::remove_dir_all(&directory).unwrap();
        }
    }
}
