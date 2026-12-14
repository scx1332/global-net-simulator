# global-net-simulator: design

Status: stage 1 (core engine, deterministic driver, real-time driver, in-process
sockets, configuration, CLI). This document is the reference for the semantics
of every modelled effect. If the code and this document disagree, that is a bug
in one of them.

Contents

1. Purpose and scope
2. Architecture
3. Time, randomness and determinism
4. Network model: nodes, interfaces, addresses, links, packets, sizes
5. The link direction pipeline (exact semantics)
6. Selection models: loss, duplication, corruption, reordering
7. Jitter
8. Routing
9. Node behaviour: hosts, routers, sockets
10. The deterministic driver (virtual time)
11. The real-time driver
12. In-process sockets and the attachment boundary
13. Observability
14. Configuration
15. Traffic generators and the command line tool
16. Not modelled
17. Departures from the original plan
18. Open questions
19. Validation targets for later stages

---

## 1. Purpose and scope

gns is a user-space network simulator. It stands in for a real network
between application endpoints: hosts, routers and point-to-point links, each
link direction with its own delay, jitter, loss, bandwidth and queue. It carries
real application datagrams (UDP) between in-process sockets, without root,
without touching kernel network configuration and without real devices.

The main use: several application nodes at once (for example several clients
and several servers of a peer-to-peer library) exchanging reliable,
TCP-like traffic carried over QUIC, on fast links with long delays, shared
bottlenecks and lossy links. Many hosts, many sockets and many concurrent
flows through shared link directions are the normal case, not an edge case.

