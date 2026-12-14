//! The example from the README: two hosts, one link, one datagram.
//!
//! `cargo run -p gns --example quickstart`

use gns::core::{LinkOverrides, Rate, TopologyBuilder};
use gns::{Network, RtConfig};
use std::time::Duration;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut b = TopologyBuilder::new();
    b.host("a").ip("10.0.0.1".parse()?);
    b.host("b").ip("10.0.0.2".parse()?);
    b.link("a", "b").params(
        LinkOverrides::default()
            .delay(Duration::from_millis(20))
            .rate(Rate::mbit(100)),
    );
    let net = Network::start(b.build()?, RtConfig::default())?;
    let sa = net.bind("a", "0.0.0.0:5000".parse()?)?;
    let sb = net.bind("b", "0.0.0.0:6000".parse()?)?;
    sa.send_to(b"hello", "10.0.0.2:6000".parse()?)?;
    let d = sb.recv_bytes()?; // arrives 20 ms plus serialization later
    println!(
        "{} -> {}: {:?}, modelled one-way latency {} ns, received {} ns after the modelled arrival",
        d.src,
        d.dst,
        String::from_utf8_lossy(&d.payload),
        d.arrival - d.sent_at,
        sb.now() - d.arrival
    );
    Ok(())
}
