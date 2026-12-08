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
    let mut pending = None;

    loop {
        if pending.is_none() && !receive_buffer.is_empty() {
            match process_tcp_data(
                &receive_buffer,
                &mut stream,
                &mut state,
                ecu_address,
                connection_id,
                &uds_tx,
                &mut pending,
            )
            .await
            {
                Ok(consumed) => {
                    receive_buffer.drain(..consumed);
                }
                Err(e) => {
                    tracing::error!(?peer, "Error processing data: {}", e);
                    break;
                }
            }
        }
        let timeout = tokio::time::sleep_until(last_activity + INACTIVITY_TIMEOUT);

        tokio::select! {
            _ = timeout => {
                tracing::info!(?peer, "Inactivity timeout, closing connection");
                break;
            }
            response = async { pending.as_mut().unwrap().receiver.recv().await }, if pending.is_some() => {
                let exchange = pending.as_ref().unwrap();
                match response {
                    Some(data) if !data.is_empty() => {
                        let intermediate = exchange.is_pending(&data);
                        let msg = DiagnosticMessage {
                            source_address: ecu_address,
                            target_address: exchange.tester_address,
                            user_data: data,
                        };
                        match tokio::time::timeout_at(last_activity + INACTIVITY_TIMEOUT, stream.write_all(&msg.encode())).await {
                            Ok(Ok(())) => last_activity = Instant::now(),
                            _ => break,
                        }
                        if !intermediate {
                            pending = None;
                        } else {
                            pending.as_mut().unwrap().sent_pending = true;
                        }
                    }
                    _ if exchange.sent_pending => break,
                    _ => pending = None,
                }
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
                        // Buffer pipelined input without dispatching a second request or
                        // changing routing activation during the current exchange.
                        if pending.is_some() && receive_buffer.len() > buf.len() {
                            tracing::warn!(?peer, "Too much pipelined input during diagnostic exchange");
                            break;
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

    drop(pending);
    drop(stream);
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
    pending: &mut Option<DiagnosticExchange>,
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
                *pending = handle_diagnostic_message(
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
        if pending.is_some() {
            break;
        }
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

struct DiagnosticExchange {
    receiver: mpsc::Receiver<Vec<u8>>,
    tester_address: u16,
    request_sid: Option<u8>,
    sent_pending: bool,
}

impl DiagnosticExchange {
    fn is_pending(&self, data: &[u8]) -> bool {
        matches!(data, [0x7F, sid, 0x78] if Some(*sid) == self.request_sid)
    }
}

async fn handle_diagnostic_message(
    payload: &[u8],
    stream: &mut TcpStream,
    state: &mut ConnectionState,
    ecu_address: u16,
    connection_id: u64,
    uds_tx: &mpsc::Sender<DoipEvent>,
) -> Result<Option<DiagnosticExchange>, Box<dyn std::error::Error>> {
    let tester_address = match state {
        ConnectionState::Active { tester_address } => *tester_address,
        ConnectionState::AwaitingActivation => {
            tracing::warn!("Diagnostic message received before routing activation");
            return Ok(None);
        }
    };

    let msg = DiagnosticMessage::parse(payload).ok_or("Invalid diagnostic message")?;
    if msg.source_address != tester_address {
        let nack = DiagnosticMessageNack {
            source_address: ecu_address,
            target_address: tester_address,
            nack_code: 0x02, // Invalid source address
        };
        stream.write_all(&nack.encode()).await?;
        return Err("Diagnostic source address does not match routing activation".into());
    }

    // Check target address
    if msg.target_address != ecu_address && msg.target_address != 0xFFFF {
        let nack = DiagnosticMessageNack {
            source_address: ecu_address,
            target_address: msg.source_address,
            nack_code: diag_nack_code::UNKNOWN_TARGET_ADDRESS,
        };
        stream.write_all(&nack.encode()).await?;
        return Ok(None);
    }

    // Send positive ack
    let ack = DiagnosticMessageAck {
        source_address: ecu_address,
        target_address: msg.source_address,
        ack_code: 0x00,
    };
    stream.write_all(&ack.encode()).await?;

    // Forward UDS request and await response
    let (resp_tx, resp_rx) = mpsc::channel::<Vec<u8>>(1);
    let request_sid = msg.user_data.first().copied();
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

    Ok(Some(DiagnosticExchange {
        receiver: resp_rx,
        tester_address,
        request_sid,
        sent_pending: false,
    }))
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

    async fn assert_wire(client: &mut TcpStream, expected: &[u8]) {
        let mut bytes = vec![0; expected.len()];
        tokio::time::timeout(Duration::from_secs(2), client.read_exact(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes, expected);
    }

    async fn activate(client: &mut TcpStream) {
        let mut frame = DoipHeader::new(PayloadType::RoutingActivationRequest, 7)
            .encode()
            .to_vec();
        frame.extend_from_slice(&[0x0E, 0x00, 0, 0, 0, 0, 0]);
        client.write_all(&frame).await.unwrap();
        assert_wire(
            client,
            &RoutingActivationResponse {
                tester_address: 0x0E00,
                entity_address: 0x1000,
                response_code: routing_response_code::SUCCESS,
                reserved: 0,
            }
            .encode(),
        )
        .await;
    }

    async fn request_exit(
        client: &mut TcpStream,
        events: &mut mpsc::Receiver<DoipEvent>,
    ) -> UdsRequest {
        client
            .write_all(
                &DiagnosticMessage {
                    source_address: 0x0E00,
                    target_address: 0x1000,
                    user_data: vec![0x37],
                }
                .encode(),
            )
            .await
            .unwrap();
        assert_wire(
            client,
            &DiagnosticMessageAck {
                source_address: 0x1000,
                target_address: 0x0E00,
                ack_code: 0,
            }
            .encode(),
        )
        .await;
        match tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
        {
            Some(DoipEvent::Request(request)) => request,
            _ => panic!("expected a diagnostic request"),
        }
    }

    #[tokio::test]
    async fn diagnostic_source_must_match_routing_activation() {
        let (mut client, server) = tcp_pair().await;
        let (tx, mut rx) = mpsc::channel(4);
        let task = tokio::spawn(handle_connection(server, 0x1000, tx));
        activate(&mut client).await;
        client
            .write_all(
                &DiagnosticMessage {
                    source_address: 0x0e01,
                    target_address: 0x1000,
                    user_data: vec![0x10, 2],
                }
                .encode(),
            )
            .await
            .unwrap();
        assert_wire(
            &mut client,
            &DiagnosticMessageNack {
                source_address: 0x1000,
                target_address: 0x0e00,
                nack_code: 0x02,
            }
            .encode(),
        )
        .await;
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap(),
            Some(DoipEvent::Disconnected { .. })
        ));
        task.await.unwrap();
    }

    async fn send_and_expect(client: &mut TcpStream, request: &UdsRequest, data: &[u8]) {
        request.response_tx.send(data.to_vec()).await.unwrap();
        assert_wire(
            client,
            &DiagnosticMessage {
                source_address: 0x1000,
                target_address: 0x0E00,
                user_data: data.to_vec(),
            }
            .encode(),
        )
        .await;
    }

    #[tokio::test]
    async fn forwards_pending_and_terminal_responses_with_one_ack_per_request() {
        let (mut client, server) = tcp_pair().await;
        let (tx, mut events) = mpsc::channel(4);
        let task = tokio::spawn(handle_connection(server, 0x1000, tx));
        activate(&mut client).await;

        let first = request_exit(&mut client, &mut events).await;
        send_and_expect(&mut client, &first, &[0x7F, 0x37, 0x78]).await;
        let alive = DoipHeader::new(PayloadType::AliveCheckRequest, 0).encode();
        client.write_all(&alive[..4]).await.unwrap();
        send_and_expect(&mut client, &first, &[0x7F, 0x37, 0x78]).await;
        client.write_all(&alive[4..]).await.unwrap();
        send_and_expect(&mut client, &first, &[0x77]).await;
        assert_wire(
            &mut client,
            &AliveCheckResponse {
                source_address: 0x1000,
            }
            .encode(),
        )
        .await;

        let second = request_exit(&mut client, &mut events).await;
        assert_eq!(first.connection_id, second.connection_id);
        assert!(first.response_tx.is_closed());
        send_and_expect(&mut client, &second, &[0x7F, 0x37, 0x78]).await;
        send_and_expect(&mut client, &second, &[0x7F, 0x37, 0x72]).await;
        drop(client);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn disconnect_closes_pending_exchange_even_if_producer_is_alive() {
        let (mut client, server) = tcp_pair().await;
        let (tx, mut events) = mpsc::channel(4);
        let task = tokio::spawn(handle_connection(server, 0x1000, tx.clone()));
        activate(&mut client).await;
        let original = request_exit(&mut client, &mut events).await;
        send_and_expect(&mut client, &original, &[0x7F, 0x37, 0x78]).await;
        drop(client);

        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), events.recv()).await.unwrap(),
            Some(DoipEvent::Disconnected { connection_id }) if connection_id == original.connection_id
        ));
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();

        let (mut replacement, server) = tcp_pair().await;
        let task = tokio::spawn(handle_connection(server, 0x1000, tx));
        activate(&mut replacement).await;
        let next = request_exit(&mut replacement, &mut events).await;
        assert_ne!(original.connection_id, next.connection_id);
        assert!(original.response_tx.send(vec![0x77]).await.is_err());
        send_and_expect(&mut replacement, &next, &[0x7F, 0x37, 0x72]).await;
        drop(replacement);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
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
            &mut None,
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
            &mut None,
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
            &mut None,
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
            &mut None,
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
            &mut None,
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
            &mut None,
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
            &mut None,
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
