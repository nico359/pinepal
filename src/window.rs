// SPDX-License-Identifier: GPL-3.0-or-later

use adw::prelude::*;
use adw::subclass::prelude::*;
use gettextrs::gettext;
use gtk::{gio, glib};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::ble_manager::{
    BleCommand, BleEvent, BleHandle, DisconnectReason, FirmwareUpdateStatus, MediaPlayerEvent,
};
use crate::dashboard_page::PinepalDashboardPage;
use crate::devices_page::PinepalDevicesPage;
use crate::step_db::StepDb;
use crate::weather::{Location, WeatherData};
use bluer::Address;
use self::update::UpdateUiEvent;
use self::weather::WeatherUiEvent;

mod media;
mod update;
mod weather;

const STEP_PERSIST_INTERVAL: Duration = Duration::from_secs(60);

mod imp {
    use super::*;

    #[derive(Debug, gtk::CompositeTemplate)]
    #[template(resource = "/io/github/nico359/pinepal/window.ui")]
    pub struct PinepalWindow {
        #[template_child]
        pub header_bar: TemplateChild<adw::HeaderBar>,
        #[template_child]
        pub back_button: TemplateChild<gtk::Button>,
        #[template_child]
        pub navigation_view: TemplateChild<adw::NavigationView>,
        #[template_child]
        pub toast_overlay: TemplateChild<adw::ToastOverlay>,
        #[template_child]
        pub devices_page: TemplateChild<PinepalDevicesPage>,

        pub dashboard_page: RefCell<Option<PinepalDashboardPage>>,
        pub ble_handle: RefCell<Option<BleHandle>>,
        pub step_db: RefCell<Option<Rc<StepDb>>>,
        pub tokio_rt: RefCell<Option<tokio::runtime::Handle>>,
        pub mp_event_tx: RefCell<Option<tokio::sync::mpsc::Sender<MediaPlayerEvent>>>,
        pub mpris_watcher: RefCell<Option<tokio::task::JoinHandle<()>>>,
        pub mpris_control: RefCell<Option<tokio::task::JoinHandle<()>>>,
        pub weather_task: RefCell<Option<tokio::task::JoinHandle<()>>>,
        pub weather_tx: RefCell<Option<tokio::sync::mpsc::Sender<WeatherUiEvent>>>,
        pub weather_cache: RefCell<Option<(Location, Instant, WeatherData)>>,
        pub update_tx: RefCell<Option<tokio::sync::mpsc::Sender<UpdateUiEvent>>>,
        pub pending_steps: RefCell<Option<(chrono::NaiveDate, u32)>>,
        pub last_step_persist: Cell<Option<Instant>>,
        pub step_flush_scheduled: Cell<bool>,
    }

