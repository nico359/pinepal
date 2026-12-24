// SPDX-License-Identifier: GPL-3.0-or-later

use adw::prelude::*;
use adw::subclass::prelude::*;
use futures::StreamExt;
use gtk::glib;

use super::PinepalWindow;
use crate::ble_manager::MediaPlayerEvent;
use crate::dashboard_page::PinepalDashboardPage;
use crate::mpris;

/// Set up the dashboard's MPRIS watcher and watch-to-player control session.
pub(super) fn setup(window: &PinepalWindow, dashboard: &PinepalDashboardPage) {
    let imp = window.imp();

    // Channel for forwarding watch media events to MPRIS control session.
    let (mp_event_tx, _mp_event_rx) = tokio::sync::mpsc::channel::<MediaPlayerEvent>(32);
    imp.mp_event_tx.replace(Some(mp_event_tx));

    // Channel for MPRIS player add/remove events (tokio -> glib).
    let (mpris_tx, mut mpris_rx) = tokio::sync::mpsc::channel::<mpris::PlayersListEvent>(32);
    let mpris_window = window.downgrade();
    glib::spawn_future_local(async move {
        while let Some(event) = mpris_rx.recv().await {
            let Some(window) = mpris_window.upgrade() else { break };
            handle_action(&window, event);
        }
    });

    // Spawn MPRIS player watcher on tokio.
    if let Some(ref rt) = *imp.tokio_rt.borrow() {
        let watcher = rt.spawn(async move {
            let conn = match zbus::Connection::session().await {
                Ok(c) => c,
                Err(e) => {
                    log::error!("MPRIS: failed to connect to session bus: {e}");
                    return;
                }
            };
            let stream = match mpris::get_players_stream(&conn).await {
                Ok(s) => s,
                Err(e) => {
                    log::error!("MPRIS: failed to get player stream: {e}");
                    return;
                }
            };
            tokio::pin!(stream);
            while let Some(event) = stream.next().await {
                if mpris_tx.send(event).await.is_err() {
                    break; // channel closed
                }
            }
        });
        imp.mpris_watcher.replace(Some(watcher));
    }

    // When user selects a player in the dropdown, start a control session.
    let ble_for_mp = imp.ble_handle.borrow().clone();
    let window_for_mp = window.clone();
    dashboard.connect_media_player_selected(move |index| {
        let rt_handle = window_for_mp.imp().tokio_rt.borrow().clone();
        if let (Some(ref rt), Some(ble)) = (rt_handle, ble_for_mp.clone()) {
            let player_names = window_for_mp
                .imp()
                .dashboard_page
                .borrow()
                .as_ref()
                .and_then(|d| {
                    let names = d.imp().player_names.borrow();
                    names.string(index as u32).map(|s| s.to_string())
                });

            abort_control_session(&window_for_mp);

            if let Some(player_name) = player_names {
                let (new_tx, new_rx) = tokio::sync::mpsc::channel::<MediaPlayerEvent>(32);
                window_for_mp.imp().mp_event_tx.replace(Some(new_tx));

                let task = rt.spawn(async move {
                    let conn = match zbus::Connection::session().await {
                        Ok(c) => c,
                        Err(e) => {
                            log::error!("MPRIS control: session bus error: {e}");
                            return;
                        }
                    };
                    if let Err(e) =
                        mpris::run_control_session(&conn, &player_name, ble, new_rx).await
                    {
                        log::error!("MPRIS control session error: {e}");
                    }
                });
                window_for_mp.imp().mpris_control.replace(Some(task));
            }
        }
    });
}

pub(super) fn handle_action(window: &PinepalWindow, action: mpris::PlayersListEvent) {
    if let Some(ref dash) = *window.imp().dashboard_page.borrow() {
        match action {
            mpris::PlayersListEvent::PlayerAdded(name) => dash.add_media_player(&name),
            mpris::PlayersListEvent::PlayerRemoved(name) => dash.remove_media_player(&name),
        }
    }
}

fn abort_control_session(window: &PinepalWindow) {
    if let Some(handle) = window.imp().mpris_control.borrow_mut().take() {
        handle.abort();
        log::debug!("MPRIS control session aborted");
    }
}

pub(super) fn stop(window: &PinepalWindow) {
    abort_control_session(window);
    if let Some(handle) = window.imp().mpris_watcher.borrow_mut().take() {
        handle.abort();
        log::debug!("MPRIS player watcher stopped");
    }
    window.imp().mp_event_tx.replace(None);
}
