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
use jiff::Timestamp;
use log::{info, warn};
use reqwest::Request;
use serde::Deserialize;
use std::borrow::Cow;
use std::error::Error;
use std::iter::zip;
use std::sync::Arc;
use std::time::Duration;

use super::receiver::{Receiver, Update};

#[derive(Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
enum HealthCheckStatus {
    Pass,
    Fail,
}

#[derive(Deserialize)]
struct HealthCheck {
    status: HealthCheckStatus,
    message: Option<String>,
}

#[derive(Deserialize, Debug)]
struct ClientError {
    code: String,
    message: Option<String>,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.message {
            Some(message) => write!(f, "client error: {} ({})", self.code, message),
            None => write!(f, "client error: {}", self.code),
        }
    }
}

impl Error for ClientError {}

fn escape<'a>(s: &'a str) -> Cow<'a, str> {
    const SPECIAL: &[char] = &['\\', ' ', ',', '#', '=', '"'];
    if s.find(SPECIAL).is_none() {
        Cow::Borrowed(s)
    } else {
        let mut out = String::with_capacity(s.len());
        let mut last = 0;
        for (pos, part) in s.match_indices(SPECIAL) {
            out.push_str(&s[last..pos]);
            out.push('\\');
            out.push_str(part);
            last = pos + 1;
        }
        out.push_str(&s[last..]);
        Cow::Owned(out)
    }
}

fn encode_write<'a>(
    out: &mut String,
    measurement: &str,
    timestamp: Timestamp,
    tags: impl IntoIterator<Item = (&'a str, &'a str)>,
    fields: impl IntoIterator<Item = (&'a str, f64)>,
) {
    out.push_str(&escape(measurement));
    let mut first = true;
    for (key, value) in tags.into_iter() {
        out.push(',');
        out.push_str(&escape(key));
        out.push('=');
        out.push_str(&escape(value));
    }
    for (key, value) in fields.into_iter() {
        out.push(if first { ' ' } else { ',' });
        first = false;
        out.push_str(&escape(key));
        out.push('=');
        out.push_str(&value.to_string());
    }
    out.push(' ');
    out.push_str(&timestamp.as_nanosecond().to_string());
    out.push('\n');
}

pub struct Influxdb2Receiver {
    client: reqwest::Client,
    base: reqwest::Url,
    write_url: reqwest::Url,
    org: String,
    bucket: String,
}

impl Influxdb2Receiver {
    async fn health(&self) -> Result<HealthCheck, Box<dyn Error>> {
        let response: reqwest::Response = self.client.get(self.base.join("health")?).send().await?;
        Ok(response.error_for_status()?.json::<HealthCheck>().await?)
    }

    pub async fn new(config: &Config) -> Result<Self, Box<dyn Error>> {
        let token_header = format!("Token {}", config.token);
        let mut token_header = reqwest::header::HeaderValue::from_str(&token_header)?;
        token_header.set_sensitive(true);

        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::AUTHORIZATION, token_header);

        let client = reqwest::Client::builder()
            .default_headers(headers)
            .timeout(Duration::from_secs(5))
            .build()?;
        let base = reqwest::Url::parse(&config.host)?;
        let write_url = base.join("/api/v2/write")?;
        let me = Self {
            client,
            base,
            write_url,
            org: config.org.to_owned(),
            bucket: config.bucket.to_owned(),
        };

        match me.health().await {
            Ok(health_check) => match health_check.status {
                HealthCheckStatus::Fail => match health_check.message {
                    Some(ref message) => {
                        warn!("Influxdb server is unhealthy: {message}");
                    }
                    None => {
                        warn!("Influxdb server is unhealthy");
                    }
                },
                HealthCheckStatus::Pass => {
                    info!(
                        "Successfully connected to Influxdb server at {}",
                        config.host
                    );
                }
            },
            Err(err) => {
                warn!("Could not connect to Influxdb server: {err}");
            }
        }
        Ok(me)
    }

    async fn send(&self, request: Request) -> Result<(), Box<dyn Error>> {
        let response = self.client.execute(request).await?;
        let status_err = response.error_for_status_ref().map(|_| ());
        if let Ok(data) = response.json::<ClientError>().await {
            return Err(Box::new(data));
        }
        status_err?;
        Ok(())
    }
}

impl Receiver for Influxdb2Receiver {
    async fn run<'a>(&mut self, mut receiver: UnboundedReceiver<Arc<Update<'a>>>) {
        while let Some(update) = receiver.next().await {
            let mut payload = String::new();
            for (field, value) in zip(update.fields.iter(), update.values.iter()) {
                let tag_storage = [
                    ("serial", update.serial.as_str()),
                    ("group", field.group),
                    ("name", field.name),
                    ("unit", field.unit),
                ];
                let tags = if field.unit.is_empty() {
                    &tag_storage[..3]
                } else {
                    &tag_storage[..]
                };
                let fields = &[("value", *value)];
                encode_write(
                    &mut payload,
                    "inverter",
                    update.timestamp,
                    tags.iter().copied(),
                    fields.iter().copied(),
                );
            }
            if !payload.is_empty() {
                let request = self
                    .client
                    .post(self.write_url.clone())
                    .header(reqwest::header::CONTENT_TYPE, "text/plain; charset=utf-8")
                    .header(reqwest::header::ACCEPT, "application/json")
                    .query(&[
                        ("precision", "ns"),
                        ("org", self.org.as_str()),
                        ("bucket", self.bucket.as_str()),
                    ])
                    .body(payload.clone())
                    .build()
                    .unwrap(); // TODO: what conditions could cause it to fail?
                loop {
                    match self.send(request.try_clone().unwrap()).await {
                        Ok(_) => {
                            break;
                        }
                        Err(err) => {
                            info!("Error writing to Influxdb; trying again in 5s ({err})");
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        }
                    }
                }
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_host")]
    pub host: String,
    pub org: String,
    pub token: String,
    pub bucket: String,
}

fn default_host() -> String {
    "http://localhost:8086".to_string()
}

#[cfg(test)]
mod test {
    use super::{encode_write, escape};
    use jiff::Timestamp;

    #[test]
    fn test_escape_fast_path() {
        assert_eq!(&escape("helloworld"), "helloworld");
    }

    #[test]
    fn test_escape() {
        assert_eq!(&escape(r#"a b,c\="d"#), r#"a\ b\,c\\\=\"d"#);
    }

    #[test]
    fn test_encode_write() {
        let fields1 = &[("foo", 1.5), ("bar", 2.5)];
        let fields2 = &[("baz", 3.5)];
        let tags = &[
            ("serial", "12345678"),
            ("group", "group1"),
            ("name", "name1"),
        ];
        let time = Timestamp::constant(1234567890, 987654321);
        let mut out = String::new();
        encode_write(
            &mut out,
            "inverter",
            time,
            tags.iter().cloned(),
            fields1.iter().cloned(),
        );
        encode_write(
            &mut out,
            "inverter",
            time,
            tags.iter().cloned(),
            fields2.iter().cloned(),
        );
        assert_eq!(
            out,
            concat!(
                "inverter,serial=12345678,group=group1,name=name1 foo=1.5,bar=2.5 1234567890987654321\n",
                "inverter,serial=12345678,group=group1,name=name1 baz=3.5 1234567890987654321\n"
            )
        );
    }
}
