// SPDX-License-Identifier: GPL-3.0-or-later
// BLE connection manager for InfiniTime watches.
// Handles discovery, connection, characteristic I/O, and reconnection with backoff.

use anyhow::Result;
use bluer::agent::{Agent, ReqError, RequestConfirmation, RequestPasskey};
use bluer::{Adapter, AdapterEvent, AdapterProperty, Address};
use futures::{Stream, StreamExt};
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{sleep, timeout, Duration};
use uuid::Uuid;

use crate::weather::WeatherData;

mod connection;
mod cts;
mod protocol;

use connection::{BondRejectedError, ConnectExit, do_connect};
use cts::start_current_time_service;

// Standard BLE UUIDs
const SRV_CURRENT_TIME: Uuid = uuid::uuid!("00001805-0000-1000-8000-00805f9b34fb");
const CHR_CURRENT_TIME: Uuid = uuid::uuid!("00002a2b-0000-1000-8000-00805f9b34fb");
const CHR_BATTERY: Uuid = uuid::uuid!("00002a19-0000-1000-8000-00805f9b34fb");
const CHR_FIRMWARE_REV: Uuid = uuid::uuid!("00002a26-0000-1000-8000-00805f9b34fb");
const CHR_HEART_RATE: Uuid = uuid::uuid!("00002a37-0000-1000-8000-00805f9b34fb");
const CHR_NEW_ALERT: Uuid = uuid::uuid!("00002a46-0000-1000-8000-00805f9b34fb");

// InfiniTime custom UUIDs
const CHR_STEP_COUNT: Uuid = uuid::uuid!("00030001-78fc-48fe-8e23-433b3a1942d0");
const CHR_SIMPLE_WEATHER: Uuid = uuid::uuid!("00050001-78fc-48fe-8e23-433b3a1942d0");
/// InfiniTime Alert Notification Service: reports the watch's response
/// (answer/reject/mute) to an incoming-call alert.
const CHR_NOTIFICATION_EVENT: Uuid = uuid::uuid!("00020001-78fc-48fe-8e23-433b3a1942d0");

/// ANS category that makes InfiniTime show the answer/reject call screen.
const ANS_CATEGORY_INCOMING_CALL: u8 = 0x03;

// Nordic Legacy DFU service UUIDs
const CHR_DFU_CONTROL_POINT: Uuid = uuid::uuid!("00001531-1212-efde-1523-785feabcd123");
const CHR_DFU_PACKET: Uuid = uuid::uuid!("00001532-1212-efde-1523-785feabcd123");

/// Minimum battery level required before starting a flash — a dead battery
/// mid-DFU can leave the watch unbootable.
const MIN_DFU_BATTERY: u8 = 30;

// InfiniTime Media Player service UUIDs
const CHR_MP_EVENTS: Uuid = uuid::uuid!("00000001-78fc-48fe-8e23-433b3a1942d0");
const CHR_MP_STATUS: Uuid = uuid::uuid!("00000002-78fc-48fe-8e23-433b3a1942d0");
const CHR_MP_ARTIST: Uuid = uuid::uuid!("00000003-78fc-48fe-8e23-433b3a1942d0");
const CHR_MP_TRACK: Uuid = uuid::uuid!("00000004-78fc-48fe-8e23-433b3a1942d0");
const CHR_MP_ALBUM: Uuid = uuid::uuid!("00000005-78fc-48fe-8e23-433b3a1942d0");
const CHR_MP_POSITION: Uuid = uuid::uuid!("00000006-78fc-48fe-8e23-433b3a1942d0");
const CHR_MP_DURATION: Uuid = uuid::uuid!("00000007-78fc-48fe-8e23-433b3a1942d0");
const CHR_MP_SPEED: Uuid = uuid::uuid!("0000000a-78fc-48fe-8e23-433b3a1942d0");
const CHR_MP_REPEAT: Uuid = uuid::uuid!("0000000b-78fc-48fe-8e23-433b3a1942d0");
const CHR_MP_SHUFFLE: Uuid = uuid::uuid!("0000000c-78fc-48fe-8e23-433b3a1942d0");

// Reconnection parameters
const BASE_DELAY_SECS: u64 = 1;
const MAX_DELAY_SECS: u64 = 60;
const CONNECT_TIMEOUT_SECS: u64 = 15;

