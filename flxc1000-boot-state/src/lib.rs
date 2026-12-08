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

use std::fs::{self, File, OpenOptions};
use std::io::{Error, ErrorKind, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

pub const BOOT_STATE_PATH: &str = "/data/boot_state";
pub const APP_V1_BINARY: &str = "/app/flxc1000-app-v1";
pub const APP_V2_BINARY: &str = "/app/flxc1000-app-v2";
pub const SUPERVISED_ENV: &str = "FLXC1000_SUPERVISED";
pub const TRIAL_ENV: &str = "FLXC1000_TRIAL";
pub const TRIAL_READY: u8 = b'R';
pub const TRIAL_COMMITTED: u8 = b'C';

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppSlot {
    V1,
    V2,
}

impl AppSlot {
    pub fn binary_path(self) -> &'static str {
        match self {
            Self::V1 => APP_V1_BINARY,
            Self::V2 => APP_V2_BINARY,
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value {
            "V1" => Some(Self::V1),
            "V2" => Some(Self::V2),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::V1 => "V1",
            Self::V2 => "V2",
        }
    }

    pub fn other(self) -> Self {
        match self {
            Self::V1 => Self::V2,
            Self::V2 => Self::V1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateStatus {
    Unknown,
    Success,
    Rollback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollbackReason {
    None,
    MissingBinary,
    StartupFailed,
    TrialInterrupted,
    ReadinessTimeout,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootState {
    pub active: AppSlot,
    pub candidate: Option<AppSlot>,
    /// One attempt is allowed. A persisted `true` on entry means it was interrupted.
    pub trial_started: bool,
    pub bootloader_requested: bool,
    pub last_update: UpdateStatus,
    pub rollback_reason: RollbackReason,
}

impl BootState {
    pub fn initial() -> Self {
        Self {
            active: AppSlot::V1,
            candidate: None,
            trial_started: false,
            bootloader_requested: false,
            last_update: UpdateStatus::Unknown,
            rollback_reason: RollbackReason::None,
        }
    }

    pub fn parse(contents: &str) -> std::io::Result<Self> {
        let invalid = |message| Error::new(ErrorKind::InvalidData, message);

        let mut active: Option<AppSlot> = None;
        let mut candidate: Option<Option<AppSlot>> = None;
        let mut bootloader_requested: Option<bool> = None;
        let mut last_update: Option<UpdateStatus> = None;
        let mut rollback_reason: Option<RollbackReason> = None;
        let mut trial_started = None;

        for line in contents.lines() {
            if let Some(value) = line.strip_prefix("active=") {
                if active.is_some() {
                    return Err(invalid("duplicate active slot"));
                }

                active =
                    Some(AppSlot::from_str(value).ok_or_else(|| invalid("invalid active slot"))?);
            } else if let Some(value) = line.strip_prefix("candidate=") {
                if candidate.is_some() {
                    return Err(invalid("duplicate candidate slot"));
                }

                candidate = Some(match value {
                    "none" => None,
                    "V1" => Some(AppSlot::V1),
                    "V2" => Some(AppSlot::V2),
                    _ => return Err(invalid("invalid candidate slot")),
                });
            } else if let Some(value) = line.strip_prefix("trial_attempts=") {
                if trial_started.is_some() {
                    return Err(invalid("duplicate trial attempts"));
                }
                trial_started = Some(match value {
                    "0" => false,
                    "1" => true,
                    _ => return Err(invalid("invalid trial attempts")),
                });
            } else if let Some(value) = line.strip_prefix("mode=") {
                if bootloader_requested.is_some() {
                    return Err(invalid("duplicate boot mode"));
                }

                bootloader_requested = Some(match value {
                    "application" => false,
                    "bootloader" => true,
                    _ => return Err(invalid("invalid boot mode")),
                });
            } else if let Some(value) = line.strip_prefix("last_update=") {
                if last_update.is_some() {
                    return Err(invalid("duplicate update status"));
                }

                last_update = Some(match value {
                    "unknown" => UpdateStatus::Unknown,
                    "success" => UpdateStatus::Success,
                    "rollback" => UpdateStatus::Rollback,
                    _ => return Err(invalid("invalid update status")),
                });
            } else if let Some(value) = line.strip_prefix("rollback_reason=") {
                if rollback_reason.is_some() {
                    return Err(invalid("duplicate rollback reason"));
                }

                rollback_reason = Some(match value {
                    "none" => RollbackReason::None,
                    "missing_binary" => RollbackReason::MissingBinary,
                    "startup_failed" => RollbackReason::StartupFailed,
                    "trial_interrupted" => RollbackReason::TrialInterrupted,
                    "readiness_timeout" => RollbackReason::ReadinessTimeout,
                    _ => return Err(invalid("invalid rollback reason")),
                });
            }
        }

        let active = active.ok_or_else(|| invalid("missing active slot"))?;
        let candidate = candidate.ok_or_else(|| invalid("missing candidate slot"))?;
        let bootloader_requested =
            bootloader_requested.ok_or_else(|| invalid("missing boot mode"))?;

        if candidate == Some(active) {
            return Err(invalid("candidate matches active slot"));
        }
        let trial_started = trial_started.unwrap_or(false);
        if trial_started && candidate.is_none() {
            return Err(invalid("trial without candidate"));
        }

        Ok(Self {
            active,
            candidate,
            trial_started,
            bootloader_requested,
            last_update: last_update.unwrap_or(UpdateStatus::Unknown),
            rollback_reason: rollback_reason.unwrap_or(RollbackReason::None),
        })
    }

    pub fn to_text(&self) -> String {
        let candidate = match self.candidate {
            Some(slot) => slot.as_str(),
            None => "none",
        };

        let mode = if self.bootloader_requested {
            "bootloader"
        } else {
            "application"
        };

        let last_update = match self.last_update {
            UpdateStatus::Unknown => "unknown",
            UpdateStatus::Success => "success",
            UpdateStatus::Rollback => "rollback",
        };

        let rollback_reason = match self.rollback_reason {
            RollbackReason::None => "none",
            RollbackReason::MissingBinary => "missing_binary",
            RollbackReason::StartupFailed => "startup_failed",
            RollbackReason::TrialInterrupted => "trial_interrupted",
            RollbackReason::ReadinessTimeout => "readiness_timeout",
        };

        let mut text = format!(
            "active={}\ncandidate={}\nmode={}\nlast_update={}\nrollback_reason={}\n",
            self.active.as_str(),
            candidate,
            mode,
            last_update,
            rollback_reason,
        );
        if self.trial_started {
            text.push_str("trial_attempts=1\n");
        }
        text
    }

    pub fn replace_candidate(&mut self, candidate: Option<AppSlot>) {
        self.candidate = candidate;
        self.trial_started = false;
    }

    pub fn read_from_path(path: &Path) -> std::io::Result<Self> {
        let contents = fs::read_to_string(path)?;

        Self::parse(&contents)
    }

    pub fn write_to_path(&self, path: &Path) -> std::io::Result<()> {
        let contents = self.to_text();

        Self::parse(&contents)?;

        write_atomically(path, &contents)
    }

    pub fn read() -> std::io::Result<Self> {
        Self::read_from_path(Path::new(BOOT_STATE_PATH))
    }

    pub fn write(&self) -> std::io::Result<()> {
        self.write_to_path(Path::new(BOOT_STATE_PATH))
    }
}

pub fn set_boot_mode(contents: &str, bootloader_requested: bool) -> std::io::Result<String> {
    let state = BootState::parse(contents)?;

    if state.bootloader_requested == bootloader_requested {
        return Ok(contents.to_owned());
    }

    let new_mode = if bootloader_requested {
        "mode=bootloader"
    } else {
        "mode=application"
    };

    let mut result = String::with_capacity(contents.len());

    for line in contents.split_inclusive('\n') {
        if line.starts_with("mode=") {
            result.push_str(new_mode);

            if line.ends_with("\r\n") {
                result.push_str("\r\n");
            } else if line.ends_with('\n') {
                result.push('\n');
            }
        } else {
            result.push_str(line);
        }
    }
    Ok(result)
}

pub fn write_atomically(path: &Path, contents: &str) -> std::io::Result<()> {
    write_with_directory_sync(path, contents, |parent| File::open(parent)?.sync_all())
}

fn write_with_directory_sync(
    path: &Path,
    contents: &str,
    mut sync_directory: impl FnMut(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let (temporary_path, mut file) = loop {
        let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);

        let temporary_path = parent.join(format!(
            ".boot_state.{}.{}.tmp",
            std::process::id(),
            counter,
        ));

        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_path)
        {
            Ok(file) => break (temporary_path, file),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                continue;
            }
            Err(error) => return Err(error),
        }
    };

    let result = (|| {
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        drop(file);

        fs::rename(&temporary_path, path)?;
        if let Err(first) = sync_directory(parent) {
            // Rename already succeeded. Recover a transient sync failure only
            // if the intended state is still visible and the retry succeeds.
            if !fs::read(path).is_ok_and(|actual| actual == contents.as_bytes())
                || sync_directory(parent).is_err()
            {
                return Err(Error::new(
                    first.kind(),
                    format!("boot state renamed; directory durability unconfirmed: {first}"),
                ));
            }
        }

        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temporary_path);
    }
    result
}

#[cfg(test)]
mod tests {
    #[test]
    fn directory_sync_failure_after_rename_reports_visible_state_and_retries() {
        let directory = create_test_directory();
        let path = directory.join("boot_state");
        for recover in [true, false] {
            fs::write(&path, "old").unwrap();
            let mut attempts = 0;
            let result = write_with_directory_sync(&path, "new", |_| {
                attempts += 1;
                assert_eq!(fs::read_to_string(&path).unwrap(), "new");
                if recover && attempts == 2 {
                    Ok(())
                } else {
                    Err(Error::other("injected sync failure"))
                }
            });
            assert_eq!(attempts, 2);
            if recover {
                result.unwrap();
            } else {
                assert!(result.unwrap_err().to_string().contains("renamed"));
            }
            assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
        }
        fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn trial_round_trip_mode_change_and_replacement() {
        let directory = create_test_directory();
        let path = directory.join("boot_state");
        let original = "active=V1\ncandidate=V2\nmode=application\nlast_update=rollback\nrollback_reason=trial_interrupted\ntrial_attempts=1\n";
        let mut state = BootState::parse(original).unwrap();
        assert!(state.trial_started);
        state.write_to_path(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(BootState::read_from_path(&path).unwrap(), state);
        state.bootloader_requested = true;
        assert_eq!(
            BootState::parse(&set_boot_mode(original, true).unwrap()).unwrap(),
            state
        );
        state.replace_candidate(Some(AppSlot::V2));
        assert!(!state.trial_started);
        assert_eq!(state.rollback_reason, RollbackReason::TrialInterrupted);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn rejects_invalid_and_inconsistent_trial_markers() {
        let base = "active=V1\ncandidate=V2\nmode=application\n";
        for field in [
            "trial_attempts=2",
            "trial_attempts=-1",
            "trial_attempts=",
            "trial_attempts=0\ntrial_attempts=1",
        ] {
            assert!(BootState::parse(&format!("{base}{field}\n")).is_err());
        }
        for candidate in ["V1", "none"] {
            assert!(BootState::parse(&format!(
                "active=V1\ncandidate={candidate}\nmode=application\ntrial_attempts=1\n"
            ))
            .is_err());
        }
        assert!(
            !BootState::parse(&format!("{base}trial_attempts=0\n"))
                .unwrap()
                .trial_started
        );
    }
    use super::*;

    fn create_test_directory() -> std::path::PathBuf {
        loop {
            let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);

            let path = std::env::temp_dir().join(format!(
                "flxc1000-boot-state-test-{}-{}",
                std::process::id(),
                counter,
            ));

            match fs::create_dir(&path) {
                Ok(()) => return path,
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                    continue;
                }
                Err(error) => panic!("Failed to create a test directory: {error}"),
            }
        }
    }

    #[test]
    fn test_app_slot_conversion() {
        assert_eq!(AppSlot::from_str("V1"), Some(AppSlot::V1));
        assert_eq!(AppSlot::from_str("V2"), Some(AppSlot::V2));
        assert_eq!(AppSlot::from_str("INVALID"), None);

        assert_eq!(AppSlot::V1.as_str(), "V1");
        assert_eq!(AppSlot::V2.as_str(), "V2");
    }

    #[test]
    fn test_other_slot() {
        assert_eq!(AppSlot::V1.other(), AppSlot::V2);
        assert_eq!(AppSlot::V2.other(), AppSlot::V1);
    }

    #[test]
    fn test_binary_paths() {
        assert_eq!(AppSlot::V1.binary_path(), "/app/flxc1000-app-v1");
        assert_eq!(AppSlot::V2.binary_path(), "/app/flxc1000-app-v2");
    }

    #[test]
    fn test_initial_boot_state() {
        let state = BootState::initial();

        assert_eq!(state.active, AppSlot::V1);
        assert_eq!(state.candidate, None);
        assert!(!state.bootloader_requested);
        assert_eq!(state.last_update, UpdateStatus::Unknown);
        assert_eq!(state.rollback_reason, RollbackReason::None);
    }

    #[test]
    fn test_parse_complete_boot_state() {
        let contents = "active=V2\ncandidate=V1\nmode=application\nlast_update=rollback\nrollback_reason=startup_failed\n";
        let state = BootState::parse(contents).unwrap();

        assert_eq!(state.active, AppSlot::V2);
        assert_eq!(state.candidate, Some(AppSlot::V1));
        assert!(!state.bootloader_requested);
        assert_eq!(state.last_update, UpdateStatus::Rollback);
        assert_eq!(state.rollback_reason, RollbackReason::StartupFailed);
    }

    #[test]
    fn test_parse_legacy_three_field_state() {
        let contents = "active=V1\ncandidate=none\nmode=application\n";
        let state = BootState::parse(contents).unwrap();

        assert_eq!(state.active, AppSlot::V1);
        assert_eq!(state.candidate, None);
        assert!(!state.bootloader_requested);
        assert_eq!(state.last_update, UpdateStatus::Unknown);
        assert_eq!(state.rollback_reason, RollbackReason::None);
    }

    #[test]
    fn test_parse_bootloader_request() {
        let contents = "active=V2\ncandidate=none\nmode=bootloader\n";
        let state = BootState::parse(contents).unwrap();

        assert_eq!(state.active, AppSlot::V2);
        assert_eq!(state.candidate, None);
        assert!(state.bootloader_requested);
    }

    #[test]
    fn test_parse_missing_required_fields() {
        for contents in [
            "",
            "candidate=none\nmode=application\n",
            "active=V1\nmode=application\n",
            "active=V1\ncandidate=none\n",
        ] {
            let error = BootState::parse(contents).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
        }
    }

    #[test]
    fn test_parse_invalid_field_values() {
        for contents in [
            "active=V3\ncandidate=none\nmode=application\n",
            "active=V1\ncandidate=V3\nmode=application\n",
            "active=V1\ncandidate=none\nmode=invalid\n",
            "active=V1\ncandidate=none\nmode=application\nlast_update=invalid\n",
            "active=V1\ncandidate=none\nmode=application\nrollback_reason=invalid\n",
        ] {
            let error = BootState::parse(contents).unwrap_err();

            assert_eq!(error.kind(), ErrorKind::InvalidData, "{contents:?}");
        }
    }

    #[test]
    fn test_parse_duplicate_fields() {
        for contents in [
            "active=V1\nactive=V2\ncandidate=none\nmode=application\n",
            "active=V1\ncandidate=none\ncandidate=V2\nmode=application\n",
            "active=V1\ncandidate=none\nmode=application\nmode=bootloader\n",
            "active=V1\ncandidate=none\nmode=application\nlast_update=success\nlast_update=rollback\n",
            "active=V1\ncandidate=none\nmode=application\nrollback_reason=none\nrollback_reason=startup_failed\n",
        ] {
            let error = BootState::parse(contents).unwrap_err();

            assert_eq!(error.kind(), ErrorKind::InvalidData, "{contents:?}");
        }
    }

    #[test]
    fn test_parse_candidate_matches_active() {
        for contents in [
            "active=V1\ncandidate=V1\nmode=application\n",
            "active=V2\ncandidate=V2\nmode=application\n",
        ] {
            let error = BootState::parse(contents).unwrap_err();

            assert_eq!(error.kind(), ErrorKind::InvalidData, "{contents:?}");
        }
    }

    #[test]
    fn test_parse_unknown_fields_and_crlf() {
        let contents =
            "note=mode=bootloader\r\nactive=V2\r\ncandidate=V1\r\nmode=application\r\nextra=keep";

        let state = BootState::parse(contents).unwrap();

        assert_eq!(state.active, AppSlot::V2);
        assert_eq!(state.candidate, Some(AppSlot::V1));
        assert!(!state.bootloader_requested);
    }

    #[test]
    fn test_serialize_initial_boot_state() {
        let state = BootState::initial();

        assert_eq!(state.to_text(), "active=V1\ncandidate=none\nmode=application\nlast_update=unknown\nrollback_reason=none\n");
    }

    #[test]
    fn test_serialize_complete_boot_state() {
        let state = BootState {
            active: AppSlot::V2,
            candidate: Some(AppSlot::V1),
            trial_started: false,
            bootloader_requested: true,
            last_update: UpdateStatus::Rollback,
            rollback_reason: RollbackReason::StartupFailed,
        };

        assert_eq!(
            state.to_text(),
            "active=V2\ncandidate=V1\nmode=bootloader\nlast_update=rollback\nrollback_reason=startup_failed\n"
        );
    }

    #[test]
    fn test_boot_state_round_trip() {
        let original = BootState {
            active: AppSlot::V2,
            candidate: Some(AppSlot::V1),
            trial_started: false,
            bootloader_requested: false,
            last_update: UpdateStatus::Rollback,
            rollback_reason: RollbackReason::MissingBinary,
        };

        let text = original.to_text();

        let restored = BootState::parse(&text).unwrap();

        assert_eq!(original, restored);
    }

    #[test]
    fn test_atomic_write_creates_file() {
        let directory = create_test_directory();
        let path = directory.join("boot_state");

        let contents = BootState::initial().to_text();

        write_atomically(&path, &contents).unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), contents);
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);

        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn test_atomic_write_replaces_existing_file() {
        let directory = create_test_directory();
        let path = directory.join("boot_state");

        let original = BootState {
            active: AppSlot::V2,
            candidate: Some(AppSlot::V1),
            trial_started: false,
            bootloader_requested: false,
            last_update: UpdateStatus::Rollback,
            rollback_reason: RollbackReason::StartupFailed,
        };

        let replacement = BootState::initial();

        write_atomically(&path, &original.to_text()).unwrap();
        write_atomically(&path, &replacement.to_text()).unwrap();

        let contents = fs::read_to_string(&path).unwrap();
        let restored = BootState::parse(&contents).unwrap();

        assert_eq!(restored, replacement);
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);

        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn test_atomic_write_missing_directory() {
        let directory = create_test_directory();
        let path = directory.join("missing").join("boot_state");

        let contents = BootState::initial().to_text();

        let error = write_atomically(&path, &contents).unwrap_err();

        assert_eq!(error.kind(), ErrorKind::NotFound);
        assert!(!path.exists());

        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn test_atomic_write_cleanup_on_rename_failure() {
        let directory = create_test_directory();
        let path = directory.join("boot_state");

        fs::create_dir(&path).unwrap();

        let contents = BootState::initial().to_text();

        assert!(write_atomically(&path, &contents).is_err());

        assert!(path.is_dir());
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);

        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn test_boot_state_persistent_round_trip() {
        let directory = create_test_directory();
        let path = directory.join("boot_state");

        let original = BootState {
            active: AppSlot::V2,
            candidate: Some(AppSlot::V1),
            trial_started: false,
            bootloader_requested: false,
            last_update: UpdateStatus::Rollback,
            rollback_reason: RollbackReason::StartupFailed,
        };

        original.write_to_path(&path).unwrap();

        let restored = BootState::read_from_path(&path).unwrap();

        assert_eq!(original, restored);

        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn test_write_rejects_invalid_boot_state() {
        let directory = create_test_directory();
        let path = directory.join("boot_state");

        let original = BootState::initial();

        original.write_to_path(&path).unwrap();

        let mut invalid = original.clone();
        invalid.candidate = Some(invalid.active);

        let error = invalid.write_to_path(&path).unwrap_err();

        assert_eq!(error.kind(), ErrorKind::InvalidData);

        let restored = BootState::read_from_path(&path).unwrap();

        assert_eq!(original, restored);

        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn test_read_rejects_malformed_boot_state() {
        let directory = create_test_directory();
        let path = directory.join("boot_state");

        fs::write(&path, "invalid boot state").unwrap();

        let error = BootState::read_from_path(&path).unwrap_err();

        assert_eq!(error.kind(), ErrorKind::InvalidData);

        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn test_read_missing_boot_state() {
        let directory = create_test_directory();
        let path = directory.join("boot_state");

        let error = BootState::read_from_path(&path).unwrap_err();

        assert_eq!(error.kind(), ErrorKind::NotFound);

        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn test_set_bootloader_mode() {
        let contents = "active=V1\ncandidate=none\nmode=application\n";

        let modified = set_boot_mode(contents, true).unwrap();

        assert_eq!(modified, "active=V1\ncandidate=none\nmode=bootloader\n");
    }

    #[test]
    fn test_set_application_mode() {
        let contents = "active=V2\ncandidate=none\nmode=bootloader\n";

        let modified = set_boot_mode(contents, false).unwrap();

        assert_eq!(modified, "active=V2\ncandidate=none\nmode=application\n");
    }

    #[test]
    fn test_set_boot_mode_preserves_fields() {
        let contents = "extra=keep\nactive=V2\nmode=application\ncandidate=V1\nlast_update=rollback\nrollback_reason=startup_failed\n";

        let modified = set_boot_mode(contents, true).unwrap();

        assert_eq!(
        modified,
        "extra=keep\nactive=V2\nmode=bootloader\ncandidate=V1\nlast_update=rollback\nrollback_reason=startup_failed\n"
    );
    }

    #[test]
    fn test_set_boot_mode_preserves_line_endings() {
        let contents = "active=V1\r\ncandidate=none\r\nmode=application\r\nextra=keep";

        let modified = set_boot_mode(contents, true).unwrap();

        assert_eq!(
            modified,
            "active=V1\r\ncandidate=none\r\nmode=bootloader\r\nextra=keep"
        );

        let contents = "active=V1\ncandidate=none\nmode=application";

        let modified = set_boot_mode(contents, true).unwrap();

        assert_eq!(modified, "active=V1\ncandidate=none\nmode=bootloader");
    }

    #[test]
    fn test_set_boot_mode_rejects_invalid_state() {
        for contents in [
            "",
            "active=V1\ncandidate=none\n",
            "active=V1\ncandidate=V1\nmode=application\n",
            "active=V1\ncandidate=none\nmode=application\nmode=bootloader\n",
        ] {
            let error = set_boot_mode(contents, true).unwrap_err();

            assert_eq!(error.kind(), ErrorKind::InvalidData);
        }
    }

    #[test]
    fn test_set_boot_mode_already_configured() {
        let contents = "active=V2\r\ncandidate=none\r\nmode=bootloader\r\nextra=keep";

        let modified = set_boot_mode(contents, true).unwrap();

        assert_eq!(modified, contents);
    }
}
