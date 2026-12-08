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

use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::mpsc;

use crate::connection::{self, DoipEvent};
use crate::header::{DoipHeader, PayloadType};
use crate::message::VehicleAnnouncement;

/// DoIP server configuration
#[derive(Debug, Clone)]
pub struct DoipConfig {
    pub ecu_address: u16,
    pub vin: [u8; 17],
    pub eid: [u8; 6],
    pub gid: [u8; 6],
}

impl DoipConfig {
    pub fn new(ecu_address: u16, vin: &[u8; 17]) -> Self {
        Self {
            ecu_address,
            vin: *vin,
            eid: [0x00; 6],
            gid: [0x00; 6],
        }
    }

    pub fn with_eid(mut self, eid: [u8; 6]) -> Self {
        self.eid = eid;
        self
    }
}

/// DoIP server — listens on UDP 13400 (vehicle identification) and TCP 13400 (diagnostic)
pub struct DoipServer {
    config: DoipConfig,
}

impl DoipServer {
    pub fn new(config: DoipConfig) -> Self {
        Self { config }
    }

    /// Run the DoIP server. Returns a channel receiver for incoming UDS requests.
    /// Each UDS request contains a response channel to send the reply back.
    pub async fn run(self) -> Result<mpsc::Receiver<DoipEvent>, Box<dyn std::error::Error>> {
        self.run_at("0.0.0.0:13400").await
    }

    async fn run_at(
        self,
        address: &str,
    ) -> Result<mpsc::Receiver<DoipEvent>, Box<dyn std::error::Error>> {
        let socket = UdpSocket::bind(address).await?;
        socket.set_broadcast(true)?;
        let listener = TcpListener::bind(address).await?;
        tracing::info!(address, "DoIP TCP and UDP sockets bound");
        let (uds_tx, uds_rx) = mpsc::channel::<DoipEvent>(32);

        let config = self.config.clone();
        tokio::spawn(async move {
            if let Err(e) = run_udp_server(&config, socket).await {
                tracing::error!("UDP server error: {}", e);
            }
        });

        let config = self.config.clone();
        tokio::spawn(async move {
            if let Err(e) = run_tcp_server(&config, uds_tx, listener).await {
                tracing::error!("TCP server error: {}", e);
            }
        });

        Ok(uds_rx)
    }
}

async fn run_udp_server(
    config: &DoipConfig,
    socket: UdpSocket,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut buf = [0u8; 1024];

    loop {
        let (n, peer) = socket.recv_from(&mut buf).await?;

        if n < DoipHeader::SIZE {
            continue;
        }

        let header = match DoipHeader::parse(&buf[..n]) {
            Some(h) => h,
            None => continue,
        };

        match PayloadType::from_u16(header.payload_type) {
            Some(PayloadType::VehicleIdentificationRequest)
            | Some(PayloadType::VehicleIdentificationRequestEid)
            | Some(PayloadType::VehicleIdentificationRequestVin) => {
                tracing::info!(?peer, "Vehicle identification request received");

                let vam = VehicleAnnouncement {
                    vin: config.vin,
                    logical_address: config.ecu_address,
                    eid: config.eid,
                    gid: config.gid,
                    further_action: 0x00,
                    sync_status: 0x00,
                };

                if let Err(e) = socket.send_to(&vam.encode(), peer).await {
                    tracing::error!("Failed to send VAM: {}", e);
                }
            }
            _ => {
                tracing::debug!(
                    ?peer,
                    payload_type = header.payload_type,
                    "Ignoring UDP message"
                );
            }
        }
    }
}

#[cfg(test)]
mod startup_tests {
    use super::*;

    fn server() -> DoipServer {
        DoipServer::new(DoipConfig::new(0x1000, b"FLXC1000TEST00001"))
    }

    #[tokio::test]
    async fn startup_returns_udp_bind_error() {
        let occupied = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        assert!(server()
            .run_at(&occupied.local_addr().unwrap().to_string())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn startup_returns_tcp_bind_error_without_leaking_udp_socket() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = occupied.local_addr().unwrap();
        assert!(server().run_at(&addr.to_string()).await.is_err());
        UdpSocket::bind(addr).await.unwrap();
    }
}

async fn run_tcp_server(
    config: &DoipConfig,
    uds_tx: mpsc::Sender<DoipEvent>,
    listener: TcpListener,
) -> Result<(), Box<dyn std::error::Error>> {
    loop {
        let (stream, peer) = listener.accept().await?;
        tracing::info!(?peer, "TCP connection accepted");

        let ecu_address = config.ecu_address;
        let tx = uds_tx.clone();

        tokio::spawn(async move {
            connection::handle_connection(stream, ecu_address, tx).await;
        });
    }
}

/// Configure the static link-local address used by both ECU variants. Do not
/// wait for carrier; the diagnostics cable may be plugged in after startup.
pub async fn configure_network() -> std::io::Result<()> {
    use std::io::Error;
    use std::time::Duration;
    use tokio::process::Command;

    const ADDRESS: &str = "169.254.16.1/16";
    let mut iface = None;
    for _ in 0..20 {
        iface = std::fs::read_dir("/sys/class/net")
            .ok()
            .and_then(|entries| {
                entries.flatten().find_map(|entry| {
                    let name = entry.file_name().into_string().ok()?;
                    (name != "lo").then_some(name)
                })
            });
        if iface.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let iface = iface.as_deref().unwrap_or("eth0");
    let link = Command::new("ip")
        .args(["link", "set", iface, "up"])
        .output()
        .await?;
    if !link.status.success() {
        return Err(Error::other(format!(
            "ip link set {iface} up: {}",
            String::from_utf8_lossy(&link.stderr)
        )));
    }
    let addr = Command::new("ip")
        .args(["addr", "add", ADDRESS, "dev", iface])
        .output()
        .await?;
    if !addr.status.success() {
        // A previous app or bootloader may already have set this address.
        let existing = Command::new("ip")
            .args(["addr", "show", "dev", iface])
            .output()
            .await?;
        if !existing.status.success()
            || !String::from_utf8_lossy(&existing.stdout)
                .lines()
                .any(|line| {
                    let mut fields = line.split_whitespace();
                    fields.next() == Some("inet") && fields.next() == Some(ADDRESS)
                })
        {
            return Err(Error::other(format!(
                "ip addr add {ADDRESS} dev {iface}: {}",
                String::from_utf8_lossy(&addr.stderr)
            )));
        }
    }
    tracing::info!(iface, ADDRESS, "Network configured");
    Ok(())
}

/// Try to read the MAC address of the first non-loopback interface for EID.
/// Falls back to zeros on failure.
pub fn get_mac_address() -> [u8; 6] {
    // On Linux, read /sys/class/net/<iface>/address
    if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == "lo" {
                continue;
            }
            let path = format!("/sys/class/net/{}/address", name);
            if let Ok(addr_str) = std::fs::read_to_string(&path) {
                let addr_str = addr_str.trim();
                let parts: Vec<&str> = addr_str.split(':').collect();
                if parts.len() == 6 {
                    let mut mac = [0u8; 6];
                    for (i, part) in parts.iter().enumerate() {
                        if let Ok(b) = u8::from_str_radix(part, 16) {
                            mac[i] = b;
                        }
                    }
                    if mac != [0u8; 6] {
                        return mac;
                    }
                }
            }
        }
    }
    [0u8; 6]
}