    impl Default for PinepalWindow {
        fn default() -> Self {
            Self {
                header_bar: Default::default(),
                back_button: Default::default(),
                navigation_view: Default::default(),
                toast_overlay: Default::default(),
                devices_page: Default::default(),
                dashboard_page: RefCell::new(None),
                ble_handle: RefCell::new(None),
                step_db: RefCell::new(None),
                tokio_rt: RefCell::new(None),
                mp_event_tx: RefCell::new(None),
                mpris_watcher: RefCell::new(None),
                mpris_control: RefCell::new(None),
                weather_task: RefCell::new(None),
                weather_tx: RefCell::new(None),
                weather_cache: RefCell::new(None),
                update_tx: RefCell::new(None),
                pending_steps: RefCell::new(None),
                last_step_persist: Cell::new(None),
                step_flush_scheduled: Cell::new(false),
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PinepalWindow {
        const NAME: &'static str = "PinepalWindow";
        type Type = super::PinepalWindow;
        type ParentType = adw::ApplicationWindow;

        fn class_init(klass: &mut Self::Class) {
            PinepalDevicesPage::ensure_type();
            PinepalDashboardPage::ensure_type();
            klass.bind_template();
        }

        fn instance_init(obj: &glib::subclass::InitializingObject<Self>) {
            obj.init_template();
        }
    }

    impl ObjectImpl for PinepalWindow {
        fn constructed(&self) {
            self.parent_constructed();
            let obj = self.obj();
            obj.setup_back_button();
            obj.setup_background_mode();
            obj.setup_find_devices_action();
            obj.setup_visibility_refresh();
        }
    }
    impl WidgetImpl for PinepalWindow {}
    impl WindowImpl for PinepalWindow {}
    impl ApplicationWindowImpl for PinepalWindow {}
    impl AdwApplicationWindowImpl for PinepalWindow {}
}

glib::wrapper! {
    pub struct PinepalWindow(ObjectSubclass<imp::PinepalWindow>)
        @extends gtk::Widget, gtk::Window, gtk::ApplicationWindow, adw::ApplicationWindow,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Native,
            gtk::Root, gtk::ShortcutManager, gio::ActionGroup, gio::ActionMap;
}

impl PinepalWindow {
    pub fn new<P: IsA<gtk::Application>>(application: &P) -> Self {
        glib::Object::builder()
            .property("application", application)
            .build()
    }

    pub fn set_tokio_rt(&self, rt: tokio::runtime::Handle) {
        self.imp().tokio_rt.replace(Some(rt));
    }

    pub fn init_ble(&self, ble: BleHandle, event_rx: tokio::sync::mpsc::Receiver<BleEvent>) {
        self.init_ble_inner(ble, event_rx, None);
    }

    /// Take over an existing BLE connection from the background service.
    /// If `connected_firmware` is `Some`, the watch is already connected and the
    /// dashboard is shown immediately without sending a Connect or StartScan command.
    /// If `None`, falls back to the normal auto-connect / scan logic.
    pub fn init_ble_takeover(
        &self,
        ble: BleHandle,
        event_rx: tokio::sync::mpsc::Receiver<BleEvent>,
        connected_firmware: Option<String>,
    ) {
        self.init_ble_inner(ble, event_rx, connected_firmware);
    }

    fn init_ble_inner(
        &self,
        ble: BleHandle,
        mut event_rx: tokio::sync::mpsc::Receiver<BleEvent>,
        connected_firmware: Option<String>,
    ) {
        let imp = self.imp();
        imp.ble_handle.replace(Some(ble.clone()));

        // Open step database
        let db = match StepDb::open() {
            Ok(db) => Rc::new(db),
            Err(e) => {
                log::error!("Failed to open step database: {e}");
                return;
            }
        };
        imp.step_db.replace(Some(db.clone()));

        // Setup devices page click handler
        let ble_for_devices = ble.clone();
        imp.devices_page.connect_device_activated(move |addr| {
            ble_for_devices.send(BleCommand::Connect(addr));
        });

        // Cancel reconnect button
        let ble_for_cancel = ble.clone();
        imp.devices_page.connect_cancel_reconnect(move || {
            ble_for_cancel.send(BleCommand::Disconnect);
        });

        if let Some(ref fw) = connected_firmware {
            // Taking over a connected service — show dashboard immediately,
            // then ask the BLE manager to re-send current characteristic values.
            log::info!("Taking over service connection, showing dashboard");
            self.show_dashboard(fw);
            ble.send(BleCommand::RequestUpdate);
        } else {
            // Start scanning or auto-connect to last known watch
            let settings = gio::Settings::new("io.github.nico359.pinepal");
            let saved_addr = settings.string("auto-connect-address");
            if saved_addr.is_empty() {
                ble.send(BleCommand::StartScan);
            } else {
                match saved_addr.parse::<Address>() {
                    Ok(addr) => {
                        log::info!("Auto-connecting to last known watch {addr}");
                        ble.send(BleCommand::Connect(addr));
                    }
                    Err(e) => {
                        log::warn!("Saved address '{saved_addr}' is invalid ({e}), scanning instead");
                        ble.send(BleCommand::StartScan);
                    }
                }
            }
        }

        // Dispatch BLE events as they arrive instead of polling at 20 Hz.
        // Keeping a strong window reference preserves background-mode operation
        // while the hidden window still needs to process connection events.
        let window = self.clone();
        glib::spawn_future_local(async move {
            while let Some(event) = event_rx.recv().await {
                window.handle_ble_event(event);
            }
        });
    }

    pub fn shutdown(&self) {
        self.set_hide_on_close(false);
        self.flush_steps();

        if let Some(ref ble) = *self.imp().ble_handle.borrow() {
            ble.send(BleCommand::Shutdown);
        }

        self.close();
    }

    fn handle_ble_event(&self, event: BleEvent) {
        let imp = self.imp();

        match event {
            BleEvent::Scanning => {
                imp.devices_page.set_scanning(true);
            }
            BleEvent::DeviceFound { address, name, .. } => {
                imp.devices_page.add_device(address, &name);
            }
            BleEvent::Connected { address, firmware } => {
                // Save address for auto-reconnect
                let settings = gio::Settings::new("io.github.nico359.pinepal");
                let _ = settings.set_string("auto-connect-address", &address.to_string());
                self.show_dashboard(&firmware);
            }
            BleEvent::FirmwareVersion(fw) => {
                if let Some(ref dash) = *imp.dashboard_page.borrow() {
                    dash.set_firmware(&fw);
                }
            }
            BleEvent::Disconnected { reason } => {
                log::info!("Disconnected: {reason}");
                match reason {
                    DisconnectReason::PairingFailed => {
                        // The BLE manager stopped auto-reconnecting — go back to
                        // discovery (starts a fresh scan) and tell the user.
                        self.show_devices();
                        imp.devices_page.set_ready();
                        imp.toast_overlay
                            .add_toast(adw::Toast::new(&gettext("Pairing failed or cancelled.")));
                    }
                    // Only start a new scan for user-initiated disconnects.  For an
                    // unexpected loss of connection the BLE manager's own reconnect
                    // loop is already running — sending StartScan here would cancel it.
                    DisconnectReason::UserCancelled
                    | DisconnectReason::UserRequestedScan
                    | DisconnectReason::UserDisconnected
                    | DisconnectReason::SwitchingDevice => self.show_devices(),
                    DisconnectReason::WatchDisconnected
                    | DisconnectReason::ConnectionLost
                    | DisconnectReason::BluetoothUnavailable => self.show_devices_no_scan(),
                }
            }
            BleEvent::BatteryLevel(level) => {
                if let Some(ref dash) = *imp.dashboard_page.borrow() {
                    dash.set_battery(level);
                }
            }
            BleEvent::HeartRate(bpm) => {
                if let Some(ref dash) = *imp.dashboard_page.borrow() {
                    dash.set_heart_rate(bpm);
                }
            }
            BleEvent::StepCount(steps) => {
                if let Some(ref dash) = *imp.dashboard_page.borrow() {
                    dash.set_steps(steps);
                }
                let today = chrono::Local::now().date_naive();
                *imp.pending_steps.borrow_mut() = Some((today, steps));

                let due = imp
                    .last_step_persist
                    .get()
                    .map_or(true, |last| last.elapsed() >= STEP_PERSIST_INTERVAL);
                if due {
                    self.flush_steps();
                } else if !imp.step_flush_scheduled.get() {
                    imp.step_flush_scheduled.set(true);
                    let window = self.downgrade();
                    glib::timeout_add_seconds_local_once(
                        STEP_PERSIST_INTERVAL.as_secs() as u32,
                        move || {
                            if let Some(window) = window.upgrade() {
                                window.imp().step_flush_scheduled.set(false);
                                window.flush_steps();
                            }
                        },
                    );
                }
            }
            BleEvent::Error(msg) => {
                log::error!("BLE error: {msg}");
                imp.devices_page.set_error(&msg);
            }
            BleEvent::BluetoothOff => {
                log::warn!("Bluetooth is off");
                // Navigate away from the dashboard (if shown) so the user sees
                // the "Bluetooth is Off" status. Don't send StartScan — the BLE
                // manager's reconnect loop will pick up once BT comes back.
                self.show_devices_no_scan();
                imp.devices_page.set_bluetooth_off();
            }
            BleEvent::BluetoothReady => {
                log::info!("Bluetooth is on");
                self.show_devices();
                imp.devices_page.set_ready();
            }
            BleEvent::Reconnecting { attempt, delay_secs } => {
                imp.devices_page.set_reconnecting(attempt, delay_secs);
            }
            BleEvent::MediaPlayerEvent(event) => {
                if let Some(ref tx) = *imp.mp_event_tx.borrow() {
                    let _ = tx.try_send(event);
                }
            }
            BleEvent::FirmwareUpdateProgress(pct) => {
                if let Some(ref dash) = *imp.dashboard_page.borrow() {
                    dash.set_update_button_label(&format!("Updating… {pct}%"));
                }
            }
            BleEvent::FirmwareUpdateStatus(status) => {
                if let Some(ref dash) = *imp.dashboard_page.borrow() {
                    let (label, sensitive) = match status {
                        FirmwareUpdateStatus::Flashing => ("Updating… 0%".to_string(), false),
                        FirmwareUpdateStatus::Rebooting => ("Rebooting…".to_string(), false),
                        FirmwareUpdateStatus::Failed(msg) => {
                            (format!("Update failed ({msg})"), true)
                        }
                    };
                    dash.set_update_button_label(&label);
                    dash.set_update_button_sensitive(sensitive);
                }
            }
            BleEvent::PasskeyRequested => {
                self.show_passkey_dialog();
            }
        }
    }

    fn flush_steps(&self) {
        let imp = self.imp();
        let Some((date, steps)) = imp.pending_steps.borrow_mut().take() else {
            return;
        };
        if let Some(ref db) = *imp.step_db.borrow() {
            if let Err(e) = db.upsert_steps(&date, steps) {
                log::error!("Failed to save steps: {e}");
            }
        }
        imp.last_step_persist.set(Some(Instant::now()));
        if self.is_visible() {
            if let Some(ref dash) = *imp.dashboard_page.borrow() {
                dash.refresh_chart();
            }
        }
    }

    /// Prompt for the 6-digit pairing code displayed on the watch.
    fn show_passkey_dialog(&self) {
        let dialog = adw::AlertDialog::builder()
            .heading(gettext("Pair with Watch"))
            .body(gettext("Enter the 6-digit code shown on your watch."))
            .build();
        let entry = gtk::Entry::builder()
            .input_purpose(gtk::InputPurpose::Digits)
            .max_length(6)
            .build();
        dialog.set_extra_child(Some(&entry));
        dialog.add_response("cancel", &gettext("Cancel"));
        dialog.add_response("pair", &gettext("Pair"));
        dialog.set_response_appearance("pair", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("pair"));

        let ble = self.imp().ble_handle.borrow().clone();
        dialog.connect_response(None, move |_, response| {
            let Some(ref ble) = ble else { return };
            if response == "pair" {
                if let Ok(code) = entry.text().parse::<u32>() {
                    ble.provide_passkey(code);
                    return;
                }
            }
            ble.cancel_passkey();
        });
        dialog.present(Some(self));
    }

    fn show_dashboard(&self, firmware: &str) {
        let imp = self.imp();
        let dashboard = PinepalDashboardPage::new();
        dashboard.set_firmware(firmware);

        // Set step DB
        if let Some(ref db) = *imp.step_db.borrow() {
            dashboard.set_step_db(db.clone());
            dashboard.refresh_chart();
        }

        // Disconnect button
        let ble_for_disc = imp.ble_handle.borrow().clone();
        dashboard.connect_disconnect(move || {
            if let Some(ref ble) = ble_for_disc {
                ble.send(BleCommand::Disconnect);
            }
        });

        media::setup(self, &dashboard);
        update::setup(self, &dashboard);
        weather::setup(self, &dashboard);

        imp.dashboard_page.replace(Some(dashboard.clone()));

        let nav_page = adw::NavigationPage::builder()
            .title("Dashboard")
            .tag("dashboard")
            .child(&dashboard)
            .build();
        imp.navigation_view.push(&nav_page);
        imp.back_button.set_visible(true);
    }

    fn show_devices(&self) {
        self.flush_steps();
        media::stop(self);
        weather::stop(self);
        let imp = self.imp();
        imp.dashboard_page.replace(None);
        imp.weather_tx.replace(None);
        imp.update_tx.replace(None);
        imp.back_button.set_visible(false);
        imp.navigation_view.pop_to_tag("devices");
        imp.devices_page.clear_devices();

        // Re-scan
        if let Some(ref ble) = *imp.ble_handle.borrow() {
            ble.send(BleCommand::StartScan);
        }
    }

    /// Navigate back to the devices page WITHOUT starting a new scan.
    /// Used when the connection was lost unexpectedly — the BLE manager's own
    /// reconnect loop is already running and must not be interrupted.
    fn show_devices_no_scan(&self) {
        self.flush_steps();
        media::stop(self);
        weather::stop(self);
        let imp = self.imp();
        imp.dashboard_page.replace(None);
        imp.weather_tx.replace(None);
        imp.update_tx.replace(None);
        imp.back_button.set_visible(false);
        imp.navigation_view.pop_to_tag("devices");
        imp.devices_page.clear_devices();
        // No BleCommand::StartScan — let the reconnect loop do its job.
    }

    fn setup_back_button(&self) {
        let window = self.clone();
        self.imp().back_button.connect_clicked(move |_| {
            if let Some(ref ble) = *window.imp().ble_handle.borrow() {
                ble.send(BleCommand::Disconnect);
            }
        });
    }

    /// While hidden, skip step-chart redraws; refresh (and flush pending step
    /// writes) when the window becomes visible again.
    fn setup_visibility_refresh(&self) {
        self.connect_visible_notify(move |window| {
            if window.is_visible() {
                window.flush_steps();
                if let Some(ref dash) = *window.imp().dashboard_page.borrow() {
                    dash.refresh_chart();
                }
            }
        });
    }

    fn setup_background_mode(&self) {
        let settings = gio::Settings::new("io.github.nico359.pinepal");
        self.set_hide_on_close(settings.boolean("run-in-background"));
        let window = self.clone();
        settings.connect_changed(Some("run-in-background"), move |s, _| {
            window.set_hide_on_close(s.boolean("run-in-background"));
        });
    }

    fn setup_find_devices_action(&self) {
        let window = self.clone();
        let action = gio::SimpleAction::new("find-devices", None);
        action.connect_activate(move |_, _| {
            let imp = window.imp();
            if imp.dashboard_page.borrow().is_some() {
                // Disconnect from watch; Disconnected event will call show_devices()
                if let Some(ref ble) = *imp.ble_handle.borrow() {
                    ble.send(BleCommand::Disconnect);
                }
            } else {
                // Not connected — jump straight to device scan
                window.show_devices();
            }
        });
        self.add_action(&action);
    }
}