The central requirement is trust. Each effect has one precise definition
(this document), the definition is implemented once (in the sans-IO core), and
the same code runs under virtual time (exact, reproducible) and under real time
(live traffic). The real-time driver measures its own error (how late each
packet was released compared to the model's intended time) and reports it with
every result.

## 2. Architecture

```
            +----------------------------- gns-cli (binary `gns`) ------------------+
            |  check | run (virtual / real time) | bench | profiles                 |
            +------------------------------------------------------------------------+
                     |                                       |
   +-----------------v-------------+          +--------------v--------------------+
   | gns-core (sans-IO)            |          | gns (real time)                   |
   |  units, config, profiles, geo |          |  Network: worker threads          |
   |  topology + builder, routing  |<---------|  UdpSocket (blocking + poll)      |
   |  link direction state machine |          |  hand-off inboxes, wait strategy  |
   |  node forwarding, stats       |          |  snapshot / control messages      |
   |  Simulation (virtual time)    |          |  flow runner (traffic generators) |
   |  traffic generators + sinks   |          +-----------------------------------+
   |  pcapng writer                |
   +-------------------------------+
```

| crate      | role | dependencies |
|------------|------|--------------|
| `gns-core` | the engine: no threads, no sockets, no clock. Time is a `u64` of nanoseconds passed in by the caller. | `bytes`, `serde`, `toml` |
| `gns`      | the real-time multithreaded driver `Network` and the in-process `UdpSocket`. Re-exports `gns-core` as `gns::core`. | `gns-core`, `bytes`, `serde`, `libc` (Linux, one call) |
| `gns-cli`  | the `gns` binary. | `gns`, `clap`, `serde`, `serde_json` |

Modules:

| module | contents |
|--------|----------|
| `gns_core::units` | parsing and formatting of durations, rates, sizes, percentages, queue limits |
| `gns_core::rng` | SplitMix64 seed derivation, xoshiro256++, normal sampling and CDF |
| `gns_core::packet` | `Packet`, `Ecn`, `HeaderSizes` |
| `gns_core::params` | `LinkParams`, `LinkOverrides`, `Selector`, `Jitter`, `DelaySpec` |
| `gns_core::impair` | selection-model and jitter state |
| `gns_core::link` | `LinkDirection`, the per-direction pipeline (section 5) |
| `gns_core::routing` | prefixes, routing tables, Dijkstra |
| `gns_core::topology` | `Topology`, `TopologyBuilder`, configuration errors |
| `gns_core::node` | `forward` (router and host decisions), `SocketTable` |
| `gns_core::stats` | counters, drop reasons, histograms, snapshots |
| `gns_core::sim` | `Simulation`, the virtual-time driver |
| `gns_core::traffic` | flow specifications, payload header, pacer, flow sink, virtual-time runner |
| `gns_core::config` | TOML parsing into the builder |
| `gns_core::profiles`, `gns_core::geo` | built-in link profiles; great-circle delays and the city table |
| `gns_core::capture` | capture hook and pcapng writer |
| `gns::network`, `gns::worker`, `gns::inbox`, `gns::clock` | the real-time driver |
| `gns::socket` | `UdpSocket` |
| `gns::flows` | real-time flow runner |

The core is organised as state machines and pure functions that the drivers
call:

* `LinkDirection` (one per direction of every link): `offer(t, packet)`,
  `poll(t, out)`, `next_wakeup()`, `set_params(t, params)`.
* `node::forward(topology, node, &mut packet)`: given the node a packet has
  reached, returns a verdict: send on link direction `d`, deliver locally, or
  drop with a reason. Nodes are stateless; the only per-packet change a node
  makes is the hop-limit decrement.
* `SocketTable` (sockets of a host): maps a destination address and port to
  a socket.

A driver owns these state machines, feeds packets into them with timestamps,
asks them when they next need attention, and moves released packets to the
next stage. The virtual-time driver does this in one thread with an event
queue. The real-time driver does it in several threads with real clocks.

## 3. Time, randomness and determinism

Time is `u64` nanoseconds since the start of the simulation. All model
arithmetic is integer arithmetic on nanoseconds and bits; floating point is
used only to sample random distributions and to convert human units.

Randomness: each link direction owns several independent random streams, one
per effect: loss (1), duplication (2), corruption selection (3), corruption
bit position (4), reordering (5), jitter (6). Each stream is a xoshiro256++
generator seeded through SplitMix64 from the tuple (global seed, link key,
direction, stream id), where the link key is the FNV-1a hash of
`"a|b|ordinal"`: the endpoint node names and the ordinal of the link among
links between the same two nodes. Consequences:

* Results do not depend on thread interleaving or on the number of worker
  threads: a link direction draws random numbers only when it processes its
  own packets.
* Enabling or changing one effect does not change the random decisions of
  another effect (adding jitter does not move which packets are lost).
* Reordering links in the configuration file, or adding unrelated links,
  does not change the streams of existing links. Renaming a node does.

Determinism guarantees:

* Virtual time: a run is a pure function of (topology, seed, the sequence of
  application calls with their timestamps). Same inputs, bit-identical
  outputs, including timestamps of every delivered packet. Tested by property
  tests (trace and JSON snapshot equality).
* Real time: the k-th packet that reaches a given stage of a given link
  direction gets the k-th decision of that stage's stream. The sequence of
  packets reaching a stage can still differ between runs because wall-clock
  timing decides queue drops and the interleaving of packets from different
  senders. For a single flow through a path without queue overflow, the set of
  lost, duplicated, corrupted and reordered packets is identical across runs
  with the same seed (tested).

## 4. Network model

### Nodes

A node is a host or a router.

* Host: a traffic endpoint. Has sockets. Does not forward packets that are not
  addressed to it (drop reason `not_local`). Hosts are never transit nodes in
  path computation.
* Router: forwards by longest-prefix match. Decrements the hop limit. Has no
  sockets; packets addressed to a router's own address are dropped with
  reason `no_socket`.

Node processing takes zero time and has unlimited capacity. Queueing happens
only in the egress queue of each link direction, as on a router whose
forwarding plane is faster than its links. Nodes keep no per-flow state and
do not rewrite addresses.

### Interfaces and addresses

Each link endpoint creates one interface on its node, named `eth0`, `eth1`, ...
in the order links are declared. An interface has zero or more IPv4 and IPv6
addresses.

* A link endpoint may carry addresses (`a = { node = "x", ip = [...] }`);
  they go on that interface.
* Addresses given on the node (`ip = [...]` in `[[host]]` or `[[router]]`, or
  `.ip(...)` in the builder) go on the node's first interface, `eth0`. A node
  with addresses but no links is an error.
* A host without any address gets an IPv4 address automatically from
  `10.0.0.0/8` in declaration order (10.0.0.1, 10.0.0.2, ...), skipping `.0`,
  `.255` and addresses already used. Routers need no addresses.
* Unspecified, multicast and loopback addresses are rejected; an address used
  twice is an error.

Address ownership follows the weak host model (as Linux): a node owns all
addresses of all its interfaces and accepts a packet addressed to any of them
on any interface. This is why node-level addresses can live on `eth0` even for
a host with several links.

### Links

A link connects two interfaces (`a` and `b`). It has two directions,
`a->b` and `b->a`, each with its own parameters (section 5). Links are full
duplex: the directions do not share capacity. A link is named `a--b` by
default (`a--b#2`, `a--b#3`, ... for further links between the same nodes),
or `name = "..."`. A direction is addressed as `"from->to"` with node names
(the first link between the two nodes) or as `"LINK:a->b"` / `"LINK:b->a"`
with the link name.

### Packets

| field       | meaning |
|-------------|---------|
| `src`, `dst` | socket addresses, both IPv4 or both IPv6 |
| `protocol`  | `Protocol::Udp` (an enum for future protocols) |
| `payload`   | `bytes::Bytes`; never copied on the path, except when corruption flips a bit (copy of that packet only) |
| `ecn`       | ECN codepoint (Not-ECT, ECT(0), ECT(1), CE), carried unchanged |
| `hop_limit` | IPv4 TTL / IPv6 hop limit; default 64 |
| `ip_size`   | size of the IP packet: payload + UDP header + IP header |
| `corrupted` | set when a bit was flipped |
| `sent_at`   | time the packet entered the network |
| `id`        | identifier for tracing |

### Sizes: what is counted where

Header sizes are configurable (`[simulation] ipv4_header = 20`,
`ipv6_header = 40`, `udp_header = 8`); IP options and extension headers are
not modelled.

| quantity | definition | used for |
|----------|------------|----------|
| payload | UDP payload bytes, what the application sends | socket byte counters, receive buffer limit |
| `ip_size` | payload + 8 (UDP) + 20 (IPv4) or 40 (IPv6) | MTU check, direction byte counters, flow rates (`rate = "100mbit"` in a `[[flow]]` is an IP-level rate), throughput reported by `gns run` and `gns bench` |
| frame | `ip_size + overhead` (`overhead` per direction, default 0; 38 models Ethernet's preamble and start delimiter 8, header 14, FCS 4 and inter-frame gap 12) | serialization time (link `rate`), byte queue limits |

Consequence for comparisons: tools that count payload only (for example the
bit rate most traffic generators report) show a few percent less than gns for
the same traffic. For 1200-byte payloads the IP size is 2.3 % larger over IPv4
and 4.0 % larger over IPv6; with `overhead = 38` the frame is 5.5 % larger
than the payload over IPv4. For small datagrams the difference is large
(100-byte payload: 28 % over IPv4). A link of `rate = "100mbit"` with
`overhead = 0` carries exactly 100 Mbit/s of IP packets.

### MTU and QUIC

`mtu` (per direction, default 1500) is the largest `ip_size` a direction
accepts; larger packets are dropped with reason `mtu_exceeded`. There is no
fragmentation and no ICMP, so a sender learns nothing except through loss.

| MTU | largest UDP payload over IPv4 / IPv6 |
|-----|--------------------------------------|
| 1500 (default) | 1472 / 1452 |
| 1280 (IPv6 minimum) | 1252 / 1232 |
| 1248 | 1220 / 1200 |
| 1228 | 1200 / 1180 |
| 9000 (`datacenter` profile) | 8972 / 8952 |

QUIC (RFC 9000, section 14) requires a path that carries UDP payloads of at
least 1200 bytes and pads the client's Initial packets to 1200 bytes. In gns:

* With the default MTU every QUIC packet size used in practice passes.
* With an MTU below the values in the 1200-byte row for the address family in
  use (1228 for IPv4, 1248 for IPv6), the padded Initial packets are dropped
  (`mtu_exceeded`) and the handshake cannot complete. The sender sees only
  timeouts.
* Between that minimum and 1500, the handshake works and the QUIC
  implementation's packetization-layer path MTU discovery (RFC 8899) probes
  larger sizes; probes above the MTU are dropped and counted as
  `mtu_exceeded`, so the discovered size is visible in the counters. Path MTU
  discovery that depends on ICMP Packet Too Big does not work (no ICMP).
* A QUIC implementation's discovered size depends on its search algorithm and
  may end slightly below the largest size the path accepts.

The size limit applies to IP packets; a segmented transmit (section 12) is
split into datagrams before the MTU check, as with UDP GSO.

## 5. The link direction pipeline

A packet offered to a link direction at time `t` (its logical arrival time at
the egress interface) passes these stages, in this order:

```
 offer(t) -> [1 MTU check] -> [2 queue admission] -> [3 FIFO queue + transmitter (rate)]
          -> [4 impairments: loss, duplication, corruption, reordering]
          -> [5 propagation: delay + jitter, FIFO rule] -> release at arrival time
```

Every offered packet is counted as offered, including those dropped by the
MTU check.

1. MTU. If `ip_size > mtu`, the packet is dropped (`mtu_exceeded`).
2. Queue admission (drop-tail). The queue holds packets whose transmission
   has not started; the packet being transmitted does not count. A packet
   that finds the transmitter idle and the queue empty starts transmitting at
   once and is always accepted, whatever the limit (so a limit of 0 means "no
   waiting room", not "no traffic"). Otherwise the limit is one of:
   * packets `N`: drop if `N` packets are already waiting;
   * bytes `B`: drop if waiting frame bytes plus this frame exceed `B`;
   * time `T`: drop if this packet would wait more than `T` before its
     transmission starts: the remaining transmission time of the current
     packet plus the waiting frame bytes at the current rate. This is a byte
     limit of about `rate * T` that follows rate changes.
   A dropped packet is counted with reason `queue_full`. When the rate is
   unlimited, nothing ever waits and the limit has no effect.
   Equal times: transmissions that start at time `t` leave the queue before a
   packet arriving at `t` is admitted.
3. Transmission. Packets leave the queue in FIFO order. A packet's
   transmission starts at `max(its arrival, end of the previous transmission)`
   and lasts `frame_size * 8 / rate` seconds. The division is exact over
   time: the remainder of each division is carried to the next packet, so the
   long-run rate is exact to the nanosecond and does not drift. The packet
   leaves the transmitter (last bit on the wire) at `tx_end`.
4. Impairments, decided when the transmission starts, using the parameters in
   force at that moment, each from its own random stream:
   1. loss: the packet is dropped (`loss`). It has consumed link capacity,
      like a frame lost on a radio or a corrupted frame discarded by the
      receiver.
   2. duplication: one extra copy is created. Copies do not consume extra
      capacity. Each copy goes through the remaining steps independently.
   3. corruption: one bit, uniformly chosen among the payload's bits, is
      flipped; the packet is marked `corrupted`. Empty payloads are not
      corrupted. See section 9 for what a host does with a corrupted packet.
   4. reordering: the packet is marked to be held back by `reorder_delay` and
      exempted from the FIFO rule below, so packets sent after it can
      overtake it.
5. Propagation. `arrival = tx_end + max(0, delay + jitter)`, where jitter is a
   sample from the jitter distribution (section 7).
   FIFO rule (default): a packet that is not marked for reordering arrives no
   earlier than the previous non-reordered packet of the same direction:
   `arrival = max(arrival, last_arrival)`. A reordered packet arrives at
   `tx_end + max(0, delay + jitter) + reorder_delay` without the FIFO rule.
   With `jitter_reorders = true` the FIFO rule is disabled entirely (netem's
   behaviour).
6. Release. The packet is handed to the node at the far end at `arrival`.

A safety limit bounds the bytes in propagation (`max_in_flight`, default 256
MiB of frames per direction); a packet that would exceed it is dropped with
reason `in_flight_limit`. It is not part of the model and is not expected to
be reached in sane configurations; it bounds memory when an unlimited-rate link
with a long delay is flooded.

### Parameter reference and comparison with netem / tbf

| parameter | meaning in gns | netem / tbf equivalent and differences |
|-----------|----------------|-----------------------------------------|
| `delay` | constant one-way propagation delay of this direction, added after transmission; `"geo"` / `"geo+2ms"` derive it from locations (section 14) | netem `delay TIME`. netem applies delay before its own rate limiting; gns applies it after (as a wire). |
| `jitter` | amplitude of the variation added to `delay`: uniform in `[-J, +J]`, or normal with standard deviation `J` (clamped at ±3J) | netem `delay TIME JITTER` with the same meaning for uniform and normal. netem reorders packets when jitter exceeds the inter-packet gap; gns does not unless `jitter_reorders = true`. |
| `jitter_distribution` | `uniform` (default) or `normal` | netem `distribution uniform/normal` (netem's default is uniform when no distribution is given). `pareto` and `paretonormal` are not implemented. |
| `jitter_correlation` | correlation of successive jitter samples, preserving the marginal distribution (section 7) | netem's correlation argument; netem's implementation shrinks the variance as correlation grows, gns's does not. |
| `jitter_reorders` | `false` (default): FIFO rule. `true`: each packet's arrival is independent, as netem | netem always behaves as `true` (unless a child qdisc is used). |
| `rate` | serialization rate in bit/s of frames (`ip_size + overhead`); `unlimited` disables serialization | netem `rate` (also with `packetoverhead`), tbf `rate`. tbf has a bucket (`burst`) that allows line-rate bursts; gns has no bucket: every frame is serialized at exactly `rate`. Linux counts the Ethernet header (14 bytes) in packet length; gns counts the IP packet plus `overhead`. |
| `overhead` | bytes added to every frame for rate and byte-queue accounting | netem `rate ... PACKETOVERHEAD`, tbf `overhead`. No cell (ATM) framing. |
| `queue` | limit of the egress queue in packets (`1000p`), bytes (`64KiB`) or time (`50ms`); default `1000p` | netem `limit` counts every packet held by netem, including those in the delay line, so a high rate times a long delay overflows it; gns's limit counts only packets waiting for the transmitter. tbf `limit` (bytes) and `latency` (time) correspond to the byte and time forms. |
| `mtu` | largest `ip_size` accepted, default 1500; larger packets are dropped | no netem equivalent (the device MTU). No fragmentation, no ICMP. |
| `loss` | selection model for loss (section 6); applied after the queue | netem `loss random P`, `loss gemodel p r 1-h 1-k` (mapping in section 6). netem drops before rate limiting, so lost packets do not use capacity; gns drops after transmission, so they do. netem's correlated random loss is not implemented (it is known not to produce the configured loss rate); use Gilbert-Elliott for bursts. |
| `duplicate` | selection model for duplication | netem `duplicate P`. netem re-enqueues the copy at the root qdisc; gns delivers the copy over the same direction with its own jitter sample. |
| `corrupt` | selection model for one-bit payload corruption | netem `corrupt P` flips a random bit anywhere in the packet, including headers; gns flips a payload bit and keeps headers intact. |
| `reorder` | selection model for packets held back by `reorder_delay` | netem `reorder P [CORR]` sends selected packets immediately (they overtake the queue of delayed packets), and `gap N`. gns holds selected packets back instead; the effect on the receiver (a packet arriving after later-sent ones) is the same, but gns's displacement is controlled by `reorder_delay` and does not require a large `delay`. |
| `reorder_delay` | extra delay of a reordered packet, default 1 ms | none |
| `max_in_flight` | safety bound on frames in propagation, default 256 MiB | none |
| `cost` | routing metric of this direction (section 8) | none |

### Runtime parameter changes

`set_params(t, params)` first advances the direction to `t` (transmissions
that start before `t` use the old parameters), then replaces the parameters.

* rate: the packet being transmitted completes at its scheduled time; later
  transmissions use the new rate.
* delay and jitter: apply to packets whose transmission starts after the
  change. Lowering the delay does not reorder: the FIFO rule holds back new
  packets behind those already in flight.
* queue limit: packets already waiting are kept even if they exceed the new
  limit; new arrivals are admitted only when below it.
* selection models: if the model changes, its state and packet numbering
  restart; if it is unchanged, they continue. The random streams always
  continue.
* MTU applies to packets offered after the change.

Routes are not recomputed when costs or delays change (section 8).

## 6. Selection models

Loss, duplication, corruption and reordering each use a selection model that
decides, for each packet reaching the stage, whether the effect applies.
Packets are numbered from 1 per direction and per stage (the n-th packet
reaching the loss stage is loss packet number n).

| model | TOML | definition |
|-------|------|------------|
| none | `"0%"` or absent | never |
| Bernoulli | `"1%"` or `{ model = "bernoulli", p = "1%" }` | independently with probability `p` |
| Gilbert-Elliott | `{ model = "gilbert-elliott", p = "1%", r = "30%", loss_good = "0%", loss_bad = "100%" }` | two-state Markov chain, starts in Good. For packet n in state S: the effect applies with probability `loss_good` (S = Good) or `loss_bad` (S = Bad); then the state moves Good->Bad with probability `p` or Bad->Good with probability `r`. Two random draws per packet. |
| every n-th | `{ model = "every-nth", n = 10 }` | packets n, 2n, 3n, ... |
| list | `{ model = "list", packets = [3, 4, 10] }` | exactly the listed packet numbers |

Gilbert-Elliott properties (used by the tests): stationary probability of Bad
is `p / (p + r)`; the mean number of consecutive packets in Bad is `1 / r`; the
mean effect rate is `loss_good * r/(p+r) + loss_bad * p/(p+r)`. With
`loss_good = 0, loss_bad = 1` (the simple Gilbert model) loss bursts have
mean length `1/r`. netem's `loss gemodel p r 1-h 1-k` corresponds to
`p`, `r`, `loss_bad = 1-h`, `loss_good = 1-k`.

## 7. Jitter

Jitter is a per-packet offset `j` added to `delay`. Parameters: amplitude `J`,
distribution, correlation `rho` in `[0, 1)`.

* uniform, `rho = 0`: `j = J * (2u - 1)`, `u` uniform in `[0, 1)`.
* normal, `rho = 0`: `j = J * clamp(z, -3, 3)`, `z` standard normal.
* `rho > 0`: a latent Gaussian AR(1) process
  `z_n = rho * z_(n-1) + sqrt(1 - rho^2) * e_n`, `e_n` standard normal,
  `z_1 = e_1`. Every `z_n` is standard normal, so the marginal distribution of
  `j` is exactly the configured one: normal uses `j = J * clamp(z_n, -3, 3)`,
  uniform uses `j = J * (2 * Phi(z_n) - 1)` with `Phi` the standard normal
  distribution function (a Gaussian copula). The lag-1 correlation of `z` is
  `rho`; for the uniform distribution the lag-1 Pearson correlation of `j` is
  `(6 / pi) * asin(rho / 2)`, slightly below `rho`.

The jitter sample is drawn once per packet that reaches the propagation stage
(including duplicate copies). With the FIFO rule, the delivered delay of a
packet can be larger than `delay + j` when it would otherwise overtake its
predecessor; the effective delay distribution therefore depends on the packet
spacing when the spacing is smaller than the jitter range. The statistics
report the actual modelled delays.

## 8. Routing

Every node has a routing table of (prefix, egress interface) entries, looked
up by longest-prefix match (separate tables for IPv4 and IPv6; one hash map per
prefix length present, searched from the longest length down).

Automatic routes: for every node `N` and every address `A` of every other node,
`N` gets a host route (`/32` or `/128`) to `A` through the first hop of the
lowest-cost path from `N` to the node owning `A`. Hosts can end a path but
are never crossed. The cost of a path is the sum of the `cost` of its link
directions in the direction of travel. The default cost of a direction is
`1 + delay in whole microseconds` (the configured propagation delay, without
jitter), so routes follow the lowest-latency path and, among paths of equal
latency, the one with fewer hops. Paths are compared by (cost, hops, index
of the first-hop link), so remaining ties go to the link declared first. Paths are
computed with Dijkstra's algorithm per source node on the directed graph of
link directions, so asymmetric costs produce asymmetric routes.

Static routes (`[[route]] node = "r1", prefix = "10.1.0.0/16",
via = "r2"` or `interface = "eth1"`) are added to the node's table. Lookup is
longest-prefix match first, as on a real router; only at equal prefix length
does a static route replace the automatic one. Because automatic routes are
host routes, a static route overrides the automatic path to an address only
if it is itself a host route (`/32`, `/128`); a shorter static prefix applies
to addresses that have no automatic route (addresses outside the topology, or
unreachable ones). `via` must name a neighbour over exactly one link; with
several parallel links use `interface`.

Routes are computed once when the topology is built. Recomputation after
link failure belongs to the timeline stage.

## 9. Node behaviour

### Routers

For a packet arriving on an interface: if the destination is one of the
router's addresses, drop (`no_socket`); else look up the route (`no_route` if
none); if the hop limit is 1 or less, drop (`hop_limit_exceeded`); otherwise
decrement the hop limit and offer the packet to the egress direction at the
arrival time. A router may send a packet back out of the interface it arrived
on.

### Hosts

Sending: a socket sends a datagram; the host looks up the route to the
destination, chooses the source address (the socket's bound address; if that
is unspecified, the first address of the destination's family on the egress
interface, else the host's first address of that family), and offers the
packet to the egress direction. With no route, single-datagram sends return
`NetworkUnreachable` (as `sendto` with `ENETUNREACH`) and every datagram is
counted as a socket drop `no_route`. Datagrams to one of the host's own
addresses are delivered locally without traversing a link and without delay.

Receiving: if the destination is not one of the host's addresses, drop
(`not_local`). If the packet is corrupted and the host verifies UDP checksums
(`udp_checksum = true`, the default, as every real IPv6 stack and practically
every IPv4 stack), drop (`checksum`): a real receiver discards such a datagram.
Setting `udp_checksum = false` delivers the damaged payload, which exercises an
application's own integrity checks. Otherwise the socket bound to the
destination address and port, or else the one bound to the unspecified address
of that family and the port, receives it; none: drop (`no_socket`).

The receive buffer of each socket is bounded in payload bytes (default 4 MiB,
settable per socket); a datagram that does not fit is dropped
(`rx_buffer_full`, counted on the node and on the socket), as a kernel socket
does when `SO_RCVBUF` is exhausted. Linux charges the kernel's per-buffer
overhead to the limit as well; gns counts payload bytes only.

Sockets bound to `[::]` receive only IPv6 (as `IPV6_V6ONLY`). IPv4-mapped
addresses are not translated in this stage. Binding port 0 picks the lowest
free port from 49152 up; binding an address the host does not own, a port in
use, or any address on a router is an error.

## 10. The deterministic driver

`gns_core::Simulation` owns all state machines and an event queue of link
wake-ups ordered by (time, direction index), with one live entry per
direction (stale entries are skipped). `run_until(t)` processes every event
with time `<= t` in that order; at equal times the lower direction index goes
first. Released packets are forwarded at their arrival time and offered to the
next direction at the same time, so a packet crosses any number of zero-delay
links within one instant. Applications act between `run_until` calls: `send`
stamps the datagram with the current virtual time; `recv` returns datagrams
with their modelled arrival time.

Each link direction reports a lower bound of its next release
(`next_wakeup`): the earliest arrival among packets in propagation, and for the
head of the queue `start + tx_time + min(delay + jitter)`. Transmission starts
are processed lazily when the direction is next touched; because the queue is
FIFO and admission checks first advance the direction to the admission time,
this gives exactly the same results as processing every transmission start as
an event.

## 11. The real-time driver

### Threads

`gns::Network::start(topology, config)` starts `workers` plain OS threads
(no async runtime). Link directions are distributed over workers round-robin
by link (both directions of a link on the same worker), or by an explicit
`link_workers` list. A worker owns its link directions exclusively; nothing
else touches them, so they need no locks.

`RtConfig` defaults: 2 workers, spin 50 us, timer slack 1 ns, inbox capacity
262144 packets per worker.

Parameter changes (`Network::set_params`) are sent to the owning worker,
applied at that worker's clock when it handles the message (normally within
microseconds), and acknowledged before the call returns.

Each worker has an inbox: a mutex-protected vector that producers append to
and the worker swaps out in one operation (batch hand-off), a `pending` flag,
a `sleeping` flag, and a bounded capacity. Producers are application threads
(sending) and other workers (forwarding). Producers append whole batches under
one lock and unpark the worker only if it is parked or about to park (the two
flags are sequentially consistent, so no wake-up is lost). Control messages
(parameter changes, report requests) use a separate list in the same inbox.

Worker loop:

1. if the inbox is pending, swap out packets and control messages; offer each
   packet to its direction at the packet's logical time (sorted by time if a
   batch is out of order);
2. for every direction whose `next_wakeup <= now`: poll it at `now`; record
   the release error `now - arrival` of every released packet; run the far
   node's forwarding; offer the packet to a local direction, append it to the
   outgoing batch for the owning worker, or append it to the delivery batch of
   a socket;
3. flush outgoing batches (one lock and at most one wake-up per destination
   worker) and delivery batches (one lock and at most one wake-up per socket);
4. answer control messages: at this point no packet of this worker is held
   outside its link directions, so its report is consistent;
5. wait until the earliest `next_wakeup` of its directions or until the inbox
   becomes pending; with nothing scheduled, park (up to 50 ms) until a
   producer wakes it.

### Logical timestamps

Every packet in transit carries its logical time: the time the sender called
`send`, or the modelled arrival time at the previous hop. A direction admits
the packet at that logical time, not at the time the worker gets to it. Errors
therefore do not accumulate along a path: a packet released 30 us late by hop
1 is admitted to hop 2 at its intended time, and only the last hop's release
error is visible to the receiver. A direction processes admissions in
non-decreasing time; a packet whose logical time is earlier than the last
time the direction has processed (it spent longer in a hand-off than the
direction's own clock advanced) is admitted at that last time. The
difference is counted in the per-direction `late_admissions` counter and the
`admission_lag` histogram. Late admissions are the real-time driver's second
error source, besides release error; both are reported.

### Waiting: hybrid sleep and spin

A worker that has nothing due for at least `spin` (the spin budget) parks with
a timeout of `due - now - spin`, then spins (checking its inbox) until `due`.
With `spin = 0` it only parks, and release accuracy is that of the operating
system's timed wake-up: on Linux this includes the thread's timer slack
(50 us by default for normal threads). `timer_slack` (Linux only, one
isolated `prctl(PR_SET_TIMERSLACK)` call, the only `unsafe` code in the
project) lowers it for worker threads.

What spinning fixes and what it does not:

* Loaded (packets due every few microseconds): the worker is awake anyway;
  spin keeps it from sleeping between closely spaced deadlines. Release error
  is then a fraction of a microsecond at the median.
* Sparse (packets far apart): the worker sleeps between packets. Its wake-up
  is late by the timer slack plus the CPU's idle-state exit latency (up to
  hundreds of microseconds on some machines, up to about 1 ms in deep idle
  states). A spin budget larger than that lateness hides it: the worker
  wakes early and spins to the deadline. A 50 us budget is too short to hide
  idle-state exit; a few hundred microseconds does, at a CPU cost.
* Not fixed by spin, in either case: the wake-up of the receiving application
  thread. gns delivers the datagram on time to the socket, then wakes the
  waiting thread through a condition variable or waker; that thread's
  scheduling latency (tens to hundreds of microseconds when it was asleep)
  adds to what the application observes. It is reported separately as
  receiver lateness (section 13).

Cost: a worker spins at most `spin` per release instant; with traffic dense in
time it effectively spins continuously and occupies one core. With `spin = 0`
it uses CPU only to process packets. `gns bench timing` measures release error
and receiver lateness for sparse and loaded traffic with and without spin and
timer slack; `docs/measurements.md` has the numbers.

### Overload

Every queue is bounded. Overload means the simulator itself could not keep
up; it is never part of the model:

* A send whose first-hop worker inbox is full: by default the excess
  datagrams are dropped and counted as `overload` on the socket; the send
  still succeeds (sends never block). With `OverloadPolicy::Wait` the sender
  waits for room instead and, before handing off, waits while any worker's
  inbox is more than a quarter full (end-to-end backpressure). `Wait` is for
  benchmarks and as-fast-as-possible generators.
* A worker-to-worker hand-off to a full inbox: the excess packets are dropped
  and counted as node drops `overload` at the forwarding node.

Any run with overload drops is not a valid model run; `gns run` prints a
warning and `overload_drops(&snapshot)` returns the total.

### Timing error budget

The error between the model's arrival time of a packet and the time the
receiving application observes it is the sum of: the release error of the last
hop (worker wake-up and processing), any admission lag along the path, the
delivery to the socket (a mutex and a condition variable or waker), and the
receiving thread's own wake-up. The first is measured per direction
(`release_error` histogram), the second per direction (`admission_lag`), the
end-to-end value by the flow sinks (`rx_lateness`) using the `arrival`
timestamp in the receive metadata.

## 12. In-process sockets and the attachment boundary

`gns::UdpSocket` is bound to (host, address, port) of a running `Network`
with `network.bind(host, addr)`. It is `Send + Sync` (all methods take
`&self`) and can be shared between threads with `Arc`. Dropping it closes and
unbinds it.

### Sending

Sends never block and never return pending (except with
`OverloadPolicy::Wait`, section 11). Each datagram is accepted into the
network or dropped and counted; a full egress queue on the first link is an
ordinary tail drop in the model (`queue_full` on that direction), exactly as
for any other queue.

* `send_to(&[u8], addr)`: one datagram, copied once into a `Bytes`.
* `send_bytes_to(Bytes, addr)`: one datagram, no copy.
* `send_transmit(&Transmit)` with
  `Transmit { destination, ecn, contents, segment_size, src_ip }`: when
  `segment_size` is set, `contents` holds several datagrams of that size, the
  last possibly shorter (UDP GSO semantics), at most `MAX_SEGMENTS` = 64. The
  contents are copied once; the segments are slices of that one buffer.
* `send_segments(Bytes, segment_size, dst, src_ip, ecn)`: the same without
  any copy: each datagram is a `Bytes` slice of the caller's buffer.
* `poll_send(cx, &Transmit)`: always `Ready`.

All datagrams of one call carry the same send timestamp and are handed off
as one batch. `src_ip` must be an address of the host. Errors returned to the
caller: closed socket or stopped network, address family mismatch, foreign
source address, segment size 0, more than 64 segments (counted as
`send_errors`); `NetworkUnreachable` for `send_to` / `send_bytes_to` without a
route. For segmented sends, "no route" is counted per datagram (`no_route`)
and the call succeeds, like a GSO send of which every segment is lost.

### Receiving

* `poll_recv(cx, bufs: &mut [IoSliceMut], meta: &mut [RecvMeta])`: fills up
  to `min(bufs.len(), meta.len())` buffers, one datagram each (a longer
  datagram is truncated to the buffer), with
  `RecvMeta { addr, len, stride, ecn, dst_ip, arrival }` (`stride == len`;
  `dst_ip` is the local destination address; `arrival` the modelled arrival
  time). Batch sizes of 32 or 64 are the intended use.
* `poll_recv_bytes(cx, out, max)`: the same without copying.
* Blocking: `recv_from`, `recv_from_timeout`, `recv_bytes`, `recv_batch(out,
  max, timeout)`; non-blocking: `try_recv_from`, `try_recv_bytes`,
  `try_recv_batch`.

Waking: when the queue is empty, `poll_recv` stores the task's waker in the
socket's single waker slot under the same mutex that deliveries take to push
datagrams, so a delivery either sees the waker or is seen by the poll; no
wake-up is lost (tested with 20000 datagrams in bursts). The last registered
waker is woken. Workers deliver in groups: one lock and at most one wake-up
per socket per worker loop iteration, however many datagrams arrived.

Receive buffer: bounded in payload bytes (`DEFAULT_RECV_BUFFER` = 4 MiB,
`set_recv_buffer_size`); overflow is dropped and counted (`rx_buffer_full`).

Per-socket counters (`stats()`): datagrams and bytes sent and received, drops
by reason (`no_route`, `overload`, `rx_buffer_full`), send errors.

These shapes follow the batch receive / segmented transmit interfaces of
common QUIC implementations, so that an adapter can implement a QUIC
library's socket trait with no copy on send (`send_segments`) and one copy on
receive (into the caller's buffers).

### Boundary for the next stage (not built)

Everything outside the simulator attaches through two calls on `Network`:
`bind(host, addr) -> UdpSocket` and the `UdpSocket` methods above. The
planned attachments are clients of this API, not changes to the core:

* Loopback UDP gateway: a process-local service that binds a real
  `std::net::UdpSocket` on `127.0.0.1:P` for each mapped virtual endpoint
  `(host, ip, port)`. Datagrams received on the real socket from the
  application are sent with the virtual socket; datagrams received by the
  virtual socket are sent to the application's real address. The gateway, not
  the simulated network, keeps the table between virtual peers and loopback
  ports, so the application can reply. Batching via the batch receive calls.
* Client crate for separate processes: a local stream or datagram socket
  (Unix domain on Linux) carrying `bind`, `send` (with segment size) and
  `recv` batch messages to a server that holds `UdpSocket`s. Payloads in the
  same messages; shared memory is a later optimisation.

The driver itself does not change for either.

## 13. Observability

Counters, all plain integers owned by one thread (atomics for socket
counters):

* per link direction: packets and bytes offered, transmitted, delivered;
  drops by reason; duplicates created, corrupted, reordered; queue depth now
  and maximum (packets and bytes); packets and bytes in propagation;
  histogram of modelled one-way delay (offer to arrival); real time only:
  histogram of release error, late admissions and the admission-lag
  histogram.
* per node: packets received, forwarded, delivered (to sockets), originated;
  drops by reason.
* per socket: datagrams and bytes sent and received; drops by reason; send
  errors.

`snapshot()` on either driver returns a `serde`-serialisable `Snapshot`
(`time_ns`, `links`, `nodes`, `sockets`). In real time the snapshot is
assembled from reports that each worker sends between two loop iterations; it
is consistent per worker, not across workers (a packet in a hand-off between
workers is in neither report). After the network drains, all counters are
final and the conservation laws below hold exactly.

Histograms are log-linear: values below 256 ns are exact, larger values fall
into buckets of relative width at most 1/128; minimum, maximum, count and sum
(so the mean) are exact. Percentiles report the bucket's midpoint, clamped to
the exact minimum and maximum, so they are within 0.4 % of the true value
(at 10 ms: within 40 us; at 100 ms: within 0.4 ms). The lowest and highest
rank return the exact minimum and maximum. To compare latencies more finely
than that, use the mean, or the lateness histograms, which measure the
difference directly. A histogram's memory grows with its largest value (about
24 KiB for values up to one second). Snapshots used only to detect an idle
network carry no histograms.

Drop reasons: `queue_full`, `mtu_exceeded`, `loss`, `in_flight_limit` (link
direction); `overload` (node or socket, simulator overload); `no_route`,
`hop_limit_exceeded`, `not_local`, `no_socket`, `checksum` (node; `no_route`
also on the sending socket); `rx_buffer_full` (node and socket).

Conservation (tested): for every direction, `offered + duplicates = delivered +
drops + queued + in_flight`; per node and end to end, every packet sent is
delivered, dropped with a reason, or still in some queue.

Packet capture: `CaptureSink` is a hook called with (direction, name, time,
packet) when a direction releases a packet (virtual-time driver). The core
contains a pcapng writer that synthesizes IPv4/IPv6 and UDP headers (with
valid checksums; corrupted packets get a checksum that does not verify) and
writes nanosecond timestamps (link type raw IP); the file opens in Wireshark.

## 14. Configuration

### File format (TOML)

```toml
[simulation]
seed = 1
# ipv4_header = 20, ipv6_header = 40, udp_header = 8
# [simulation.geo] fibre_speed = 204190.0, route_factor = 1.3

[defaults]                 # applied to every link direction
rate = "1gbit"
queue = "1000p"

[profiles.my-dsl]          # reusable named profile, may extend a built-in one
base = "dsl"
loss = "0.5%"

[[host]]
name = "alice"
ip = ["10.0.1.1", "fd00::1"]
location = "Frankfurt"     # or { lat = 50.11, lon = 8.68 }

[[router]]
name = "r1"

[[link]]
a = "alice"                # or { node = "alice", ip = ["10.0.1.1"] }
b = "r1"
profile = "my-dsl"
delay = "5ms"              # both directions
[link.a_to_b]              # one direction
rate = "2mbit"

[[route]]                  # optional static route
node = "r1"
prefix = "10.9.0.0/16"
via = "r2"                 # neighbour name, or interface = "eth1"

[[flow]]                   # traffic for `gns run`
from = "alice"
to = "bob"
rate = "100mbit"           # IP-level rate, or "max"
size = 1200                # UDP payload bytes
```

Merge order for each direction, later wins: built-in defaults, `[defaults]`,
the profile's base chain (base first; at each level its keys for both
directions, then its `a_to_b`/`b_to_a`), the link's keys, the link's
`a_to_b`/`b_to_a`. A user profile may not shadow a built-in name; cyclic
bases are an error.

Validation is strict: unknown keys, unknown nodes, duplicate names or
addresses, bad units, static routes whose `via` is not a neighbour, and
parameter values out of range are errors. Errors name the offending key path
(for example `link[3].a_to_b.loss: ...`) or the line and column from the TOML
parser.

### Units

| kind | accepted | notes |
|------|----------|-------|
| duration | `"36ms"`, `"1.5s"`, `"250us"`, `"250µs"`, `"100ns"`, `"0"` | unit required except for 0 |
| rate | `"1gbit"`, `"100mbit"`, `"64kbit"`, `"1000bit"`, `"unlimited"` | SI prefixes (1 kbit = 1000 bit) as in tc; `bps` forms are rejected because tc reads them as bytes per second |
| size | `"1500B"`, `"64KiB"`, `"4MiB"`, `"1MB"`, `"1GiB"` | IEC binary and SI decimal prefixes |
| percentage | `"0.1%"`, `"100%"` | bare numbers are rejected to avoid the 0.01 vs 1 ambiguity |
| queue | `"1000p"`, `"64KiB"`, `"50ms"` | packets, bytes, time |

### Builder API

`TopologyBuilder` has the same power as the file: hosts, routers, links with
profiles and per-direction overrides, static routes, defaults, custom
profiles, locations and settings. The file is parsed into the same builder
(tested: a file and the equivalent builder calls give identical topologies).

### Built-in profiles

`docs/profiles.md` lists every value with its source or the assumption behind
it. Access profiles are asymmetric and assume that `a` is the subscriber
side (a->b is the uplink). `gns profiles` prints the resolved values.

### Geographic mode

A host or router may have a location (`location = "Tokyo"` from the
built-in table of 40 cities, or `{ lat, lon }` in degrees). A link with
`delay = "geo"` (or `"geo+2ms"` for an additional fixed delay) takes its
propagation delay from the great-circle distance between its endpoints:

```
distance = haversine(lat1, lon1, lat2, lon2) with R = 6371.0088 km
delay    = distance * route_factor / fibre_speed + extra
```

`fibre_speed` defaults to 204 190 km/s (light in silica fibre, group index
about 1.468); `route_factor` (the ratio of the cable path to the great
circle) defaults to 1.3. Both are set in `[simulation.geo]`. The speed is
physics; the route factor is an assumption: long-haul cable routes are longer
than the great circle by roughly 1.2 to 2, short routes typically more.

## 15. Traffic generators and the command line tool

### Flows

A flow sends datagrams from one host to another: constant bit rate
(`rate = "50mbit"`, an IP-level rate) or as fast as possible (`rate = "max"`),
with a payload `size` (default 1200), `start`, optional `duration`, port
(default 9000 + flow index) and address family (`ipv6 = true`).

Every payload starts with a 24-byte header: `"GNS1"`, flow index (u32), sequence
number (u64), send time in ns (u64), big-endian; the rest is filler. The pacer
sends packet k at `start + k * ip_size * 8 / rate` with exact integer carry, so
the long-run rate is exact.

The sink counts unique datagrams (duplicates by a bitset of sequence
numbers), reordered datagrams (a datagram whose sequence number is below the
highest seen so far, in the sense of RFC 4737), malformed payloads, one-way
latency (receive time minus the send time in the header) and, in real time,
receiver lateness (receive time minus modelled arrival). Rates are IP-level;
the receive rate is computed over the receive window and excludes the first
datagram's bytes.

* Virtual time (`gns_core::traffic::run_virtual`): sends until `duration`,
  then runs until the network is idle; receive time = modelled arrival.
  `"max"` means the first hop's rate (the fastest a sender can usefully
  send).
