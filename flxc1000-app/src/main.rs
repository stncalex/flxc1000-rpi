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
use std::fs;
use std::process;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::sync::mpsc::{self, Sender};

use ace_server::config::*;
use ace_server::handler::ServerHandler;
use ace_server::nrc::BuiltinNrc;
use ace_server::security_provider::{SecurityError, SecurityProvider};
use ace_server::server::{UdsServer, MAX_FRAME, MAX_OUTBOX};
use ace_sim::clock::Instant as AceInstant;
use ace_sim::io::NodeAddress;

use flxc1000_doip::server::{get_mac_address, DoipConfig, DoipServer};
mod oled;

#[cfg(feature = "hw")]
mod rgb;

const ECU_ADDRESS: u16 = 0x1000;
const VIN: &[u8; 17] = b"FLXC1000TEST00001";

// App variant identification: DID 0xF100 = 0x000101
const VARIANT_ID: [u8; 3] = [0x00, 0x01, 0x01];

const BOOT_STATE_PATH: &str = "/data/boot_state";

const RESET_NONE: u8 = 0;
const RESET_HARD: u8 = 1;

/// Routine status codes (routineStatusRecord byte)
const ROUTINE_IDLE: u8 = 0x00;
const ROUTINE_RUNNING: u8 = 0x01;
const ROUTINE_COMPLETED: u8 = 0x02;
const ROUTINE_ABORTED: u8 = 0x03;

const ETHERNET_POLL_INTERVAL_MS: u64 = 250;
const MAIN_LED_COUNT: usize = 24;

// Hardcoded test DTCs
const DTC_CODE1: [u8; 3] = [0x01, 0xE2, 0x40]; // 0x01E240
const DTC_CODE2: [u8; 3] = [0x03, 0x94, 0x47]; // 0x039447

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Dtc {
    code: [u8; 3],
    status: u8,
}

struct SharedState {
    pending_reset: AtomicU8,
    session_type: AtomicU8,
    routine_status: AtomicU8,
    vin: Mutex<[u8; 17]>,
    dtcs: Mutex<Vec<Dtc>>,

    // Bits 0-23 represent the 24 RGB LEDs connected in series on GPIO18.
    rgb_led_mask: AtomicU32,
    led_pulse_requests: AtomicU64,
    ethernet_connected: AtomicBool,

    #[cfg(feature = "hw")]
    rgb_shutdown: AtomicBool,

    flux_capacitor_power: i32,
    last_error: Mutex<Option<String>>,
    oled_tx: Mutex<Option<Sender<oled::OledEvent>>>,
}

