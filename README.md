# global-net-simulator

`gns` is a user-space network simulator. It stands in for a real network
between application endpoints: hosts, routers and point-to-point links whose
directions each have their own delay, jitter, loss, bandwidth and queue. It
carries real UDP datagrams between in-process sockets, in virtual time
(exact and reproducible) or in real time (live traffic, multithreaded), with
no root privileges and no kernel network configuration.

Every effect is defined in [docs/design.md](docs/design.md), implemented once
in a sans-IO core, tested, and in real time its timing error is measured and
reported with every result ([docs/measurements.md](docs/measurements.md)).

Status: stage 1. In-process sockets only; a loopback UDP gateway and a client
crate for separate processes are designed but not built (design section 12).

## Quick start

```
cargo build --release
./target/release/gns check examples/transatlantic.toml
./target/release/gns run examples/transatlantic.toml --virtual --links
./target/release/gns run examples/shared-bottleneck.toml --workers 4 --links
./target/release/gns bench throughput --hops 1,4 --sizes 1200 --workers 1,4
./target/release/gns bench timing --loads sparse,1gbit
./target/release/gns bench shared --flows 64 --total 1gbit
./target/release/gns profiles
```

A topology file:

```toml
[simulation]
seed = 1

[[host]]
name = "client"
ip = "10.0.0.1"

[[router]]
name = "r1"

[[host]]
name = "server"
ip = "10.0.0.2"

[[link]]
a = "client"
b = "r1"
profile = "cable"          # built-in profile; a->b is the uplink

[[link]]
a = "r1"
b = "server"
delay = "36ms"
rate = "1gbit"
queue = "4MiB"
loss = "0.1%"
[link.b_to_a]              # one direction only
jitter = "2ms"

[[flow]]                   # traffic for `gns run`
from = "client"
to = "server"
rate = "50mbit"            # IP-level rate, or "max"
size = 1200                # UDP payload bytes
```

From Rust (complete program in `crates/gns/examples/quickstart.rs`):

```rust
use gns::{Network, RtConfig};
use gns::core::{LinkOverrides, Rate, TopologyBuilder};
use std::time::Duration;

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
```

The deterministic driver `gns::core::Simulation` has the same model with
explicit virtual time (`send`, `run_until`, `recv`).

## The model in one page

* Nodes are hosts (endpoints with sockets) and routers (longest-prefix-match
  forwarding, hop limit). Node processing takes no time.
* Links are point-to-point and full duplex; each direction is a pipeline:
  MTU check, drop-tail queue (limit in packets, bytes or time), transmitter at
  `rate` with exact integer serialization, then loss, duplication,
  corruption and reordering decided at transmission start, then propagation
  `delay + jitter`. Jitter never reorders packets unless enabled.
* Loss and the other effects use Bernoulli, Gilbert-Elliott, every-n-th or
  explicit-list selection; jitter is uniform or truncated normal with
  optional correlation that preserves the distribution.
* Sizes: rates and MTU count IP packets (payload + UDP + IP headers) plus an
  optional per-link framing overhead.
* Routing: automatic lowest-latency host routes, plus static routes.
* Randomness: one seeded stream per effect, link and direction; virtual-time
  runs are bit-for-bit reproducible.
* Real time: worker threads own link directions; packets carry logical
  timestamps so timing errors do not accumulate across hops; workers sleep
  and then spin to each release time. Release error, admission lag and the
  application's receive lateness are measured.
* Sockets: never-blocking sends, segmented (GSO-style) transmits of up to 64
  datagrams without copying, poll-based batch receive with metadata and
  wakers, bounded receive buffers with drop counters.
* Observability: per direction, node and socket counters, drops by reason,
  queue depths, delay and timing histograms, JSON snapshots, pcapng capture
  (virtual time).
* Configuration: TOML with units (`"36ms"`, `"100mbit"`, `"4MiB"`, `"1%"`),
  strict validation naming the offending key, named link profiles
  ([docs/profiles.md](docs/profiles.md)), geographic delays from city
  locations, and an equivalent builder API.

## Crates

| crate | contents |
|-------|----------|
| `crates/gns-core` | sans-IO engine, virtual-time driver, configuration, traffic generators |
| `crates/gns` | real-time driver and in-process sockets |
| `crates/gns-cli` | the `gns` command |

## Limits

Read these before trusting a result:

* Real-time accuracy depends on the machine. Under load the simulator
  releases packets within a microsecond; for sparse traffic the default
  50 us spin cannot hide CPU wake-up latency (about 100 us late at the median
  on the measured machine), and the receiving application's own wake-up adds
  tens to hundreds of microseconds that no simulator setting removes.
* Constant-rate flows sharing a full drop-tail queue split the drops in a way
  that depends on microsecond timing; aggregate drops are robust, per-flow
  shares under perfectly periodic traffic are not.
* A run with `overload` drops is not a valid model run; `gns run` warns.
* Not modelled: node processing time, fragmentation and ICMP, link-layer
  behaviour, queue disciplines other than drop-tail, ECN marking, token
  bucket bursts, route changes during a run, NAT and firewalls, sender-side
  socket buffers. See design section 16.

## Development

```
cargo +1.96.0 fmt --all --check
cargo +1.96.0 clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo +1.91.0 check --workspace --all-targets   # minimum supported Rust version
```

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