* Real time (`gns::flows::run_flows`): constant-rate flows are multiplexed
  over sender threads (default 2), which sleep and spin to each due time and
  send every due datagram of a flow as one segmented transmit (up to 32).
  Each `"max"` flow gets its own sender thread using `OverloadPolicy::Wait`,
  so its rate is the simulator's own ceiling. Receivers are multiplexed over
  threads (default 2) that use `poll_recv_bytes` with a thread-unparking
  waker. Receive buffers are 64 MiB so that the measurement is not limited by
  the receiving threads. Flows start 20 ms after setup; after the senders
  stop, the runner waits until the network is idle (up to 10 s).

### Command line

* `gns check FILE`: validate; print nodes, interfaces and addresses, links
  with the resolved parameters of each direction, every node's routes, and
  the flows.
* `gns run FILE [--virtual] [--duration D] [--flow SPEC]... [--seed N]
  [--workers N] [--spin D] [--timer-slack D|default] [--links] [--json]`: run
  the flows of the file (or given with `--flow
  "FROM->TO,rate=R,size=N,start=D,duration=D,port=P,ipv6,name=X"`) in real
  time (default) or virtual time; print per-flow sent, received, loss,
  duplicates, reordering, receive rate, latency percentiles and, in real
  time, receiver lateness; per-direction statistics with `--links`; JSON with
  the full snapshot with `--json`. Warns when a real-time run had overload
  drops.
