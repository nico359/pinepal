// SPDX-License-Identifier: GPL-3.0-or-later

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk::glib;
use tokio::sync::mpsc;

use super::PinepalWindow;
use crate::ble_manager::BleCommand;
use crate::dashboard_page::PinepalDashboardPage;
use crate::updater::{self, LatestRelease};

/// Firmware update-check results delivered back to the glib main loop.
pub enum UpdateUiEvent {
    Available(LatestRelease),
    UpToDate,
    Error(String),
}

pub(super) fn setup(window: &PinepalWindow, dashboard: &PinepalDashboardPage) {
    let imp = window.imp();
    let (update_tx, mut update_rx) = mpsc::channel(4);
    imp.update_tx.replace(Some(update_tx));

    let update_window = window.downgrade();
    glib::spawn_future_local(async move {
        while let Some(event) = update_rx.recv().await {
            let Some(window) = update_window.upgrade() else { break };
            handle_event(&window, event);
        }
    });

    let window_for_update = window.clone();
    dashboard.connect_check_update(move || {
        check_for_update(&window_for_update);
    });
}

/// Check GitHub for a newer InfiniTime release than the connected watch's.
fn check_for_update(window: &PinepalWindow) {
    let imp = window.imp();
    let Some(rt) = imp.tokio_rt.borrow().clone() else { return };
    let Some(tx) = imp.update_tx.borrow().clone() else { return };
    let Some(current) = imp
        .dashboard_page
        .borrow()
        .as_ref()
        .map(|d| d.firmware_version())
    else {
        return;
    };
    if let Some(ref dash) = *imp.dashboard_page.borrow() {
        dash.set_update_button_sensitive(false);
        dash.set_update_button_label("Checking…");
    }
    rt.spawn(async move {
        match updater::fetch_latest().await {
            Ok(release) => {
                if updater::is_newer(&release.version, &current) {
                    let _ = tx.send(UpdateUiEvent::Available(release)).await;
                } else {
                    let _ = tx.send(UpdateUiEvent::UpToDate).await;
                }
            }
            Err(e) => {
                log::warn!("Firmware check failed: {e:#}");
                let _ = tx.send(UpdateUiEvent::Error(e.to_string())).await;
            }
        }
    });
}

fn handle_event(window: &PinepalWindow, event: UpdateUiEvent) {
    let imp = window.imp();
    match event {
        UpdateUiEvent::Available(release) => {
            if let Some(ref dash) = *imp.dashboard_page.borrow() {
                dash.set_update_button_label("Check for Update");
                dash.set_update_button_sensitive(true);
            }
            show_update_dialog(window, release);
        }
        UpdateUiEvent::UpToDate => {
            if let Some(ref dash) = *imp.dashboard_page.borrow() {
                dash.set_update_button_label("Up to Date");
                dash.set_update_button_sensitive(true);
            }
        }
        UpdateUiEvent::Error(msg) => {
            log::warn!("Firmware check error: {msg}");
            if let Some(ref dash) = *imp.dashboard_page.borrow() {
                dash.set_update_button_label("Check Failed");
                dash.set_update_button_sensitive(true);
            }
        }
    }
}

fn show_update_dialog(window: &PinepalWindow, release: LatestRelease) {
    let dialog = adw::AlertDialog::builder()
        .heading("Firmware Update Available")
        .body(format!(
            "InfiniTime {} is available. Keep the watch nearby and charged during the update.",
            release.version
        ))
        .build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("install", "Install");
    dialog.set_response_appearance("install", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("install"));
    dialog.set_close_response("cancel");

    let dialog_window = window.clone();
    dialog.connect_response(None, move |_, response| {
        if response == "install" {
            start_firmware_update(&dialog_window, release.clone());
        }
    });
    dialog.present(Some(window));
}

/// Download the DFU package and hand it to the BLE manager to flash.
fn start_firmware_update(window: &PinepalWindow, release: LatestRelease) {
    let imp = window.imp();
    let Some(rt) = imp.tokio_rt.borrow().clone() else { return };
    let Some(ble) = imp.ble_handle.borrow().clone() else { return };
    let Some(tx) = imp.update_tx.borrow().clone() else { return };
    if let Some(ref dash) = *imp.dashboard_page.borrow() {
        dash.set_update_button_sensitive(false);
        dash.set_update_button_label("Downloading…");
    }
    rt.spawn(async move {
        match updater::download_package(&release).await {
            Ok(package) => ble.send(BleCommand::InstallFirmware(package)),
            Err(e) => {
                log::warn!("Firmware download failed: {e:#}");
                let _ = tx.send(UpdateUiEvent::Error(e.to_string())).await;
            }
        }
    });
}
