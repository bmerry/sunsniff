/* Copyright 2022 Bruce Merry
 *
 * This program is free software: you can redistribute it and/or modify it
 * under the terms of the GNU General Public License as published by the Free
 * Software Foundation, either version 3 of the License, or (at your option)
 * any later version.
 *
 * This program is distributed in the hope that it will be useful, but WITHOUT
 * ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or
 * FITNESS FOR A PARTICULAR PURPOSE. See the GNU General Public License for
 * more details.
 *
 * You should have received a copy of the GNU General Public License along
 * with this program. If not, see <https://www.gnu.org/licenses/>.
 */

use futures::channel::mpsc::UnboundedReceiver;
use futures::stream::StreamExt;
use log::{info, warn};
use rumqttc::{AsyncClient, ClientError, Event, EventLoop, MqttOptions, OptionError, QoS};
use serde::{self, Deserialize, Serialize};
use serde_json;
use std::collections::HashSet;
use std::iter::zip;
use std::sync::Arc;
use tokio::select;
use url::Url;

use super::fields::{Field, FieldType};
use super::receiver::{Receiver, Update};

fn log_event(event: &Event) {
    info!("Received event: {:?}", event);
}

struct ClassInfo<'a> {
    device_class: Option<&'a str>,
    state_class: &'a str,
}

impl<'a> ClassInfo<'a> {
    const fn new(device_class: &'a str, state_class: &'a str) -> Self {
        ClassInfo {
            device_class: Some(device_class),
            state_class,
        }
    }

    const fn new_no_device(state_class: &'a str) -> Self {
        ClassInfo {
            device_class: None,
            state_class,
        }
    }
}

impl From<FieldType> for ClassInfo<'static> {
    fn from(ft: FieldType) -> Self {
        match ft {
            FieldType::Charge | FieldType::Unitless => ClassInfo::new_no_device("measurement"),
            FieldType::Current => ClassInfo::new("current", "measurement"),
            FieldType::Energy => ClassInfo::new("energy", "total_increasing"),
            FieldType::Frequency => ClassInfo::new_no_device("measurement"),
            FieldType::Power => ClassInfo::new("power", "measurement"),
            FieldType::StateOfCharge => ClassInfo::new("battery", "measurement"),
            FieldType::Temperature => ClassInfo::new("temperature", "measurement"),
            FieldType::Time => ClassInfo::new_no_device("measurement"),
            FieldType::Voltage => ClassInfo::new("voltage", "measurement"),
        }
    }
}

#[derive(Serialize)]
struct Device<'a> {
    identifiers: (&'a str,),
}

#[derive(Serialize)]
struct Sensor<'a> {
    device: Device<'a>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device_class: Option<&'a str>,
    expire_after: i32,
    name: &'a str,
    object_id: &'a str,
    state_class: &'a str,
    state_topic: &'a str,
    unique_id: &'a str,
    unit_of_measurement: &'a str,
}

/// Field associated with a specific device
struct DeviceField<'a> {
    field: &'a Field<'a>,
    serial: &'a str,
    unique_id: String,
    state_topic: String,
    config_topic: String,
}

impl<'a> DeviceField<'a> {
    fn new(field: &'a Field<'a>, serial: &'a str) -> Self {
        let unique_id = format!("sunsniff_{}_{}", serial, field.id);
        let state_topic = format!("homeassistant/sensor/{unique_id}/state");
        let config_topic = format!("homeassistant/sensor/{unique_id}/config");
        Self {
            field,
            serial,
            unique_id,
            state_topic,
            config_topic,
        }
    }
}

/// Set an client ID in the URL if there isn't one.
///
/// This works around https://github.com/bytebeamio/rumqtt/issues/1086
fn default_client_id(url: &mut Url) {
    if !url.query_pairs().any(|(key, _)| key == "client_id") {
        url.query_pairs_mut().append_pair("client_id", "");
    }
}

pub struct MqttReceiver {
    client: AsyncClient,
    event_loop: EventLoop,
    registered: HashSet<String>,
}

impl MqttReceiver {
    pub fn new(config: &Config) -> Result<Self, OptionError> {
        let mut url = Url::parse(&config.url)?;
        default_client_id(&mut url);
        let mut options = MqttOptions::try_from(url)?;
        if let Some(username) = config.username.as_ref()
            && let Some(password) = config.password.as_ref()
        {
            options.set_credentials(username, password);
        }
        let (client, event_loop) = AsyncClient::new(options, 5);
        Ok(MqttReceiver {
            client,
            event_loop,
            registered: HashSet::new(),
        })
    }

    async fn register_field(
        client: &mut AsyncClient,
        registered: &mut HashSet<String>,
        field: &DeviceField<'_>,
    ) -> Result<(), ClientError> {
        if !registered.contains(&field.unique_id) {
            let full_name = format!("{} {}", field.field.group, field.field.name);
            let class_info: ClassInfo = field.field.field_type.into();
            let sensor = Sensor {
                device: Device {
                    identifiers: (field.serial,),
                },
                device_class: class_info.device_class,
                expire_after: 600,
                name: &full_name,
                object_id: &field.unique_id,
                state_class: class_info.state_class,
                state_topic: &field.state_topic,
                unique_id: &field.unique_id,
                unit_of_measurement: field.field.unit,
            };
            // TODO: more graceful error handling on to_vec
            client
                .publish(
                    &field.config_topic,
                    QoS::AtLeastOnce,
                    true,
                    serde_json::to_vec(&sensor).unwrap(),
                )
                .await?;
            registered.insert(field.unique_id.to_owned());
        }
        Ok(())
    }
}

impl Receiver for MqttReceiver {
    async fn run<'a>(&mut self, mut receiver: UnboundedReceiver<Arc<Update<'a>>>) {
        // When the receiver closes, the first pattern will match, which will drop
        // the polling of the rumqttc event loop.
        select! {
            _ = async {
                while let Some(update) = receiver.next().await {
                    for (field, value) in zip(update.fields.iter(), update.values.iter()) {
                        let device_field = DeviceField::new(field, &update.serial);
                        Self::register_field(&mut self.client, &mut self.registered, &device_field)
                            .await
                            .unwrap_or_else(|e| warn!("Registering {} failed: {}", field.id, e));
                        let payload = value.to_string().as_bytes().to_vec();
                        self.client.publish(device_field.state_topic, QoS::AtMostOnce, false, payload)
                            .await
                            .unwrap_or_else(|e| warn!("Sending update for {} failed: {}", field.id, e));
                    }
                }
            } => {}
            _ = async {
                loop {
                    match self.event_loop.poll().await {
                        Ok(event) => {
                            log_event(&event);
                        }
                        Err(err) => {
                            warn!("MQTT connection error: {}", err);
                        }
                    }
                }
            } => {}
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub url: String,
    pub username: Option<String>,
    pub password: Option<String>,
}

#[cfg(test)]
mod test {
    use super::*;
    use url::Url;

    #[test]
    fn test_default_client_id_missing() {
        let mut url = Url::parse("mqtt://example.com:1883/topic").unwrap();
        default_client_id(&mut url);
        assert_eq!(url.as_str(), "mqtt://example.com:1883/topic?client_id=");
    }

    #[test]
    fn test_default_client_id_present() {
        let mut url = Url::parse("mqtt://example.com:1883/topic?client_id=myclientid").unwrap();
        default_client_id(&mut url);
        assert_eq!(
            url.as_str(),
            "mqtt://example.com:1883/topic?client_id=myclientid"
        );
    }
}