* `gns bench throughput [--hops 1,2,4] [--sizes 64,1200,9000] [--workers
  1,2,4,8] [--flows N] [--placement round-robin|per-flow] [--duration D]`:
  packets/s and Gbit/s through independent chains of routers with
  as-fast-as-possible flows.
* `gns bench timing [--loads sparse,10mbit,1gbit,max] [--spins 0,50us]
  [--slacks default,1ns]`: release error and receiver lateness of one link.
* `gns bench shared [--flows 16,64,256] [--total 1gbit,10gbit] [--phase
  staggered|aligned]`: many clients and servers, one constant-rate flow
  each, through one shared link; loss, overload, late admissions, release
  error and receiver lateness.
* `gns profiles`: built-in profiles with resolved values.

## 16. Not modelled

* Packet processing time and capacity of nodes (zero, unlimited).
* Fragmentation, ICMP (no Packet Too Big, no Time Exceeded).
* Link-layer behaviour: no ARP, no MAC, no shared media, no retransmissions
  at layer 2 (losses are end results).
* Queue disciplines other than drop-tail FIFO (CoDel/FQ may come later).
* ECN marking (codepoints are carried, never set).
* Token-bucket bursts (tbf `burst`): the transmitter is a constant-rate
  server.
* Cross traffic other than the traffic the user sends.
* Routing protocol dynamics; link up/down (timeline stage).
* NAT and firewalls: out of scope; connectivity is taken as given.
* IPv4-mapped IPv6 sockets.
* Socket send buffers (`SO_SNDBUF`) and sender-side blocking (section 18).

