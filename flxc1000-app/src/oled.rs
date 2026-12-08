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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OledEvent {
    LastErrorChanged(String),
    EthernetChanged(bool),
}

#[cfg(any(feature = "hw", test))]
mod logic {
    use super::OledEvent;
    use std::time::Duration;
    use tokio::sync::mpsc::Receiver;
    use tokio::time::Instant;

    const INITIAL_RETRY_DELAY_SECS: u64 = 2;

    const MAX_RETRY_DELAY_SECS: u64 = 60;

    pub(super) const OLED_RECOVERY_INTERVAL: Duration = Duration::from_secs(5);

    pub(super) enum OledWakeup {
        Event(OledEvent),
        Recovery,
        Shutdown,
    }

    pub(super) async fn wait_for_event(
        receiver: &mut Receiver<OledEvent>,
        recovery_deadline: Instant,
    ) -> OledWakeup {
        if receiver.is_closed() {
            return OledWakeup::Shutdown;
        }

        if Instant::now() >= recovery_deadline {
            return OledWakeup::Recovery;
        }

        tokio::select! {
            biased;

            _ = tokio::time::sleep_until(recovery_deadline) => {
                OledWakeup::Recovery
            }

            event = receiver.recv() => {
                match event {
                    Some(event) => OledWakeup::Event(event),
                    None => OledWakeup::Shutdown,
                }
            }
        }
    }

    pub(super) struct RetryBackoff {
        delay_secs: u64,
    }

    impl RetryBackoff {
        pub(super) fn new() -> Self {
            Self {
                delay_secs: INITIAL_RETRY_DELAY_SECS,
            }
        }

        pub(super) fn next_delay(&mut self) -> Duration {
            let delay = Duration::from_secs(self.delay_secs);

            self.delay_secs = (self.delay_secs * 2).min(MAX_RETRY_DELAY_SECS);

            delay
        }

        pub(super) fn is_initial(&self) -> bool {
            self.delay_secs == INITIAL_RETRY_DELAY_SECS
        }

        pub(super) fn reset(&mut self) {
            self.delay_secs = INITIAL_RETRY_DELAY_SECS;
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct OledState {
        pub(super) power: i32,
        pub(super) last_error: Option<String>,
        pub(super) ethernet_connected: bool,
    }

    impl OledState {
        pub(super) fn apply_event(&mut self, event: OledEvent) -> bool {
            let previous = self.clone();

            match event {
                OledEvent::LastErrorChanged(message) => {
                    self.last_error = Some(message);
                }
                OledEvent::EthernetChanged(connected) => {
                    self.ethernet_connected = connected;
                }
            }

            *self != previous
        }
    }

    pub(super) fn format_version(version: &str) -> String {
        const WIDTH: usize = 21;
        const DIRTY: &str = "-dirty";

        if version.chars().count() <= WIDTH {
            return version.to_owned();
        }

        let (clean, dirty) = match version.strip_suffix(DIRTY) {
            Some(clean) => (clean, DIRTY),
            None => (version, ""),
        };
        let available = WIDTH - dirty.len();

        // Git describe appends a commit count and a g-prefixed hash to the tag.
        if let Some((tag_and_count, commit)) = clean.rsplit_once('-') {
            if let Some((_, count)) = tag_and_count.rsplit_once('-') {
                let is_count = !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit());
                let is_commit = commit.strip_prefix('g').is_some_and(|hash| {
                    !hash.is_empty() && hash.bytes().all(|b| b.is_ascii_hexdigit())
                });

                if is_count && is_commit {
                    if count.len() + 1 + commit.len() <= available {
                        return format!("{count}-{commit}{dirty}");
                    }
                    return format!("{}{dirty}", short(commit, available));
                }
            }
        }

        format!("{}{dirty}", short(clean, available))
    }