impl SharedState {
    fn set_last_error(&self, msg: impl Into<String>) {
        const MAX_ERROR_LENGTH: usize = 42;

        let message: String = msg.into().chars().take(MAX_ERROR_LENGTH).collect();

        // Store the error in the application's shared state.
        if let Ok(mut last_error) = self.last_error.lock() {
            *last_error = Some(message.clone());
        }

        // Notify the OLED without blocking diagnostic handling.
        if let Ok(sender) = self.oled_tx.lock() {
            if let Some(sender) = sender.as_ref() {
                match sender.try_send(oled::OledEvent::LastErrorChanged(message)) {
                    Ok(()) => {}

                    Err(mpsc::error::TrySendError::Full(_)) => {
                        // A queued event will trigger a refresh from the latest shared state.
                    }

                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        tracing::debug!("OLED event channel is closed");
                    }
                }
            }
        }
    }

    // Set or clear an individual bit in the RGB LED mask.
    fn set_led(&self, index: usize, high: bool) {
        if index >= MAIN_LED_COUNT {
            return;
        }

        let bit = 1u32 << index;

        if high {
            self.rgb_led_mask.fetch_or(bit, Ordering::SeqCst);
        } else {
            self.rgb_led_mask.fetch_and(!bit, Ordering::SeqCst);
        }
    }

    // Clear all bits in the RGB LED mask.
    fn all_leds_off(&self) {
        self.rgb_led_mask.store(0, Ordering::SeqCst);
    }

    fn led_cascade_test(&self) {
        self.all_leds_off();

        // Light 24 LEDs progressively at 50ms intervals to keep the SelfTest duration close to the original 1.5 sec.
        for i in 0..MAIN_LED_COUNT {
            if self.routine_status.load(Ordering::SeqCst) == ROUTINE_ABORTED {
                tracing::info!("SelfTest aborted during cascade");
                self.all_leds_off();
                return;
            }

            self.set_led(i, true);
            std::thread::sleep(Duration::from_millis(50));
        }

        // Hold all LEDs on for 500ms while checking for cancellation.
        for _ in 0..10 {
            if self.routine_status.load(Ordering::SeqCst) == ROUTINE_ABORTED {
                self.all_leds_off();
                tracing::info!("SelfTest aborted during final hold.");
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        self.all_leds_off();

        if self
            .routine_status
            .compare_exchange(
                ROUTINE_RUNNING,
                ROUTINE_COMPLETED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
        {
            tracing::info!("RGB SelfTest cascade completed");
        }
    }
}

// ---------------------------------------------------------------------------
// ServerHandler
// ---------------------------------------------------------------------------

struct AppHandler {
    shared: Arc<SharedState>,
    self_test_thread: Option<JoinHandle<()>>,
}

impl ServerHandler for AppHandler {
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
            0xF190 => {
                let vin = self.shared.vin.lock().unwrap();
                buf[..17].copy_from_slice(&*vin);
                Ok(17)
            }
            0xF200 => {
                // Read the Flux Capacitor power consumption.
                let bytes = self.shared.flux_capacitor_power.to_be_bytes();
                buf[..4].copy_from_slice(&bytes);

                // Request a visible LED pulse without delaying the UDS response.
                self.shared
                    .led_pulse_requests
                    .fetch_add(1, Ordering::Relaxed);

                Ok(4)
            }
            _ => Err(BuiltinNrc::RequestOutOfRange),
        }
    }

    fn write_did(&mut self, did: u16, data: &[u8]) -> Result<(), BuiltinNrc> {
        match did {
            0xF190 => {
                if data.len() != 17 {
                    return Err(BuiltinNrc::IncorrectMessageLengthOrInvalidFormat);
                }
                let mut vin = self.shared.vin.lock().unwrap();
                vin.copy_from_slice(data);
                tracing::info!("VIN updated to: {}", String::from_utf8_lossy(data));
                Ok(())
            }
            _ => Err(BuiltinNrc::RequestOutOfRange),
        }
    }

    fn ecu_reset(&mut self, reset_type: u8) -> Result<(), BuiltinNrc> {
        match reset_type {
            0x01 => {
                tracing::info!("ECUReset HardReset — switching to bootloader");
                if let Err(e) = fs::write(BOOT_STATE_PATH, "boot_requested\n") {
                    tracing::error!("Failed to write boot_state: {}", e);
                    return Err(BuiltinNrc::ConditionsNotCorrect);
                }
                self.shared
                    .pending_reset
                    .store(RESET_HARD, Ordering::SeqCst);
                Ok(())
            }
            _ => Err(BuiltinNrc::SubFunctionNotSupported),
        }
    }

    fn routine_control(
        &mut self,
        routine_id: u16,
        sub_function: u8,
        _data: &[u8],
        buf: &mut [u8],
    ) -> Result<usize, BuiltinNrc> {
        match (sub_function, routine_id) {
            // Start (0x01) — spawn LED cascade on a background thread
            (0x01, 0x1001) => {
                let status = self.shared.routine_status.load(Ordering::SeqCst);

                if status == ROUTINE_RUNNING {
                    return Err(BuiltinNrc::RequestSequenceError);
                }

                // Prevent overlapping SelfTest workers.
                if let Some(thread) = &self.self_test_thread {
                    if !thread.is_finished() {
                        return Err(BuiltinNrc::RequestSequenceError);
                    }
                }

                self.shared
                    .routine_status
                    .compare_exchange(status, ROUTINE_RUNNING, Ordering::SeqCst, Ordering::SeqCst)
                    .map_err(|_| BuiltinNrc::RequestSequenceError)?;

                tracing::info!("RoutineControl SelfTest Start - 24-LED cascade on GPIO18");

                let shared = Arc::clone(&self.shared);

                self.self_test_thread = Some(std::thread::spawn(move || {
                    shared.led_cascade_test();
                }));

                buf[0] = ROUTINE_RUNNING;
                Ok(1)
            }
            // Stop (0x02) — abort running routine
            (0x02, 0x1001) => {
                self.shared
                    .routine_status
                    .compare_exchange(
                        ROUTINE_RUNNING,
                        ROUTINE_ABORTED,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    )
                    .map_err(|_| BuiltinNrc::RequestSequenceError)?;

                tracing::info!("RoutineControl SelfTest Stop - aborting");

                buf[0] = ROUTINE_ABORTED;
                Ok(1)
            }
            // RequestResults (0x03) — return current status
            (0x03, 0x1001) => {
                let status = self.shared.routine_status.load(Ordering::SeqCst);
                tracing::debug!(
                    "RoutineControl SelfTest RequestResults — status={:#04x}",
                    status
                );
                buf[0] = status;
                Ok(1)
            }
            _ => Err(BuiltinNrc::RequestOutOfRange),
        }
    }
}

