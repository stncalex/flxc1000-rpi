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

use std::ffi::CString;
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::process;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use ace_server::config::*;
use ace_server::handler::ServerHandler;
use ace_server::nrc::BuiltinNrc;
use ace_server::security_provider::{SecurityError, SecurityProvider};
use ace_server::server::UdsServer;
use ace_sim::clock::{Duration as AceDuration, Instant as AceInstant};
use ace_sim::io::{InboundFrame, NodeAddress};

use flxc1000_boot_state::{AppSlot, BootState, BOOT_STATE_PATH};

use flxc1000_doip::server::{configure_network, get_mac_address, DoipConfig, DoipServer};
use flxc1000_doip::DoipEvent;

const ECU_ADDRESS: u16 = 0x1000;
const VIN: &[u8; 17] = b"FLXC1000TEST00001";

mod rgb;

/// Boot variant identification: DID 0xF100 = 0xFF0000
const VARIANT_ID: [u8; 3] = [0xFF, 0x00, 0x00];

const RESET_NONE: u8 = 0;
const RESET_HARD: u8 = 1;
const RESET_SOFT: u8 = 3;

const APP_V1_DOWNLOAD: &str = "/app/flxc1000-app-v1.download";
const APP_V2_DOWNLOAD: &str = "/app/flxc1000-app-v2.download";

fn staged_download_path(slot: AppSlot) -> &'static str {
    match slot {
        AppSlot::V1 => APP_V1_DOWNLOAD,
        AppSlot::V2 => APP_V2_DOWNLOAD,
    }
}

fn parse_boot_state_for_update(contents: &str) -> Result<BootState, BuiltinNrc> {
    let state = BootState::parse(contents).map_err(|_| BuiltinNrc::GeneralProgrammingFailure)?;

    if state.bootloader_requested {
        return Err(BuiltinNrc::GeneralProgrammingFailure);
    }

    Ok(state)
}

fn write_boot_state_to_path(state: &BootState, path: &std::path::Path) -> std::io::Result<()> {
    state.write_to_path(path)
}

fn write_boot_state_atomically(state: &BootState) -> std::io::Result<()> {
    write_boot_state_to_path(state, std::path::Path::new(BOOT_STATE_PATH))
}

fn validate_download_size(expected_size: usize, received_size: usize) -> Result<(), BuiltinNrc> {
    if expected_size == 0 || received_size != expected_size {
        return Err(BuiltinNrc::GeneralProgrammingFailure);
    }
    Ok(())
}

#[derive(Debug)]
enum ChunkError {
    SizeExceeded,
    Write(std::io::Error),
}

fn write_transfer_chunk(
    file: &mut impl Write,
    received_size: &mut usize,
    expected_size: usize,
    data: &[u8],
) -> Result<(), ChunkError> {
    let new_size = received_size
        .checked_add(data.len())
        .filter(|&size| size <= expected_size)
        .ok_or(ChunkError::SizeExceeded)?;

    file.write_all(data).map_err(ChunkError::Write)?;
    *received_size = new_size;

    Ok(())
}

const MAX_DOWNLOAD_SIZE: usize = 64 * 1024 * 1024;
const MAX_BLOCK_LENGTH: u32 = 4095;

fn decode_download_size(address: &[u8], size: &[u8], dfi: u8) -> Result<usize, BuiltinNrc> {
    // Temporary workaround for the reversed ALFID nibbles in the pinned
    // ACE server (ACE #13). Equal widths are decoded correctly either way.
    if dfi != 0 || address.is_empty() || address.len() != size.len() {
        return Err(BuiltinNrc::RequestOutOfRange);
    }

    size.iter()
        .try_fold(0usize, |value, &byte| {
            value.checked_mul(256)?.checked_add(usize::from(byte))
        })
        .filter(|size| (1..=MAX_DOWNLOAD_SIZE).contains(size))
        .ok_or(BuiltinNrc::RequestOutOfRange)
}

fn app_partition_is_mounted(mountinfo: &str) -> bool {
    writable_partition_is_mounted(mountinfo, "/app", "/dev/mmcblk0p2")
}

fn writable_partition_is_mounted(mountinfo: &str, mount: &str, device: &str) -> bool {
    let mut found = false;
    for line in mountinfo.lines() {
        let Some((before, after)) = line.split_once(" - ") else {
            return false;
        };
        let mut fields = before.split_whitespace();
        let root = fields.nth(3);
        if fields.next() != Some(mount) {
            continue;
        }
        let mut details = after.split_whitespace();
        if found
            || root != Some("/")
            || !fields
                .next()
                .is_some_and(|options| options.split(',').any(|opt| opt == "rw"))
            || details.next() != Some("ext4")
            || details.next() != Some(device)
            || !details
                .next()
                .is_some_and(|options| options.split(',').any(|opt| opt == "rw"))
        {
            return false;
        }
        found = true;
    }
    found
}

fn check_update_mounts() -> Result<(), BuiltinNrc> {
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").map_err(|error| {
        tracing::error!(%error, "Failed to inspect mounts before download");
        BuiltinNrc::ConditionsNotCorrect
    })?;
    if !app_partition_is_mounted(&mountinfo) {
        tracing::warn!("Expected writable application partition is not mounted at /app");
        return Err(BuiltinNrc::ConditionsNotCorrect);
    }
    if !writable_partition_is_mounted(&mountinfo, "/data", "/dev/mmcblk0p3") {
        tracing::warn!("Expected writable state partition is not mounted at /data");
        return Err(BuiltinNrc::ConditionsNotCorrect);
    }
    Ok(())
}

fn check_download_capacity(expected_size: usize) -> Result<(), BuiltinNrc> {
    check_update_mounts()?;
    let stats = nix::sys::statvfs::statvfs("/app").map_err(|error| {
        tracing::error!(%error, "Failed to read application partition capacity");
        BuiltinNrc::ConditionsNotCorrect
    })?;
    // Use only currently available blocks; don't count on reclaiming any
    // space from a staging file or either application binary.
    validate_download_capacity(
        expected_size,
        u64::from(stats.blocks_available()),
        u64::from(stats.fragment_size()),
    )
}

/// If the active slot is unknown, bootstrap only completely vacant storage.
/// V1 is a vacant reservation, not a selection of an existing application.
fn state_for_download(
    path: &std::path::Path,
    app_directory: &std::path::Path,
) -> std::io::Result<BootState> {
    use std::fs;
    use std::io::{Error, ErrorKind};

    let present = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => true,
        Ok(_) => return Err(Error::other("boot state is not a regular file")),
        Err(error) if error.kind() == ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    let contents = if present { fs::read(path)? } else { Vec::new() };
    if let Ok(text) = std::str::from_utf8(&contents) {
        if let Ok(state) = BootState::parse(text) {
            if state.bootloader_requested {
                return Err(Error::other("bootloader request was not consumed"));
            }
            return Ok(state);
        }
    }
    for name in ["flxc1000-app-v1", "flxc1000-app-v2", "flxc1000-app"] {
        match fs::symlink_metadata(app_directory.join(name)) {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(_) => {
                return Err(Error::other(
                    "unknown active slot; repair boot state manually",
                ))
            }
        }
    }
    if !contents.is_empty() {
        let backup = path.with_file_name("boot_state.recovery-backup");
        match fs::hard_link(path, &backup) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                // Retry safely after an interrupted repair. Keep any unrelated backup.
                if !fs::symlink_metadata(&backup)?.is_file() || fs::read(&backup)? != contents {
                    return Err(Error::other(
                        "different boot state recovery backup already exists",
                    ));
                }
            }
            Err(error) => return Err(error),
        }
        File::open(backup)?.sync_all()?;
        File::open(
            path.parent()
                .ok_or_else(|| Error::other("missing state directory"))?,
        )?
        .sync_all()?;
    }
    let state = BootState::initial();
    state.write_to_path(path)?;
    Ok(state)
}

fn validate_download_capacity(
    expected_size: usize,
    available_blocks: u64,
    fragment_size: u64,
) -> Result<(), BuiltinNrc> {
    if expected_size as u128 > u128::from(available_blocks) * u128::from(fragment_size) {
        return Err(BuiltinNrc::RequestOutOfRange);
    }
    Ok(())
}

fn create_staged_download(path: &std::path::Path) -> std::io::Result<File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

struct StagingPath {
    path: std::path::PathBuf,
    identity: (u64, u64),
}

