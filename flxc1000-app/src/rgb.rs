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

use rs_ws281x::{ChannelBuilder, ControllerBuilder, StripType};

use std::{
    sync::{atomic::Ordering, Arc},
    thread,
    time::Duration,
};

use super::{SharedState, MAIN_LED_COUNT};

const SELF_TEST_LED_COUNT: i32 = 8;
const BRANCH_COUNT: usize = 3;
const BRANCH_LENGTH: usize = 8;
const ANIMATION_DELAY_MS: u64 = 90;
const RGB_REFRESH_MS: u64 = 10;
const LED_PULSE_DURATION_MS: u64 = 150;

// Brightness levels repeated across the three 8-LED sticks.
const LEVELS: [u8; 8] = [80, 105, 130, 155, 180, 205, 230, 255];

// Convert RGB values to the BGRW format expected by rs_ws281x.
fn rgb(r: u8, g: u8, b: u8) -> [u8; 4] {
    [b, g, r, 0]
}

pub fn spawn_status_task(shared: Arc<SharedState>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut last_pulse_request = 0u64;

        while !shared.rgb_shutdown.load(Ordering::SeqCst) {
            match run(Arc::clone(&shared), &mut last_pulse_request) {
                Ok(()) => break,
                Err(e) => {
                    shared.set_last_error(format!("RGB: {e}"));

                    tracing::warn!("RGB error: {}. Retrying in 5 seconds.", e);

                    for _ in 0..50 {
                        if shared.rgb_shutdown.load(Ordering::SeqCst) {
                            return;
                        }

                        thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        }
    })
}

fn render_and_acknowledge(
    render: impl FnOnce() -> Result<(), String>,
    last_pulse_request: &mut u64,
    pulse_request: u64,
    new_pulse_request: bool,
) -> Result<(), String> {
    render()?;

    if new_pulse_request {
        *last_pulse_request = pulse_request;
    }

    Ok(())
}

fn run(shared: Arc<SharedState>, last_pulse_request: &mut u64) -> Result<(), String> {
    let mut controller = ControllerBuilder::new()
        .freq(800_000)
        .dma(10)
        // RGB #1 - main Flux Capacitor LEDs
        // GPIO18 = physical pin 12
        .channel(
            0,
            ChannelBuilder::new()
                .pin(18)
                .count(MAIN_LED_COUNT as i32)
                .strip_type(StripType::Ws2812)
                .brightness(32)
                .build(),
        )
        // RGB #2 - reserved for a future hardware expansion.
        // GPIO13 = physical pin 33 (currently no LEDs connected)
        .channel(
            1,
            ChannelBuilder::new()
                .pin(13)
                .count(SELF_TEST_LED_COUNT)
                .strip_type(StripType::Ws2812)
                .brightness(32)
                .build(),
        )
        .build()
        .map_err(|e| format!("Failed to initialize RGB LEDs: {e:?}"))?;

    render_boot_blink(&mut controller, &shared, *last_pulse_request)?;

    let mut animation_position: usize = 0;
    let mut displayed_position: usize = 0;
    let mut next_animation_update = std::time::Instant::now();
    let mut last_mask: Option<u32> = None;
    let mut last_connected: Option<bool> = None;
    let mut last_self_test_active: Option<bool> = None;

    // Track requests to flash LED 1
    let mut pulse_until: Option<std::time::Instant> = None;
    let mut last_pulse_active = false;

    loop {
        if shared.rgb_shutdown.load(Ordering::SeqCst) {
            render_self_test_main(&mut controller, 0);
            render_self_test_bar(&mut controller, 0);

            controller
                .render()
                .map_err(|e| format!("Failed to clear RGB LEDs: {e:?}"))?;

            tracing::info!("RGB controller shutting down");
            return Ok(());
        }

        let now = std::time::Instant::now();
        let connected = shared.ethernet_connected.load(Ordering::Relaxed);

        let mut mask = shared.rgb_led_mask.load(Ordering::SeqCst);
        let self_test_active =
            shared.routine_status.load(Ordering::SeqCst) == super::ROUTINE_RUNNING;

        // Check whether a new LED pulse was requested.
        let pulse_request = shared.led_pulse_requests.load(Ordering::Relaxed);

        let new_pulse_request =
            pulse_request != *last_pulse_request && !self_test_active && connected;

        if new_pulse_request {
            pulse_until = Some(now + Duration::from_millis(LED_PULSE_DURATION_MS));
        }

        // Keep LED 1 illuminated while the pulse is active.
        if let Some(deadline) = pulse_until {
            if now >= deadline {
                pulse_until = None;
            } else if !self_test_active {
                mask |= 1u32;
            }
        }

        // Update the eight-LED bar when its mask changes.
        let mask_changed = last_mask != Some(mask);

        if mask_changed {
            render_self_test_bar(&mut controller, mask);
            last_mask = Some(mask);
        }

        // Update the main animation only when needed.
        let state_changed =
            last_connected != Some(connected) || last_self_test_active != Some(self_test_active);

        let animation_due = now >= next_animation_update;

        let pulse_active = pulse_until.is_some();
        let pulse_changed = last_pulse_active != pulse_active;

        let advance_animation = state_changed || (connected && !self_test_active && animation_due);

        if advance_animation || mask_changed || pulse_changed || new_pulse_request {
            if self_test_active {
                // SelfTest takes priority over normal animations.
                render_self_test_main(&mut controller, mask);
            } else if !connected {
                // Ethernet disconnected: solid red.
                for led in controller.leds_mut(0).iter_mut() {
                    *led = rgb(255, 0, 0);
                }
            } else {
                // Advance only when the timer expires or the state changes.
                if advance_animation {
                    displayed_position = animation_position;
                }

                render_flux_idle(&mut controller, displayed_position);

                if advance_animation {
                    let delay = if animation_position == BRANCH_LENGTH - 1 {
                        ANIMATION_DELAY_MS + 200
                    } else {
                        ANIMATION_DELAY_MS
                    };

                    animation_position = (animation_position + 1) % BRANCH_LENGTH;

                    next_animation_update = now + Duration::from_millis(delay);
                }
            }

            // Show the diagnostic LED pulse on the physical RGB channel.
            if connected && !self_test_active && pulse_active {
                controller.leds_mut(0)[0] = rgb(0, 255, 0);
            }

            last_connected = Some(connected);
            last_self_test_active = Some(self_test_active);
            last_pulse_active = pulse_active;

            // Send both channels to the physical LEDs.
            render_and_acknowledge(
                || {
                    controller
                        .render()
                        .map_err(|e| format!("Failed to render RGB LEDs: {e:?}"))
                },
                last_pulse_request,
                pulse_request,
                new_pulse_request,
            )?;
        }

        thread::sleep(Duration::from_millis(RGB_REFRESH_MS));
    }
}

fn render_flux_idle(controller: &mut rs_ws281x::Controller, position: usize) {
    let leds = controller.leds_mut(0);

    // Soft background glow
    for led in leds.iter_mut() {
        *led = rgb(5, 15, 30);
    }

    // Pulse on all three branches
    for branch in 0..BRANCH_COUNT {
        let base = branch * BRANCH_LENGTH;

        // Stick 3 is physically reversed
        let current = if branch == 2 {
            base + (BRANCH_LENGTH - 1 - position)
        } else {
            base + position
        };

        leds[current] = rgb(120, 220, 255);

        if position >= 1 {
            let trail_1 = if branch == 2 {
                base + (BRANCH_LENGTH - position)
            } else {
                base + position - 1
            };

            leds[trail_1] = rgb(50, 120, 200);
        }

        if position >= 2 {
            let trail_2 = if branch == 2 {
                base + (BRANCH_LENGTH + 1 - position)
            } else {
                base + position - 2
            };

            leds[trail_2] = rgb(15, 45, 90);
        }
    }

    // When the pulse reaches the center,
    // make the three center LEDs flash brighter
    if position == BRANCH_LENGTH - 1 {
        leds[7] = rgb(180, 255, 255);
        leds[15] = rgb(180, 255, 255);
        leds[16] = rgb(180, 255, 255);
    }
}

// Render the reserved secondary RGB channel.
fn render_self_test_bar(controller: &mut rs_ws281x::Controller, mask: u32) {
    let leds = controller.leds_mut(1);

    for (i, led) in leds.iter_mut().enumerate() {
        let enabled = (mask & (1u32 << i)) != 0;

        *led = if enabled {
            rgb(0, LEVELS[i], 0)
        } else {
            rgb(0, 0, 0)
        };
    }
}

fn should_interrupt_boot_blink(shared: &SharedState, last_pulse_request: u64) -> bool {
    shared.rgb_shutdown.load(Ordering::SeqCst)
        || shared.routine_status.load(Ordering::SeqCst) == super::ROUTINE_RUNNING
        || shared.led_pulse_requests.load(Ordering::Relaxed) != last_pulse_request
}

fn render_boot_blink(
    controller: &mut rs_ws281x::Controller,
    shared: &SharedState,
    last_pulse_request: u64,
) -> Result<(), String> {
    for mask in [0x00FF_FFFF, 0, 0x00FF_FFFF, 0] {
        if should_interrupt_boot_blink(shared, last_pulse_request) {
            return Ok(());
        }

        render_self_test_main(controller, mask);

        controller
            .render()
            .map_err(|e| format!("Failed to render boot blink: {e:?}"))?;

        for _ in 0..15 {
            if should_interrupt_boot_blink(shared, last_pulse_request) {
                return Ok(());
            }

            thread::sleep(Duration::from_millis(RGB_REFRESH_MS));
        }
    }

    Ok(())
}

fn render_self_test_main(controller: &mut rs_ws281x::Controller, mask: u32) {
    let leds = controller.leds_mut(0);

    for (i, led) in leds.iter_mut().enumerate() {
        let enabled = (mask & (1u32 << i)) != 0;

        *led = if enabled {
            rgb(0, LEVELS[i % LEVELS.len()], 0)
        } else {
            rgb(0, 0, 0)
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::test_handler;

    #[test]
    fn boot_blink_continues_without_diagnostics() {
        let handler = test_handler();

        assert!(!should_interrupt_boot_blink(&handler.shared, 0,));
    }

    #[test]
    fn boot_blink_yields_to_self_test() {
        let handler = test_handler();

        handler
            .shared
            .routine_status
            .store(crate::ROUTINE_RUNNING, Ordering::SeqCst);

        assert!(should_interrupt_boot_blink(&handler.shared, 0,));
    }

    #[test]
    fn boot_blink_yields_to_pending_pulse() {
        let handler = test_handler();

        handler
            .shared
            .led_pulse_requests
            .fetch_add(1, Ordering::Relaxed);

        assert!(should_interrupt_boot_blink(&handler.shared, 0,));

        assert!(!should_interrupt_boot_blink(&handler.shared, 1,));
    }

    #[test]
    fn boot_blink_yields_to_shutdown() {
        let handler = test_handler();

        handler.shared.rgb_shutdown.store(true, Ordering::SeqCst);

        assert!(should_interrupt_boot_blink(&handler.shared, 0,));
    }

    #[test]
    fn boot_blink_yields_to_pulse_after_retry() {
        let handler = test_handler();
        let last_pulse_request = 3;

        handler
            .shared
            .led_pulse_requests
            .store(4, Ordering::Relaxed);

        assert!(should_interrupt_boot_blink(
            &handler.shared,
            last_pulse_request,
        ));
    }

    #[test]
    fn succesful_render_acknowledges_pulse() {
        let mut last_pulse_request = 0;

        let result = render_and_acknowledge(|| Ok(()), &mut last_pulse_request, 1, true);

        assert!(result.is_ok());
        assert_eq!(last_pulse_request, 1);
    }

    #[test]
    fn failed_render_preserves_pending_pulse() {
        let mut last_pulse_request = 0;

        let result = render_and_acknowledge(
            || Err("Simulated rendering failure".to_string()),
            &mut last_pulse_request,
            1,
            true,
        );

        assert!(result.is_err());
        assert_eq!(last_pulse_request, 0);

        // Simulate a successful rendering attempt after recovery.
        let result = render_and_acknowledge(|| Ok(()), &mut last_pulse_request, 1, true);

        assert!(result.is_ok());
        assert_eq!(last_pulse_request, 1);
    }

    #[test]
    fn deferred_pulse_is_not_acknowledged() {
        let mut last_pulse_request = 0;

        let result = render_and_acknowledge(|| Ok(()), &mut last_pulse_request, 1, false);
        assert!(result.is_ok());
        assert_eq!(last_pulse_request, 0);
    }
}