const DEVICE_NAME: &str = "InfiniTime";

/// Await the next adapter event, or stay pending if there is no event stream.
async fn next_adapter_event<S>(events: &mut Option<S>) -> Option<AdapterEvent>
where
    S: Stream<Item = AdapterEvent> + Unpin,
{
    match events {
        Some(stream) => stream.next().await,
        None => std::future::pending().await,
    }
}

type BluezSignalStream = Pin<Box<dyn Stream<Item = zbus::Message> + Send>>;

async fn next_bluez_signal(stream: &mut Option<BluezSignalStream>) -> Option<zbus::Message> {
    match stream.as_mut() {
        Some(s) => s.next().await,
        None => std::future::pending().await,
    }
}

/// Subscribe to BlueZ's Device1.Disconnected signal for this device. The signal
/// carries the actual disconnect reason (Authentication, Timeout, Local, ...),
/// which is much more reliable than guessing from the generic Connect error.
async fn watch_device_disconnected(
    system_bus: Option<&zbus::Connection>,
    adapter_name: &str,
    addr: Address,
) -> Option<BluezSignalStream> {
    let conn = system_bus?;
    let path = format!(
        "/org/bluez/{}/dev_{}",
        adapter_name,
        addr.to_string().replace(':', "_")
    );
    let proxy = match zbus::Proxy::new(conn, "org.bluez", path.as_str(), "org.bluez.Device1").await {
        Ok(p) => p,
        Err(e) => {
            log::debug!("Cannot watch BlueZ Disconnected signal for {addr}: {e}");
            return None;
        }
    };
    match proxy.receive_signal("Disconnected").await {
        Ok(stream) => {
            log::debug!("Watching BlueZ Disconnected reason for {addr}");
            Some(Box::pin(stream) as BluezSignalStream)
        }
        Err(e) => {
            log::debug!("Cannot subscribe to BlueZ Disconnected signal for {addr}: {e}");
            None
        }
    }
}

fn note_disconnected_signal(msg: &zbus::Message, addr: Address, auth_failure: &mut bool) {
    match msg.body().deserialize::<(String, String)>() {
        Ok((reason, detail)) => {
            log::debug!("BlueZ Disconnected for {addr}: {reason} ({detail})");
            if reason == "org.bluez.Reason.Authentication" {
                *auth_failure = true;
            }
        }
        Err(e) => log::debug!("Could not parse BlueZ Disconnected signal for {addr}: {e}"),
    }
}

/// Waits until the Bluetooth adapter is powered on.
/// Sends `BleEvent::BluetoothOff` while waiting so the UI can inform the user.
/// Returns `false` if a shutdown command is received and the task should exit.
async fn wait_for_bluetooth_on(
    adapter: &Adapter,
    tx: &mpsc::Sender<BleEvent>,
    rx: &mut mpsc::Receiver<BleCommand>,
    emit_ready: bool,
    pending_cmds: &mut VecDeque<BleCommand>,
) -> bool {
    match adapter.is_powered().await {
        Ok(true) | Err(_) => return true,
        Ok(false) => {}
    }

    log::warn!("Bluetooth is off — waiting for user to enable it");
    let _ = tx.send(BleEvent::BluetoothOff).await;

    let mut events = match adapter.events().await {
        Ok(e) => Some(e),
        Err(e) => {
            log::error!("Cannot subscribe to adapter events: {e} — falling back to polling");
            None
        }
    };

    // Re-check after subscribing so we can't miss a power-on between the first
    // check and signal subscription.
    if adapter.is_powered().await.unwrap_or(false) {
        log::info!("Bluetooth turned on");
        if emit_ready {
            let _ = tx.send(BleEvent::BluetoothReady).await;
        }
        return true;
    }

    let mut poll = tokio::time::interval(Duration::from_secs(2));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            event = next_adapter_event(&mut events) => {
                match event {
                    Some(AdapterEvent::PropertyChanged(AdapterProperty::Powered(true))) => {
                        log::info!("Bluetooth turned on — resuming");
                        if emit_ready {
                            let _ = tx.send(BleEvent::BluetoothReady).await;
                        }
                        return true;
                    }
                    Some(_) => {}
                    None => {
                        log::warn!("Adapter event stream ended while waiting for Bluetooth — falling back to polling");
                        events = None;
                    }
                }
            }
            _ = poll.tick() => {
                if adapter.is_powered().await.unwrap_or(false) {
                    log::info!("Bluetooth turned on");
                    if emit_ready {
                        let _ = tx.send(BleEvent::BluetoothReady).await;
                    }
                    return true;
                }
            }
            cmd = rx.recv() => {
                match cmd {
                    Some(BleCommand::Shutdown) | None => return false,
                    Some(cmd) => pending_cmds.push_back(cmd),
                }
            }
        }
    }
}