## 17. Departures from the original plan

* Node-level addresses on multi-link nodes. The first plan required
  addresses per link endpoint on nodes with several links. Node-level
  addresses now go on `eth0` and are owned by the node (weak host model);
  routing is per address, so this changes nothing on the wire and makes
  router-heavy topologies much shorter to write.
* No per-node mutable state. The first plan kept `&mut` node state and room
  for address rewriting for later NAT and firewall stages. Those are out of
  scope, so forwarding is a stateless function.
* Sends never block. The first plan had blocking sends retrying on
  simulator overload. A sender that blocks distorts timing for every other
  flow on the same thread, and real UDP sends on non-blocking sockets do not
  wait either; overload is now counted, with `OverloadPolicy::Wait` only for
  generators that want the simulator's ceiling.
* `try_send_to` was dropped: every send is already non-blocking.
* The `forward` and socket-table pieces are a function and a table rather
  than the `Forwarder` and `HostStack` objects of the first plan; the
  behaviour is the same.

## 18. Open questions

* Socket send-buffer backpressure: real UDP senders block (or get
  `EAGAIN`) when the bytes they have queued in the local qdisc exceed
  `SO_SNDBUF`. gns sends never block; a sender that outruns its first link
  loses packets at that link's queue. QUIC paces its sends, so this matters
  mostly for unpaced senders. Modelling the send buffer needs a feedback path
  from the first-hop worker to the socket.
