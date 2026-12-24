// SPDX-License-Identifier: GPL-3.0-or-later

use anyhow::{anyhow, Result};
use bluer::{Adapter, AdapterEvent, AdapterProperty, Address, Device};
use futures::StreamExt;
use std::collections::HashMap;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout, Duration};
use uuid::Uuid;

use super::protocol::{build_alert_message, install_firmware, write_mp_info, write_weather};
use super::{
    next_bluez_signal, note_disconnected_signal, watch_device_disconnected, BleCommand, BleEvent,
    CallAction, DisconnectReason, MediaPlayerEvent, NoCharacteristicsError, PairingFailedError,
    ANS_CATEGORY_INCOMING_CALL, CHR_BATTERY, CHR_FIRMWARE_REV, CHR_HEART_RATE, CHR_MP_EVENTS,
    CHR_NEW_ALERT, CHR_NOTIFICATION_EVENT, CHR_STEP_COUNT, CONNECT_TIMEOUT_SECS,
};

pub(super) enum ConnectExit {
    UserRequested,
    Shutdown,
    BluetoothOff,
    NewDevice(Address),
}

pub(super) async fn do_connect(
    adapter: &Adapter,
    system_bus: Option<&zbus::Connection>,
    addr: Address,
    tx: &mpsc::Sender<BleEvent>,
    rx: &mut mpsc::Receiver<BleCommand>,
    call_action_tx: &mpsc::Sender<CallAction>,
) -> Result<ConnectExit> {
    let device = adapter.device(addr)?;

    // Subscribe to adapter events early so we detect BT being turned off.
    let mut adapter_events = adapter.events().await?;
    let mut adapter_events_closed = false;

    // InfiniTime needs a bonded (encrypted) link to reconnect reliably; an
    // unbonded GATT connection drops out. Pair first if we have no bond —
    // this drives the passkey prompt via our agent. Treat a failed property
    // read as an error rather than "not paired": a transient D-Bus error must
    // never start a re-pair.
    match device.is_paired().await {
        Ok(true) => {}
        Ok(false) => {
            log::info!("Not bonded to {addr} — starting secure pairing");
            if let Err(e) = device.pair().await {
                log::warn!("Pairing with {addr} failed: {e}");
                return Err(PairingFailedError.into());
            }
            let _ = device.set_trusted(true).await;
            log::info!("Bonded with {addr}");
        }
        Err(e) => return Err(anyhow!("Failed to read pairing state for {addr}: {e}")),
    }

    log::info!("Initiating connection to {addr} (timeout {}s)", CONNECT_TIMEOUT_SECS);

    // Track Connected property changes and BlueZ's Disconnected reason while
    // connecting: A rejected bond establishes a link and then disconnects with
    // Reason.Authentication, whereas an out-of-range attempt never connects.
    let mut prop_stream = device.events().await?;
    let mut disconnect_stream = watch_device_disconnected(system_bus, adapter.name(), addr).await;
    let mut saw_connected = false;
    let mut auth_failure = false;
    let mut prop_stream_closed = false;

    // Connect with timeout, cancellable by Disconnect/Shutdown commands.
    let connect_fut = timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS), device.connect());
    tokio::pin!(connect_fut);
    let connect_result = loop {
        tokio::select! {
            result = &mut connect_fut => break result,
            evt = prop_stream.next(), if !prop_stream_closed => {
                match evt {
                    Some(bluer::DeviceEvent::PropertyChanged(
                        bluer::DeviceProperty::Connected(true)
                    )) => saw_connected = true,
                    Some(_) => {}
                    None => prop_stream_closed = true,
                }
            }
            evt = adapter_events.next(), if !adapter_events_closed => {
                match evt {
                    Some(AdapterEvent::PropertyChanged(AdapterProperty::Powered(false))) => {
                        log::warn!("Bluetooth turned off while connecting to {addr}");
                        let _ = tx.send(BleEvent::BluetoothOff).await;
                        return Ok(ConnectExit::BluetoothOff);
                    }
                    Some(_) => {}
                    None => adapter_events_closed = true,
                }
            }
            msg = next_bluez_signal(&mut disconnect_stream) => {
                match msg {
                    Some(msg) => note_disconnected_signal(&msg, addr, &mut auth_failure),
                    None => disconnect_stream = None,
                }
            }
            Some(cmd) = rx.recv() => {
                match cmd {
                    BleCommand::Disconnect => {
                        log::info!("User cancelled connection attempt to {addr}");
                        let _ = device.disconnect().await;
                        let _ = tx.send(BleEvent::Disconnected { reason: DisconnectReason::UserCancelled }).await;
                        return Ok(ConnectExit::UserRequested);
                    }
                    BleCommand::StartScan => {
                        log::info!("User requested scan, aborting connection attempt to {addr}");
                        let _ = device.disconnect().await;
                        let _ = tx.send(BleEvent::Disconnected { reason: DisconnectReason::UserRequestedScan }).await;
                        return Ok(ConnectExit::UserRequested);
                    }
                    BleCommand::Shutdown => {
                        log::info!("Shutdown during connection attempt to {addr}");
                        let _ = device.disconnect().await;
                        return Ok(ConnectExit::Shutdown);
                    }
                    _ => {} // other commands are ignored while connecting
                }
            }
        }
    };
    match connect_result {
        Err(_) => {
            log::warn!("Connection to {addr} timed out after {}s", CONNECT_TIMEOUT_SECS);
            // Dropping the D-Bus future does not cancel BlueZ's Connect call.
            // Disconnect cancels a pending Connect and prevents it from
            // lingering into the next reconnect attempt.
            let _ = device.disconnect().await;
            return Err(anyhow!("Connection timed out"));
        }
        Ok(Err(e)) => {
            log::warn!("Connection to {addr} failed: {e}");
            let msg = e.to_string();
            // Property/disconnect signals can race the Connect error reply.
            let drain_until = tokio::time::Instant::now() + Duration::from_millis(150);
            loop {
                let remaining = drain_until.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                tokio::select! {
                    _ = sleep(remaining) => break,
                    evt = prop_stream.next(), if !prop_stream_closed => {
                        match evt {
                            Some(bluer::DeviceEvent::PropertyChanged(
                                bluer::DeviceProperty::Connected(true)
                            )) => saw_connected = true,
                            Some(_) => {}
                            None => prop_stream_closed = true,
                        }
                    }
                    msg = next_bluez_signal(&mut disconnect_stream) => {
                        match msg {
                            Some(msg) => note_disconnected_signal(&msg, addr, &mut auth_failure),
                            None => disconnect_stream = None,
                        }
                    }
                }
            }
            let explicit = is_explicit_bond_failure(&msg);
            if auth_failure || (saw_connected && explicit) {
                return Err(BondRejectedError(format!("Connection failed: {e}")).into());
            }
            if saw_connected && msg.contains("le-connection-abort-by-local") {
                log::warn!(
                    "Connection to {addr} dropped after link-up ({msg}) without an authentication-failure reason — not clearing the bond"
                );
            }
            return Err(anyhow!("Connection failed: {e}"));
        }
        Ok(Ok(())) => {
            log::info!("TCP/ACL link established to {addr}");
            drop(disconnect_stream);
        }
    }

    log::debug!("Waiting for GATT service resolution on {addr}");
    // Discover characteristics
    let chars = match discover_characteristics(&device).await {
        Ok(c) => c,
        Err(e) => {
            // Don't leave a half-established connection behind for the next
            // reconnect attempt.
            let _ = device.disconnect().await;
            return Err(e);
        }
    };
    log::info!(
        "Discovered {} GATT characteristics on {addr}",
        chars.len()
    );

    // Show the dashboard immediately with a placeholder — real data arrives below.
    let _ = tx.send(BleEvent::Connected { address: addr, firmware: "…".into() }).await;

    // Read firmware, battery, heart rate and step count in parallel.
    let fw_chr    = chars.get(&CHR_FIRMWARE_REV).cloned();
    let bat_chr   = chars.get(&CHR_BATTERY).cloned();
    let hr_chr    = chars.get(&CHR_HEART_RATE).cloned();
    let steps_chr = chars.get(&CHR_STEP_COUNT).cloned();

    let (firmware, battery, hr, steps) = tokio::join!(
        async move {
            let data = fw_chr?.read().await.ok()?;
            String::from_utf8(data).ok().filter(|s| !s.is_empty())
        },
        async move {
            let data = bat_chr?.read().await.ok()?;
            data.first().copied()
        },
        async move {
            let data = hr_chr?.read().await.ok()?;
            data.get(1).copied()
        },
        async move {
            let data = steps_chr?.read().await.ok()?;
            <[u8; 4]>::try_from(data.as_slice()).ok().map(u32::from_le_bytes)
        },
    );

    let fw = firmware.unwrap_or_else(|| "Unknown".into());
    log::info!("Firmware version: {fw}");
    let _ = tx.send(BleEvent::FirmwareVersion(fw)).await;
    // Tracked locally (not just forwarded) so InstallFirmware can gate on it.
    let mut current_battery = battery;
    if let Some(level) = battery {
        log::debug!("Initial battery level: {level}%");
        let _ = tx.send(BleEvent::BatteryLevel(level)).await;
    }
    if let Some(bpm) = hr {
        log::debug!("Initial heart rate: {bpm} bpm");
        let _ = tx.send(BleEvent::HeartRate(bpm)).await;
    }
    if let Some(count) = steps {
        log::debug!("Initial step count: {count}");
        let _ = tx.send(BleEvent::StepCount(count)).await;
    }

    // Start notify streams (boxed since bluer streams aren't Unpin)
    let mut battery_stream: Option<std::pin::Pin<Box<dyn futures::Stream<Item = Vec<u8>> + Send>>> =
        if let Some(chr) = chars.get(&CHR_BATTERY) {
            match chr.notify().await {
                Ok(s) => { log::debug!("Battery notify subscribed"); Some(Box::pin(s) as _) }
                Err(e) => { log::warn!("Battery notify failed: {e}"); None }
            }
        } else { None };
    let mut hr_stream: Option<std::pin::Pin<Box<dyn futures::Stream<Item = Vec<u8>> + Send>>> =
        if let Some(chr) = chars.get(&CHR_HEART_RATE) {
            match chr.notify().await {
                Ok(s) => { log::debug!("Heart rate notify subscribed"); Some(Box::pin(s) as _) }
                Err(e) => { log::warn!("Heart rate notify failed: {e}"); None }
            }
        } else { None };
    let mut step_stream: Option<std::pin::Pin<Box<dyn futures::Stream<Item = Vec<u8>> + Send>>> =
        if let Some(chr) = chars.get(&CHR_STEP_COUNT) {
            match chr.notify().await {
                Ok(s) => { log::debug!("Step count notify subscribed"); Some(Box::pin(s) as _) }
                Err(e) => { log::warn!("Step count notify failed: {e}"); None }
            }
        } else { None };

    // Media player event stream (button presses from the watch)
    let mut mp_event_stream: Option<std::pin::Pin<Box<dyn futures::Stream<Item = Vec<u8>> + Send>>> =
        if let Some(chr) = chars.get(&CHR_MP_EVENTS) {
            match chr.notify().await {
                Ok(s) => { log::debug!("Media player events subscribed"); Some(Box::pin(s) as _) }
                Err(e) => { log::debug!("Media player events not available: {e}"); None }
            }
        } else { None };

    // Incoming-call response stream (answer/reject/mute pressed on the watch)
    let mut call_event_stream: Option<std::pin::Pin<Box<dyn futures::Stream<Item = Vec<u8>> + Send>>> =
        if let Some(chr) = chars.get(&CHR_NOTIFICATION_EVENT) {
            match chr.notify().await {
                Ok(s) => { log::debug!("Call event notify subscribed"); Some(Box::pin(s) as _) }
                Err(e) => { log::debug!("Call event notify not available: {e}"); None }
            }
        } else { None };

    let alert_chr = chars.get(&CHR_NEW_ALERT).cloned();

    // Poll the link directly too — BlueZ property-change events aren't always
    // delivered, and missing a disconnect would wedge us "connected" (writes
    // start failing with Not connected while the dashboard looks fine).
    // Fallback only (BlueZ property events are normally immediate); keep this
    // gentle so background operation doesn't wake the CPU every few seconds.
    let mut health = tokio::time::interval(Duration::from_secs(10));
    health.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    log::info!("Connected and streaming data from {addr}");

    // Connected event loop
    loop {
        tokio::select! {
            _ = health.tick() => {
                if !device.is_connected().await.unwrap_or(false) {
                    log::warn!("Device {addr} no longer connected (health poll)");
                    let _ = tx.send(BleEvent::Disconnected {
                        reason: DisconnectReason::WatchDisconnected,
                    }).await;
                    return Err(anyhow!("Device disconnected"));
                }
            }
            val = next_or_pending(&mut battery_stream) => {
                if let Some(&v) = val.first() {
                    log::debug!("Battery update: {v}%");
                    current_battery = Some(v);
                    let _ = tx.send(BleEvent::BatteryLevel(v)).await;
                }
            }
            val = next_or_pending(&mut hr_stream) => {
                if let Some(&v) = val.get(1) {
                    log::debug!("Heart rate update: {v} bpm");
                    let _ = tx.send(BleEvent::HeartRate(v)).await;
                }
            }
            val = next_or_pending(&mut step_stream) => {
                if let Ok(bytes) = <[u8; 4]>::try_from(val.as_slice()) {
                    let _ = tx.send(BleEvent::StepCount(u32::from_le_bytes(bytes))).await;
                }
            }
            val = next_or_pending(&mut mp_event_stream) => {
                if let Some(&v) = val.first() {
                    if let Some(evt) = MediaPlayerEvent::from_raw(v) {
                        log::debug!("Media player event: {:?}", evt);
                        let _ = tx.send(BleEvent::MediaPlayerEvent(evt)).await;
                    }
                }
            }
            val = next_or_pending(&mut call_event_stream) => {
                if let Some(&v) = val.first() {
                    if let Some(action) = CallAction::from_event(v) {
                        log::info!("Call action from watch: {:?}", action);
                        let _ = call_action_tx.try_send(action);
                    }
                }
            }
            evt = prop_stream.next() => {
                match evt {
                    Some(bluer::DeviceEvent::PropertyChanged(
                        bluer::DeviceProperty::Connected(false)
                    )) => {
                        log::warn!("Device {addr} reported Connected=false via property stream");
                        let _ = tx.send(BleEvent::Disconnected {
                            reason: DisconnectReason::WatchDisconnected,
                        }).await;
                        return Err(anyhow!("Device disconnected"));
                    }
                    Some(bluer::DeviceEvent::PropertyChanged(prop)) => {
                        log::debug!("Device property changed: {prop:?}");
                    }
                    None => {
                        log::warn!("Property event stream for {addr} ended unexpectedly");
                        let _ = tx.send(BleEvent::Disconnected {
                            reason: DisconnectReason::ConnectionLost,
                        }).await;
                        return Err(anyhow!("Property stream ended"));
                    }
                }
            }
            Some(cmd) = rx.recv() => {
                match cmd {
                    BleCommand::Disconnect => {
                        log::info!("User requested disconnect from {addr}");
                        let _ = device.disconnect().await;
                        let _ = tx.send(BleEvent::Disconnected {
                            reason: DisconnectReason::UserDisconnected,
                        }).await;
                        return Ok(ConnectExit::UserRequested);
                    }
                    BleCommand::Connect(new_addr) => {
                        log::info!("Switching device from {addr} to {new_addr}");
                        let _ = device.disconnect().await;
                        let _ = tx.send(BleEvent::Disconnected {
                            reason: DisconnectReason::SwitchingDevice,
                        }).await;
                        return Ok(ConnectExit::NewDevice(new_addr));
                    }
                    BleCommand::SendNotification { title, body } => {
                        log::debug!("Sending alert: '{title}'");
                        if let Some(ref chr) = alert_chr {
                            let msg = build_alert_message(0x00, &title, &body);
                            if let Err(e) = chr.write(&msg).await {
                                log::warn!("Alert write failed: {e}");
                            }
                        }
                    }
                    BleCommand::SendMpInfo(info) => {
                        write_mp_info(&chars, &info).await;
                    }
                    BleCommand::SendWeather(data) => {
                        if let Err(e) = write_weather(&chars, &data).await {
                            log::warn!("Weather write failed: {e}");
                        }
                    }
                    BleCommand::IncomingCall { name, number } => {
                        // Category "Call" makes InfiniTime show the answer/reject screen.
                        let (title, body) = if name.is_empty() {
                            (number.as_str(), "")
                        } else {
                            (name.as_str(), number.as_str())
                        };
                        if let Some(ref chr) = alert_chr {
                            let msg = build_alert_message(ANS_CATEGORY_INCOMING_CALL, title, body);
                            if let Err(e) = chr.write(&msg).await {
                                log::warn!("Call alert write failed: {e}");
                            }
                        }
                    }
                    BleCommand::InstallFirmware(package) => {
                        // ponytail: blocks this event loop for the ~1min transfer,
                        // same tradeoff pinetime-furios makes — a DFU-in-progress
                        // watch shouldn't be juggling other commands anyway.
                        install_firmware(&chars, &tx, current_battery, package).await;
                    }
                    BleCommand::RequestUpdate => {
                        log::info!("RequestUpdate: re-reading all characteristics for {addr}");
                        let fw_chr    = chars.get(&CHR_FIRMWARE_REV).cloned();
                        let bat_chr   = chars.get(&CHR_BATTERY).cloned();
                        let hr_chr    = chars.get(&CHR_HEART_RATE).cloned();
                        let steps_chr = chars.get(&CHR_STEP_COUNT).cloned();
                        let tx2 = tx.clone();
                        tokio::spawn(async move {
                            if let Some(chr) = fw_chr {
                                if let Ok(data) = chr.read().await {
                                    if let Ok(fw) = String::from_utf8(data) {
                                        let _ = tx2.send(BleEvent::FirmwareVersion(fw)).await;
                                    }
                                }
                            }
                            if let Some(chr) = bat_chr {
                                if let Ok(data) = chr.read().await {
                                    if let Some(&v) = data.first() {
                                        let _ = tx2.send(BleEvent::BatteryLevel(v)).await;
                                    }
                                }
                            }
                            if let Some(chr) = hr_chr {
                                if let Ok(data) = chr.read().await {
                                    if let Some(&v) = data.get(1) {
                                        let _ = tx2.send(BleEvent::HeartRate(v)).await;
                                    }
                                }
                            }
                            if let Some(chr) = steps_chr {
                                if let Ok(data) = chr.read().await {
                                    if let Ok(bytes) = <[u8; 4]>::try_from(data.as_slice()) {
                                        let _ = tx2.send(BleEvent::StepCount(u32::from_le_bytes(bytes))).await;
                                    }
                                }
                            }
                        });
                    }
                    BleCommand::Shutdown => {
                        log::info!("Shutdown requested while connected to {addr}");
                        let _ = device.disconnect().await;
                        return Ok(ConnectExit::Shutdown);
                    }
                    _ => {}
                }
            }
            evt = adapter_events.next() => {
                match evt {
                    Some(AdapterEvent::PropertyChanged(AdapterProperty::Powered(false))) => {
                        log::warn!("Bluetooth turned off while connected to {addr}");
                        let _ = tx.send(BleEvent::BluetoothOff).await;
                        return Err(anyhow!("Bluetooth adapter powered off"));
                    }
                    None => {
                        log::warn!("Adapter event stream ended while connected to {addr}");
                        let _ = tx.send(BleEvent::Disconnected {
                            reason: DisconnectReason::BluetoothUnavailable,
                        }).await;
                        return Err(anyhow!("Adapter event stream ended"));
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Helper: await next item from an Option<Pin<Box<Stream>>>, or pend forever if None.
async fn next_or_pending(
    stream: &mut Option<std::pin::Pin<Box<dyn futures::Stream<Item = Vec<u8>> + Send>>>,
) -> Vec<u8> {
    match stream.as_mut() {
        Some(s) => match s.next().await {
            Some(v) => v,
            None => std::future::pending().await,
        },
        None => std::future::pending().await,
    }
}

async fn discover_characteristics(
    device: &Device,
) -> Result<HashMap<Uuid, bluer::gatt::remote::Characteristic>> {
    // Wait for services to be resolved (up to 5 s total, 100 ms steps).
    let mut resolved = false;
    for i in 0..50 {
        match device.is_services_resolved().await {
            Ok(true) => {
                log::debug!("GATT services resolved after {}ms", i * 100);
                resolved = true;
                break;
            }
            Ok(false) => {}
            Err(e) => log::warn!("is_services_resolved error: {e}"),
        }
        sleep(Duration::from_millis(100)).await;
    }
    if !resolved {
        log::warn!("Services not resolved after 5s — proceeding anyway");
    }

    let mut map = HashMap::new();
    for service in device.services().await? {
        for chr in service.characteristics().await? {
            let uuid = chr.uuid().await?;
            map.insert(uuid, chr);
        }
    }

    if map.is_empty() {
        return Err(NoCharacteristicsError.into());
    }
    Ok(map)
}

/// Indicates that a connection was actually established and then failed with a
/// BlueZ error that can mean the watch rejected the stored LTK. This is separate
/// from a plain `le-connection-abort-by-local`, which BlueZ also returns when no
/// advertising report was seen at all (watch out of range).
#[derive(Debug)]
pub(super) struct BondRejectedError(String);

impl std::fmt::Display for BondRejectedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BondRejectedError {}

/// BlueZ errors that explicitly identify a missing/rejected bond key.
///
/// Deliberately excludes `le-connection-abort-by-local`: BlueZ uses that
/// generic error for connect timeouts, out-of-range attempts and link loss as
/// well as encryption failures, so it is not proof that the bond is stale.
fn is_explicit_bond_failure(err: &str) -> bool {
    let err = err.to_ascii_lowercase();
    err.contains("key missing")
        || err.contains("key-missing")
        || err.contains("authentication fail")
}

#[cfg(test)]
mod tests {
    use super::is_explicit_bond_failure;

    #[test]
    fn generic_le_abort_is_not_a_bond_failure() {
        assert!(!is_explicit_bond_failure("le-connection-abort-by-local"));
    }

    #[test]
    fn explicit_key_and_auth_errors_are_bond_failures() {
        assert!(is_explicit_bond_failure("le-connection-key-missing"));
        assert!(is_explicit_bond_failure("br-connection-key-missing"));
        assert!(is_explicit_bond_failure(
            "Connection failed: PIN or Key Missing"
        ));
        assert!(is_explicit_bond_failure(
            "Connection failed: Authentication Failure"
        ));
    }
}