async fn wait_reconnect_delay(
    adapter: &Adapter,
    delay_secs: u64,
    rx: &mut mpsc::Receiver<BleCommand>,
) -> ReconnectWait {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(delay_secs);
    let mut events = match adapter.events().await {
        Ok(e) => Some(e),
        Err(e) => {
            log::warn!("Cannot subscribe to adapter events during reconnect wait: {e}");
            None
        }
    };
    if !adapter.is_powered().await.unwrap_or(true) {
        return ReconnectWait::BluetoothOff;
    }
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return ReconnectWait::Elapsed,
            cmd = rx.recv() => match cmd {
                Some(BleCommand::Disconnect) => return ReconnectWait::Disconnect,
                Some(BleCommand::StartScan) => return ReconnectWait::StartScan,
                Some(BleCommand::Connect(addr)) => return ReconnectWait::Connect(addr),
                Some(BleCommand::Shutdown) | None => return ReconnectWait::Shutdown,
                Some(_) => {}
            },
            evt = next_adapter_event(&mut events) => {
                match evt {
                    Some(AdapterEvent::PropertyChanged(AdapterProperty::Powered(false))) => {
                        return ReconnectWait::BluetoothOff;
                    }
                    Some(_) => {}
                    None => events = None,
                }
            }
        }
    }
}

enum ReconnectWait {
    Elapsed,
    BluetoothOff,
    Disconnect,
    StartScan,
    Connect(Address),
    Shutdown,
}

/// Why a connection/discovery session ended or was stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisconnectReason {
    /// The user cancelled or disconnected, or requested a scan.
    UserCancelled,
    UserRequestedScan,
    UserDisconnected,
    /// The user picked a different device.
    SwitchingDevice,
    /// Pairing was cancelled, rejected, or failed.
    PairingFailed,
    /// The watch dropped the link or the link disappeared.
    WatchDisconnected,
    ConnectionLost,
    BluetoothUnavailable,
}

impl std::fmt::Display for DisconnectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::UserCancelled => "User cancelled",
            Self::UserRequestedScan => "User requested scan",
            Self::UserDisconnected => "User disconnected",
            Self::SwitchingDevice => "Switching device",
            Self::PairingFailed => "Pairing failed or cancelled",
            Self::WatchDisconnected => "Watch disconnected",
            Self::ConnectionLost => "Connection lost",
            Self::BluetoothUnavailable => "Bluetooth unavailable",
        };
        f.write_str(text)
    }
}

/// Status/progress of a firmware flash operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirmwareUpdateStatus {
    Flashing,
    Rebooting,
    Failed(String),
}

/// Events sent from BLE manager to the UI.
#[derive(Debug, Clone)]
pub enum BleEvent {
    Scanning,
    DeviceFound {
        address: Address,
        name: String,
        rssi: Option<i16>,
    },
    Connected {
        address: Address,
        firmware: String,
    },
    FirmwareVersion(String),
    Disconnected {
        reason: DisconnectReason,
    },
    BatteryLevel(u8),
    HeartRate(u8),
    StepCount(u32),
    Error(String),
    BluetoothOff,
    BluetoothReady,
    Reconnecting {
        attempt: u32,
        delay_secs: u64,
    },
    MediaPlayerEvent(MediaPlayerEvent),
    /// 0..=100 progress of an in-progress firmware flash.
    FirmwareUpdateProgress(u8),
    /// Firmware update stage/status.
    FirmwareUpdateStatus(FirmwareUpdateStatus),
    /// The watch is displaying a 6-digit pairing code; the UI should prompt for it.
    PasskeyRequested,
}

/// Media player button event from the watch.
#[derive(Debug, Clone)]
pub enum MediaPlayerEvent {
    AppOpened,
    Play,
    Pause,
    Next,
    Previous,
    VolumeUp,
    VolumeDown,
}