// ---------------------------------------------------------------------------
// SecurityProvider — App variant has no security access
// ---------------------------------------------------------------------------

struct AppSecurity;

impl SecurityProvider for AppSecurity {
    fn generate_seed(&mut self, _level: u8, _buf: &mut [u8]) -> Result<usize, SecurityError> {
        Err(SecurityError::InvalidKey)
    }
    fn validate_key(&self, _level: u8, _seed: &[u8], _key: &[u8]) -> Result<(), SecurityError> {
        Err(SecurityError::InvalidKey)
    }
}

// ---------------------------------------------------------------------------
// DTC services (0x14, 0x19) — handled outside ace-server
// ---------------------------------------------------------------------------

fn handle_clear_dtc(data: &[u8], shared: &SharedState) -> Vec<u8> {
    if data.len() < 4 {
        return vec![0x7F, 0x14, 0x13]; // NRC incorrectMessageLength
    }
    let group = u32::from_be_bytes([0x00, data[1], data[2], data[3]]);
    tracing::info!(
        group = format_args!("0x{:06X}", group),
        "ClearDiagnosticInformation"
    );
    shared.dtcs.lock().unwrap().clear();
    vec![0x54] // positive response SID
}

fn handle_read_dtc(data: &[u8], shared: &SharedState) -> Vec<u8> {
    if data.len() < 2 {
        return vec![0x7F, 0x19, 0x13];
    }
    let report_type = data[1];
    match report_type {
        0x02 => {
            // reportDTCByStatusMask
            if data.len() < 3 {
                return vec![0x7F, 0x19, 0x13];
            }
            let status_mask = data[2];
            let dtcs = shared.dtcs.lock().unwrap();
            let mut resp = vec![0x59, report_type, 0xFF]; // positive response SID + report type + availability mask
            for dtc in dtcs.iter() {
                if dtc.status & status_mask != 0 {
                    resp.extend_from_slice(&dtc.code);
                    resp.push(dtc.status);
                }
            }
            resp
        }
        _ => vec![0x7F, 0x19, 0x12], // NRC subFunctionNotSupported
    }
}

// ---------------------------------------------------------------------------
// Server config
// ---------------------------------------------------------------------------

fn app_server_config() -> ServerConfig {
    ServerConfig::new(ECU_ADDRESS, 0xFFFF)
        // Sessions
        .with_session(SessionConfig::default_session())
        .with_session(SessionConfig::extended_session())
        // Services
        .with_service(ServiceConfig::new(0x10, &[0x01, 0x03])) // DiagnosticSessionControl
        .with_service(ServiceConfig::new(0x11, &[0x01, 0x03])) // ECUReset
        .with_service(ServiceConfig::new(0x22, &[0x01, 0x03])) // ReadDataByIdentifier
        .with_service(ServiceConfig::new(0x2E, &[0x03])) // WriteDataByIdentifier (extended only)
        .with_service(ServiceConfig::new(0x31, &[0x03])) // RoutineControl (extended only)
        .with_service(ServiceConfig::new(0x3E, &[0x01, 0x03])) // TesterPresent
        // DIDs
        .with_did(DidConfig::read_only(0xF100, &[0x01, 0x03])) // variant ID
        .with_did(DidConfig::read_only(0xF186, &[0x01, 0x03])) // session
        .with_did(DidConfig::read_write(0xF190, &[0x01, 0x03], &[0x03])) // VIN (write in extended)
        .with_did(DidConfig::read_only(0xF200, &[0x01, 0x03])) // FluxCapacitorPowerConsumption
}

