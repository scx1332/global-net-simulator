//! Sans-IO core of the global-net-simulator.
//!
//! The engine has no threads, no sockets and no clock: time is a `u64` of
//! nanoseconds passed in by the caller and randomness comes from seeded
//! generators. The same state machines run under the deterministic driver
//! in this crate ([`Simulation`]) and under the real-time driver of the
//! `gns` crate.
//!
//! The semantics of every modelled effect are defined in `docs/design.md`.

pub mod capture;
pub mod config;
pub mod geo;
pub mod impair;
pub mod link;
pub mod node;
pub mod packet;
pub mod params;
pub mod profiles;
pub mod rng;
pub mod routing;
pub mod sim;
pub mod stats;
pub mod topology;
pub mod traffic;
pub mod units;

pub use capture::{CaptureSink, PcapngWriter};
pub use config::{Config, load_config, parse_config};
pub use link::{Admission, LinkDirection, Released};
pub use packet::{Ecn, HeaderSizes, Packet, Protocol};
pub use params::{DelaySpec, Jitter, JitterDistribution, LinkOverrides, LinkParams, Selector};
pub use profiles::Profile;
pub use routing::Prefix;
pub use sim::{Datagram, SendOptions, Simulation, SocketId};
pub use stats::{DropReason, Histogram, Snapshot};
pub use topology::{ConfigError, DirId, NodeId, NodeKind, Topology, TopologyBuilder, Via};
pub use units::{QueueLimit, Rate};