impl MediaPlayerEvent {
    pub fn from_raw(v: u8) -> Option<Self> {
        match v {
            0xe0 => Some(MediaPlayerEvent::AppOpened),
            0x00 => Some(MediaPlayerEvent::Play),
            0x01 => Some(MediaPlayerEvent::Pause),
            0x03 => Some(MediaPlayerEvent::Next),
            0x04 => Some(MediaPlayerEvent::Previous),
            0x05 => Some(MediaPlayerEvent::VolumeUp),
            0x06 => Some(MediaPlayerEvent::VolumeDown),
            _ => None,
        }
    }
}

/// A response to an incoming call, pressed on the watch.
#[derive(Clone, Copy, Debug)]
pub enum CallAction {
    Answer,
    Reject,
    Mute,
}

impl CallAction {
    /// Map an InfiniTime Notification Event byte to a call action.
    pub fn from_event(byte: u8) -> Option<CallAction> {
        match byte {
            0x00 => Some(CallAction::Reject),
            0x01 => Some(CallAction::Answer),
            0x02 => Some(CallAction::Mute),
            _ => None,
        }
    }
}

/// Media track info sent to the watch's media player service.
#[derive(Debug, Default, Clone)]
pub struct MpInfo {
    pub artist: Option<String>,
    pub album: Option<String>,
    pub track: Option<String>,
    pub playing: Option<bool>,
    pub position: Option<u32>,
    pub duration: Option<u32>,
    pub speed: Option<f32>,
    pub repeat: Option<bool>,
    pub shuffle: Option<bool>,
}

/// Commands sent from UI to BLE manager.
#[derive(Debug)]
pub enum BleCommand {
    StartScan,
    Connect(Address),
    Disconnect,
    SendNotification { title: String, body: String },
    /// Re-read all characteristic values and re-emit the corresponding events.
    /// Used when the GUI opens and takes over an already-connected service session.
    RequestUpdate,
    Shutdown,
    /// Send media player info to the watch.
    SendMpInfo(MpInfo),
    /// Push weather data to the watch's Simple Weather Service.
    SendWeather(WeatherData),
    /// Flash a downloaded DFU package to the watch.
    InstallFirmware(crate::updater::DfuPackage),
    /// Show an incoming call on the watch (answer/reject screen).
    IncomingCall { name: String, number: String },
}

/// Shared slot resolving an in-flight pairing passkey request. Accessed
/// directly (not via BleCommand) because the BLE task is blocked inside
/// `device.pair()` while waiting for the code — a queued command would deadlock.
type PasskeySlot = Arc<Mutex<Option<oneshot::Sender<u32>>>>;

/// Handle for sending commands to the BLE task from the UI (glib) thread.
#[derive(Clone, Debug)]
pub struct BleHandle {
    cmd_tx: mpsc::Sender<BleCommand>,
    passkey_slot: PasskeySlot,
}

impl BleHandle {
    /// Send a command to the BLE manager. Non-blocking, drops if full.
    pub fn send(&self, cmd: BleCommand) {
        let _ = self.cmd_tx.try_send(cmd);
    }

    /// Provide the passkey shown on the watch to an in-flight pairing request.
    pub fn provide_passkey(&self, code: u32) {
        if let Some(tx) = self.passkey_slot.lock().unwrap().take() {
            let _ = tx.send(code);
        }
    }

    /// Cancel an in-flight passkey request (user dismissed the dialog).
    pub fn cancel_passkey(&self) {
        // Dropping the sender makes the agent answer Canceled to BlueZ.
        let _ = self.passkey_slot.lock().unwrap().take();
    }
}

/// Spawn the BLE manager on the given tokio runtime.
/// Returns a command handle and a receiver for BLE events.
/// Watch-pressed call actions (answer/reject/mute) are forwarded to `call_action_tx`.
pub fn spawn(
    rt: &tokio::runtime::Runtime,
    call_action_tx: mpsc::Sender<CallAction>,
) -> (BleHandle, mpsc::Receiver<BleEvent>) {
    let (event_tx, event_rx) = mpsc::channel(64);
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let passkey_slot = PasskeySlot::default();
    rt.spawn(ble_task(event_tx, cmd_rx, passkey_slot.clone(), call_action_tx));
    (BleHandle { cmd_tx, passkey_slot }, event_rx)
}

