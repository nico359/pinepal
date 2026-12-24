// SPDX-License-Identifier: GPL-3.0-or-later

use anyhow::{Context, Result};
use std::collections::HashMap;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::weather::WeatherData;

use super::{
    BleEvent, FirmwareUpdateStatus, MpInfo, CHR_DFU_CONTROL_POINT, CHR_DFU_PACKET, CHR_MP_ALBUM,
    CHR_MP_ARTIST, CHR_MP_DURATION, CHR_MP_POSITION, CHR_MP_REPEAT, CHR_MP_SHUFFLE, CHR_MP_SPEED,
    CHR_MP_STATUS, CHR_MP_TRACK, CHR_SIMPLE_WEATHER, MIN_DFU_BATTERY,
};

pub(super) fn build_alert_message(category: u8, title: &str, body: &str) -> Vec<u8> {
    let mut msg = vec![category, 1];
    msg.extend_from_slice(title.as_bytes());
    msg.push(0x00);
    msg.extend_from_slice(body.as_bytes());
    msg
}

/// Flash a firmware package to the watch, reporting progress/status via `tx`.
pub(super) async fn install_firmware(
    chars: &HashMap<Uuid, bluer::gatt::remote::Characteristic>,
    tx: &mpsc::Sender<BleEvent>,
    battery: Option<u8>,
    package: crate::updater::DfuPackage,
) {
    let (Some(cp), Some(pkt)) = (chars.get(&CHR_DFU_CONTROL_POINT), chars.get(&CHR_DFU_PACKET)) else {
        let _ = tx
            .send(BleEvent::FirmwareUpdateStatus(FirmwareUpdateStatus::Failed(
                "watch has no DFU service".into(),
            )))
            .await;
        return;
    };
    if let Some(level) = battery {
        if level < MIN_DFU_BATTERY {
            let _ = tx
                .send(BleEvent::FirmwareUpdateStatus(FirmwareUpdateStatus::Failed(
                    format!("battery {level}% too low (need {MIN_DFU_BATTERY}%)"),
                )))
                .await;
            return;
        }
    }

    log::info!("Starting firmware flash to version {}", package.version);
    let _ = tx
        .send(BleEvent::FirmwareUpdateStatus(FirmwareUpdateStatus::Flashing))
        .await;

    let result = crate::dfu::run_dfu(cp, pkt, &package.bin, &package.dat, |p| {
        let _ = tx.try_send(BleEvent::FirmwareUpdateProgress(p));
    })
    .await;

    match result {
        Ok(()) => {
            log::info!("Firmware flashed; watch is rebooting");
            let _ = tx
                .send(BleEvent::FirmwareUpdateStatus(FirmwareUpdateStatus::Rebooting))
                .await;
        }
        Err(e) => {
            log::warn!("Firmware flash failed: {e:#}");
            let _ = tx
                .send(BleEvent::FirmwareUpdateStatus(FirmwareUpdateStatus::Failed(
                    e.to_string(),
                )))
                .await;
        }
    }
}

/// Encode weather into InfiniTime Simple Weather Service current/forecast messages.
/// Layout matches the firmware's `SimpleWeatherService` parser (temps int16 0.01°C LE).
fn encode_weather_messages(w: &WeatherData) -> (Vec<u8>, Option<Vec<u8>>) {
    // Current: [0]=type, [1]=version, [2..10]=timestamp, [10..12]=temp,
    // [12..14]=min, [14..16]=max, [16..48]=city(32B), [48]=icon.
    let mut current = Vec::with_capacity(49);
    current.push(0); // CurrentWeather
    current.push(0); // version 0 (no sunrise/sunset)
    current.extend_from_slice(&w.timestamp.to_le_bytes());
    current.extend_from_slice(&w.current_temp.to_le_bytes());
    current.extend_from_slice(&w.today_min.to_le_bytes());
    current.extend_from_slice(&w.today_max.to_le_bytes());
    let mut city = [0u8; 32];
    let name = w.location.as_bytes();
    let n = name.len().min(32);
    city[..n].copy_from_slice(&name[..n]);
    current.extend_from_slice(&city);
    current.push(w.current_icon);

    // Forecast: [0]=type, [1]=version, [2..10]=timestamp, [10]=nbDays,
    // then 5 bytes/day: min(i16), max(i16), icon.
    let forecast = if w.forecast.is_empty() {
        None
    } else {
        let days = &w.forecast[..w.forecast.len().min(5)];
        let mut forecast = Vec::with_capacity(11 + days.len() * 5);
        forecast.push(1); // Forecast
        forecast.push(0); // version 0
        forecast.extend_from_slice(&w.timestamp.to_le_bytes());
        forecast.push(days.len() as u8);
        for day in days {
            forecast.extend_from_slice(&day.min.to_le_bytes());
            forecast.extend_from_slice(&day.max.to_le_bytes());
            forecast.push(day.icon);
        }
        Some(forecast)
    };
    (current, forecast)
}