    pub(super) fn format_error(error: &str) -> String {
        const WIDTH: usize = 17;

        if let Some(cause) = error.strip_prefix("RGB: Failed to initialize RGB LEDs: ") {
            return short(&format!("RGB: {cause}"), WIDTH);
        }

        if let Some(cause) = error.strip_prefix("RGB: Failed to render RGB LEDs: ") {
            return short(&format!("RGB: {cause}"), WIDTH);
        }

        if let Some(cause) = error.strip_prefix("RGB: Failed to render boot blink: ") {
            return short(&format!("RGB: {cause}"), WIDTH);
        }

        if let Some(cause) = error.strip_prefix("RGB: Failed to clear RGB LEDs: ") {
            return short(&format!("RGB: {cause}"), WIDTH);
        }

        if error.starts_with("UDS response: ") {
            return "UDS response fail".to_owned();
        }

        short(error, WIDTH)
    }

    pub(super) fn short(value: &str, max: usize) -> String {
        value.chars().take(max).collect()
    }
}

#[cfg(feature = "hw")]
mod hardware {
    use super::logic::{
        format_error, format_version, wait_for_event, OledState, OledWakeup, RetryBackoff,
        OLED_RECOVERY_INTERVAL,
    };
    use super::OledEvent;
    use crate::SharedState;
    use embedded_graphics::{
        mono_font::{ascii::FONT_6X10, MonoTextStyleBuilder},
        pixelcolor::BinaryColor,
        prelude::*,
        text::{Baseline, Text},
    };
    use rppal::i2c::I2c;
    use ssd1306::{prelude::*, I2CDisplayInterface, Ssd1306};
    use std::sync::{atomic::Ordering, Arc};
    use std::{fmt::Debug, thread, time::Duration};
    use tokio::runtime::Handle;
    use tokio::sync::mpsc::Receiver;
    use tokio::time::Instant;

    const OLED_ADDRESS: u8 = 0x3C;

