// SPDX-License-Identifier: GPL-3.0-or-later

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk::glib;
use std::cell::RefCell;

mod imp {
    use super::*;

    #[derive(Debug, Default, gtk::CompositeTemplate)]
    #[template(resource = "/io/github/nico359/pinepal/devices_page.ui")]
    pub struct PinepalDevicesPage {
        #[template_child]
        pub status_page: TemplateChild<adw::StatusPage>,
        #[template_child]
        pub scan_spinner: TemplateChild<gtk::Spinner>,
        #[template_child]
        pub device_list: TemplateChild<gtk::ListBox>,
        #[template_child]
        pub cancel_reconnect_button: TemplateChild<gtk::Button>,

        pub devices: RefCell<Vec<(bluer::Address, String, gtk::Image, gtk::Spinner)>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PinepalDevicesPage {
        const NAME: &'static str = "PinepalDevicesPage";
        type Type = super::PinepalDevicesPage;
        type ParentType = gtk::Box;

        fn class_init(klass: &mut Self::Class) {
            klass.bind_template();
        }

        fn instance_init(obj: &glib::subclass::InitializingObject<Self>) {
            obj.init_template();
        }
    }

    impl ObjectImpl for PinepalDevicesPage {}
    impl WidgetImpl for PinepalDevicesPage {}
    impl BoxImpl for PinepalDevicesPage {}
}

glib::wrapper! {
    pub struct PinepalDevicesPage(ObjectSubclass<imp::PinepalDevicesPage>)
        @extends gtk::Widget, gtk::Box,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl PinepalDevicesPage {
    pub fn new() -> Self {
        glib::Object::builder().build()
    }

    pub fn set_scanning(&self, scanning: bool) {
        let imp = self.imp();
        imp.scan_spinner.set_spinning(scanning);
        imp.cancel_reconnect_button.set_visible(false);
        if scanning {
            imp.status_page.set_title("Looking for InfiniTime…");
            imp.status_page.set_description(Some(
                "Make sure your PineTime is nearby and Bluetooth is enabled.",
            ));
        }
    }

    pub fn set_reconnecting(&self, attempt: u32, delay_secs: u64) {
        let imp = self.imp();
        imp.scan_spinner.set_spinning(true);
        let title = if attempt <= 1 { "Connecting…" } else { "Reconnecting…" };
        imp.status_page.set_title(title);
        let desc = if delay_secs == 0 {
            format!("Attempt {attempt}, connecting…")
        } else {
            format!("Attempt {attempt}, retrying in {delay_secs}s")
        };
        imp.status_page.set_description(Some(&desc));
        imp.device_list.set_visible(false);
        imp.cancel_reconnect_button.set_visible(true);
    }

    pub fn set_ready(&self) {
        let imp = self.imp();
        imp.scan_spinner.set_spinning(false);
        imp.cancel_reconnect_button.set_visible(false);
        imp.status_page.set_title("Find Your PineTime");
        imp.status_page
            .set_description(Some("Tap the scan button to search for nearby devices."));
        imp.status_page.set_icon_name(Some("bluetooth-symbolic"));
        imp.device_list.set_visible(false);
    }

    pub fn set_bluetooth_off(&self) {
        let imp = self.imp();
        imp.scan_spinner.set_spinning(false);
        imp.cancel_reconnect_button.set_visible(false);
        imp.status_page.set_title("Bluetooth is Off");
        imp.status_page
            .set_description(Some("Turn on Bluetooth to connect to your PineTime."));
        imp.status_page.set_icon_name(Some("bluetooth-disabled-symbolic"));
    }

    pub fn set_error(&self, message: &str) {
        let imp = self.imp();
        imp.scan_spinner.set_spinning(false);
        imp.cancel_reconnect_button.set_visible(false);
        imp.status_page.set_title("Connection Error");
        imp.status_page.set_description(Some(message));
        imp.status_page.set_icon_name(Some("dialog-error-symbolic"));
    }

    /// Add a discovered device to the list. Returns true if it's new.
    pub fn add_device(&self, address: bluer::Address, name: &str) -> bool {
        let imp = self.imp();
        let mut devices = imp.devices.borrow_mut();

        // Check for duplicate
        if devices.iter().any(|(a, _, _, _)| *a == address) {
            return false;
        }

        let arrow = gtk::Image::from_icon_name("go-next-symbolic");
        let spinner = gtk::Spinner::builder()
            .width_request(16)
            .height_request(16)
            .visible(false)
            .build();

        let row = adw::ActionRow::builder()
            .title(name)
            .subtitle(&address.to_string())
            .activatable(true)
            .build();
        row.add_suffix(&spinner);
        row.add_suffix(&arrow);

        devices.push((address, name.to_string(), arrow, spinner));

        imp.device_list.append(&row);
        imp.device_list.set_visible(true);
        imp.status_page.set_title("Devices Found");
        imp.status_page.set_description(Some("Tap a device to connect"));

        true
    }

    /// Get the address for a device at a given index.
    pub fn device_address_at(&self, index: usize) -> Option<bluer::Address> {
        self.imp().devices.borrow().get(index).map(|(a, _, _, _)| *a)
    }

    /// Show a connecting spinner on the row at `index`, hiding its arrow.
    pub fn set_row_connecting(&self, index: usize) {
        let devices = self.imp().devices.borrow();
        if let Some((_, _, arrow, spinner)) = devices.get(index) {
            arrow.set_visible(false);
            spinner.set_visible(true);
            spinner.set_spinning(true);
        }
    }

    /// Connect the list's row-activated signal.
    pub fn connect_device_activated<F: Fn(bluer::Address) + 'static>(&self, f: F) {
        let page = self.clone();
        self.imp().device_list.connect_row_activated(move |_, row| {
            let idx = row.index() as usize;
            if let Some(addr) = page.device_address_at(idx) {
                page.set_row_connecting(idx);
                f(addr);
            }
        });
    }

    pub fn clear_devices(&self) {
        let imp = self.imp();
        imp.devices.borrow_mut().clear();
        // Remove all rows
        while let Some(child) = imp.device_list.first_child() {
            imp.device_list.remove(&child);
        }
        imp.device_list.set_visible(false);
        imp.cancel_reconnect_button.set_visible(false);
        imp.status_page.set_icon_name(Some("bluetooth-symbolic"));
    }

    pub fn connect_cancel_reconnect<F: Fn() + 'static>(&self, f: F) {
        self.imp().cancel_reconnect_button.connect_clicked(move |_| f());
    }
}

impl Default for PinepalDevicesPage {
    fn default() -> Self {
        Self::new()
    }
}