/// Main BLE task — runs on tokio, manages state machine.
async fn ble_task(
    tx: mpsc::Sender<BleEvent>,
    mut rx: mpsc::Receiver<BleCommand>,
    passkey_slot: PasskeySlot,
    call_action_tx: mpsc::Sender<CallAction>,
) {
    log::info!("BLE task started");

    let session = match bluer::Session::new().await {
        Ok(s) => s,
        Err(e) => {
            log::error!("Bluetooth session init failed: {e}");
            let _ = tx.send(BleEvent::Error(format!("Bluetooth init failed: {e}"))).await;
            return;
        }
    };
    let adapter = match session.default_adapter().await {
        Ok(a) => {
            log::info!(
                "Using Bluetooth adapter: {} (addr {})",
                a.name(),
                a.address().await.unwrap_or_default()
            );
            a
        }
        Err(e) => {
            log::error!("No Bluetooth adapter available: {e}");
            let _ = tx.send(BleEvent::Error(format!("No Bluetooth adapter: {e}"))).await;
            return;
        }
    };

    // Used to observe BlueZ's Device1.Disconnected reason (e.g.
    // org.bluez.Reason.Authentication) for diagnosing rejected bonds.
    let system_bus = match zbus::Connection::system().await {
        Ok(conn) => Some(conn),
        Err(e) => {
            log::warn!("Cannot connect to system bus for BlueZ disconnect reasons: {e}");
            None
        }
    };

    let mut pending_cmds: VecDeque<BleCommand> = VecDeque::new();

    // Wait for Bluetooth to be powered on before proceeding.
    if !wait_for_bluetooth_on(&adapter, &tx, &mut rx, true, &mut pending_cmds).await {
        return; // shutdown requested while waiting
    }
    log::info!("Adapter is powered on");

    // Start the local Current Time Service so InfiniTime can sync its clock on connect.
    let _cts_handle = match start_current_time_service(&adapter).await {
        Ok(h) => {
            log::info!("Current Time Service registered (watch will sync time on connect)");
            Some(h)
        }
        Err(e) => {
            log::warn!("Failed to register Current Time Service: {e} (time sync unavailable)");
            None
        }
    };

    // KeyboardDisplay pairing agent: InfiniTime shows a 6-digit code, the user
    // types it into the app. Without this the system agent negotiates Just-Works
    // (NoInputNoOutput), whose bonds reconnect unreliably on InfiniTime.
    let _agent = match session
        .register_agent(make_agent(passkey_slot, tx.clone()))
        .await
    {
        Ok(h) => Some(h),
        Err(e) => {
            log::warn!("Could not register pairing agent: {e} — relying on system agent");
            None
        }
    };

    let mut auto_addr: Option<Address> = None;
    let mut attempts: u32 = 0;
    let mut user_disconnected = false;
    let mut needs_rescan = false;
    let mut bond_reject_streak: u32 = 0;

    loop {
        // Commands received while we were waiting for Bluetooth to be turned
        // on were queued instead of dropped, so apply them now.
        while let Some(cmd) = pending_cmds.pop_front() {
            match cmd {
                BleCommand::Shutdown => {
                    log::info!("BLE task received shutdown while waiting for Bluetooth");
                    return;
                }
                BleCommand::Connect(addr) => {
                    log::info!("User requested connect to {addr} (queued while Bluetooth off)");
                    auto_addr = Some(addr);
                    attempts = 0;
                    needs_rescan = false;
                    user_disconnected = false;
                    bond_reject_streak = 0;
                }
                BleCommand::Disconnect => {
                    if auto_addr.is_some() {
                        log::info!("User cancelled reconnect (queued while Bluetooth off)");
                        auto_addr = None;
                        user_disconnected = true;
                        attempts = 0;
                        needs_rescan = false;
                        bond_reject_streak = 0;
                        let _ = tx
                            .send(BleEvent::Disconnected { reason: DisconnectReason::UserCancelled })
                            .await;
                    }
                }
                BleCommand::StartScan => {
                    log::info!("User requested scan (queued while Bluetooth off)");
                    auto_addr = None;
                    user_disconnected = true;
                    attempts = 0;
                    needs_rescan = false;
                    bond_reject_streak = 0;
                    log::info!("Starting BLE scan");
                    let _ = tx.send(BleEvent::Scanning).await;
                    if let Err(e) = do_scan(&adapter, &tx).await {
                        log::error!("Scan error: {e}");
                        let _ = tx.send(BleEvent::Error(format!("Scan error: {e}"))).await;
                    }
                }
                _ => {}
            }
        }

        // If we should auto-reconnect, do so after backoff
        if let (Some(addr), false) = (auto_addr, user_disconnected) {
            // Pause the entire reconnect state machine while Bluetooth is off.
            // Do this before emitting Reconnecting so the UI keeps showing the
            // Bluetooth-off screen and no connection attempts happen.
            if !adapter.is_powered().await.unwrap_or(true) {
                log::warn!("Bluetooth is off — pausing reconnect attempts for {addr}");
                attempts = 0;
                bond_reject_streak = 0;
                // Don't emit BluetoothReady — the Reconnecting event below handles the UI.
                if !wait_for_bluetooth_on(&adapter, &tx, &mut rx, false, &mut pending_cmds).await {
                    return;
                }
                continue;
            }

            if attempts > 0 {
                let delay = reconnect_delay(attempts);
                log::info!("Reconnect attempt {attempts} — waiting {delay}s before retrying {addr}");
                let _ = tx.send(BleEvent::Reconnecting { attempt: attempts, delay_secs: delay }).await;
                match wait_reconnect_delay(&adapter, delay, &mut rx).await {
                    ReconnectWait::Elapsed => {
                        log::debug!("Reconnect backoff elapsed, proceeding");
                    }
                    ReconnectWait::BluetoothOff => {
                        log::warn!("Bluetooth turned off during reconnect wait — pausing");
                        attempts = 0;
                        bond_reject_streak = 0;
                        // Don't emit BluetoothReady — the Reconnecting event below handles the UI.
                        if !wait_for_bluetooth_on(&adapter, &tx, &mut rx, false, &mut pending_cmds).await {
                            return;
                        }
                        continue;
                    }
                    ReconnectWait::Disconnect => {
                        log::info!("User cancelled reconnect");
                        auto_addr = None;
                        user_disconnected = true;
                        attempts = 0;
                        needs_rescan = false;
                        bond_reject_streak = 0;
                        let _ = tx.send(BleEvent::Disconnected { reason: DisconnectReason::UserCancelled }).await;
                        continue;
                    }
                    ReconnectWait::StartScan => {
                        log::info!("User requested device scan, cancelling reconnect");
                        auto_addr = None;
                        user_disconnected = true;
                        attempts = 0;
                        needs_rescan = false;
                        bond_reject_streak = 0;
                        let _ = tx.send(BleEvent::Disconnected { reason: DisconnectReason::UserRequestedScan }).await;
                        continue;
                    }
                    ReconnectWait::Shutdown => {
                        log::info!("BLE task shutting down during reconnect wait");
                        return;
                    }
                    ReconnectWait::Connect(new_addr) => {
                        log::info!("User requested new device {new_addr} during reconnect wait");
                        auto_addr = Some(new_addr);
                        attempts = 0;
                        needs_rescan = false;
                        user_disconnected = false;
                        bond_reject_streak = 0;
                        continue;
                    }
                }
            }

            // Re-check right before scanning/connecting (covers power-off races).
            // Don't emit BluetoothReady — the Reconnecting event below handles the UI.
            if !adapter.is_powered().await.unwrap_or(true) {
                attempts = 0;
                bond_reject_streak = 0;
                if !wait_for_bluetooth_on(&adapter, &tx, &mut rx, false, &mut pending_cmds).await {
                    return;
                }
                continue;
            }

            // BlueZ evicts device D-Bus objects after repeated failures. Re-scan now (after
            // the backoff) so the object is fresh when we immediately attempt to connect.
            if needs_rescan {
                log::info!("BlueZ dropped device object for {addr} — rescanning to refresh cache");
                let _ = do_scan(&adapter, &tx).await;
                needs_rescan = false;
            }

            log::info!("Connecting to {addr} (attempt {})", attempts + 1);

            // Tell the UI we're now actively attempting a connection.
            let _ = tx.send(BleEvent::Reconnecting { attempt: attempts + 1, delay_secs: 0 }).await;

            // Attempt connection
            match do_connect(&adapter, system_bus.as_ref(), addr, &tx, &mut rx, &call_action_tx).await {
                Ok(ConnectExit::UserRequested) => {
                    log::info!("Disconnected by user request");
                    auto_addr = None;
                    user_disconnected = true;
                    attempts = 0;
                    bond_reject_streak = 0;
                }
                Ok(ConnectExit::Shutdown) => {
                    log::info!("BLE task shutting down");
                    return;
                }
                Ok(ConnectExit::BluetoothOff) => {
                    log::info!("Connection attempt paused: Bluetooth turned off");
                    attempts = 0;
                    bond_reject_streak = 0;
                }
                Ok(ConnectExit::NewDevice(new_addr)) => {
                    log::info!("Switching to new device {new_addr}");
                    auto_addr = Some(new_addr);
                    attempts = 0;
                    user_disconnected = false;
                    bond_reject_streak = 0;
                }
                Err(e) => {
                    let err = e.to_string();
                    log::warn!("Connection attempt {} failed: {e}", attempts + 1);
                    if e.downcast_ref::<PairingFailedError>().is_some() {
                        // Pairing failed or was cancelled — don't silently fall
                        // through to an unbonded connection (unreliable on
                        // InfiniTime, and looks like pairing succeeded). Stop
                        // auto-reconnecting; the next explicit user Connect
                        // prompts again.
                        auto_addr = None;
                        user_disconnected = true;
                        attempts = 0;
                        bond_reject_streak = 0;
                        let _ = tx.send(BleEvent::Disconnected {
                            reason: DisconnectReason::PairingFailed,
                        }).await;
                    } else if e.downcast_ref::<BondRejectedError>().is_some()
                        && device_is_paired(&adapter, addr).await
                    {
                        // BlueZ says the watch is bonded, but the watch rejected
                        // our stored key during encryption. Require two in a row:
                        // a single ACL connect + drop can also happen at the edge
                        // of range, and must not cost the user their bond.
                        bond_reject_streak += 1;
                        if bond_reject_streak >= 2 {
                            log::warn!(
                                "Stored bond for {addr} was rejected by the watch twice — clearing stale pairing and re-pairing"
                            );
                            if let Err(rm_err) = adapter.remove_device(addr).await {
                                log::warn!("Failed to remove stale BlueZ device {addr}: {rm_err}");
                            }
                            needs_rescan = true;
                            attempts = 0;
                            bond_reject_streak = 0;
                        } else {
                            log::warn!(
                                "Watch rejected stored bond for {addr} ({bond_reject_streak}/2) — retrying before clearing pairing"
                            );
                            attempts += 1;
                        }
                    } else {
                        bond_reject_streak = 0;
                        attempts += 1;
                        if err.contains("not present or removed") {
                            needs_rescan = true;
                        }
                        // Removing the BlueZ device object also deletes the bond.
                        // Never do that automatically on a noisy GATT failure — it
                        // turns a transient connection issue into a re-pair prompt.
                        if e.downcast_ref::<NoCharacteristicsError>().is_some() {
                            log::warn!(
                                "No characteristics found for {addr}; keeping stored bond and retrying"
                            );
                        }
                    }
                }
            }
            continue;
        }

        // Idle — wait for a command or Bluetooth being turned off
        log::debug!("BLE task idle, waiting for command");
        let mut idle_events = adapter.events().await.ok();
        tokio::select! {
            evt = next_adapter_event(&mut idle_events) => {
                match evt {
                    Some(AdapterEvent::PropertyChanged(AdapterProperty::Powered(false))) => {
                        log::warn!("Bluetooth turned off while idle");
                        if !wait_for_bluetooth_on(&adapter, &tx, &mut rx, true, &mut pending_cmds).await {
                            return;
                        }
                        continue;
                    }
                    Some(_) => {}
                    None => {
                        // Event stream unavailable/ended — avoid spinning.
                        sleep(Duration::from_secs(1)).await;
                    }
                }
            }
            cmd = rx.recv() => {
                match cmd {
                    Some(BleCommand::StartScan) => {
                        if !adapter.is_powered().await.unwrap_or(true) {
                            if !wait_for_bluetooth_on(&adapter, &tx, &mut rx, true, &mut pending_cmds).await {
                                return;
                            }
                        }
                        log::info!("Starting BLE scan");
                        let _ = tx.send(BleEvent::Scanning).await;
                        if let Err(e) = do_scan(&adapter, &tx).await {
                            log::error!("Scan error: {e}");
                            let _ = tx.send(BleEvent::Error(format!("Scan error: {e}"))).await;
                        }
                    }
                    Some(BleCommand::Connect(addr)) => {
                        log::info!("User requested connect to {addr}");
                        auto_addr = Some(addr);
                        attempts = 0;
                        needs_rescan = false;
                        user_disconnected = false;
                        bond_reject_streak = 0;
                    }
                    Some(BleCommand::Shutdown) => {
                        log::info!("BLE task received shutdown");
                        return;
                    }
                    Some(_) => {}
                    None => {
                        log::warn!("BLE command channel closed, task exiting");
                        return;
                    }
                }
            }
        }
    }
}