* Worker assignment: round-robin by link is simple but not optimal; a flow
  whose hops sit on different workers pays one hand-off per hop, and each
  hand-off can cause late admissions. Locality-aware assignment (or explicit
  pinning, already possible through `RtConfig::link_workers`) may be better
  for many flows.
* Default spin budget (50 us): enough under load, too short to hide
  idle-state exit for sparse traffic (section 11, measurements). A larger
  default costs a core per worker on sparse traffic.
* Should duplicate copies count against the queue (netem re-enqueues them)?
* Jitter under the FIFO rule distorts the configured distribution when packets
  are dense; an alternative is a slowly varying delay process (correlated
  jitter applied to time rather than to packets).
* Phase effects: constant-rate flows arriving in lockstep at a full drop-tail
  queue share the drops unevenly (the classic phase effect of drop-tail
  queues). The model is exact; real traffic has less regular timing. A
  random-drop or fair-queue discipline would reduce it.

## 19. Validation targets for later stages

Reference figures from QUIC over comparable real paths, to be reproduced
through the loopback gateway once it exists (not measured in this stage):

* One QUIC stream over a link with 18 ms one-way delay carried 32.6 MiB/s,
  limited by the stream flow-control window divided by the round-trip time.
* Eight streams over the same link limited to 1 Gbit/s with a 4 MiB queue
  carried 116 MiB/s.

`examples/shared-bottleneck.toml` has the same bottleneck (1 Gbit/s, 18 ms,
4 MiB queue) shared by several clients and servers.
