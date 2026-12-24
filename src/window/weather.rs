// SPDX-License-Identifier: GPL-3.0-or-later

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk::{gio, glib};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use super::PinepalWindow;
use crate::ble_manager::BleCommand;
use crate::dashboard_page::PinepalDashboardPage;
use crate::weather::{self, Location, WeatherData};

/// Weather results delivered from the tokio task back to the glib main loop.
pub enum WeatherUiEvent {
    Updated(String),
    Fetched { location: Location, data: WeatherData },
    Error(String),
    /// A geocode succeeded; the glib thread should (re)start the refresh loop
    /// (it owns the !Send GTK/BLE handles, so this can't be done from tokio).
    LocationResolved(Location),
}

const WEATHER_REFRESH_INTERVAL: Duration = Duration::from_secs(30 * 60);

pub(super) fn setup(window: &PinepalWindow, dashboard: &PinepalDashboardPage) {
    let imp = window.imp();
    let (weather_tx, mut weather_rx) = mpsc::channel(4);
    imp.weather_tx.replace(Some(weather_tx));

    let weather_window = window.downgrade();
    glib::spawn_future_local(async move {
        while let Some(event) = weather_rx.recv().await {
            let Some(window) = weather_window.upgrade() else { break };
            let imp = window.imp();
            match event {
                WeatherUiEvent::Updated(summary) => {
                    if let Some(ref dash) = *imp.dashboard_page.borrow() {
                        dash.set_weather(&summary);
                    }
                }
                WeatherUiEvent::Fetched { location, data } => {
                    let summary = data.summary();
                    *imp.weather_cache.borrow_mut() = Some((location, Instant::now(), data));
                    if let Some(ref dash) = *imp.dashboard_page.borrow() {
                        dash.set_weather(&summary);
                    }
                }
                WeatherUiEvent::Error(msg) => {
                    if let Some(ref dash) = *imp.dashboard_page.borrow() {
                        dash.set_weather(&format!("Error: {msg}"));
                    }
                }
                WeatherUiEvent::LocationResolved(loc) => {
                    let settings = gio::Settings::new("io.github.nico359.pinepal");
                    let _ =
                        settings.set_string("weather-location", &format_saved_location(&loc));
                    start_weather_refresh(&window, loc);
                }
            }
        }
    });

    let window_for_weather = window.clone();
    dashboard.connect_weather_activated(move || {
        show_weather_dialog(&window_for_weather);
    });

    // Resume pushing weather for the last saved location, if any.
    let settings = gio::Settings::new("io.github.nico359.pinepal");
    let saved = settings.string("weather-location");
    if let Some(loc) = parse_saved_location(&saved) {
        dashboard.set_weather(&format!("Loading weather for {}…", loc.name));
        start_weather_refresh(window, loc);
    }
}

/// Prompt for an address/city, then start pushing weather for it.
fn show_weather_dialog(window: &PinepalWindow) {
    let entry = gtk::Entry::builder()
        .placeholder_text("e.g. Berlin, Germany")
        .activates_default(true)
        .build();

    let dialog = adw::AlertDialog::builder()
        .heading("Weather Location")
        .body("Location on this device isn't reliable - enter an address or city instead.")
        .extra_child(&entry)
        .build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("set", "Set");
    dialog.set_response_appearance("set", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("set"));
    dialog.set_close_response("cancel");

    let dialog_window = window.clone();
    dialog.connect_response(None, move |_, response| {
        if response != "set" {
            return;
        }
        let query = entry.text().to_string();
        if query.trim().is_empty() {
            return;
        }
        geocode_and_start(&dialog_window, query);
    });
    dialog.present(Some(window));
}

/// Resolve `query` to coordinates; the refresh loop is (re)started once the
/// result comes back on the glib thread (see the `LocationResolved` handler).
fn geocode_and_start(window: &PinepalWindow, query: String) {
    let Some(rt) = window.imp().tokio_rt.borrow().clone() else { return };
    let Some(tx) = window.imp().weather_tx.borrow().clone() else { return };
    rt.spawn(async move {
        match weather::geocode(&query).await {
            Ok(loc) => {
                let _ = tx
                    .send(WeatherUiEvent::Updated(format!(
                        "Loading weather for {}…",
                        loc.name
                    )))
                    .await;
                let _ = tx.send(WeatherUiEvent::LocationResolved(loc)).await;
            }
            Err(e) => {
                log::warn!("Geocoding failed: {e:#}");
                let _ = tx
                    .send(WeatherUiEvent::Error(format!("location not found: {e}")))
                    .await;
            }
        }
    });
}

/// Fetch weather for `loc`, push it to the watch, and repeat every 30
/// minutes for as long as this task runs (aborted on disconnect). Reopening
/// the dashboard reuses a fresh cached fetch instead of waking the network.
fn start_weather_refresh(window: &PinepalWindow, loc: Location) {
    stop(window);
    let imp = window.imp();
    let Some(rt) = imp.tokio_rt.borrow().clone() else { return };
    let Some(ble) = imp.ble_handle.borrow().clone() else { return };
    let Some(tx) = imp.weather_tx.borrow().clone() else { return };

    let cached = imp
        .weather_cache
        .borrow()
        .as_ref()
        .and_then(|(cached_loc, fetched_at, data)| {
            if *cached_loc == loc && fetched_at.elapsed() < WEATHER_REFRESH_INTERVAL {
                Some((*fetched_at, data.clone()))
            } else {
                None
            }
        });

    let initial_delay = if let Some((fetched_at, data)) = cached {
        ble.send(BleCommand::SendWeather(data.clone()));
        let _ = tx.try_send(WeatherUiEvent::Updated(data.summary()));
        WEATHER_REFRESH_INTERVAL.saturating_sub(fetched_at.elapsed())
    } else {
        Duration::ZERO
    };

    let task = rt.spawn(async move {
        if !initial_delay.is_zero() {
            tokio::time::sleep(initial_delay).await;
        }
        loop {
            match weather::fetch(&loc).await {
                Ok(data) => {
                    ble.send(BleCommand::SendWeather(data.clone()));
                    let _ = tx
                        .send(WeatherUiEvent::Fetched {
                            location: loc.clone(),
                            data,
                        })
                        .await;
                }
                Err(e) => {
                    log::warn!("Weather fetch failed: {e:#}");
                    let _ = tx.send(WeatherUiEvent::Error(e.to_string())).await;
                }
            }
            tokio::time::sleep(WEATHER_REFRESH_INTERVAL).await;
        }
    });
    imp.weather_task.replace(Some(task));
}

pub(super) fn stop(window: &PinepalWindow) {
    if let Some(handle) = window.imp().weather_task.borrow_mut().take() {
        handle.abort();
        log::debug!("Weather refresh task stopped");
    }
}

/// Format a location for storage as a single GSettings string.
fn format_saved_location(loc: &Location) -> String {
    format!("{}|{}|{}", loc.name, loc.lat, loc.lon)
}

/// Parse a location previously saved by `format_saved_location`.
fn parse_saved_location(saved: &str) -> Option<Location> {
    let mut parts = saved.splitn(3, '|');
    let name = parts.next()?.to_string();
    let lat: f64 = parts.next()?.parse().ok()?;
    let lon: f64 = parts.next()?.parse().ok()?;
    if name.is_empty() {
        return None;
    }
    Some(Location { lat, lon, name })
}
