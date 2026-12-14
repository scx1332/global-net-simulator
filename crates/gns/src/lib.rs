//! Real-time driver and in-process sockets of the global-net-simulator.
//!
//! [`Network::start`] runs a [`gns_core::Topology`] on worker threads in real
//! time; [`Network::bind`] returns a [`UdpSocket`] attached to a host of the
//! simulated network. The model itself (links, routing, statistics) lives in
//! [`gns_core`], re-exported as [`core`]. Semantics: `docs/design.md`.

pub use gns_core as core;

pub mod clock;
pub mod flows;
mod inbox;
mod network;
pub mod observe;
pub mod placement;
mod socket;
mod worker;

pub use gns_core::packet::{MAX_UDP_PAYLOAD_V4, MAX_UDP_PAYLOAD_V6};
pub use network::{Network, RtConfig, overload_drops};
pub use observe::{CaptureHandle, CaptureReport, Validity, ValidityThresholds};
pub use placement::Placement;
pub use socket::{
    DEFAULT_RECV_BUFFER, MAX_SEGMENTS, OverloadPolicy, RecvMeta, RxDatagram, Transmit, UdpSocket,
};