    pub fn spawn_status_task(
        shared: Arc<SharedState>,
        mut receiver: Receiver<OledEvent>,
    ) -> thread::JoinHandle<()> {
        let runtime = Handle::current();

        thread::spawn(move || {
            log_i2c_diagnostics();

            let mut backoff = RetryBackoff::new();

            while !receiver.is_closed() {
                match run(Arc::clone(&shared), &mut receiver, &mut backoff, &runtime) {
                    Ok(()) => break,
                    Err(e) => {
                        if receiver.is_closed() {
                            break;
                        }

                        let first_failure = backoff.is_initial();
                        let delay = backoff.next_delay();

                        if first_failure {
                            tracing::warn!(
                                "OLED error: {}. Retrying in {} seconds.",
                                e,
                                delay.as_secs()
                            );
                        } else {
                            tracing::debug!(
                                "OLED retry failed: {}. Retrying in {} seconds.",
                                e,
                                delay.as_secs()
                            );
                        }

                        // Allow shutdown to interrupt the retry backoff.
                        for _ in 0..delay.as_millis() / 100 {
                            if receiver.is_closed() {
                                return;
                            }

                            thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
            }
        })
    }

    fn log_i2c_diagnostics() {
        match std::fs::read("/proc/device-tree/soc/i2c@7e804000/status") {
            Ok(bytes) => {
                let status = String::from_utf8_lossy(&bytes);
                tracing::debug!("I2C status:{}", status.trim_end_matches('\0'));
            }
            Err(e) => {
                tracing::debug!("Could not read I2C status: {}", e);
            }
        }

        for path in ["/dev/i2c-0", "/dev/i2c-1", "/dev/i2c-3"] {
            tracing::debug!("{} exists: {}", path, std::path::Path::new(path).exists());
        }
    }

    fn run(
        shared: Arc<SharedState>,
        receiver: &mut Receiver<OledEvent>,
        backoff: &mut RetryBackoff,
        runtime: &Handle,
    ) -> Result<(), String> {
        let mut i2c = None;
        let mut last_error = String::new();

        for attempt in 1..=50 {
            if receiver.is_closed() {
                return Ok(());
            }
            match I2c::new() {
                Ok(bus) => {
                    tracing::info!("I2C available after attempt {}", attempt);
                    i2c = Some(bus);
                    break;
                }
                Err(e) => {
                    last_error = e.to_string();

                    if attempt == 1 || attempt % 10 == 0 {
                        tracing::debug!("Waiting for I2C, attempt {}/50: {}", attempt, e);
                    }

                    thread::sleep(Duration::from_millis(200));
                }
            }
        }

        let i2c =
            i2c.ok_or_else(|| format!("Failed to open I2C after 10 seconds: {}", last_error))?;

        let interface = I2CDisplayInterface::new_custom_address(i2c, OLED_ADDRESS);

        let mut display = Ssd1306::new(interface, DisplaySize128x64, DisplayRotation::Rotate0)
            .into_buffered_graphics_mode();

        display.init().map_err(fmt_err("init oled"))?;

        // Initialize the cached display state.
        let mut state = OledState {
            power: shared.flux_capacitor_power,
            last_error: shared.last_error.lock().ok().and_then(|e| e.clone()),
            ethernet_connected: shared.ethernet_connected.load(Ordering::Relaxed),
        };

        // Draw the initial OLED screen once.
        draw_status(&mut display, &state)?;
        display.flush().map_err(fmt_err("flush oled"))?;

        // Reset the retry delay after successful display initialization.
        backoff.reset();

        tracing::info!("OLED initialized successfully");

        // Wait for events instead of redrawing every 500 ms.

        let mut recovery_deadline = Instant::now() + OLED_RECOVERY_INTERVAL;

        loop {
            if receiver.is_closed() {
                break;
            }

            let previous = state.clone();

            let wakeup = runtime.block_on(wait_for_event(receiver, recovery_deadline));

            let recovery_required = match wakeup {
                OledWakeup::Event(event) => {
                    state.apply_event(event);
                    false
                }
                OledWakeup::Recovery => true,
                OledWakeup::Shutdown => break,
            };

            // Process a bounded batch of queued events.
            for _ in 0..16 {
                match receiver.try_recv() {
                    Ok(event) => {
                        state.apply_event(event);
                    }
                    Err(_) => break,
                }
            }

            // Synchronize with the latest application state.
            if let Ok(error) = shared.last_error.lock() {
                state.last_error = error.clone();
            }

            state.ethernet_connected = shared.ethernet_connected.load(Ordering::Relaxed);

            if receiver.is_closed() {
                break;
            }

            // Recover from a possible silent controller reset.
            if recovery_required {
                display.init().map_err(fmt_err("reinit oled"))?;
            }

            // Redraw when the state changes or recovery is required.
            if recovery_required || state != previous {
                draw_status(&mut display, &state)?;
                display.flush().map_err(fmt_err("flush oled"))?;
            }

            if recovery_required {
                recovery_deadline = Instant::now() + OLED_RECOVERY_INTERVAL;
            }
        }

        // Clear the OLED before shutting down.
        display
            .clear(BinaryColor::Off)
            .map_err(fmt_err("clear oled"))?;

        display.flush().map_err(fmt_err("flush oled"))?;

        tracing::info!("OLED thread shutting down");

        Ok(())
    }

    fn draw_status<D>(display: &mut D, state: &OledState) -> Result<(), String>
    where
        D: DrawTarget<Color = BinaryColor>,
        D::Error: Debug,
    {
        display
            .clear(BinaryColor::Off)
            .map_err(fmt_err("clear oled"))?;

        let style = MonoTextStyleBuilder::new()
            .font(&FONT_6X10)
            .text_color(BinaryColor::On)
            .build();

        let version = option_env!("FLXC1000_BUILD_VERSION").unwrap_or("unknown");
        let power = state.power;
        let err = state.last_error.as_deref().unwrap_or("none");
        let eth = if state.ethernet_connected {
            "connected"
        } else {
            "disconnected"
        };

        let lines = [
            "FLXC1000".to_owned(),
            format_version(version),
            format!("Power {}", power),
            format!("Err {}", format_error(err)),
            format!("Eth {}", eth),
        ];

        for (i, line) in lines.iter().enumerate() {
            Text::with_baseline(line, Point::new(0, i as i32 * 12), style, Baseline::Top)
                .draw(display)
                .map_err(fmt_err("draw oled"))?;
        }

        Ok(())
    }

    fn fmt_err<E: Debug>(context: &'static str) -> impl FnOnce(E) -> String {
        move |e| format!("{context}: {e:?}")
    }
}

#[cfg(feature = "hw")]
pub use hardware::spawn_status_task;

#[cfg(test)]
mod tests {
    use super::logic::format_error;
    use super::logic::{format_version, OledState, RetryBackoff};
    use super::logic::{wait_for_event, OledWakeup};
    use super::OledEvent;
    use std::time::Duration;
    use tokio::time::Instant;

    #[test]
    fn short_versions_fit_unchanged() {
        assert_eq!(format_version("ae3b3e0"), "ae3b3e0");
        assert_eq!(
            format_version("123456789012345678901"),
            "123456789012345678901"
        );
        assert_eq!(
            format_version("1234567890123456789012"),
            "123456789012345678901"
        );
    }

    #[test]
    fn tagged_versions_fit_unchanged() {
        assert_eq!(format_version("v1.2.3"), "v1.2.3");
        assert_eq!(format_version("v1.2.3-12-gae3b3e0"), "v1.2.3-12-gae3b3e0");
    }

    #[test]
    fn long_tagged_versions_keep_the_commit() {
        assert_eq!(
            format_version("long-release-tag-42-gae3b3e0"),
            "42-gae3b3e0"
        );
        assert_eq!(
            format_version("long-release-tag-123456-gae3b3e012345678"),
            "gae3b3e012345678"
        );
    }

    #[test]
    fn dirty_versions_keep_the_suffix() {
        assert_eq!(format_version("ae3b3e0-dirty"), "ae3b3e0-dirty");
        assert_eq!(
            format_version("long-release-tag-42-gae3b3e0-dirty"),
            "42-gae3b3e0-dirty"
        );
        assert_eq!(
            format_version("long-release-tag-42-g12345678901234567890-dirty"),
            "g12345678901234-dirty"
        );
    }

    #[test]
    fn unknown_version_fits_unchanged() {
        assert_eq!(format_version("unknown"), "unknown");
    }

    #[test]
    fn oled_event_updates_cached_state() {
        let mut state = OledState {
            power: 1210,
            last_error: None,
            ethernet_connected: true,
        };

        // A new error should change the display state.
        let changed = state.apply_event(OledEvent::LastErrorChanged("UDS failed".to_string()));

        assert!(changed);
        assert_eq!(state.last_error.as_deref(), Some("UDS failed"));

        // Repeating the same error should not require a redraw.
        let changed = state.apply_event(OledEvent::LastErrorChanged("UDS failed".to_string()));

        assert!(!changed);

        // Losing Ethernet connectivity should change the display state.
        let changed = state.apply_event(OledEvent::EthernetChanged(false));

        assert!(changed);
        assert!(!state.ethernet_connected);
    }

    #[test]
    fn identical_ethernet_event_keeps_state_unchanged() {
        let mut state = OledState {
            power: 42,
            last_error: None,
            ethernet_connected: true,
        };

        let previous = state.clone();

        state.apply_event(OledEvent::EthernetChanged(true));

        assert_eq!(state, previous);
    }

    #[test]
    fn queued_events_produce_final_state() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<OledEvent>(16);

        sender.try_send(OledEvent::EthernetChanged(false)).unwrap();

        sender
            .try_send(OledEvent::LastErrorChanged("Test error".to_string()))
            .unwrap();

        sender.try_send(OledEvent::EthernetChanged(true)).unwrap();

        let mut state = OledState {
            power: 42,
            last_error: None,
            ethernet_connected: true,
        };

        while let Ok(event) = receiver.try_recv() {
            state.apply_event(event);
        }

        assert!(state.ethernet_connected);
        assert_eq!(state.last_error.as_deref(), Some("Test error"));

        // All queued event have been processed.
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn full_channel_can_recover_latest_error() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<OledEvent>(1);

        // Fill the channel with an older event.
        sender
            .try_send(OledEvent::LastErrorChanged("Old error".to_string()))
            .unwrap();

        // Simulate the latest application state.
        let latest_error = Some("New error".to_string());

        // The new notifications cannot be queued.
        let result = sender.try_send(OledEvent::LastErrorChanged("New error".to_string()));

        assert!(matches!(
            result,
            Err(tokio::sync::mpsc::error::TrySendError::Full(_))
        ));

        let mut state = OledState {
            power: 0,
            last_error: None,
            ethernet_connected: true,
        };

        // Process the event already waiting in the channel.
        while let Ok(event) = receiver.try_recv() {
            state.apply_event(event);
        }

        // Simulate the production OLED loop's state synchronization.
        state.last_error = latest_error;

        assert_eq!(state.last_error.as_deref(), Some("New error"));
    }

    #[test]
    fn retry_backoff_doubles_delay() {
        let mut backoff = RetryBackoff::new();

        for expected in [2, 4, 8, 16, 32] {
            assert_eq!(backoff.next_delay(), Duration::from_secs(expected));
        }
    }

    #[test]
    fn retry_backoff_caps_at_maximum() {
        let mut backoff = RetryBackoff::new();

        for _ in 0..5 {
            backoff.next_delay();
        }

        for _ in 0..10 {
            assert_eq!(backoff.next_delay(), Duration::from_secs(60));
        }
    }

    #[test]
    fn retry_backoff_resets_after_recovery() {
        let mut backoff = RetryBackoff::new();

        for _ in 0..10 {
            backoff.next_delay();
        }

        backoff.reset();

        assert_eq!(backoff.next_delay(), Duration::from_secs(2));
        assert_eq!(backoff.next_delay(), Duration::from_secs(4));
    }

    #[test]
    fn retry_backoff_detects_first_failure() {
        let mut backoff = RetryBackoff::new();

        assert!(backoff.is_initial());

        backoff.next_delay();

        assert!(!backoff.is_initial());

        backoff.reset();

        assert!(backoff.is_initial());
    }

    #[test]
    fn rgb_initialization_error_preserves_cause() {
        assert_eq!(
            format_error("RGB: Failed to initialize RGB LEDs: Mailbox"),
            "RGB: Mailbox"
        );
    }

    #[test]
    fn rgb_render_error_preserves_cause() {
        assert_eq!(
            format_error("RGB: Failed to render RGB LEDs: DmaError"),
            "RGB: DmaError"
        );
    }

    #[test]
    fn uds_negative_response_remains_unchanged() {
        assert_eq!(format_error("UDS SID 22 NRC 31"), "UDS SID 22 NRC 31");
    }

    #[test]
    fn uds_response_failure_is_shortened() {
        assert_eq!(
            format_error("UDS response: channel closed"),
            "UDS response fail"
        );
    }

    #[test]
    fn error_message_respects_display_width() {
        let result = format_error("RGB: Failed to initialize RGB LEDs: VeryLongHardwareError");

        assert!(result.chars().count() <= 17);
    }

    #[tokio::test]
    async fn idle_oled_triggers_recovery() {
        let (_sender, mut receiver) = tokio::sync::mpsc::channel::<OledEvent>(16);

        let deadline = Instant::now() + Duration::from_millis(10);

        let result = wait_for_event(&mut receiver, deadline).await;

        assert!(matches!(result, OledWakeup::Recovery));
    }

    #[tokio::test]
    async fn oled_event_arrives_before_recovery() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<OledEvent>(16);

        sender
            .send(OledEvent::EthernetChanged(false))
            .await
            .unwrap();

        let result = wait_for_event(&mut receiver, Instant::now() + Duration::from_secs(5)).await;

        assert!(matches!(
            result,
            OledWakeup::Event(OledEvent::EthernetChanged(false))
        ));
    }

    #[tokio::test]
    async fn closed_channel_triggers_shutdown() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<OledEvent>(16);

        drop(sender);

        let result = wait_for_event(&mut receiver, Instant::now() + Duration::from_secs(5)).await;

        assert!(matches!(result, OledWakeup::Shutdown));
    }

    #[tokio::test]
    async fn recovery_has_priority_over_queued_events() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<OledEvent>(16);

        sender
            .send(OledEvent::EthernetChanged(false))
            .await
            .unwrap();

        let result = wait_for_event(&mut receiver, Instant::now()).await;

        assert!(matches!(result, OledWakeup::Recovery));

        // The queued event must remain available.
        assert!(matches!(
            receiver.try_recv(),
            Ok(OledEvent::EthernetChanged(false))
        ));
    }
}
