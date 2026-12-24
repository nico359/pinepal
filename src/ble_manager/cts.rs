// SPDX-License-Identifier: GPL-3.0-or-later

use bluer::gatt::local::{
    Application, ApplicationHandle, Characteristic, CharacteristicRead, Service,
};
use bluer::Adapter;
use chrono::{Datelike, Local, Timelike};
use futures::FutureExt;

use super::{CHR_CURRENT_TIME, SRV_CURRENT_TIME};

/// Starts a local GATT server advertising the Current Time Service (CTS).
/// InfiniTime reads this characteristic on connect to sync its clock.
/// The returned handle must be kept alive to keep the service registered.
pub(super) async fn start_current_time_service(adapter: &Adapter) -> bluer::Result<ApplicationHandle> {
    let app = Application {
        services: vec![Service {
            uuid: SRV_CURRENT_TIME,
            primary: true,
            characteristics: vec![Characteristic {
                uuid: CHR_CURRENT_TIME,
                read: Some(CharacteristicRead {
                    read: true,
                    fun: Box::new(move |_req| {
                        async move {
                            let now = Local::now();
                            let year = (now.year() as u16).to_le_bytes();
                            let payload = vec![
                                year[0],
                                year[1],
                                now.month() as u8,
                                now.day() as u8,
                                now.hour() as u8,
                                now.minute() as u8,
                                now.second() as u8,
                                now.weekday().number_from_monday() as u8,
                                0x00, // Fractions256
                                0x00, // Adjust reason
                            ];
                            log::debug!("CTS read: {:?}", payload);
                            Ok(payload)
                        }
                        .boxed()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    adapter.serve_gatt_application(app).await
}