// ---------------------------------------------------------------------------
// Reset helper
// ---------------------------------------------------------------------------

#[cfg(feature = "hw")]
async fn shutdown_hardware(
    shared: &SharedState,
    rgb_thread: &JoinHandle<()>,
    oled_thread: &JoinHandle<()>,
) {
    // Request RGB shutdown.
    shared.rgb_shutdown.store(true, Ordering::SeqCst);

    // Drop the OLED sender to close the event channel.
    if let Ok(mut sender) = shared.oled_tx.lock() {
        sender.take();
    }

    // Allow both workers up to approximately one second to clean up.
    for _ in 0..100 {
        if rgb_thread.is_finished() && oled_thread.is_finished() {
            return;
        }

        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    if !rgb_thread.is_finished() {
        tracing::warn!("Timed out waiting for RGB shutdown");
    }

    if !oled_thread.is_finished() {
        tracing::warn!("Timed out waiting for OLED shutdown");
    }
}

async fn poweroff_if_init() {
    // Regular processes can exit normally.
    if std::process::id() != 1 {
        return;
    }

    tracing::info!("Running as PID 1, powering off the system");

    // Flush pending filesystem writes before powering off.
    unsafe {
        nix::libc::sync();
    }

    let result = unsafe { nix::libc::reboot(nix::libc::RB_POWER_OFF) };

    if result == -1 {
        tracing::error!(
            "System poweroff failed: {}",
            std::io::Error::last_os_error()
        );
    }

    // PID 1 must not exit, even if poweroff fails.
    std::future::pending::<()>().await;
}

fn do_hard_reset() -> ! {
    let c_path = CString::new("/init").expect("invalid path");
    let argv = [c_path.clone()];
    let env: Vec<CString> = vec![
        CString::new("PATH=/bin:/sbin").unwrap(),
        CString::new("HOME=/").unwrap(),
    ];
    match nix::unistd::execve(&c_path, &argv, &env) {
        Ok(infallible) => match infallible {},
        Err(e) => {
            tracing::error!("execve /init failed: {}", e);
            process::exit(1);
        }
    }
}

// ---------------------------------------------------------------------------
// ace_sim::clock helper
// ---------------------------------------------------------------------------

fn ace_now(boot: &std::time::Instant) -> AceInstant {
    AceInstant::from_micros(boot.elapsed().as_micros() as u64)
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() {
    // To enable persistent logging (pull SD card and read /data/debug.log), set
    // LOG_TO_FILE to true. Disabled by default to reduce flash wear.
    const LOG_TO_FILE: bool = false;

    if LOG_TO_FILE {
        if let Ok(f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("/data/debug.log")
        {
            tracing_subscriber::fmt()
                .with_target(false)
                .with_writer(Mutex::new(f))
                .init();
        } else {
            tracing_subscriber::fmt()
                .with_target(false)
                .with_writer(std::io::stderr)
                .init();
        }
    } else {
        tracing_subscriber::fmt()
            .with_target(false)
            .with_writer(std::io::stderr)
            .init();
    }

    tracing::info!(
        "flxc1000-app starting (App variant, address 0x{:04X})",
        ECU_ADDRESS
    );

    // Bring up networking via /etc/network/interfaces (static link-local, carrier-independent)
    let eth_interface = configure_network().await;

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

    // Initialize the DoIP server.
    let doip_config = DoipConfig::new(ECU_ADDRESS, VIN).with_eid(mac);
    let doip = DoipServer::new(doip_config);
    let mut uds_rx = doip.run().await.expect("Failed to start DoIP server");

    // Initialize SharedState.
    let shared = Arc::new(SharedState {
        pending_reset: AtomicU8::new(RESET_NONE),
        session_type: AtomicU8::new(0x01),
        routine_status: AtomicU8::new(ROUTINE_IDLE),
        ethernet_connected: AtomicBool::new(ethernet_connected(&eth_interface)),

        #[cfg(feature = "hw")]
        rgb_shutdown: AtomicBool::new(false),

        vin: Mutex::new(*VIN),
        dtcs: Mutex::new(vec![
            Dtc {
                code: DTC_CODE1,
                status: 0x2F,
            },
            Dtc {
                code: DTC_CODE2,
                status: 0x24,
            },
        ]),

        rgb_led_mask: AtomicU32::new(0),
        led_pulse_requests: AtomicU64::new(0),
        flux_capacitor_power: 1210, // 1.21 GW
        last_error: Mutex::new(None),
        oled_tx: Mutex::new(None),
    });

    // Initialize the application handler.
    let handler = AppHandler {
        shared: Arc::clone(&shared),
        self_test_thread: None,
    };

    // Initialize the UDS server.
    let mut server = UdsServer::new(
        app_server_config(),
        handler,
        AppSecurity,
        NodeAddress(ECU_ADDRESS as u32),
    );

    // Initialize the OLED worker
    #[cfg(feature = "hw")]
    let oled_thread = {
        let (oled_tx, oled_rx) = mpsc::channel::<oled::OledEvent>(16);

        // Make the sender available to application handlers.
        *shared.oled_tx.lock().unwrap() = Some(oled_tx);

        // Start the OLED thread with its event receiver.
        oled::spawn_status_task(Arc::clone(&shared), oled_rx)
    };

    // Monitor Ethernet connectivity independently of the hardware threads.
    tokio::spawn(monitor_ethernet(Arc::clone(&shared), eth_interface));

    // Start the RGB status and animation worker.
    #[cfg(feature = "hw")]
    let rgb_thread = rgb::spawn_status_task(Arc::clone(&shared));

    // Initialize the application clock.
    let boot_time = std::time::Instant::now();
    tracing::info!("App ECU ready, waiting for diagnostic requests");

    // Register the SIGTERM handler.
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("Failed to register SIGTERM handler");

    loop {
        let req = tokio::select! {
            _ = sigterm.recv() => {
                tracing::info!("SIGTERM received, shutting down");
                break;
            }
            request = uds_rx.recv() => {
                match request {
                    Some(req) => req,
                    None => break,
                }
            }
        };

        // Log the received request.
        tracing::debug!(
            src = format_args!("0x{:04X}", req.source_address),
            tgt = format_args!("0x{:04X}", req.target_address),
            data = format_args!("{:02X?}", &req.data),
            "UDS request"
        );

        // Update the diagnostic clock and session.
        let now = ace_now(&boot_time);
        shared
            .session_type
            .store(server.session_type(), Ordering::Relaxed);

        let response = if !req.data.is_empty() {
            match req.data[0] {
                // DTC services not handled by ace-server — pre-filter
                0x14 => handle_clear_dtc(&req.data, &shared),
                0x19 => handle_read_dtc(&req.data, &shared),
                _ => {
                    let src = NodeAddress(req.source_address as u32);
                    let _ = server.handle(&src, &req.data, now);
                    let _ = server.tick(now);
                    shared
                        .session_type
                        .store(server.session_type(), Ordering::Relaxed);

                    let mut outbox: heapless::Vec<
                        (NodeAddress, heapless::Vec<u8, MAX_FRAME>),
                        MAX_OUTBOX,
                    > = heapless::Vec::new();
                    server.drain_outbox(&mut outbox);

                    outbox
                        .into_iter()
                        .find(|(dst, _)| dst == &src)
                        .map(|(_, data)| data.to_vec())
                        .unwrap_or_default()
                }
            }
        } else {
            vec![0x7F, 0x00, 0x13]
        };

        // Log the generated response.
        tracing::debug!(data = format_args!("{:02X?}", &response), "UDS response");

        // Report negative diagnostic responses on the OLED.
        if let [0x7F, sid, nrc, ..] = response.as_slice() {
            if *nrc != 0x78 {
                shared.set_last_error(format!("UDS SID {:02X} NRC {:02X}", sid, nrc));
            }
        }

        // Send the response.
        if let Err(e) = req.response_tx.send(response).await {
            shared.set_last_error(format!("UDS response: {e}"));
            tracing::error!("Failed to send UDS response: {}", e);
        }

        // Check for pending reset AFTER response is sent
        let reset = shared.pending_reset.swap(RESET_NONE, Ordering::SeqCst);
        if reset == RESET_HARD {
            tokio::time::sleep(Duration::from_millis(50)).await;

            #[cfg(feature = "hw")]
            shutdown_hardware(&shared, &rgb_thread, &oled_thread).await;

            do_hard_reset();
        }
    }
    #[cfg(feature = "hw")]
    shutdown_hardware(&shared, &rgb_thread, &oled_thread).await;
    poweroff_if_init().await;
}

async fn configure_network() -> String {
    // Wait for USB-Ethernet to enumerate (RPi3 B+ LAN7515 takes a few seconds)
    let iface = wait_for_eth_interface().await;

    // Equivalent to busybox ifup with /etc/network/interfaces "auto eth0 / static":
    //   ip link set <iface> up
    //   ip addr add <addr>/<mask> dev <iface>
    // The interface comes up immediately, carrier-independent.
    let steps: &[&[&str]] = &[
        &["link", "set", &iface, "up"],
        &["addr", "add", "169.254.16.1/16", "dev", &iface],
    ];

    for args in steps {
        match tokio::process::Command::new("ip")
            .args(*args)
            .output()
            .await
        {
            Ok(output) if !output.status.success() => {
                tracing::warn!(
                    "ip {:?}: {}",
                    args,
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            Err(e) => tracing::error!("ip {:?}: {}", args, e),
            _ => {}
        }
    }

    tracing::info!("Network configured: 169.254.16.1/16 on {}", iface);

    iface
}

// Wait up to 10 s for a non-loopback network interface in /sys/class/net.
async fn wait_for_eth_interface() -> String {
    for attempt in 0..20 {
        if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name != "lo" {
                    tracing::info!("Found network interface: {} (attempt {})", name, attempt);
                    return name;
                }
            }
        }
        if attempt == 0 {
            tracing::info!("Waiting for network interface to appear...");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    tracing::warn!("No network interface found after 10s, defaulting to eth0");
    "eth0".to_string()
}

// Check the carrier status of the selected network interface.
fn ethernet_connected(iface: &str) -> bool {
    let path = format!("/sys/class/net/{iface}/carrier");

    std::fs::read_to_string(path)
        .map(|value| value.trim() == "1")
        .unwrap_or(false)
}

async fn monitor_ethernet(shared: Arc<SharedState>, iface: String) {
    loop {
        let connected = ethernet_connected(&iface);

        let previous = shared.ethernet_connected.swap(connected, Ordering::Relaxed);

        if previous != connected {
            tracing::info!("Ethernet link changed: {}", connected);

            if let Ok(sender) = shared.oled_tx.lock() {
                if let Some(sender) = sender.as_ref() {
                    match sender.try_send(oled::OledEvent::EthernetChanged(connected)) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            // A queued event will trigger a refresh.
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            tracing::debug!("OLED event channel is closed");
                        }
                    }
                }
            }
        }

        tokio::time::sleep(Duration::from_millis(ETHERNET_POLL_INTERVAL_MS)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn test_handler() -> AppHandler {
        AppHandler {
            shared: Arc::new(SharedState {
                pending_reset: AtomicU8::new(RESET_NONE),
                session_type: AtomicU8::new(0x01),
                routine_status: AtomicU8::new(ROUTINE_IDLE),
                ethernet_connected: AtomicBool::new(false),
                vin: Mutex::new(*VIN),
                dtcs: Mutex::new(vec![]),
                rgb_led_mask: AtomicU32::new(0),
                led_pulse_requests: AtomicU64::new(0),
                flux_capacitor_power: 1210,
                last_error: Mutex::new(None),
                oled_tx: Mutex::new(None),

                #[cfg(feature = "hw")]
                rgb_shutdown: AtomicBool::new(false),
            }),
            self_test_thread: None,
        }
    }

    #[test]
    fn self_test_start_sets_running_immediately() {
        let mut handler = test_handler();
        let mut buf = [0u8; 8];

        let result = handler.routine_control(0x1001, 0x01, &[], &mut buf);

        assert_eq!(result.unwrap(), 1);
        assert_eq!(buf[0], ROUTINE_RUNNING);

        handler
            .routine_control(0x1001, 0x03, &[], &mut buf)
            .unwrap();

        assert_eq!(buf[0], ROUTINE_RUNNING);

        let result = handler.routine_control(0x1001, 0x01, &[], &mut buf);

        assert!(matches!(result, Err(BuiltinNrc::RequestSequenceError)));

        handler
            .routine_control(0x1001, 0x02, &[], &mut buf)
            .unwrap();

        handler.self_test_thread.take().unwrap().join().unwrap();
    }

    #[test]
    fn self_test_immediate_stop_and_restart() {
        let mut handler = test_handler();
        let mut buf = [0u8; 8];

        // Start the SelfTest.
        handler
            .routine_control(0x1001, 0x01, &[], &mut buf)
            .unwrap();

        // Stop immediately.
        let result = handler.routine_control(0x1001, 0x02, &[], &mut buf);

        assert_eq!(result.unwrap(), 1);
        assert_eq!(buf[0], ROUTINE_ABORTED);

        // Wait for the worker to finish.
        handler.self_test_thread.take().unwrap().join().unwrap();

        // Verify that ABORTED was not overwritten.
        handler
            .routine_control(0x1001, 0x03, &[], &mut buf)
            .unwrap();

        assert_eq!(buf[0], ROUTINE_ABORTED);

        // Verify that the LED mask was cleared.
        assert_eq!(handler.shared.rgb_led_mask.load(Ordering::SeqCst), 0);

        // Start another SelfTest.
        let result = handler.routine_control(0x1001, 0x01, &[], &mut buf);

        assert_eq!(result.unwrap(), 1);
        assert_eq!(buf[0], ROUTINE_RUNNING);

        // Clean up the second worker.
        handler
            .routine_control(0x1001, 0x02, &[], &mut buf)
            .unwrap();

        handler.self_test_thread.take().unwrap().join().unwrap();
    }

    #[test]
    fn self_test_stop_during_final_hold() {
        let mut handler = test_handler();
        let mut buf = [0u8; 8];

        handler
            .routine_control(0x1001, 0x01, &[], &mut buf)
            .unwrap();

        // Wait until all 24 LEDs are enabled.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);

        while handler.shared.rgb_led_mask.load(Ordering::SeqCst) != 0x00FF_FFFF {
            assert!(
                std::time::Instant::now() < deadline,
                "SelfTest did not reach the final LED state"
            );

            std::thread::sleep(Duration::from_millis(10));
        }

        // Allow the worker to enter the final hold.
        std::thread::sleep(Duration::from_millis(100));

        // Stop the SelfTest during the hold.
        handler
            .routine_control(0x1001, 0x02, &[], &mut buf)
            .unwrap();

        assert_eq!(buf[0], ROUTINE_ABORTED);

        handler.self_test_thread.take().unwrap().join().unwrap();

        // Verify that completion did not overwrite ABORTED.
        handler
            .routine_control(0x1001, 0x03, &[], &mut buf)
            .unwrap();

        assert_eq!(buf[0], ROUTINE_ABORTED);

        assert_eq!(handler.shared.rgb_led_mask.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn poweroff_returns_for_normal_process() {
        assert_ne!(std::process::id(), 1);

        let result = tokio::time::timeout(Duration::from_secs(1), poweroff_if_init()).await;

        assert!(result.is_ok(), "Normal processes must be allowed to exit");
    }
}
