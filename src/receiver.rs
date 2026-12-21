/* Copyright 2022-2023 Bruce Merry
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

//! Trait to be implemented by receiver plugins

use futures::channel::mpsc::UnboundedReceiver;
use futures::stream::Stream;
use jiff::Timestamp;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use super::fields::Field;

/// A set of values associated with all fields
#[derive(Debug)]
pub struct Update<'a> {
    /// Nanoseconds since UNIX epoch
    pub timestamp: Timestamp,
    /// Inverter serial number
    pub serial: String,
    /// Fields contained in the update
    pub fields: &'a [Field<'a>],
    /// Values for the fields in `fields` (with the same length)
    pub values: Vec<f64>,
}

/// Trait to be implemented by receiver plugins
pub trait Receiver {
    /// Run forever, receiving a stream of updates
    fn run<'a>(&mut self, receiver: UnboundedReceiver<Arc<Update<'a>>>)
    -> impl Future<Output = ()>;
}

impl<'a> Update<'a> {
    pub fn new(
        timestamp: Timestamp,
        serial: impl Into<String>,
        fields: &'a [Field<'a>],
        values: Vec<f64>,
    ) -> Self {
        Update {
            timestamp,
            serial: serial.into(),
            fields,
            values,
        }
    }
}

pub type UpdateItem = Arc<Update<'static>>;
pub type UpdateStream = Pin<Box<dyn Stream<Item = UpdateItem>>>;
