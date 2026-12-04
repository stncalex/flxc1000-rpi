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

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::header::{DoipHeader, PayloadType};
use crate::message::*;

const INACTIVITY_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_PAYLOAD_SIZE: u32 = 64 * 1024; // 64 KiB max payload

static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(1);

/// A request from the DoIP layer to the UDS layer
#[derive(Debug)]
pub struct UdsRequest {
    pub connection_id: u64,
    pub source_address: u16,
    pub target_address: u16,
    pub data: Vec<u8>,
    pub response_tx: mpsc::Sender<Vec<u8>>,
}

#[derive(Debug)]
pub enum DoipEvent {
    Request(UdsRequest),
    Disconnected { connection_id: u64 },
}

/// State of a single TCP connection
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionState {
    AwaitingActivation,
    Active { tester_address: u16 },
}

/// Handle a single DoIP TCP connection
pub async fn handle_connection(
    mut stream: TcpStream,
    ecu_address: u16,
    uds_tx: mpsc::Sender<DoipEvent>,
) {
    let peer = stream.peer_addr().ok();
    let connection_id = NEXT_CONNECTION_ID.fetch_add(1, Ordering::Relaxed);
    tracing::info!(?peer, "DoIP TCP connection accepted");

    let mut state = ConnectionState::AwaitingActivation;
    let mut buf = vec![0u8; DoipHeader::SIZE + MAX_PAYLOAD_SIZE as usize];
    let mut receive_buffer: Vec<u8> = Vec::new();
    let mut last_activity = Instant::now();

    loop {
        let timeout = tokio::time::sleep_until(last_activity + INACTIVITY_TIMEOUT);

        tokio::select! {
            _ = timeout => {
                tracing::info!(?peer, "Inactivity timeout, closing connection");
                break;
            }
            result = stream.read(&mut buf) => {
                match result {
                    Ok(0) => {
                        tracing::info!(?peer, "Connection closed by peer");
                        break;
                    }
                    Ok(n) => {
                        last_activity = Instant::now();

                        receive_buffer.extend_from_slice(&buf[..n]);

                        match process_tcp_data(
                            &receive_buffer,
                            &mut stream,
                            &mut state,
                            ecu_address,
                            connection_id,
                            &uds_tx,
                        ).await {
                            Ok(consumed) => {
                                receive_buffer.drain(..consumed);
                            }
                            Err(e) => {
                                tracing::error!(?peer, "Error processing data: {}", e);
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        tracing::error!(?peer, "Read error: {}", e);
                        break;
                    }
                }
            }
        }
    }

    if let Err(error) = uds_tx.send(DoipEvent::Disconnected { connection_id }).await {
        tracing::debug!(
            connection_id,
            ?error,
            "Failed to send disconnect notification"
        );
    }
}

async fn process_tcp_data(
    data: &[u8],
    stream: &mut TcpStream,
    state: &mut ConnectionState,
    ecu_address: u16,
    connection_id: u64,
    uds_tx: &mpsc::Sender<DoipEvent>,
) -> Result<usize, Box<dyn std::error::Error>> {
    let mut offset = 0;

    while offset + DoipHeader::SIZE <= data.len() {
        let header = match DoipHeader::parse(&data[offset..]) {
            Some(h) => h,
            None => break,
        };

        if !header.is_valid() {
            return Err("Invalid DoIP header".into());
        }

        if header.payload_length > MAX_PAYLOAD_SIZE {
            return Err("DoIP payload exceeds maximum size".into());
        }

        let total_len = DoipHeader::SIZE + header.payload_length as usize;

        if offset + total_len > data.len() {
            tracing::debug!("Incomplete DoIP message, waiting for more data");
            break;
        }

        let payload = &data[offset + DoipHeader::SIZE..offset + total_len];

        match PayloadType::from_u16(header.payload_type) {
            Some(PayloadType::RoutingActivationRequest) => {
                handle_routing_activation(payload, stream, state, ecu_address).await?;
            }
            Some(PayloadType::DiagnosticMessage) => {
                handle_diagnostic_message(
                    payload,
                    stream,
                    state,
                    ecu_address,
                    connection_id,
                    uds_tx,
                )
                .await?;
            }
            Some(PayloadType::AliveCheckRequest) => {
                let resp = AliveCheckResponse {
                    source_address: ecu_address,
                };
                stream.write_all(&resp.encode()).await?;
            }
            other => {
                tracing::warn!(
                    "Unsupported DoIP payload type: {:?} (0x{:04X})",
                    other,
                    header.payload_type
                );
            }
        }

        offset += total_len;
    }

    Ok(offset)
}

async fn handle_routing_activation(
    payload: &[u8],
    stream: &mut TcpStream,
    state: &mut ConnectionState,
    ecu_address: u16,
) -> Result<(), Box<dyn std::error::Error>> {
    let req =
        RoutingActivationRequest::parse(payload).ok_or("Invalid routing activation request")?;

    tracing::info!(
        tester_address = format_args!("0x{:04X}", req.source_address),
        activation_type = req.activation_type,
        "Routing activation request"
    );

    let resp = RoutingActivationResponse {
        tester_address: req.source_address,
        entity_address: ecu_address,
        response_code: routing_response_code::SUCCESS,
        reserved: 0,
    };

    stream.write_all(&resp.encode()).await?;
    *state = ConnectionState::Active {
        tester_address: req.source_address,
    };
    tracing::info!(
        tester_address = format_args!("0x{:04X}", req.source_address),
        "Routing activated"
    );
    Ok(())
}

async fn handle_diagnostic_message(
    payload: &[u8],
    stream: &mut TcpStream,
    state: &mut ConnectionState,
    ecu_address: u16,
    connection_id: u64,
    uds_tx: &mpsc::Sender<DoipEvent>,
) -> Result<(), Box<dyn std::error::Error>> {
    let tester_address = match state {
        ConnectionState::Active { tester_address } => *tester_address,
        ConnectionState::AwaitingActivation => {
            tracing::warn!("Diagnostic message received before routing activation");
            return Ok(());
        }
    };

    let msg = DiagnosticMessage::parse(payload).ok_or("Invalid diagnostic message")?;

    // Check target address
    if msg.target_address != ecu_address && msg.target_address != 0xFFFF {
        let nack = DiagnosticMessageNack {
            source_address: ecu_address,
            target_address: msg.source_address,
            nack_code: diag_nack_code::UNKNOWN_TARGET_ADDRESS,
        };
        stream.write_all(&nack.encode()).await?;
        return Ok(());
    }

    // Send positive ack
    let ack = DiagnosticMessageAck {
        source_address: ecu_address,
        target_address: msg.source_address,
        ack_code: 0x00,
    };
    stream.write_all(&ack.encode()).await?;

    // Forward UDS request and await response
    let (resp_tx, mut resp_rx) = mpsc::channel::<Vec<u8>>(1);
    let uds_req = UdsRequest {
        connection_id,
        source_address: msg.source_address,
        target_address: msg.target_address,
        data: msg.user_data,
        response_tx: resp_tx,
    };

    uds_tx
        .send(DoipEvent::Request(uds_req))
        .await
        .map_err(|_| "UDS handler closed")?;

    // Wait for UDS response
    if let Some(response_data) = resp_rx.recv().await {
        if !response_data.is_empty() {
            let resp_msg = DiagnosticMessage {
                source_address: ecu_address,
                target_address: tester_address,
                user_data: response_data,
            };
            stream.write_all(&resp_msg.encode()).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const TEST_CONNECTION_ID: u64 = 1;
    use tokio::net::TcpListener;

    async fn tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();

        let addr = listener.local_addr().unwrap();

        let client = TcpStream::connect(addr).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();

        (client, server)
    }

    #[tokio::test]
    async fn incomplete_header_is_not_consumed() {
        let (_client, mut server) = tcp_pair().await;
        let (uds_tx, _uds_rx) = mpsc::channel(1);

        let mut state = ConnectionState::AwaitingActivation;

        let data = [0x02, 0xFD, 0x80, 0x01];

        let consumed = process_tcp_data(
            &data,
            &mut server,
            &mut state,
            0x1000,
            TEST_CONNECTION_ID,
            &uds_tx,
        )
        .await
        .unwrap();

        assert_eq!(consumed, 0);
    }

    #[tokio::test]
    async fn incomplete_payload_is_not_consumed() {
        let (_client, mut server) = tcp_pair().await;
        let (uds_tx, _uds_rx) = mpsc::channel(1);

        let mut state = ConnectionState::AwaitingActivation;

        let header = DoipHeader::new(PayloadType::DiagnosticMessage, 10);

        let mut data = header.encode().to_vec();
        data.extend_from_slice(&[0x01, 0x02, 0x03]);

        let consumed = process_tcp_data(
            &data,
            &mut server,
            &mut state,
            0x1000,
            TEST_CONNECTION_ID,
            &uds_tx,
        )
        .await
        .unwrap();

        assert_eq!(consumed, 0);
    }

    #[tokio::test]
    async fn complete_message_is_consumed() {
        let (mut client, mut server) = tcp_pair().await;
        let (uds_tx, _uds_rx) = mpsc::channel(1);

        let mut state = ConnectionState::AwaitingActivation;

        let header = DoipHeader::new(PayloadType::AliveCheckRequest, 0);

        let data = header.encode();

        let consumed = process_tcp_data(
            &data,
            &mut server,
            &mut state,
            0x1000,
            TEST_CONNECTION_ID,
            &uds_tx,
        )
        .await
        .unwrap();

        assert_eq!(consumed, data.len());

        let expected = AliveCheckResponse {
            source_address: 0x1000,
        }
        .encode();

        let mut response = vec![0u8; expected.len()];

        tokio::time::timeout(Duration::from_secs(1), client.read_exact(&mut response))
            .await
            .unwrap()
            .unwrap();

        assert_eq!(response, expected);
    }

    #[tokio::test]
    async fn multiple_messages_are_consumed() {
        let (mut client, mut server) = tcp_pair().await;
        let (uds_tx, _uds_rx) = mpsc::channel(1);

        let mut state = ConnectionState::AwaitingActivation;

        let header = DoipHeader::new(PayloadType::AliveCheckRequest, 0);

        let mut data = header.encode().to_vec();
        data.extend_from_slice(&header.encode());

        let consumed = process_tcp_data(
            &data,
            &mut server,
            &mut state,
            0x1000,
            TEST_CONNECTION_ID,
            &uds_tx,
        )
        .await
        .unwrap();

        assert_eq!(consumed, data.len());

        let expected = AliveCheckResponse {
            source_address: 0x1000,
        }
        .encode();

        let mut response = vec![0u8; expected.len() * 2];

        tokio::time::timeout(Duration::from_secs(1), client.read_exact(&mut response))
            .await
            .unwrap()
            .unwrap();

        assert_eq!(response, expected.repeat(2));
    }

    #[tokio::test]
    async fn incomplete_trailing_message_is_preserved() {
        let (mut client, mut server) = tcp_pair().await;
        let (uds_tx, _uds_rx) = mpsc::channel(1);

        let mut state = ConnectionState::AwaitingActivation;

        let header = DoipHeader::new(PayloadType::AliveCheckRequest, 0);

        let mut data = header.encode().to_vec();
        data.extend_from_slice(&header.encode()[..4]);

        let consumed = process_tcp_data(
            &data,
            &mut server,
            &mut state,
            0x1000,
            TEST_CONNECTION_ID,
            &uds_tx,
        )
        .await
        .unwrap();

        assert_eq!(consumed, 8);

        data.drain(..consumed);

        assert_eq!(data.len(), 4);
        assert_eq!(&data[..], &header.encode()[..4]);

        let expected = AliveCheckResponse {
            source_address: 0x1000,
        }
        .encode();

        let mut response = vec![0u8; expected.len()];

        tokio::time::timeout(Duration::from_secs(1), client.read_exact(&mut response))
            .await
            .unwrap()
            .unwrap();

        assert_eq!(response, expected);
    }

    #[tokio::test]
    async fn fragment_message_is_reassembled() {
        let (mut client, server) = tcp_pair().await;
        let (uds_tx, _uds_rx) = mpsc::channel(1);

        let task = tokio::spawn(handle_connection(server, 0x1000, uds_tx));

        let data = DoipHeader::new(PayloadType::AliveCheckRequest, 0).encode();

        client.write_all(&data[..4]).await.unwrap();

        let mut byte = [0u8; 1];

        assert!(
            tokio::time::timeout(Duration::from_millis(100), client.read(&mut byte),)
                .await
                .is_err()
        );

        client.write_all(&data[4..]).await.unwrap();

        let expected = AliveCheckResponse {
            source_address: 0x1000,
        }
        .encode();

        let mut response = vec![0u8; expected.len()];

        tokio::time::timeout(Duration::from_secs(1), client.read_exact(&mut response))
            .await
            .unwrap()
            .unwrap();

        assert_eq!(response, expected);

        drop(client);

        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn large_uds_request_is_reassembled() {
        let (mut client, server) = tcp_pair().await;
        let (uds_tx, mut uds_rx) = mpsc::channel(1);

        let task = tokio::spawn(handle_connection(server, 0x1000, uds_tx));

        let mut activation = DoipHeader::new(PayloadType::RoutingActivationRequest, 7)
            .encode()
            .to_vec();

        activation.extend_from_slice(&[0x0E, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);

        client.write_all(&activation).await.unwrap();

        let mut activation_response = [0u8; 17];

        tokio::time::timeout(
            Duration::from_secs(1),
            client.read_exact(&mut activation_response),
        )
        .await
        .unwrap()
        .unwrap();

        let mut uds_data = vec![0xAA; 4095];
        uds_data[0] = 0x36;
        uds_data[1] = 0x01;

        let message = DiagnosticMessage {
            source_address: 0x0E00,
            target_address: 0x1000,
            user_data: uds_data.clone(),
        }
        .encode();

        let split = message.len() / 2;

        client.write_all(&message[..split]).await.unwrap();

        assert!(
            tokio::time::timeout(Duration::from_millis(100), uds_rx.recv(),)
                .await
                .is_err()
        );

        client.write_all(&message[split..]).await.unwrap();

        let request = tokio::time::timeout(Duration::from_secs(1), uds_rx.recv())
            .await
            .unwrap()
            .unwrap();

        let request = match request {
            DoipEvent::Request(req) => req,
            _ => panic!("Expected an UDS request"),
        };

        assert_eq!(request.source_address, 0x0E00);
        assert_eq!(request.target_address, 0x1000);
        assert_eq!(request.data.len(), 4095);
        assert_eq!(request.data, uds_data);

        request.response_tx.send(vec![0x76, 0x01]).await.unwrap();

        let expected = DiagnosticMessage {
            source_address: 0x1000,
            target_address: 0x0E00,
            user_data: vec![0x76, 0x01],
        }
        .encode();

        let mut ack = [0u8; 13];
        let mut response = vec![0u8; expected.len()];

        tokio::time::timeout(Duration::from_secs(1), async {
            client.read_exact(&mut ack).await.unwrap();
            client.read_exact(&mut response).await.unwrap();
        })
        .await
        .unwrap();

        assert_eq!(response, expected);

        drop(client);

        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn invalid_header_is_rejected() {
        let (_client, mut server) = tcp_pair().await;
        let (uds_tx, _uds_rx) = mpsc::channel(1);

        let mut state = ConnectionState::AwaitingActivation;

        let mut data = DoipHeader::new(PayloadType::AliveCheckRequest, 0).encode();

        data[1] = 0x00;

        let result = process_tcp_data(
            &data,
            &mut server,
            &mut state,
            0x1000,
            TEST_CONNECTION_ID,
            &uds_tx,
        )
        .await;

        assert!(result.is_err());

        assert_eq!(result.unwrap_err().to_string(), "Invalid DoIP header");
    }

    #[tokio::test]
    async fn oversized_payload_is_rejected() {
        let (_client, mut server) = tcp_pair().await;
        let (uds_tx, _uds_rx) = mpsc::channel(1);

        let mut state = ConnectionState::AwaitingActivation;

        let data = DoipHeader::new(PayloadType::DiagnosticMessage, MAX_PAYLOAD_SIZE + 1).encode();

        let result = process_tcp_data(
            &data,
            &mut server,
            &mut state,
            0x1000,
            TEST_CONNECTION_ID,
            &uds_tx,
        )
        .await;

        assert!(result.is_err());

        assert_eq!(
            result.unwrap_err().to_string(),
            "DoIP payload exceeds maximum size"
        );
    }

    #[tokio::test]
    async fn disconnect_with_incomplete_message() {
        let (mut client, server) = tcp_pair().await;
        let (uds_tx, mut uds_rx) = mpsc::channel(1);

        let task = tokio::spawn(handle_connection(server, 0x1000, uds_tx));

        let mut activation = DoipHeader::new(PayloadType::RoutingActivationRequest, 7)
            .encode()
            .to_vec();

        activation.extend_from_slice(&[0x0E, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);

        client.write_all(&activation).await.unwrap();

        let mut activation_response = [0u8; 17];

        tokio::time::timeout(
            Duration::from_secs(1),
            client.read_exact(&mut activation_response),
        )
        .await
        .unwrap()
        .unwrap();

        let header = DoipHeader::new(PayloadType::DiagnosticMessage, 100).encode();

        client.write_all(&header).await.unwrap();

        client
            .write_all(&[0x0E, 0x00, 0x10, 0x00, 0x36, 0x01])
            .await
            .unwrap();

        drop(client);

        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();

        let event = tokio::time::timeout(Duration::from_secs(1), uds_rx.recv())
            .await
            .unwrap();

        assert!(matches!(event, Some(DoipEvent::Disconnected { .. })));

        assert!(uds_rx.recv().await.is_none());
    }
}