impl StagingPath {
    fn create(base: &str) -> std::io::Result<(File, Self)> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let path: std::path::PathBuf = format!(
                "{base}.{}.{}",
                process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            )
            .into();
            match create_staged_download(&path) {
                Ok(file) => {
                    let metadata = file.metadata()?;
                    return Ok((
                        file,
                        Self {
                            path,
                            identity: (metadata.dev(), metadata.ino()),
                        },
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }

    fn owns_path(&self) -> bool {
        std::fs::symlink_metadata(&self.path)
            .is_ok_and(|m| m.is_file() && (m.dev(), m.ino()) == self.identity)
    }
}

impl Drop for StagingPath {
    fn drop(&mut self) {
        if self.owns_path() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn clear_candidate(state: &mut BootState, path: &std::path::Path) -> std::io::Result<()> {
    let mut updated = state.clone();

    updated.replace_candidate(None);

    write_boot_state_to_path(&updated, path)?;

    *state = updated;

    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum BlockAction {
    Write,
    Duplicate,
}

fn validate_block_sequence(
    last_accepted: Option<u8>,
    incoming: u8,
) -> Result<BlockAction, BuiltinNrc> {
    let expected = match last_accepted {
        Some(last) => last.wrapping_add(1),
        None => 1,
    };

    if incoming == expected {
        Ok(BlockAction::Write)
    } else if last_accepted == Some(incoming) {
        Ok(BlockAction::Duplicate)
    } else {
        Err(BuiltinNrc::WrongBlockSequenceCounter)
    }
}

// ---------------------------------------------------------------------------
// Shared state between handler (owned by UdsServer) and the main loop
// ---------------------------------------------------------------------------

struct SharedState {
    pending_reset: AtomicU8,
    session_type: AtomicU8,
    update_active: AtomicBool,
}

// ---------------------------------------------------------------------------
// ServerHandler — application-level UDS hooks
// ---------------------------------------------------------------------------

#[derive(Default)]
struct TransferState {
    transfer_file: Option<File>,
    staging: Option<StagingPath>,
    expected_size: usize,
    received_size: usize,
    target_slot: Option<AppSlot>,
    last_block_sequence: Option<u8>,
    owner_connection_id: Option<u64>,
}

impl TransferState {
    fn reset(&mut self) {
        *self = Self::default(); // Replaces the entire transfer state with its default values.
    }
}

fn handle_session_transition(
    previous_session: u8,
    current_session: u8,
    transfer: &Mutex<TransferState>,
    shared: &SharedState,
) {
    if previous_session == 0x02 && current_session != 0x02 {
        let mut transfer = transfer.lock().unwrap();

        if transfer.transfer_file.is_some() {
            tracing::info!(
                previous_session,
                current_session,
                "Leaving programming session, aborting active download"
            );
            transfer.reset();

            shared.update_active.store(false, Ordering::Relaxed);
        }
    }
}

fn handle_disconnect(connection_id: u64, transfer: &Mutex<TransferState>, shared: &SharedState) {
    let mut transfer = transfer.lock().unwrap();

    if transfer.owner_connection_id == Some(connection_id) {
        transfer.reset();

        shared.update_active.store(false, Ordering::Relaxed);

        tracing::info!(connection_id, "Abandoned download aborted");
    }
}

#[cfg(test)]
fn transfer_owned_by_other(connection_id: u64, transfer: &Mutex<TransferState>) -> bool {
    let transfer = transfer.lock().unwrap();

    transfer
        .owner_connection_id
        .is_some_and(|owner| owner != connection_id)
}

struct BootHandler {
    shared: Arc<SharedState>,
    transfer: Arc<Mutex<TransferState>>,
}

fn boot_handler(shared: &Arc<SharedState>) -> (BootHandler, Arc<Mutex<TransferState>>) {
    let transfer = Arc::new(Mutex::new(TransferState::default()));
    let handler = BootHandler {
        shared: Arc::clone(shared),
        transfer: Arc::clone(&transfer),
    };
    (handler, transfer)
}

impl ServerHandler for BootHandler {
    type Error = BuiltinNrc;

    fn read_did(&self, did: u16, buf: &mut [u8]) -> Result<usize, BuiltinNrc> {
        match did {
            0xF100 => {
                buf[..3].copy_from_slice(&VARIANT_ID);
                Ok(3)
            }
            0xF186 => {
                buf[0] = self.shared.session_type.load(Ordering::Relaxed);
                Ok(1)
            }
            _ => Err(BuiltinNrc::RequestOutOfRange),
        }
    }

    fn write_did(&mut self, _did: u16, _data: &[u8]) -> Result<(), BuiltinNrc> {
        Err(BuiltinNrc::RequestOutOfRange)
    }

    fn ecu_reset(&mut self, reset_type: u8) -> Result<(), BuiltinNrc> {
        match reset_type {
            0x01 => {
                tracing::info!("ECUReset HardReset — will re-exec /init after response");
                self.shared
                    .pending_reset
                    .store(RESET_HARD, Ordering::SeqCst);
                Ok(())
            }
            0x03 => {
                tracing::info!("ECUReset SoftReset — will restart boot after response");
                self.shared
                    .pending_reset
                    .store(RESET_SOFT, Ordering::SeqCst);
                Ok(())
            }
            _ => Err(BuiltinNrc::SubFunctionNotSupported),
        }
    }

    fn request_download(
        &mut self,
        memory_address: &[u8],
        memory_size: &[u8],
        compression_method: u8,
        _encrypting_method: u8,
        buf: &mut [u8],
    ) -> Result<usize, BuiltinNrc> {
        tracing::info!("RequestDownload: preparing update file");

        if self.transfer.lock().unwrap().transfer_file.is_some() {
            return Err(BuiltinNrc::ConditionsNotCorrect);
        }

        // Pinned ACE passes the full DFI byte in the compression argument.
        let expected_size = decode_download_size(memory_address, memory_size, compression_method)?;
        check_download_capacity(expected_size)?;

        let boot_state = state_for_download(
            std::path::Path::new(BOOT_STATE_PATH),
            std::path::Path::new("/app"),
        )
        .map_err(|e| {
            tracing::error!(error = %e, "Cannot prepare boot state for download");
            BuiltinNrc::GeneralProgrammingFailure
        })?;

        let target_slot = boot_state.active.other();

        // Write to the temporary download file
        let target_path = staged_download_path(target_slot);

        tracing::info!(
            active = ?boot_state.active,
            target = ?target_slot,
            path = target_path,
            "RequestDownload: selected inactive application slot"
        );

        let (file, staging) = StagingPath::create(target_path).map_err(|e| {
            tracing::error!(
                error = %e,
                "Failed to create temporary download file"
            );

            BuiltinNrc::GeneralProgrammingFailure
        })?;

        let mut boot_state = boot_state;
        clear_candidate(&mut boot_state, std::path::Path::new(BOOT_STATE_PATH)).map_err(|e| {
            tracing::error!(error = %e, "Failed to clear previous candidate");
            BuiltinNrc::GeneralProgrammingFailure
        })?;

        {
            let mut transfer = self.transfer.lock().unwrap();

            transfer.transfer_file = Some(file);
            transfer.staging = Some(staging);
            transfer.target_slot = Some(target_slot);
            transfer.expected_size = expected_size;
            transfer.received_size = 0;

            // Start the update light show
            self.shared.update_active.store(true, Ordering::Relaxed);
        }

        // lengthFormatIdentifier: 0x40 (4 bytes for maxNumberOfBlockLength)
        // maxNumberOfBlockLength: 0x00000FFF (4095 bytes)
        buf[0] = 0x40;
        buf[1..5].copy_from_slice(&MAX_BLOCK_LENGTH.to_be_bytes());
        Ok(5)
    }

    fn transfer_data(
        &mut self,
        block_sequence_counter: u8,
        data: &[u8],
        _buf: &mut [u8],
    ) -> Result<usize, BuiltinNrc> {
        let mut transfer = self.transfer.lock().unwrap();

        // TransferData requires an active download.
        if transfer.transfer_file.is_none() {
            return Err(BuiltinNrc::RequestSequenceError);
        }

        if data.is_empty() || data.len() > MAX_BLOCK_LENGTH as usize - 2 {
            return Err(BuiltinNrc::IncorrectMessageLengthOrInvalidFormat);
        }

        match validate_block_sequence(transfer.last_block_sequence, block_sequence_counter)? {
            BlockAction::Duplicate => {
                tracing::info!(
                    block = block_sequence_counter,
                    "TransferData: duplicate block acknowledged"
                );

                // Do not write the same block twice.
                return Ok(0);
            }

            BlockAction::Write => {}
        }

        let transfer = &mut *transfer;

        let file = transfer
            .transfer_file
            .as_mut()
            .ok_or(BuiltinNrc::RequestSequenceError)?;

        match write_transfer_chunk(
            file,
            &mut transfer.received_size,
            transfer.expected_size,
            data,
        ) {
            Ok(()) => {}
            Err(ChunkError::SizeExceeded) => return Err(BuiltinNrc::GeneralProgrammingFailure),
            Err(ChunkError::Write(error)) => {
                tracing::error!(%error, "Failed to write update block; aborting download");
                transfer.reset();
                self.shared.update_active.store(false, Ordering::Relaxed);
                return Err(BuiltinNrc::GeneralProgrammingFailure);
            }
        }

        // Only advance the sequence after the write succeeds.
        transfer.last_block_sequence = Some(block_sequence_counter);

        tracing::info!(
            block = block_sequence_counter,
            bytes = data.len(),
            total = transfer.received_size,
            "TransferData: wrote block to update file"
        );

        Ok(0)
    }

    fn request_transfer_exit(
        &mut self,
        _parameter_record: &[u8],
        _buf: &mut [u8],
    ) -> Result<usize, BuiltinNrc> {
        // 1. Take ownership of the downloaded file and transfer metadata.
        let (file, staging, target_slot, expected_size, received_size) = {
            let mut transfer = self.transfer.lock().unwrap();

            if transfer.transfer_file.is_none()
                || validate_download_size(transfer.expected_size, transfer.received_size).is_err()
            {
                return Err(BuiltinNrc::RequestSequenceError);
            }
            let file = transfer
                .transfer_file
                .take()
                .ok_or(BuiltinNrc::RequestSequenceError)?;

            let target_slot = transfer.target_slot.take();
            let staging = transfer.staging.take();
            let expected_size = transfer.expected_size;
            let received_size = transfer.received_size;

            transfer.reset();

            // Stop the update animation, including if finalization fails.
            self.shared.update_active.store(false, Ordering::Relaxed);

            (file, staging, target_slot, expected_size, received_size)
        };

        // 2. Check the actual file length before the image can be published.
        let actual_size = file
            .metadata()
            .map_err(|error| {
                tracing::error!(%error, "Failed to inspect downloaded file");
                BuiltinNrc::GeneralProgrammingFailure
            })?
            .len();
        if actual_size != expected_size as u64 {
            tracing::error!(
                expected_size,
                actual_size,
                "Downloaded file has unexpected length"
            );
            return Err(BuiltinNrc::GeneralProgrammingFailure);
        }

        check_update_mounts()?;

        // 3. Sync the downloaded data to storage.
        file.sync_all().map_err(|e| {
            tracing::error!(
                error = %e,
                "Failed to sync update file"
            );

            BuiltinNrc::GeneralProgrammingFailure
        })?;

        // 4. Retrieve the inactive application slot.
        let target_slot = target_slot.ok_or(BuiltinNrc::RequestSequenceError)?;

        let staging = staging.ok_or(BuiltinNrc::GeneralProgrammingFailure)?;
        let target_path = target_slot.binary_path();

        // 5. Make the staged application executable.
        let permissions = std::fs::Permissions::from_mode(0o755);

        file.set_permissions(permissions).map_err(|e| {
            tracing::error!(
                error = %e,
                "Failed to set downloaded application permissions"
            );

            BuiltinNrc::GeneralProgrammingFailure
        })?;

        // 6. Sync the file again after changing permissions.
        file.sync_all().map_err(|e| {
            tracing::error!(
                error = %e,
                "Failed to sync staged executable"
            );

            BuiltinNrc::GeneralProgrammingFailure
        })?;

        // 7. Read and verify the current boot state before publishing.
        let boot_state_contents = std::fs::read_to_string(BOOT_STATE_PATH).map_err(|e| {
            tracing::error!(
                error = %e,
                "Failed to read boot state"
            );

            BuiltinNrc::GeneralProgrammingFailure
        })?;

        let mut boot_state = parse_boot_state_for_update(&boot_state_contents)?;

        // Never replace the currently active application.
        if boot_state.active == target_slot {
            tracing::error!("Target slot became active during download");

            return Err(BuiltinNrc::GeneralProgrammingFailure);
        }

        // 8. Finalize the binary in the inactive slot.
        if !staging.owns_path() || !file.metadata().is_ok_and(|m| m.nlink() == 1) {
            tracing::error!("Staged download path no longer identifies the private file");
            return Err(BuiltinNrc::GeneralProgrammingFailure);
        }
        std::fs::rename(&staging.path, target_path).map_err(|e| {
            tracing::error!(
                error = %e,
                "Failed to finalize application binary"
            );

            BuiltinNrc::GeneralProgrammingFailure
        })?;

        // 9. Persist the filesystem rename.
        File::open("/app")
            .and_then(|dir| dir.sync_all())
            .map_err(|e| {
                tracing::error!(
                    error = %e,
                    "Failed to sync application directory"
                );

                BuiltinNrc::GeneralProgrammingFailure
            })?;

        // 10. Mark the completed application as candidate.
        boot_state.replace_candidate(Some(target_slot));

        write_boot_state_atomically(&boot_state).map_err(|e| {
            tracing::error!(
                error = %e,
                "Failed to save candidate boot state"
            );

            BuiltinNrc::GeneralProgrammingFailure
        })?;

        tracing::info!(
            target = ?target_slot,
            expected = expected_size,
            received = received_size,
            "TransferExit: application finalized successfully"
        );

        Ok(0)
    }
}

// ---------------------------------------------------------------------------
// SecurityProvider — seed/key with XOR 0xDEADBEEF
// ---------------------------------------------------------------------------

struct BootSecurity;

impl SecurityProvider for BootSecurity {
    fn generate_seed(&mut self, _level: u8, buf: &mut [u8]) -> Result<usize, SecurityError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u32;
        let seed = now.wrapping_mul(2654435761); // Knuth multiplicative hash
        buf[..4].copy_from_slice(&seed.to_be_bytes());
        Ok(4)
    }

    fn validate_key(&self, _level: u8, seed: &[u8], key: &[u8]) -> Result<(), SecurityError> {
        if seed.len() < 4 || key.len() < 4 {
            return Err(SecurityError::InvalidKey);
        }
        let seed_u32 = u32::from_be_bytes([seed[0], seed[1], seed[2], seed[3]]);
        let expected = seed_u32 ^ 0xDEAD_BEEF;
        let actual = u32::from_be_bytes([key[0], key[1], key[2], key[3]]);
        if actual == expected {
            Ok(())
        } else {
            Err(SecurityError::InvalidKey)
        }
    }
}

// ---------------------------------------------------------------------------
// Build the ace-server configuration for the Boot variant
// ---------------------------------------------------------------------------

const MAX_FRAME: usize = 4096;
const MAX_OUTBOX: usize = 16;
const DIAGNOSTIC_TICK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);
type DiagnosticConfig = ServerConfig<8, 32, 64, 8>;
type DiagnosticServer<H, S> =
    UdsServer<MAX_FRAME, MAX_OUTBOX, 8, 32, 64, 8, 5_000, 50, 5_000, 10_000, 3, 16, 8, H, S>;

fn boot_server_config() -> DiagnosticConfig {
    ServerConfig::new(ECU_ADDRESS, 0xFFFF)
        // Sessions
        .with_session(SessionConfig::default_session())
        .with_session(SessionConfig::programming_session())
        .with_session(SessionConfig::extended_session())
        // Services: (SID, allowed sessions)
        .with_service(ServiceConfig::new(0x10, &[0x01, 0x02, 0x03])) // DiagnosticSessionControl
        .with_service(ServiceConfig::new(0x11, &[0x01, 0x02, 0x03])) // ECUReset
        .with_service(ServiceConfig::new(0x22, &[0x01, 0x02, 0x03])) // ReadDataByIdentifier
        .with_service(ServiceConfig::new(0x27, &[0x02, 0x03])) // SecurityAccess
        .with_service(ServiceConfig::secured(0x34, &[0x02], 0x03)) // RequestDownload (programming, sec 03)
        .with_service(ServiceConfig::secured(0x36, &[0x02], 0x03)) // TransferData
        .with_service(ServiceConfig::secured(0x37, &[0x02], 0x03)) // RequestTransferExit
        .with_service(ServiceConfig::new(0x3E, &[0x01, 0x02, 0x03])) // TesterPresent
        // DIDs
        .with_did(DidConfig::read_only(0xF100, &[0x01, 0x02, 0x03])) // variant ID
        .with_did(DidConfig::read_only(0xF186, &[0x01, 0x02, 0x03])) // session
        // Security levels
        .with_security_level(SecurityLevelConfig {
            level: 0x03,
            max_attempts: 3,
            lockout_duration: AceDuration::from_secs(10),
            seed_length: 4,
            key_length: 4,
        })
}

// ---------------------------------------------------------------------------
// Reset helpers
// ---------------------------------------------------------------------------

fn do_hard_reset() -> ! {
    tracing::info!("Performing real system reboot");

    match nix::sys::reboot::reboot(nix::sys::reboot::RebootMode::RB_AUTOBOOT) {
        Ok(infallible) => match infallible {},
        Err(e) => {
            tracing::error!("System reboot failed: {}", e);
            process::exit(1);
        }
    }
}

fn do_soft_reset() -> ! {
    let exe = std::env::current_exe().unwrap_or_else(|_| "/boot/flxc1000-boot".into());
    let c_path = CString::new(exe.to_string_lossy().as_ref()).expect("invalid path");
    let argv = [c_path.clone()];
    let env: Vec<CString> = vec![
        CString::new("PATH=/bin:/sbin").unwrap(),
        CString::new("HOME=/").unwrap(),
    ];
    match nix::unistd::execve(&c_path, &argv, &env) {
        Ok(infallible) => match infallible {},
        Err(e) => {
            tracing::error!("execve self failed: {}", e);
            process::exit(1);
        }
    }
}

// ---------------------------------------------------------------------------
// ace_sim::clock helpers — convert std::time to ace Instant
// ---------------------------------------------------------------------------

fn ace_now(boot: &std::time::Instant) -> AceInstant {
    AceInstant::from_micros(boot.elapsed().as_micros() as u64)
}

fn dispatch_request<S: SecurityProvider>(
    server: &mut DiagnosticServer<BootHandler, S>,
    owner: &mut Option<u64>,
    connection: u64,
    frame: &InboundFrame<'_>,
    now: AceInstant,
) -> Option<u8> {
    if server.session_type() == 1 {
        *owner = None;
    }
    let sid = frame.data.first().copied()?;
    // ACE #12: ServiceConfig::secured does not enforce security at this pin.
    // Leave wrong-session rejection to ACE.
    if matches!(sid, 0x34 | 0x36 | 0x37) && server.session_type() == 2 {
        if server.security_level() != 3 {
            return Some(0x33);
        }
        if *owner != Some(connection) {
            return Some(0x21);
        }
    }
    if owner.is_some_and(|id| id != connection) {
        return Some(0x21);
    }
    if sid == 0x34 && server.session_type() == 2 {
        if let Err(nrc) = validate_download_frame(frame.data) {
            return Some(nrc);
        }
    }
    if let Err(error) = server.handle(frame, now) {
        tracing::warn!(?error, "ACE failed to handle diagnostic request");
    }
    *owner = (server.session_type() != 1).then_some(connection);
    None
}

fn validate_download_frame(data: &[u8]) -> Result<(), u8> {
    let alfid = *data.get(2).ok_or(0x13u8)?;
    let address = usize::from(alfid & 0x0f);
    let size = usize::from(alfid >> 4);
    if data.len() != 3 + address + size {
        return Err(0x13);
    }
    if address == 0 || address != size {
        return Err(0x31);
    }
    Ok(())
}

fn revoke_disconnected_owner<S: SecurityProvider>(
    server: &mut DiagnosticServer<BootHandler, S>,
    owner: &mut Option<u64>,
    connection: u64,
    now: AceInstant,
) {
    if *owner == Some(connection) {
        // Clear session, unlock and pending seed without losing lockout counters.
        let ecu = NodeAddress(u32::from(ECU_ADDRESS));
        let frame = InboundFrame::new(ecu.clone(), ecu, &[0x10, 0x81]);
        if let Err(error) = server.handle(&frame, now) {
            tracing::error!(?error, "Failed to reset disconnected diagnostic owner");
        }
        let mut outbox = Default::default();
        let _ = server.drain_outbox(&mut outbox);
        if server.session_type() == 1 {
            *owner = None;
        }
    }
}

fn tick_diagnostics(server: &mut DiagnosticServer<BootHandler, BootSecurity>, now: AceInstant) {
    if let Err(error) = server.tick(now) {
        tracing::warn!(?error, "ACE diagnostic tick failed");
    }

    // No periodic services or deferred operations are enabled in boot. A tick frame
    // has no request channel and must not be assigned to the next matching address.
    let mut outbox = Default::default();
    match server.drain_outbox(&mut outbox) {
        Ok(0) => {}
        Ok(count) => tracing::warn!(count, "Discarding unbound ACE tick responses"),
        Err(error) => tracing::warn!(?error, "Failed to drain ACE tick responses"),
    }
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();

    tracing::info!(
        "flxc1000-boot starting (Boot variant, address 0x{:04X})",
        ECU_ADDRESS
    );

    // On cold boots there is no app to bring up the interface. Retry without
    // exiting PID 1 if enumeration or configuration temporarily fails.
    while let Err(error) = configure_network().await {
        tracing::error!(%error, "Bootloader network initialization failed; retrying");
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    let mac = get_mac_address();
    tracing::info!(
        "EID (MAC): {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        mac[0],
        mac[1],
        mac[2],
        mac[3],
        mac[4],
        mac[5]
    );

    let doip_config = DoipConfig::new(ECU_ADDRESS, VIN).with_eid(mac);
    let mut uds_rx = loop {
        match DoipServer::new(doip_config.clone()).run().await {
            Ok(receiver) => break receiver,
            Err(error) => {
                tracing::error!(%error, "Bootloader DoIP startup failed; retrying");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
    };

    let shared = Arc::new(SharedState {
        pending_reset: AtomicU8::new(RESET_NONE),
        session_type: AtomicU8::new(0x01),
        update_active: AtomicBool::new(false),
    });

    rgb::spawn_update_task(Arc::clone(&shared));

    let (handler, transfer) = boot_handler(&shared);

    let mut server = DiagnosticServer::new(
        boot_server_config(),
        handler,
        BootSecurity,
        NodeAddress(ECU_ADDRESS as u32),
    );

    let boot_time = std::time::Instant::now();

    let mut diagnostic_tick = tokio::time::interval(DIAGNOSTIC_TICK_INTERVAL);

    diagnostic_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    tracing::info!("Boot ECU ready, waiting for diagnostic requests");

    let mut diagnostic_owner = None;
    loop {
        let req = tokio::select! {
            event = uds_rx.recv() => {
                match event {
                    Some(DoipEvent::Request(req)) => req,

                    Some(DoipEvent::Disconnected { connection_id }) => {
                        tracing::info!(
                            connection_id,
                            "Diagnostic connection disconnected"
                        );

                        handle_disconnect(connection_id, &transfer, &shared);
                        revoke_disconnected_owner(&mut server, &mut diagnostic_owner, connection_id, ace_now(&boot_time));
                        shared.session_type.store(server.session_type(), Ordering::Relaxed);

                        continue;
                    }

                    None => break,
                }
            }
            _ = diagnostic_tick.tick() => {
                let now = ace_now(&boot_time);
                let previous_session = server.session_type();

                tick_diagnostics(&mut server, now);

                handle_session_transition(
                    previous_session,
                    server.session_type(),
                    &transfer,
                    &shared,
                );

                shared.session_type.store(
                    server.session_type(),
                    Ordering::Relaxed,
                );

                continue;
            }
        };

        tracing::debug!(
            src = format_args!("0x{:04X}", req.source_address),
            tgt = format_args!("0x{:04X}", req.target_address),
            data = format_args!("{:02X?}", &req.data),
            "UDS request"
        );

        let now = ace_now(&boot_time);
        let previous_session = server.session_type();

        tick_diagnostics(&mut server, now);

        handle_session_transition(previous_session, server.session_type(), &transfer, &shared);

        // Keep session_type in shared state up to date for DID 0xF186
        shared
            .session_type
            .store(server.session_type(), Ordering::Relaxed);

        let src = NodeAddress(u32::from(req.source_address));
        let frame = InboundFrame::new(
            src.clone(),
            NodeAddress(u32::from(req.target_address)),
            &req.data,
        );

        let previous_session = server.session_type();

        if let Some(nrc) = dispatch_request(
            &mut server,
            &mut diagnostic_owner,
            req.connection_id,
            &frame,
            now,
        ) {
            if let Err(error) = req.response_tx.send(vec![0x7f, req.data[0], nrc]).await {
                tracing::warn!(?error, "Failed to send UDS response");
            }
            continue;
        }

        handle_session_transition(previous_session, server.session_type(), &transfer, &shared);

        // Update session_type after handle (may have changed)
        shared
            .session_type
            .store(server.session_type(), Ordering::Relaxed);

        // Drain outbox → collect response for this tester
        let mut outbox = Default::default();
        if let Err(error) = server.drain_outbox(&mut outbox) {
            tracing::warn!(?error, "ACE failed to drain diagnostic responses");
        }

        let mut responses = outbox
            .into_iter()
            .filter(|(dst, _)| dst == &src)
            .map(|(_, data)| data)
            .peekable();

        if req.data.first() == Some(&0x34)
            && responses.peek().and_then(|data| data.first()) == Some(&0x74)
        {
            let mut transfer = transfer.lock().unwrap();

            if transfer.transfer_file.is_some() {
                transfer.owner_connection_id = Some(req.connection_id);

                tracing::info!(connection_id = req.connection_id, "Download owner assigned");
            }
        }

        for response in responses {
            tracing::debug!(data = format_args!("{:02X?}", &response), "UDS response");
            if let Err(error) = req.response_tx.send(response.to_vec()).await {
                tracing::warn!(?error, "Failed to send UDS response");
                break;
            }
        }
        drop(req.response_tx);

        // Check for pending reset AFTER response is sent
        let reset = shared.pending_reset.swap(RESET_NONE, Ordering::SeqCst);
        match reset {
            RESET_HARD => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                do_hard_reset();
            }
            RESET_SOFT => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                do_soft_reset();
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn production_dispatch_locks_flash_and_revokes_connection_authorization() {
        fn exchange(
            server: &mut DiagnosticServer<BootHandler, BootSecurity>,
            owner: &mut Option<u64>,
            connection: u64,
            data: &[u8],
            now: AceInstant,
        ) -> Vec<u8> {
            let frame =
                InboundFrame::new(NodeAddress(0xe80), NodeAddress(ECU_ADDRESS.into()), data);
            if let Some(nrc) = dispatch_request(server, owner, connection, &frame, now) {
                return vec![0x7f, data[0], nrc];
            }
            let mut outbox = Default::default();
            server.drain_outbox(&mut outbox).unwrap();
            assert_eq!(outbox.len(), 1);
            outbox[0].1.to_vec()
        }

        let directory = recovery_fixture("dispatch");
        let original = directory.join("confirmed");
        std::fs::write(&original, b"unchanged").unwrap();
        let (shared, transfer) = active_transfer_fixture();
        // A writable fixture catches accidental handler entry without touching /app.
        let (file, stage) =
            StagingPath::create(directory.join("staged").to_str().unwrap()).unwrap();
        let staged = stage.path.clone();
        {
            let mut transfer = transfer.lock().unwrap();
            transfer.transfer_file = Some(file);
            transfer.staging = Some(stage);
        }
        let handler = BootHandler {
            shared: Arc::clone(&shared),
            transfer: Arc::clone(&transfer),
        };
        let mut server = DiagnosticServer::new(
            boot_server_config(),
            handler,
            BootSecurity,
            NodeAddress(ECU_ADDRESS.into()),
        );
        let mut owner = None;
        let mut now = AceInstant::ZERO;
        let download = [0x34, 0, 0x22, 0, 0, 0, 100];
        assert_eq!(
            exchange(&mut server, &mut owner, 1, &download, now),
            [0x7f, 0x34, 0x7f]
        );
        assert_eq!(
            exchange(&mut server, &mut owner, 1, &[0x10, 2], now)[0],
            0x50
        );
        for request in [&download[..], &[0x36, 2, 0xba], &[0x37]] {
            assert_eq!(
                exchange(&mut server, &mut owner, 1, request, now),
                [0x7f, request[0], 0x33]
            );
        }
        assert_eq!(std::fs::metadata(&staged).unwrap().len(), 0);
        assert_eq!(std::fs::read(&original).unwrap(), b"unchanged");
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 2);
        let unlock = |server: &mut _, owner: &mut _, connection, now| {
            let seed = exchange(server, owner, connection, &[0x27, 3], now);
            let key =
                (u32::from_be_bytes(seed[2..].try_into().unwrap()) ^ 0xdead_beef).to_be_bytes();
            let request = [0x27, 4, key[0], key[1], key[2], key[3]];
            assert_eq!(
                exchange(server, owner, connection, &request, now),
                [0x67, 4]
            );
        };
        unlock(&mut server, &mut owner, 1, now);
        assert_eq!(
            exchange(&mut server, &mut owner, 1, &[0x36, 2, 0xba], now),
            [0x76, 2]
        );
        assert_eq!(std::fs::read(&staged).unwrap(), [0xba]);
        for request in [&download[..], &[0x10, 1], &[0x11, 1], &[0x27, 3]] {
            assert_eq!(
                exchange(&mut server, &mut owner, 2, request, now),
                [0x7f, request[0], 0x21]
            );
        }
        handle_disconnect(1, &transfer, &shared);
        revoke_disconnected_owner(&mut server, &mut owner, 1, now);
        assert!(!staged.exists());
        assert_eq!(
            (owner, server.session_type(), server.security_level()),
            (None, 1, 0)
        );
        assert_eq!(
            exchange(&mut server, &mut owner, 2, &[0x10, 2], now)[0],
            0x50
        );
        assert_eq!(
            exchange(&mut server, &mut owner, 2, &download, now),
            [0x7f, 0x34, 0x33]
        );
        unlock(&mut server, &mut owner, 2, now);
        assert_eq!(
            exchange(&mut server, &mut owner, 2, &[0x36, 1, 0], now),
            [0x7f, 0x36, 0x24]
        );
        assert_eq!(
            exchange(&mut server, &mut owner, 2, &[0x10, 1], now)[0],
            0x50
        );
        assert_eq!((owner, server.security_level()), (None, 0));
        assert_eq!(
            exchange(&mut server, &mut owner, 3, &[0x10, 2], now)[0],
            0x50
        );
        unlock(&mut server, &mut owner, 3, now);
        now = AceInstant::from_micros(6_000_000);
        tick_diagnostics(&mut server, now);
        assert_eq!(server.security_level(), 0);
        assert_eq!(
            exchange(&mut server, &mut owner, 4, &[0x10, 2], now)[0],
            0x50
        );
        assert_eq!(
            exchange(&mut server, &mut owner, 4, &download, now),
            [0x7f, 0x34, 0x33]
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn exclusive_staging_rejects_aliases_and_fifo_without_touching_confirmed_image() {
        use std::{fs, os::unix::fs::symlink};
        let directory = recovery_fixture("stage-alias");
        let active = directory.join("active");
        let bad = directory.join("download");
        fs::write(&active, b"confirmed").unwrap();
        symlink(&active, &bad).unwrap();
        assert!(create_staged_download(&bad).is_err());
        fs::remove_file(&bad).unwrap();
        fs::hard_link(&active, &bad).unwrap();
        assert!(create_staged_download(&bad).is_err());
        fs::remove_file(&bad).unwrap();
        nix::unistd::mkfifo(&bad, nix::sys::stat::Mode::S_IRUSR).unwrap();
        assert!(create_staged_download(&bad).is_err());

        let (mut file, staging) = StagingPath::create(bad.to_str().unwrap()).unwrap();
        file.write_all(b"some data").unwrap();
        let path = staging.path.clone();
        drop(TransferState {
            transfer_file: Some(file),
            staging: Some(staging),
            ..Default::default()
        });
        assert!(!path.exists());
        assert!(bad.exists());
        assert_eq!(fs::read(&active).unwrap(), b"confirmed");
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn request_download_frame_requires_exact_lengths_and_equal_widths() {
        assert_eq!(validate_download_frame(&[0x34, 0]), Err(0x13));
        assert_eq!(
            validate_download_frame(&[0x34, 0, 0x22, 0, 0, 0]),
            Err(0x13)
        );
        assert_eq!(
            validate_download_frame(&[0x34, 0, 0x22, 0, 0, 0, 1, 0]),
            Err(0x13)
        );
        assert_eq!(
            validate_download_frame(&[0x34, 0, 0x21, 0, 0, 1]),
            Err(0x31)
        );
        assert_eq!(
            validate_download_frame(&[0x34, 0, 0x22, 0x12, 0x34, 0, 1]),
            Ok(())
        );
        assert_eq!(
            validate_download_frame(&[0x34, 0, 0x44, 0, 0, 0, 0, 0, 0, 0, 1]),
            Ok(())
        );
    }

    fn recovery_fixture(name: &str) -> std::path::PathBuf {
        let directory =
            std::env::temp_dir().join(format!("flxc-wp5-{name}-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        directory
    }

    #[test]
    fn recovery_download_repairs_vacant_storage_and_archives_invalid_state() {
        let directory = recovery_fixture("vacant");
        let path = directory.join("boot_state");
        for contents in [None, Some(&b""[..]), Some(&b"invalid\xff"[..])] {
            if let Some(contents) = contents {
                std::fs::write(&path, contents).unwrap();
            }
            let state = state_for_download(&path, &directory).unwrap();
            assert_eq!(state.active.other(), AppSlot::V2);
            assert_eq!(BootState::read_from_path(&path).unwrap(), state);
        }
        assert_eq!(
            std::fs::read(directory.join("boot_state.recovery-backup")).unwrap(),
            b"invalid\xff"
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn recovery_refuses_unknown_occupied_slots_but_accepts_valid_state() {
        let directory = recovery_fixture("occupied");
        let path = directory.join("boot_state");
        std::fs::write(directory.join("flxc1000-app-v1"), b"v1").unwrap();
        std::fs::write(directory.join("flxc1000-app-v2"), b"v2").unwrap();
        std::fs::write(&path, b"invalid").unwrap();
        assert!(state_for_download(&path, &directory).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"invalid");
        let state = BootState::initial();
        state.write_to_path(&path).unwrap();
        assert_eq!(state_for_download(&path, &directory).unwrap(), state);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn recovery_fails_when_state_cannot_be_persisted_or_backed_up() {
        let directory = recovery_fixture("persistence");
        assert!(state_for_download(&directory.join("missing/boot_state"), &directory).is_err());
        let path = directory.join("boot_state");
        std::fs::write(&path, b"invalid").unwrap();
        std::fs::write(directory.join("boot_state.recovery-backup"), b"other").unwrap();
        assert!(state_for_download(&path, &directory).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"invalid");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn recovery_requires_expected_writable_state_mount() {
        for (root, source, options, expected) in [
            ("/", "/dev/mmcblk0p3", "rw", true),
            ("/other", "/dev/mmcblk0p3", "rw", false),
            ("/", "/dev/mmcblk0p3", "ro", false),
            ("/", "/dev/mmcblk0p2", "rw", false),
        ] {
            let entry = format!("36 25 179:3 {root} /data {options} - ext4 {source} {options}\n");
            assert_eq!(
                writable_partition_is_mounted(&entry, "/data", "/dev/mmcblk0p3"),
                expected
            );
        }
    }

    const TEST_TRANSFER_OWNER: u64 = 1;
    const TEST_OTHER_CONNECTION: u64 = 2;

    fn active_transfer_fixture() -> (Arc<SharedState>, Arc<Mutex<TransferState>>) {
        let shared = Arc::new(SharedState {
            pending_reset: AtomicU8::new(RESET_NONE),
            session_type: AtomicU8::new(0x02),
            update_active: AtomicBool::new(true),
        });

        let transfer = Arc::new(Mutex::new(TransferState {
            transfer_file: Some(File::open(std::env::current_exe().unwrap()).unwrap()),
            staging: None,
            expected_size: 100,
            received_size: 40,
            target_slot: Some(AppSlot::V2),
            last_block_sequence: Some(1),
            owner_connection_id: Some(TEST_TRANSFER_OWNER),
        }));

        (shared, transfer)
    }

    fn assert_transfer_reset(transfer: &Mutex<TransferState>) {
        let transfer = transfer.lock().unwrap();

        assert!(transfer.transfer_file.is_none());
        assert!(transfer.target_slot.is_none());
        assert_eq!(transfer.expected_size, 0);
        assert_eq!(transfer.received_size, 0);
        assert!(transfer.last_block_sequence.is_none());
        assert!(transfer.owner_connection_id.is_none());
    }

    #[test]
    fn production_handler_observes_loop_transfer_cleanup() {
        for disconnect in [true, false] {
            let (shared, fixture) = active_transfer_fixture();
            let (mut handler, transfer) = boot_handler(&shared);
            *handler.transfer.lock().unwrap() = std::mem::take(&mut *fixture.lock().unwrap());

            assert!(transfer_owned_by_other(TEST_OTHER_CONNECTION, &transfer));
            handle_disconnect(TEST_OTHER_CONNECTION, &transfer, &shared);
            // A duplicate block acknowledges without writing to the fixture file.
            assert_eq!(handler.transfer_data(1, &[0xAA], &mut []), Ok(0));

            if disconnect {
                handle_disconnect(TEST_TRANSFER_OWNER, &transfer, &shared);
            } else {
                handle_session_transition(0x02, 0x01, &transfer, &shared);
            }
            assert_transfer_reset(&transfer);
            assert_eq!(
                handler.transfer_data(1, &[0xAA], &mut []),
                Err(BuiltinNrc::RequestSequenceError)
            );
            assert!(!shared.update_active.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn production_tick_expires_shared_transfer_and_leaves_no_unbound_frames() {
        let (shared, fixture) = active_transfer_fixture();
        let (handler, transfer) = boot_handler(&shared);
        *handler.transfer.lock().unwrap() = std::mem::take(&mut *fixture.lock().unwrap());
        let ecu = NodeAddress(u32::from(ECU_ADDRESS));
        let mut server =
            DiagnosticServer::new(boot_server_config(), handler, BootSecurity, ecu.clone());
        let session = InboundFrame::new(NodeAddress(0x0E80), ecu, &[0x10, 0x02]);
        server.handle(&session, AceInstant::ZERO).unwrap();
        let previous_session = server.session_type();
        assert_eq!(previous_session, 0x02);

        // Leave the response unbound to exercise the tick's outbox isolation.
        tick_diagnostics(&mut server, AceInstant::from_micros(5_001_000));
        assert_eq!(server.session_type(), 0x01);
        handle_session_transition(previous_session, server.session_type(), &transfer, &shared);
        assert_transfer_reset(&transfer);
        assert!(!shared.update_active.load(Ordering::Relaxed));
        assert_eq!(server.drain_outbox(&mut Default::default()).unwrap(), 0);
    }

    #[test]
    fn download_parameters_are_checked_before_staging() {
        let address = [0; 4];
        assert_eq!(decode_download_size(&address, &[0, 0, 0, 42], 0), Ok(42));
        assert_eq!(decode_download_size(&[0x12, 0x34], &[0, 42], 0), Ok(42));
        assert_eq!(
            decode_download_size(&address, &[4, 0, 0, 0], 0),
            Ok(MAX_DOWNLOAD_SIZE)
        );

        for (address, size, dfi) in [
            (&address[..], &[0, 0, 0, 42][..], 0x01),
            (&address[..], &[0, 0, 0, 42][..], 0x10),
            (&address[..2], &[0, 0, 0, 42][..], 0),
            (&[][..], &[][..], 0),
            (&address[..], &[0; 4][..], 0),
            (&address[..], &[4, 0, 0, 1][..], 0),
            (&[0; 9][..], &[1, 0, 0, 0, 0, 0, 0, 0, 42][..], 0),
        ] {
            let (shared, transfer) = active_transfer_fixture();
            transfer.lock().unwrap().reset();
            shared.update_active.store(false, Ordering::Relaxed);
            let mut handler = BootHandler { shared, transfer };
            assert_eq!(
                handler.request_download(address, size, dfi, 0, &mut [0; 5]),
                Err(BuiltinNrc::RequestOutOfRange)
            );
            assert_transfer_reset(&handler.transfer);
        }
    }

    #[test]
    fn download_requires_expected_writable_partition_and_available_space() {
        let mount = "36 25 179:2 / /app rw,relatime - ext4 /dev/mmcblk0p2 rw\n";
        assert!(app_partition_is_mounted(mount));
        assert!(!app_partition_is_mounted(""));
        assert!(!app_partition_is_mounted(
            &mount.replace("mmcblk0p2", "mmcblk0p3")
        ));
        assert!(!app_partition_is_mounted(&mount.replace("rw", "ro")));
        assert!(!app_partition_is_mounted(&mount.repeat(2)));
        assert_eq!(validate_download_capacity(4096, 1, 4096), Ok(()));
        assert_eq!(
            validate_download_capacity(4097, 1, 4096),
            Err(BuiltinNrc::RequestOutOfRange)
        );
    }

    #[test]
    fn rejected_transfer_requests_preserve_active_download() {
        let (shared, transfer) = active_transfer_fixture();
        let mut handler = BootHandler { shared, transfer };
        assert_eq!(
            handler.request_download(&[0; 4], &[0, 0, 0, 1], 0, 0, &mut [0; 5]),
            Err(BuiltinNrc::ConditionsNotCorrect)
        );
        assert_eq!(
            handler.transfer_data(1, &[], &mut []),
            Err(BuiltinNrc::IncorrectMessageLengthOrInvalidFormat)
        );
        assert_eq!(
            handler.transfer_data(2, &[0; MAX_BLOCK_LENGTH as usize - 1], &mut []),
            Err(BuiltinNrc::IncorrectMessageLengthOrInvalidFormat)
        );
        assert_eq!(
            handler.transfer_data(2, &[0; 61], &mut []),
            Err(BuiltinNrc::GeneralProgrammingFailure)
        );
        assert_eq!(
            handler.request_transfer_exit(&[], &mut []),
            Err(BuiltinNrc::RequestSequenceError)
        );
        assert_eq!(handler.transfer_data(1, &[0], &mut []), Ok(0));

        let state = handler.transfer.lock().unwrap();
        assert!(state.transfer_file.is_some());
        assert_eq!(state.expected_size, 100);
        assert_eq!(state.received_size, 40);
        assert_eq!(state.last_block_sequence, Some(1));
        assert_eq!(state.owner_connection_id, Some(TEST_TRANSFER_OWNER));
        assert_eq!(state.target_slot, Some(AppSlot::V2));
        assert!(handler.shared.update_active.load(Ordering::Relaxed));
    }

    #[test]
    fn write_failure_aborts_download_and_prevents_exit() {
        // The fixture uses a read-only file, so a valid new block fails at write_all.
        let (shared, transfer) = active_transfer_fixture();
        let mut handler = BootHandler { shared, transfer };
        assert_eq!(
            handler.transfer_data(2, &[0; 60], &mut []),
            Err(BuiltinNrc::GeneralProgrammingFailure)
        );
        assert_transfer_reset(&handler.transfer);
        assert!(!handler.shared.update_active.load(Ordering::Relaxed));
        assert_eq!(
            handler.request_transfer_exit(&[], &mut []),
            Err(BuiltinNrc::RequestSequenceError)
        );
    }

    #[test]
    fn partial_write_does_not_count_as_received() {
        struct PartialWriter(Vec<u8>);
        impl Write for PartialWriter {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                if self.0.is_empty() {
                    self.0.push(data[0]);
                    Ok(1)
                } else {
                    Err(std::io::Error::other("injected write failure"))
                }
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut writer = PartialWriter(Vec::new());
        let mut received = 40;
        assert!(matches!(
            write_transfer_chunk(&mut writer, &mut received, 100, &[1, 2]),
            Err(ChunkError::Write(_))
        ));
        assert_eq!(writer.0, [1]);
        assert_eq!(received, 40);
    }

    #[test]
    fn exit_rejects_file_length_mismatch_even_when_counter_matches() {
        let (shared, transfer) = active_transfer_fixture();
        {
            let mut state = transfer.lock().unwrap();
            assert_ne!(
                state
                    .transfer_file
                    .as_ref()
                    .unwrap()
                    .metadata()
                    .unwrap()
                    .len(),
                100
            );
            state.received_size = state.expected_size;
        }
        let mut handler = BootHandler { shared, transfer };
        assert_eq!(
            handler.request_transfer_exit(&[], &mut []),
            Err(BuiltinNrc::GeneralProgrammingFailure)
        );
        assert_transfer_reset(&handler.transfer);
        assert!(!handler.shared.update_active.load(Ordering::Relaxed));
    }

    #[test]
    fn test_complete_download() {
        let expected_size = 1000;
        let received_size = 1000;

        let result = validate_download_size(expected_size, received_size);

        assert!(result.is_ok());
    }

    #[test]
    fn test_interrupted_download() {
        let expected_size = 1000;
        let received_size = 400;

        let result = validate_download_size(expected_size, received_size);

        assert!(result.is_err());
    }

    #[test]
    fn test_oversized_download() {
        let expected_size = 1000;
        let received_size = 1200;

        let result = validate_download_size(expected_size, received_size);

        assert!(result.is_err());
    }

    #[test]
    fn test_empty_download() {
        let expected_size = 0;
        let received_size = 0;

        let result = validate_download_size(expected_size, received_size);

        assert!(result.is_err());
    }

    #[test]
    fn test_real_file_transfer() {
        let path = std::env::temp_dir().join(format!("flxc-complete-{}.bin", std::process::id()));

        let mut file = File::create(&path).unwrap();

        let expected_size = 1000;
        let mut received_size = 0;

        // Simulate two UDS TransferData chunks
        let chunk1 = vec![0xAA; 500];
        let chunk2 = vec![0xBB; 500];

        write_transfer_chunk(&mut file, &mut received_size, expected_size, &chunk1).unwrap();

        write_transfer_chunk(&mut file, &mut received_size, expected_size, &chunk2).unwrap();

        file.sync_all().unwrap();
        drop(file);

        // Check the actual data stored on the disk
        let contents = std::fs::read(&path).unwrap();

        assert_eq!(contents.len(), 1000);
        assert_eq!(&contents[..500], chunk1.as_slice());
        assert_eq!(&contents[500..], chunk2.as_slice());
        assert_eq!(received_size, 1000);

        assert!(validate_download_size(expected_size, received_size).is_ok());

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn test_real_interrupted_transfer() {
        let path =
            std::env::temp_dir().join(format!("flxc-interrupted-{}.bin", std::process::id()));

        let mut file = File::create(&path).unwrap();

        let expected_size = 1000;
        let mut received_size = 0;

        // Only 40% of the application arrives
        let chunk = vec![0xAA; 400];

        write_transfer_chunk(&mut file, &mut received_size, expected_size, &chunk).unwrap();

        file.sync_all().unwrap();
        drop(file);

        // Verify all 400 bytes were stored
        let contents = std::fs::read(&path).unwrap();

        assert_eq!(contents.len(), 400);
        assert_eq!(contents, chunk);
        assert_eq!(received_size, 400);

        // Finalization must reject the incomplete download
        assert!(validate_download_size(expected_size, received_size).is_err());

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn test_download_paths_are_separated() {
        assert_ne!(staged_download_path(AppSlot::V1), AppSlot::V1.binary_path());

        assert_ne!(staged_download_path(AppSlot::V2), AppSlot::V2.binary_path());
    }

    #[test]
    fn test_v1_v2_download_paths() {
        assert_eq!(
            staged_download_path(AppSlot::V1),
            "/app/flxc1000-app-v1.download"
        );

        assert_eq!(
            staged_download_path(AppSlot::V2),
            "/app/flxc1000-app-v2.download"
        );
    }

    #[test]
    fn test_interrupted_download_restart() {
        use std::fs;

        let test_dir = std::env::temp_dir().join(format!("flxc-restart-{}", std::process::id()));

        fs::create_dir_all(&test_dir).unwrap();

        let final_path = test_dir.join("app-v2");
        let download_path = test_dir.join("app-v2.download");

        let original = vec![0x11; 1000];
        fs::write(&final_path, &original).unwrap();

        let expected_size = 1000;
        let mut received_size = 0;

        // First attempt: only 400 bytes arrive.
        let mut file = create_staged_download(&download_path).unwrap();

        write_transfer_chunk(
            &mut file,
            &mut received_size,
            expected_size,
            &vec![0xAA; 400],
        )
        .unwrap();

        drop(file);

        assert_eq!(fs::metadata(&download_path).unwrap().len(), 400);
        assert_eq!(fs::read(&final_path).unwrap(), original);
        assert!(create_staged_download(&download_path).is_err());
        fs::remove_file(&download_path).unwrap();

        // Second attempt: start again.
        let mut file = create_staged_download(&download_path).unwrap();
        received_size = 0;

        let new_binary = vec![0xBB; 1000];

        write_transfer_chunk(&mut file, &mut received_size, expected_size, &new_binary).unwrap();

        file.sync_all().unwrap();
        drop(file);

        assert_eq!(fs::read(&download_path).unwrap(), new_binary);
        assert!(validate_download_size(expected_size, received_size).is_ok());

        // The finalized executable is still unchanged.
        assert_eq!(fs::read(&final_path).unwrap(), original);

        fs::remove_dir_all(test_dir).unwrap();
    }

    #[test]
    fn test_interrupted_download_preserves_active_slot() {
        use std::fs;

        let test_dir = std::env::temp_dir().join(format!("flxc-state-test-{}", std::process::id()));

        fs::create_dir_all(&test_dir).unwrap();

        let state_path = test_dir.join("boot_state");

        // Start with V1 active and V2 selected as candidate
        let mut state = BootState {
            active: AppSlot::V2,
            candidate: Some(AppSlot::V1),
            trial_started: false,
            bootloader_requested: false,
            last_update: flxc1000_boot_state::UpdateStatus::Rollback,
            rollback_reason: flxc1000_boot_state::RollbackReason::StartupFailed,
        };

        write_boot_state_to_path(&state, &state_path).unwrap();

        // Simulate RequestDownload preparing for another V2 update
        clear_candidate(&mut state, &state_path).unwrap();

        // Read the persisted state as fresh process would.
        let contents = fs::read_to_string(&state_path).unwrap();
        let restored = BootState::parse(&contents).unwrap();

        assert_eq!(restored.active, AppSlot::V2);
        assert_eq!(restored.candidate, None);

        assert_eq!(
            restored.last_update,
            flxc1000_boot_state::UpdateStatus::Rollback
        );

        assert_eq!(
            restored.rollback_reason,
            flxc1000_boot_state::RollbackReason::StartupFailed
        );

        assert!(!restored.bootloader_requested);
        assert_eq!(state, restored);

        fs::remove_dir_all(test_dir).unwrap();
    }

    #[test]
    fn test_valid_boot_state_for_update() {
        let text = "active=V2\ncandidate=none\nmode=application\n";

        let state = parse_boot_state_for_update(text).unwrap();

        assert_eq!(state.active, AppSlot::V2);
        assert_eq!(state.candidate, None);
    }

    #[test]
    fn test_invalid_active_slot_rejected() {
        let text = "active=INVALID\ncandidate=none\nmode=application\n";

        assert!(parse_boot_state_for_update(text).is_err());
    }

    #[test]
    fn test_missing_active_slot_rejected() {
        let text = "candidate=V1\nmode=application\n";

        assert!(parse_boot_state_for_update(text).is_err());
    }

    #[test]
    fn test_duplicate_active_slot_rejected() {
        let text = "active=V1\nactive=V2\ncandidate=none\nmode=application\n";

        assert!(parse_boot_state_for_update(text).is_err());
    }

    #[test]
    fn test_first_block_must_be_one() {
        assert_eq!(
            validate_block_sequence(None, 1).unwrap(),
            BlockAction::Write
        );

        assert!(validate_block_sequence(None, 2).is_err());
    }

    #[test]
    fn test_blocks_in_order() {
        assert_eq!(
            validate_block_sequence(Some(1), 2).unwrap(),
            BlockAction::Write
        );
    }

    #[test]
    fn test_duplicate_block() {
        assert_eq!(
            validate_block_sequence(Some(2), 2).unwrap(),
            BlockAction::Duplicate
        );
    }

    #[test]
    fn test_out_of_order_block() {
        assert!(validate_block_sequence(Some(2), 4).is_err());
    }

    #[test]
    fn test_block_counter_wraparound() {
        assert_eq!(
            validate_block_sequence(Some(255), 0).unwrap(),
            BlockAction::Write
        );
    }

    #[test]
    fn download_handler_errors_are_sent_as_negative_responses() {
        struct TestSecurity;
        impl SecurityProvider for TestSecurity {
            fn generate_seed(&mut self, _: u8, buf: &mut [u8]) -> Result<usize, SecurityError> {
                buf[..4].copy_from_slice(&[1, 2, 3, 4]);
                Ok(4)
            }

            fn validate_key(&self, _: u8, _: &[u8], _: &[u8]) -> Result<(), SecurityError> {
                Ok(())
            }
        }

        let handler = BootHandler {
            shared: Arc::new(SharedState {
                pending_reset: AtomicU8::new(RESET_NONE),
                session_type: AtomicU8::new(0x01),
                update_active: AtomicBool::new(false),
            }),
            transfer: Arc::new(Mutex::new(TransferState::default())),
        };

        let ecu = NodeAddress(u32::from(ECU_ADDRESS));
        let tester = NodeAddress(0x0e80);
        let mut server =
            DiagnosticServer::new(boot_server_config(), handler, TestSecurity, ecu.clone());
        let mut exchange = |data: &[u8]| {
            let frame = InboundFrame::new(tester.clone(), ecu.clone(), data);
            server.handle(&frame, AceInstant::ZERO).unwrap();
            let mut outbox = Default::default();
            server.drain_outbox(&mut outbox).unwrap();
            assert_eq!(outbox.len(), 1);
            assert_eq!(outbox[0].0, tester);
            outbox[0].1.to_vec()
        };
        assert_eq!(exchange(&[0x10, 2])[0], 0x50);
        assert_eq!(exchange(&[0x27, 3])[0], 0x67);
        assert_eq!(exchange(&[0x27, 4, 0, 0, 0, 0])[0], 0x67);
        assert_eq!(exchange(&[0x34, 0, 0x11, 0, 0]), [0x7f, 0x34, 0x31]);
        assert_eq!(exchange(&[0x34, 1, 0x11, 0, 1]), [0x7f, 0x34, 0x31]);
        assert_eq!(exchange(&[0x34, 0, 0x21, 0, 0, 1]), [0x7f, 0x34, 0x31]);
        assert_eq!(exchange(&[0x36, 1, 0]), [0x7f, 0x36, 0x24]);
        assert_eq!(exchange(&[0x37]), [0x7f, 0x37, 0x24]);
    }

    #[test]
    fn programming_session_expires_after_innactivity() {
        let shared = Arc::new(SharedState {
            pending_reset: AtomicU8::new(RESET_NONE),
            session_type: AtomicU8::new(0x01),
            update_active: AtomicBool::new(false),
        });

        let handler = BootHandler {
            shared: Arc::clone(&shared),
            transfer: Arc::new(Mutex::new(TransferState::default())),
        };

        let ecu = NodeAddress(u32::from(ECU_ADDRESS));
        let tester = NodeAddress(0x0E80);

        let mut server =
            DiagnosticServer::new(boot_server_config(), handler, BootSecurity, ecu.clone());

        let frame = InboundFrame::new(tester, ecu, &[0x10, 0x02]);

        server.handle(&frame, AceInstant::ZERO).unwrap();

        assert_eq!(server.session_type(), 0x02);

        server.tick(AceInstant::from_micros(6_000_000)).unwrap();

        assert_eq!(server.session_type(), 0x01);
    }

    #[test]
    fn extended_session_expires_after_innactivity() {
        let shared = Arc::new(SharedState {
            pending_reset: AtomicU8::new(RESET_NONE),
            session_type: AtomicU8::new(0x01),
            update_active: AtomicBool::new(false),
        });

        let handler = BootHandler {
            shared: Arc::clone(&shared),
            transfer: Arc::new(Mutex::new(TransferState::default())),
        };

        let ecu = NodeAddress(u32::from(ECU_ADDRESS));
        let tester = NodeAddress(0x0E80);

        let mut server =
            DiagnosticServer::new(boot_server_config(), handler, BootSecurity, ecu.clone());

        let frame = InboundFrame::new(tester, ecu, &[0x10, 0x03]);

        server.handle(&frame, AceInstant::ZERO).unwrap();

        assert_eq!(server.session_type(), 0x03);

        server.tick(AceInstant::from_micros(6_000_000)).unwrap();

        assert_eq!(server.session_type(), 0x01);
    }

    #[test]
    fn session_remains_active_before_s3_expiration() {
        let shared = Arc::new(SharedState {
            pending_reset: AtomicU8::new(RESET_NONE),
            session_type: AtomicU8::new(0x01),
            update_active: AtomicBool::new(false),
        });

        let handler = BootHandler {
            shared: Arc::clone(&shared),
            transfer: Arc::new(Mutex::new(TransferState::default())),
        };

        let ecu = NodeAddress(u32::from(ECU_ADDRESS));
        let tester = NodeAddress(0x0E80);

        let mut server =
            DiagnosticServer::new(boot_server_config(), handler, BootSecurity, ecu.clone());

        let frame = InboundFrame::new(tester, ecu, &[0x10, 0x02]);

        server.handle(&frame, AceInstant::ZERO).unwrap();

        assert_eq!(server.session_type(), 0x02);

        server.tick(AceInstant::from_micros(4_000_000)).unwrap();

        assert_eq!(server.session_type(), 0x02);

        server.tick(AceInstant::from_micros(6_000_000)).unwrap();

        assert_eq!(server.session_type(), 0x01);
    }

    #[test]
    fn tester_present_refreshes_s3_timer() {
        let shared = Arc::new(SharedState {
            pending_reset: AtomicU8::new(RESET_NONE),
            session_type: AtomicU8::new(0x01),
            update_active: AtomicBool::new(false),
        });

        let handler = BootHandler {
            shared: Arc::clone(&shared),
            transfer: Arc::new(Mutex::new(TransferState::default())),
        };

        let ecu = NodeAddress(u32::from(ECU_ADDRESS));
        let tester = NodeAddress(0x0E80);

        let mut server =
            DiagnosticServer::new(boot_server_config(), handler, BootSecurity, ecu.clone());

        let frame = InboundFrame::new(tester.clone(), ecu.clone(), &[0x10, 0x02]);

        server.handle(&frame, AceInstant::ZERO).unwrap();

        assert_eq!(server.session_type(), 0x02);

        let tester_present = InboundFrame::new(tester, ecu, &[0x3E, 0x00]);

        server
            .handle(&tester_present, AceInstant::from_micros(4_000_000))
            .unwrap();

        server.tick(AceInstant::from_micros(6_000_000)).unwrap();

        assert_eq!(server.session_type(), 0x02);

        server.tick(AceInstant::from_micros(10_000_000)).unwrap();

        assert_eq!(server.session_type(), 0x01);
    }

    #[test]
    fn late_request_cannot_revive_expired_session() {
        let shared = Arc::new(SharedState {
            pending_reset: AtomicU8::new(RESET_NONE),
            session_type: AtomicU8::new(0x01),
            update_active: AtomicBool::new(false),
        });

        let handler = BootHandler {
            shared: Arc::clone(&shared),
            transfer: Arc::new(Mutex::new(TransferState::default())),
        };

        let ecu = NodeAddress(u32::from(ECU_ADDRESS));
        let tester = NodeAddress(0x0E80);

        let mut server =
            DiagnosticServer::new(boot_server_config(), handler, BootSecurity, ecu.clone());

        let frame = InboundFrame::new(tester.clone(), ecu.clone(), &[0x10, 0x02]);

        server.handle(&frame, AceInstant::ZERO).unwrap();

        assert_eq!(server.session_type(), 0x02);

        let now = AceInstant::from_micros(6_000_000);

        server.tick(now).unwrap();

        assert_eq!(server.session_type(), 0x01);

        let tester_present = InboundFrame::new(tester, ecu, &[0x3E, 0x00]);

        server.handle(&tester_present, now).unwrap();

        assert_eq!(server.session_type(), 0x01);
    }

    #[test]
    fn shared_session_state_reflects_expiration() {
        let shared = Arc::new(SharedState {
            pending_reset: AtomicU8::new(RESET_NONE),
            session_type: AtomicU8::new(0x01),
            update_active: AtomicBool::new(false),
        });

        let handler = BootHandler {
            shared: Arc::clone(&shared),
            transfer: Arc::new(Mutex::new(TransferState::default())),
        };

        let ecu = NodeAddress(u32::from(ECU_ADDRESS));
        let tester = NodeAddress(0x0E80);

        let mut server =
            DiagnosticServer::new(boot_server_config(), handler, BootSecurity, ecu.clone());

        let frame = InboundFrame::new(tester, ecu, &[0x10, 0x02]);

        server.handle(&frame, AceInstant::ZERO).unwrap();

        shared
            .session_type
            .store(server.session_type(), Ordering::Relaxed);

        assert_eq!(shared.session_type.load(Ordering::Relaxed), 0x02);

        server.tick(AceInstant::from_micros(6_000_000)).unwrap();

        shared
            .session_type
            .store(server.session_type(), Ordering::Relaxed);

        assert_eq!(server.session_type(), 0x01);

        assert_eq!(shared.session_type.load(Ordering::Relaxed), 0x01);
    }

    #[test]
    fn leaving_programming_sessions_aborts_download() {
        let (shared, transfer) = active_transfer_fixture();

        handle_session_transition(0x02, 0x01, &transfer, &shared);

        assert_transfer_reset(&transfer);

        assert!(!shared.update_active.load(Ordering::Relaxed));
    }

    #[test]
    fn s3_expiration_aborts_download() {
        let (shared, transfer) = active_transfer_fixture();

        let handler = BootHandler {
            shared: Arc::clone(&shared),
            transfer: Arc::clone(&transfer),
        };

        let ecu = NodeAddress(u32::from(ECU_ADDRESS));
        let tester = NodeAddress(0x0E80);

        let mut server =
            DiagnosticServer::new(boot_server_config(), handler, BootSecurity, ecu.clone());

        let frame = InboundFrame::new(tester, ecu, &[0x10, 0x02]);

        server.handle(&frame, AceInstant::ZERO).unwrap();

        assert_eq!(server.session_type(), 0x02);

        let previous_session = server.session_type();

        server.tick(AceInstant::from_micros(6_000_000)).unwrap();

        assert_eq!(server.session_type(), 0x01);

        handle_session_transition(previous_session, server.session_type(), &transfer, &shared);

        assert_transfer_reset(&transfer);

        assert!(!shared.update_active.load(Ordering::Relaxed));
    }

    #[test]
    fn owner_disconnect_aborts_download() {
        let (shared, transfer) = active_transfer_fixture();

        handle_disconnect(TEST_TRANSFER_OWNER, &transfer, &shared);

        assert_transfer_reset(&transfer);

        assert!(!shared.update_active.load(Ordering::Relaxed));
    }

    #[test]
    fn unrelated_disconnect_preserves_download() {
        let (shared, transfer) = active_transfer_fixture();

        handle_disconnect(TEST_OTHER_CONNECTION, &transfer, &shared);

        let transfer = transfer.lock().unwrap();

        assert!(transfer.transfer_file.is_some());

        assert_eq!(transfer.owner_connection_id, Some(TEST_TRANSFER_OWNER),);

        assert_eq!(transfer.expected_size, 100);
        assert_eq!(transfer.received_size, 40);
        assert_eq!(transfer.last_block_sequence, Some(1));

        assert!(shared.update_active.load(Ordering::Relaxed));
    }

    #[test]
    fn transfer_ownership_is_enforced() {
        let (shared, transfer) = active_transfer_fixture();

        assert!(!transfer_owned_by_other(TEST_TRANSFER_OWNER, &transfer,));

        assert!(transfer_owned_by_other(TEST_OTHER_CONNECTION, &transfer,));

        handle_disconnect(TEST_TRANSFER_OWNER, &transfer, &shared);

        assert!(!transfer_owned_by_other(TEST_OTHER_CONNECTION, &transfer,));
    }

    #[test]
    fn abandoned_transfer_cannot_be_resumed() {
        let (shared, transfer) = active_transfer_fixture();

        let mut handler = BootHandler {
            shared: Arc::clone(&shared),
            transfer: Arc::clone(&transfer),
        };

        handle_disconnect(TEST_TRANSFER_OWNER, &transfer, &shared);

        let mut response_buffer = [0u8; 16];

        let result = handler.transfer_data(2, &[0xAA, 0xBB], &mut response_buffer);

        assert!(matches!(result, Err(BuiltinNrc::RequestSequenceError),));

        let result = handler.request_transfer_exit(&[], &mut response_buffer);

        assert!(matches!(result, Err(BuiltinNrc::RequestSequenceError),));

        assert_transfer_reset(&transfer);
    }

    #[test]
    fn update_animation_stops_after_session_cleanup() {
        let (shared, transfer) = active_transfer_fixture();

        handle_session_transition(0x02, 0x02, &transfer, &shared);

        assert!(shared.update_active.load(Ordering::Relaxed));

        assert!(transfer.lock().unwrap().transfer_file.is_some());

        handle_session_transition(0x02, 0x03, &transfer, &shared);

        assert!(!shared.update_active.load(Ordering::Relaxed));

        assert_transfer_reset(&transfer);
    }

    #[tokio::test]
    async fn periodic_tick_expires_session_without_requests() {
        let shared = Arc::new(SharedState {
            pending_reset: AtomicU8::new(RESET_NONE),
            session_type: AtomicU8::new(0x01),
            update_active: AtomicBool::new(false),
        });

        let handler = BootHandler {
            shared: Arc::clone(&shared),
            transfer: Arc::new(Mutex::new(TransferState::default())),
        };

        let ecu = NodeAddress(u32::from(ECU_ADDRESS));
        let tester = NodeAddress(0x0E80);

        let mut server =
            DiagnosticServer::new(boot_server_config(), handler, BootSecurity, ecu.clone());

        let frame = InboundFrame::new(tester, ecu, &[0x10, 0x02]);

        server.handle(&frame, AceInstant::ZERO).unwrap();

        assert_eq!(server.session_type(), 0x02);

        let (_uds_tx, mut uds_rx) = tokio::sync::mpsc::channel::<u8>(1);

        let mut diagnostic_tick = tokio::time::interval(DIAGNOSTIC_TICK_INTERVAL);

        diagnostic_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut elapsed_us = 0u64;
        let mut tick_count = 0;

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                tokio::select! {
                    request = uds_rx.recv() => {
                        panic!(
                            "Unexpected diagnostic request: {:?}",
                            request
                        );
                    }

                    _ = diagnostic_tick.tick() => {
                        elapsed_us += 1_000_000;
                        tick_count += 1;

                        server.tick(
                            AceInstant::from_micros(elapsed_us)
                        ).unwrap();

                        shared.session_type.store(
                            server.session_type(),
                            Ordering::Relaxed,
                        );

                        if server.session_type() == 0x01 {
                            break;
                        }
                    }
                }
            }
        })
        .await
        .expect("Diagnostic session did not expire");

        assert_eq!(server.session_type(), 0x01);

        assert_eq!(shared.session_type.load(Ordering::Relaxed), 0x01);

        assert_eq!(tick_count, 6);
    }

    #[test]
    fn test_update_parser_preserves_diagnostics() {
        let contents = "active=V2\ncandidate=V1\nmode=application\nlast_update=rollback\nrollback_reason=startup_failed\n";

        let state = parse_boot_state_for_update(contents).unwrap();

        assert_eq!(state.active, AppSlot::V2);
        assert_eq!(state.candidate, Some(AppSlot::V1));

        assert_eq!(
            state.last_update,
            flxc1000_boot_state::UpdateStatus::Rollback
        );

        assert_eq!(
            state.rollback_reason,
            flxc1000_boot_state::RollbackReason::StartupFailed
        );
    }

    #[test]
    fn test_update_parser_rejects_pending_bootloader_request() {
        let contents = "active=V1\ncandidate=none\nmode=bootloader\n";

        assert!(matches!(
            parse_boot_state_for_update(contents),
            Err(BuiltinNrc::GeneralProgrammingFailure)
        ));
    }

    #[test]
    fn test_update_parser_rejects_invalid_diagnostics() {
        for contents in [
            "active=V1\ncandidate=none\nmode=application\nlast_update=invalid\n",
            "active=V1\ncandidate=none\nmode=application\nrollback_reason=invalid\n",
        ] {
            assert!(matches!(
                parse_boot_state_for_update(contents),
                Err(BuiltinNrc::GeneralProgrammingFailure)
            ));
        }
    }

    #[test]
    fn test_clear_candidate_preserves_state_on_write_failure() {
        let mut state = BootState {
            active: AppSlot::V2,
            candidate: Some(AppSlot::V1),
            trial_started: false,
            bootloader_requested: false,
            last_update: flxc1000_boot_state::UpdateStatus::Rollback,
            rollback_reason: flxc1000_boot_state::RollbackReason::MissingBinary,
        };

        let original = state.clone();

        let path = std::path::Path::new("/dev/null/boot_state");

        assert!(clear_candidate(&mut state, path).is_err());

        assert_eq!(state, original);
    }
}
