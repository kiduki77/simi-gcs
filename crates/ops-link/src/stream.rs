//! Telemetry stream rates. A radio link gets fewer messages than an IP link, because a telemetry
//! radio carries a few kilobytes a second shared by every vehicle on it.

use ops_api::LinkEndpoint;

/// Requested telemetry rate for MAV_DATA_STREAM_ALL, 1 to 50 Hz. ArduPilot follows it; PX4
/// streams by its own MAVLink instance settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamRate(u8);

impl StreamRate {
    pub const fn new(hz: u8) -> Option<Self> {
        match hz {
            1..=50 => Some(Self(hz)),
            _ => None,
        }
    }

    pub const fn hz(self) -> u8 {
        self.0
    }
}

/// Which rate a link gets. A serial port is a telemetry radio; UDP and TCP are IP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StreamGroup {
    Radio,
    Ip,
}

impl StreamGroup {
    pub const ALL: [StreamGroup; 2] = [StreamGroup::Radio, StreamGroup::Ip];

    pub fn of(endpoint: &LinkEndpoint) -> Self {
        match endpoint {
            LinkEndpoint::Serial { .. } => StreamGroup::Radio,
            LinkEndpoint::UdpListen { .. }
            | LinkEndpoint::UdpClient { .. }
            | LinkEndpoint::TcpClient { .. } => StreamGroup::Ip,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamRates {
    pub radio: StreamRate,
    pub ip: StreamRate,
}

impl StreamRates {
    /// 4 Hz on a radio, 10 Hz on IP.
    pub const DEFAULT: StreamRates = StreamRates {
        radio: StreamRate(4),
        ip: StreamRate(10),
    };

    pub const fn get(self, group: StreamGroup) -> StreamRate {
        match group {
            StreamGroup::Radio => self.radio,
            StreamGroup::Ip => self.ip,
        }
    }

    pub fn for_endpoint(self, endpoint: &LinkEndpoint) -> StreamRate {
        self.get(StreamGroup::of(endpoint))
    }
}

impl Default for StreamRates {
    fn default() -> Self {
        Self::DEFAULT
    }
}