#[derive(Debug)]
struct PairingFailedError;

impl std::fmt::Display for PairingFailedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Pairing failed or cancelled")
    }
}

impl std::error::Error for PairingFailedError {}

#[derive(Debug)]
struct NoCharacteristicsError;

impl std::fmt::Display for NoCharacteristicsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("No characteristics found")
    }
}

impl std::error::Error for NoCharacteristicsError {}

async fn device_is_paired(adapter: &Adapter, addr: Address) -> bool {
    match adapter.device(addr) {
        Ok(device) => device.is_paired().await.unwrap_or(false),
        Err(_) => false,
    }
}

fn reconnect_delay(attempts: u32) -> u64 {
    BASE_DELAY_SECS
        .saturating_mul(1u64.checked_shl(attempts.saturating_sub(1).min(6)).unwrap_or(MAX_DELAY_SECS))
        .min(MAX_DELAY_SECS)
}

async fn do_scan(adapter: &Adapter, tx: &mpsc::Sender<BleEvent>) -> Result<()> {
    log::debug!("Setting LE discovery filter");
    let filter = bluer::DiscoveryFilter {
        transport: bluer::DiscoveryTransport::Le,
        ..Default::default()
    };
    adapter.set_discovery_filter(filter).await?;

    log::info!("Discovery started (10 s window)");
    let discover = adapter.discover_devices().await?;
    tokio::pin!(discover);

    let scan_end = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut found = 0u32;

    loop {
        let remaining = scan_end.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match timeout(remaining, discover.next()).await {
            Ok(Some(bluer::AdapterEvent::DeviceAdded(addr))) => {
                if let Ok(device) = adapter.device(addr) {
                    let name = device.name().await.ok().flatten().unwrap_or_default();
                    log::debug!("Discovered device {addr}: '{name}'");
                    if name == DEVICE_NAME {
                        let rssi = device.rssi().await.ok().flatten();
                        log::info!("Found InfiniTime at {addr} (RSSI: {rssi:?})");
                        found += 1;
                        let _ = tx.send(BleEvent::DeviceFound { address: addr, name, rssi }).await;
                    }
                }
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    log::info!("Discovery finished — found {found} InfiniTime device(s)");
    Ok(())
}

/// Build a `KeyboardDisplay` pairing agent: `request_passkey` asks the UI for
/// the code the watch displays; `request_confirmation` auto-accepts the
/// numeric-comparison fallback. InfiniTime's secure pairing needs this — a
/// Just-Works bond (NoInputNoOutput) reconnects unreliably.
fn make_agent(passkey_slot: PasskeySlot, tx: mpsc::Sender<BleEvent>) -> Agent {
    Agent {
        request_default: true,
        request_passkey: Some(Box::new(move |req: RequestPasskey| {
            let passkey_slot = passkey_slot.clone();
            let tx = tx.clone();
            Box::pin(async move {
                log::info!(
                    "Watch {} is displaying a pairing code — awaiting entry from UI",
                    req.device
                );
                let (code_tx, code_rx) = oneshot::channel();
                *passkey_slot.lock().unwrap() = Some(code_tx);
                if tx.send(BleEvent::PasskeyRequested).await.is_err() {
                    return Err(ReqError::Canceled);
                }
                code_rx.await.map_err(|_| ReqError::Canceled)
            })
        })),
        request_confirmation: Some(Box::new(|req: RequestConfirmation| {
            Box::pin(async move {
                log::info!(
                    "Auto-confirming pairing code {} for {}",
                    req.passkey,
                    req.device
                );
                Ok(())
            })
        })),
        ..Default::default()
    }
}