/// Write weather to InfiniTime's Simple Weather Service: a Current
/// message (type 0) and, if available, a Forecast message (type 1).
pub(super) async fn write_weather(
    chars: &HashMap<Uuid, bluer::gatt::remote::Characteristic>,
    w: &WeatherData,
) -> Result<()> {
    let Some(c) = chars.get(&CHR_SIMPLE_WEATHER) else {
        return Ok(());
    };
    let (current, forecast) = encode_weather_messages(w);
    c.write(&current).await.context("writing current weather")?;
    if let Some(forecast) = forecast {
        c.write(&forecast).await.context("writing forecast")?;
    }
    Ok(())
}

pub(super) async fn write_mp_info(
    chars: &HashMap<Uuid, bluer::gatt::remote::Characteristic>,
    info: &MpInfo,
) {
    if let (Some(ref chr), Some(ref val)) = (chars.get(&CHR_MP_ARTIST), &info.artist) {
        if let Err(e) = chr.write(val.as_bytes()).await { log::warn!("MP artist write failed: {e}"); }
    }
    if let (Some(ref chr), Some(ref val)) = (chars.get(&CHR_MP_ALBUM), &info.album) {
        if let Err(e) = chr.write(val.as_bytes()).await { log::warn!("MP album write failed: {e}"); }
    }
    if let (Some(ref chr), Some(ref val)) = (chars.get(&CHR_MP_TRACK), &info.track) {
        if let Err(e) = chr.write(val.as_bytes()).await { log::warn!("MP track write failed: {e}"); }
    }
    if let (Some(ref chr), Some(playing)) = (chars.get(&CHR_MP_STATUS), info.playing) {
        let val = [u8::from(playing)];
        if let Err(e) = chr.write(&val).await { log::warn!("MP status write failed: {e}"); }
    }
    if let (Some(ref chr), Some(pos)) = (chars.get(&CHR_MP_POSITION), info.position) {
        let val = pos.to_be_bytes();
        if let Err(e) = chr.write(&val).await { log::warn!("MP position write failed: {e}"); }
    }
    if let (Some(ref chr), Some(dur)) = (chars.get(&CHR_MP_DURATION), info.duration) {
        let val = dur.to_be_bytes();
        if let Err(e) = chr.write(&val).await { log::warn!("MP duration write failed: {e}"); }
    }
    if let (Some(ref chr), Some(speed)) = (chars.get(&CHR_MP_SPEED), info.speed) {
        let val = ((speed * 100.0) as u32).to_be_bytes();
        if let Err(e) = chr.write(&val).await { log::warn!("MP speed write failed: {e}"); }
    }
    if let (Some(ref chr), Some(repeat)) = (chars.get(&CHR_MP_REPEAT), info.repeat) {
        let val = [u8::from(repeat)];
        if let Err(e) = chr.write(&val).await { log::warn!("MP repeat write failed: {e}"); }
    }
    if let (Some(ref chr), Some(shuffle)) = (chars.get(&CHR_MP_SHUFFLE), info.shuffle) {
        let val = [u8::from(shuffle)];
        if let Err(e) = chr.write(&val).await { log::warn!("MP shuffle write failed: {e}"); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alert_message_layout() {
        let msg = build_alert_message(0x03, "Alice", "123");
        assert_eq!(&msg[..2], &[0x03, 1]);
        assert_eq!(&msg[2..8], b"Alice\0");
        assert_eq!(&msg[8..], b"123");
    }

    #[test]
    fn weather_current_message_layout() {
        let w = WeatherData {
            timestamp: 0x0102030405060708,
            location: "Berlin".into(),
            current_temp: 2150,
            today_min: 1000,
            today_max: 2500,
            current_icon: 3,
            forecast: vec![],
        };
        let (current, forecast) = encode_weather_messages(&w);
        assert_eq!(current.len(), 49);
        assert!(forecast.is_none());
        assert_eq!(&current[..2], &[0, 0]);
        assert_eq!(&current[2..10], &w.timestamp.to_le_bytes());
        assert_eq!(&current[10..12], &w.current_temp.to_le_bytes());
        assert_eq!(&current[16..22], b"Berlin");
        assert_eq!(current[48], 3);
    }
}
