# global-net-simulator: design

This document is the reference for the semantics of every modelled effect.
If the code and this document disagree, that is a bug in one of them.

Contents

1. Purpose and scope
2. Architecture
3. Time, randomness and determinism
4. Network model: nodes, interfaces, addresses, links, packets, sizes
5. The link direction pipeline: stages, decision horizon, queue
   disciplines, token bucket, link state, runtime changes, timeline
6. Selection models: loss, duplication, corruption, reordering
7. Jitter
8. Routing
9. Node behaviour: hosts, routers, sockets
10. The deterministic driver (virtual time)
11. The real-time driver: placement, worker loop, waiting, overload,
    failures, shutdown
12. In-process sockets and the attachment boundary
13. Observability: counters, snapshots, capture, time series, flows,
    validity
14. Configuration
15. Traffic generators and the command line tool
16. Not modelled
17. Design decisions
18. Open questions
19. Validation

---

## 1. Purpose and scope

gns is a user-space network simulator. It stands in for a real network
between application endpoints: hosts, routers and point-to-point links, each
link direction with its own delay, jitter, loss, bandwidth, queue and queue
discipline. It carries real application datagrams (UDP) between in-process
sockets, without root, without touching kernel network configuration and
without real devices.

The main use: several application nodes at once (for example several clients
and several servers of a peer-to-peer library) exchanging reliable,
TCP-like traffic carried over QUIC, on fast links with long delays, shared
bottlenecks, lossy links and links whose properties change during the run.
Many hosts, many sockets and many concurrent flows through shared link
directions are the normal case, not an edge case.

The central requirement is trust. Each effect has one precise definition
(this document), the definition is implemented once (in the sans-IO core), and
the same code runs under virtual time (exact, reproducible) and under real time
(live traffic). The real-time driver measures its own error (how late each
packet was released compared to the model's intended time, and how many
packets it had to admit late) and every run reports whether it stayed within
stated thresholds (section 13, validity). `gns validate` checks the model
against closed-form results and the real-time driver against virtual time
(section 19).

NAT, firewalls, relays and hole punching are out of scope: connectivity
between hosts is taken as given.

## 2. Architecture

```
   +------------------------------- gns-cli (binary `gns`) ------------------------------+
   |  check | diagram | run (virtual / real time) | validate | bench | profiles          |
   +-------------------------------------------------------------------------------------+
                     |                                       |
   +-----------------v---------------+          +------------v----------------------+
   | gns-core (sans-IO)              |          | gns (real time)                   |
   |  units, config, profiles, geo   |          |  Network: worker threads,         |
   |  topology + builder, routing    |<---------|    placement, wait strategy       |
   |  timeline (scheduled changes)   |          |  UdpSocket (blocking + poll)      |
   |  link direction state machine,  |          |  hand-off inboxes                 |
   |    queue disciplines            |          |  snapshots, capture, sampling,    |
   |  node forwarding, stats         |          |    flow accounting, validity      |
   |  Simulation (virtual time)      |          |  flow runner (traffic generators) |
   |  traffic generators + sinks     |          +-----------------------------------+
   |  capture (pcapng), time series, |
   |    per-flow counters            |
   +---------------------------------+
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
| `gns_core::packet` | `Packet`, `Ecn`, `HeaderSizes`, UDP payload limits |
| `gns_core::params` | `LinkParams`, `LinkOverrides`, `Selector`, `Jitter`, `DelaySpec` |
| `gns_core::qdisc` | `QueueDiscipline`: drop-tail, CoDel, FQ-CoDel (section 5) |
| `gns_core::impair` | selection-model and jitter state |
| `gns_core::link` | `LinkDirection`, the per-direction pipeline (section 5) |
| `gns_core::timeline` | events and their expansion into timed changes (section 5) |
| `gns_core::routing` | prefixes, routing tables, Dijkstra |
| `gns_core::topology` | `Topology`, `TopologyBuilder`, configuration errors |
| `gns_core::node` | `forward` (router and host decisions), `SocketTable` |
| `gns_core::stats` | counters, drop reasons, histograms, snapshots |
| `gns_core::observe` | time-series samples, per-flow counters (section 13) |
| `gns_core::capture` | capture points, capture hook, pcapng writer |
| `gns_core::sim` | `Simulation`, the virtual-time driver |
| `gns_core::traffic` | flow specifications, arrival and size models, payload header, pacer, flow sink, virtual-time runner |
| `gns_core::config` | TOML parsing into the builder |
| `gns_core::profiles`, `gns_core::geo` | built-in link profiles; great-circle delays and the city table |
| `gns::network`, `gns::worker`, `gns::inbox`, `gns::clock`, `gns::placement` | the real-time driver |
| `gns::observe` | real-time capture, sampling specification, run validity |
| `gns::socket` | `UdpSocket` |
| `gns::flows` | real-time flow runner |

The core is organised as state machines and pure functions that the drivers
call:

* `LinkDirection` (one per direction of every link): `offer(t, packet)`,
  `poll(t, out)`, `next_wakeup()`, `set_params(t, params)`,
  `set_up(t, up)`.
* `node::forward(topology, node, &mut packet)`: given the node a packet has
  reached, returns a verdict: send on link direction `d`, deliver locally, or
  drop with a reason. Nodes are stateless; the only per-packet change a node
  makes is the hop-limit decrement.
* `SocketTable` (sockets of a host): maps a destination address and port to
  a socket.
* `Timeline`: the scheduled changes of every direction, sorted by time.

A driver owns these state machines, feeds packets into them with timestamps,
applies scheduled changes at their times, asks the directions when they next
need attention, and moves released packets to the next stage. The
virtual-time driver does this in one thread with an event queue. The
real-time driver does it in several threads with real clocks.

## 3. Time, randomness and determinism

Time is `u64` nanoseconds since the start of the simulation. All model
arithmetic is integer arithmetic on nanoseconds and bits; floating point is
used only to sample random distributions and to convert human units.
Durations in parameters are bounded by one day and sizes by what the
arithmetic can hold, so that no sum or product in the model overflows
(validation rejects larger values; conversions from `Duration` saturate).

Randomness: each link direction owns several independent random streams, one
per effect: loss (1), duplication (2), corruption selection (3), corruption
bit position (4), reordering (5), jitter (6). The flow hash key of FQ-CoDel
(7) is derived the same way. Each stream is a xoshiro256++ generator seeded
through SplitMix64 from the tuple (global seed, link key, direction, stream
id), where the link key is the FNV-1a hash of `"a|b|ordinal"`: the endpoint
node names and the ordinal of the link among links between the same two
nodes. Consequences:

* Results do not depend on thread interleaving or on the number of worker
  threads: a link direction draws random numbers only when it processes its
  own packets.
* Enabling or changing one effect does not change the random decisions of
  another effect (adding jitter does not move which packets are lost).
* Reordering links in the configuration file, or adding unrelated links,
  does not change the streams of existing links. Renaming a node does.

Traffic generators with random arrivals or sizes (section 15) draw from
streams seeded by (global seed, flow index).

Determinism guarantees:

* Virtual time: a run is a pure function of (topology including its
  timeline, seed, the sequence of application calls with their timestamps).
  Same inputs, bit-identical outputs, including timestamps of every
  delivered packet. Tested by property tests (trace and JSON snapshot
  equality).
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

`Topology::addrs_of(name)`, `ipv4_of(name)` and `ipv6_of(name)` (also on
`Network`) return a node's addresses in interface order, or its first
address of a family.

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
| `ecn`       | ECN codepoint (Not-ECT, ECT(0), ECT(1), CE); set by the sender, changed only by a queue discipline with ECN marking (ECT to CE) |
| `hop_limit` | IPv4 TTL / IPv6 hop limit; default 64 |
| `ip_size`   | size of the IP packet: payload + UDP header + IP header |
| `corrupted` | set when a bit was flipped |
| `sent_at`   | time the packet entered the network |
| `id`        | identifier for tracing |

The largest UDP payload a send accepts is 65507 bytes over IPv4 and 65527
over IPv6 (`MAX_UDP_PAYLOAD_V4`, `MAX_UDP_PAYLOAD_V6`); larger sends fail
with `InvalidInput`, as on a real socket. Whether such a datagram passes a
link is decided by that link's MTU.

### Sizes: what is counted where

Header sizes are configurable (`[simulation] ipv4_header = 20`,
`ipv6_header = 40`, `udp_header = 8`); IP options and extension headers are
not modelled.

| quantity | definition | used for |
|----------|------------|----------|
| payload | UDP payload bytes, what the application sends | socket byte counters, receive buffer limit |
| `ip_size` | payload + 8 (UDP) + 20 (IPv4) or 40 (IPv6) | MTU check, direction byte counters, flow rates (`rate = "100mbit"` in a `[[flow]]` is an IP-level rate), throughput reported by `gns run` and `gns bench` |
| frame | `ip_size + overhead` (`overhead` per direction, default 0) | serialization time (link `rate`), token bucket, byte queue limits, FQ-CoDel byte counts |

A link's `rate` counts the IP and UDP headers but, with the default
`overhead = 0`, no link-layer framing: a link of `rate = "1gbit"` carries
exactly 1 Gbit/s of IP packets. A real 1 Gbit/s Ethernet link also carries
38 bytes of framing per packet (preamble and start delimiter 8, header 14,
FCS 4, inter-frame gap 12), so with 1200-byte payloads over IPv4 it carries
about 2.5 % less application data than the simulated link. Set
`overhead = 38` to model Ethernet's line rate; the `lan` and `datacenter`
profiles do, the others do not (`docs/profiles.md` says why).

Consequence for comparisons: tools that count payload only (for example the
bit rate most traffic generators report) show a few percent less than gns for
the same traffic. For 1200-byte payloads the IP size is 2.3 % larger over IPv4
and 4.0 % larger over IPv6; with `overhead = 38` the frame is 5.5 % larger
than the payload over IPv4. For small datagrams the difference is large
(100-byte payload: 28 % over IPv4).

### MTU and QUIC

`mtu` (per direction, default 1500, at most 65535) is the largest `ip_size`
a direction accepts; larger packets are dropped with reason `mtu_exceeded`.
There is no fragmentation and no ICMP, so a sender learns nothing except
through loss.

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
 offer(t) -> [0 link state] -> [1 MTU check] -> [2 queue admission] -> [3 queue discipline]
          -> [4 transmitter: rate or token bucket]
          -> [5 impairments: loss, duplication, corruption, reordering]
          -> [6 propagation: delay + jitter, FIFO rule] -> release at arrival time
```

Every offered packet is counted as offered, including those dropped by the
first stages.

0. Link state. A direction that is down drops the packet (`link_down`).
1. MTU. If `ip_size > mtu`, the packet is dropped (`mtu_exceeded`).
2. Queue admission. The queue holds packets whose transmission has not
   started; the packet being transmitted does not count, nor does a packet
   that the token bucket holds back (it has been selected and waits only
   for tokens). A packet that finds the transmitter idle and the queue empty
   starts transmitting at once and is always accepted, whatever the limit
   (so a limit of 0 means "no waiting room", not "no traffic"). Otherwise
   the limit is one of:
   * packets `N`: drop if `N` packets are already waiting;
   * bytes `B`: drop if waiting frame bytes plus this frame exceed `B`;
   * time `T`: drop if this packet would wait more than `T` before its
     transmission starts: the remaining transmission time of the current
     packet plus the waiting frame bytes at the current rate (with a token
     bucket: the time until the bucket holds the waiting bytes and this
     frame). This is a byte limit of about `rate * T` that follows rate
     changes.
   A dropped packet is counted with reason `queue_full`. When the rate is
   unlimited, nothing ever waits and the limit has no effect. With FQ-CoDel
   the limit is applied differently (below).
   Equal times: transmissions that start at time `t` leave the queue before a
   packet arriving at `t` is admitted.
3. Queue discipline: which waiting packet is transmitted next, and whether
   it is dropped or marked first (below). The default, `drop_tail`, is a
   FIFO.
4. Transmission. When the transmitter is free, the discipline selects the
   next packet at the selection time `D = max(end of the previous
   transmission, admission time of the earliest waiting packet)`. Without a
   token bucket the transmission starts at `D` and lasts
   `frame_size * 8 / rate` seconds. The division is exact over time: the
   remainder of each division is carried to the next packet, so the long-run
   rate is exact to the nanosecond and does not drift. The packet leaves the
   transmitter (last bit on the wire) at `tx_end`. With a token bucket see
   below.
5. Impairments, decided when the transmission starts, using the parameters in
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
6. Propagation. `arrival = tx_end + max(0, delay + jitter)`, where jitter is a
   sample from the jitter distribution (section 7).
   FIFO rule (default): a packet that is not marked for reordering arrives no
   earlier than the previous non-reordered packet of the same direction:
   `arrival = max(arrival, last_arrival)`. A reordered packet arrives at
   `tx_end + max(0, delay + jitter) + reorder_delay` without the FIFO rule.
   With `jitter_reorders = true` the FIFO rule is disabled entirely (netem's
   behaviour).
7. Release. The packet is handed to the node at the far end at `arrival`.

A safety limit bounds the bytes in propagation (`max_in_flight`, default 256
MiB of frames per direction); a packet that would exceed it is dropped with
reason `in_flight_limit`. It is not part of the model and is not expected to
be reached in sane configurations; it bounds memory when an unlimited-rate link
with a long delay is flooded.

### Decision horizon

A direction's results depend on the order of its admissions only through
its decisions: an admission accepted or refused, a selection or a
transmission start, a parameter or state change. The direction keeps the
time of its latest decision, its horizon (`decided()`).

* An offer at a time at or after the horizon is exact, even if the
  direction has already been polled past that time (polling releases
  packets but decides nothing new about later admissions).
* An offer at a time before the horizon would have to change a decision
  already taken. It is admitted at the horizon instead, counted in
  `late_admissions`, and the difference is recorded in the `admission_lag`
  histogram. This happens only in real time, when a packet spends longer in
  a hand-off between workers than the receiving direction's own processing
  advanced (section 11).
* A change (parameters, link state) requested for a time before the horizon
  takes effect at the horizon and is counted in `late_changes`.

In virtual time admissions are in time order and nothing is ever late.

### Queue disciplines

`qdisc` selects the discipline of a direction's egress queue:

| `qdisc` | behaviour |
|---------|-----------|
| `"drop_tail"` (default; also `"fifo"`) | FIFO; the limit is applied at admission (pipeline step 2) |
| `"codel"` or `{ kind = "codel", target = "5ms", interval = "100ms", ecn = false }` | FIFO managed by CoDel (RFC 8289); the limit is still applied at admission |
| `"fq_codel"` or `{ kind = "fq_codel", flows = 1024, quantum = 1514, target, interval, ecn = true }` | flow queues served by deficit round robin, each managed by CoDel (RFC 8290) |

Defaults: `target` 5 ms, `interval` 100 ms; `codel` has ECN marking off,
`fq_codel` on (as Linux); `flows` 1024; `quantum` 0 means one maximum-size
frame (`mtu + overhead`).

CoDel, as specified in RFC 8289 and implemented by Linux:

* Decisions are made at the selection time `D` from the sojourn time of the
  packet at the head, `D - admission time`. A packet can be dropped only
  when it is about to be transmitted; dropping or marking does not use link
  capacity.
* The sojourn time is "above target" when it is at least `target` and more
  than one maximum-size frame remains queued after the dequeue. The first
  time it is above target, CoDel notes `first_above_time = D + interval`;
  it stays noted while the sojourn stays above target and is cleared
  otherwise. Once `D >= first_above_time`, CoDel enters the dropping state:
  it drops the head (`aqm`) and transmits the next packet, sets
  `count = 1` and `drop_next = D + interval / sqrt(count)` (integer
  nanoseconds, rounded down).
* In the dropping state, while `D >= drop_next` and the sojourn stays above
  target, it drops the head, increments `count` and sets
  `drop_next = drop_next + interval / sqrt(count)`. When the sojourn falls
  below target, or the queue empties, it leaves the dropping state.
* Re-entering the dropping state less than 16 intervals after the last
  `drop_next`, with more than one drop in the last dropping period, starts
  with `count = count - lastcount` (the Linux variant of RFC 8289's
  resumption rule) instead of 1.
* ECN: with `ecn = true` a packet whose codepoint is ECT(0) or ECT(1) is
  marked CE instead of dropped, and transmitted; a packet that is already CE
  counts as marked. Not-ECT packets are dropped as without ECN. Marks are
  counted in `ecn_marked`. A sender that cannot set a codepoint (all
  packets Not-ECT) therefore always sees drops; sockets have a default
  codepoint for this (section 12).

CoDel controls the queue of senders that slow down when they see drops or
marks. A sender that does not (a constant-rate UDP flow above the link rate)
keeps the queue at its limit: CoDel's drop rate grows only as the square
root of the time spent in the dropping state, so for 30 % overload it
would need about a minute to match the excess, and the queue limit does the
dropping meanwhile (`examples/fq-codel.toml` shows this).

FQ-CoDel, as specified in RFC 8290:

* Each packet goes to one of `flows` queues chosen by a keyed hash of its
  5-tuple (source and destination address and port, protocol). The key is
  derived from the direction's seed (stream 7), as Linux perturbs its hash.
* A flow queue that becomes non-empty and is in neither list joins the list
  of new flows with a deficit of one quantum. Selection serves the first
  flow of the new list, else of the old list. A flow whose deficit is used
  up gets another quantum and moves to the end of the old list. A selected
  flow's packet is taken through CoDel (with that flow's own CoDel state,
  and its own `count`, but "above target" judged with the total backlog as
  in Linux) and its frame size is charged to the deficit. A new flow that
  turns out empty moves to the old list if that list is not empty (so a
  stream of new flows cannot starve old ones), otherwise leaves the lists.
* The queue limit (packets or bytes; a time limit counts the predicted wait
  as for drop-tail) is applied after enqueueing: while it is exceeded, the
  packet at the head of the flow queue with the most bytes is dropped
  (`queue_full`), which may be the packet just offered.

A sparse flow (one that empties its queue between packets) is therefore
served before backlogged flows, and backlogged flows share the link by bytes,
within one quantum.

### Token bucket

`burst` (bytes, default 0 = off; needs a finite rate, at least one
maximum-size frame) replaces the constant-rate transmitter with a token
bucket as in tbf:

* The bucket holds at most `burst` bytes of tokens and fills at `rate`. It is
  full when the direction is created or when `burst` is first set.
* A selected packet (at selection time `D`) is transmitted at the first time
  at or after `D` at which the bucket holds its frame size; the tokens are
  taken and the packet leaves at once (no serialization time). Until then
  it is held outside the queue (it no longer counts against the limit).
* Token arithmetic is exact: a token count of 1 bit is 1e9 units and the
  bucket gains `rate` units per nanosecond, so the long-run rate is exact.

So a burst of up to `burst` bytes after an idle period leaves at once,
after which packets leave at `rate`.

### Link state

A direction is up or down (`set_up(t, up)`, or `down`/`up` events).

* Down at `T`: everything decided before `T` stays; every packet waiting in
  the queue or held by the token bucket, and every packet in propagation
  whose arrival is after `T` (including the one being transmitted), is
  dropped (`link_down`). A packet arriving exactly at `T` is delivered.
  While down, every offered packet is dropped (`link_down`).
* Up at `T`: the transmitter is idle at `T` and packets offered from `T` on
  are transmitted normally. A token bucket keeps the tokens it had, plus
  those gained while down (so it is usually full).
* Routes are not recomputed: a router keeps sending packets into a down
  direction, where they are dropped (a black hole, as on a real network
  before the routing protocol reacts). Section 8.

### Runtime parameter changes

`set_params(t, params)` (and `set` events) take effect at `t`: transmissions
that start before `t` use the old parameters, transmissions that start at or
after `t` and packets offered at or after `t` use the new ones. A transmission
whose start time equals `t` uses the new parameters.

* rate: the packet being transmitted completes at its scheduled time; later
  transmissions use the new rate. The carried remainder of the serialization
  division is reset when the rate changes.
* delay and jitter: apply to packets whose transmission starts at or after
  the change. Lowering the delay does not reorder: the FIFO rule holds back
  new packets behind those already in flight.
* queue limit: packets already waiting are kept even if they exceed the new
  limit; new arrivals are admitted only when below it.
* queue discipline: new parameters of the same kind keep the discipline's
  state (FQ-CoDel only when `flows` is unchanged); a different kind takes
  over the waiting packets in their admission order with fresh state.
* token bucket: the tokens gained up to `t` are kept, capped at the new
  `burst`; setting `burst` on a direction without one starts with a full
  bucket.
* selection models: if the model changes, its state and packet numbering
  restart; if it is unchanged, they continue. The random streams always
  continue.
* MTU applies to packets offered at or after the change.

Routes are not recomputed when costs or delays change (section 8).

### Timeline

A timeline schedules changes in the configuration (`[[event]]`) or the
builder (`TopologyBuilder::event`). Each event has a time `at`, a target
(`link = "a--b"` for both directions, or `direction = "a->b"`), and one
action:

| action | TOML | effect |
|--------|------|--------|
| set | `set = { delay = "120ms", loss = "1%" }` | applies the overrides (any link key, profile keys excepted) on top of the parameters in force |
| down | `down = true`, or `down = "2s"` | takes the target down; with a duration, brings it up again after it |
| up | `up = true` | brings the target up |
| ramp | `ramp = { rate = ["80mbit", "10mbit"] }`, `duration = "1.9s"`, optional `steps` | changes `delay`, `jitter`, `rate`, `loss` (Bernoulli) or `queue` linearly from the first to the second value |

`repeat = N` with `every = "2s"` repeats an event `N` times (every must be
longer than the event's own duration).

A ramp is a staircase of `steps + 1` parameter sets at
`at + duration * k / steps` for `k = 0 ... steps`, each value the rounded
linear interpolation for its step; `steps` defaults to one step per 10 ms
(`ceil(duration / 10ms)`, at most 100000). Rates, delays and queue limits are
rounded to whole bits per second, nanoseconds and units.

Building the topology expands every event into primitive changes (set,
down, up) at exact times, sorted by (time, event order, step, direction),
and checks that every parameter set reached is valid; an invalid one is a
configuration error naming the event. Both drivers apply the same changes
with the same calls, so a timeline means the same in virtual and in real
time:

* virtual time: a change at `T` is applied before any link wake-up at `T`
  and before the application's next call at or after `T`;
* real time: each worker applies the changes of its own directions in time
  order, interleaved with its admissions by logical time (a change at `T`
  precedes admissions at `T`), and before releasing packets. A change can be
  late only if the worker had already decided something after `T`; such
  changes take effect at the horizon and are counted (`late_changes`), and
  make the run invalid.

`gns check` lists the timeline; `examples/delay-step.toml`,
`examples/outage.toml` and `examples/sawtooth.toml` show a delay step, a
2-second outage and a sawtooth rate.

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

Gilbert-Elliott properties (checked by `gns validate`): stationary
probability of Bad is `p / (p + r)`; the mean number of consecutive packets
in Bad is `1 / r`; the mean effect rate is
`loss_good * r/(p+r) + loss_bad * p/(p+r)`. With `loss_good = 0,
loss_bad = 1` (the simple Gilbert model) loss bursts have mean length `1/r`
and gaps mean length `1/p`. netem's `loss gemodel p r 1-h 1-k` corresponds
to `p`, `r`, `loss_bad = 1-h`, `loss_good = 1-k`.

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

Routes are computed once when the topology is built and never change during
a run: not when a link goes down, not when its delay or cost changes. A down
direction is a black hole (its packets are dropped as `link_down`), which is
what a real network does until its routing protocol converges, and is
deterministic. To model a failover, give the backup path its own static
routes or change parameters on both paths with events.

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
addresses are not translated. Binding port 0 picks the lowest free port from
49152 up; binding an address the host does not own, a port in use, or any
address on a router is an error.

Closing a socket (dropping a `UdpSocket`, or `Simulation::close`) unbinds
it; datagrams that arrive afterwards are dropped as `no_socket`. Its
counters are added to its host's `closed_sockets` total and it leaves the
snapshot's socket list (section 13), so that memory and snapshot size stay
bounded when an application opens and closes many sockets.

## 10. The deterministic driver

`gns_core::Simulation` owns all state machines, the timeline and an event
queue of link wake-ups ordered by (time, direction index), with one live
entry per direction (stale entries are skipped). `run_until(t)` processes, in
time order, every timeline change, link wake-up and time-series sample with
time `<= t`. At equal times: changes first (in timeline order), then
wake-ups (lower direction index first), then the sample, which therefore
covers everything up to and including its time. Released packets are
forwarded at their arrival time and offered to the next direction at the
same time, so a packet crosses any number of zero-delay links within one
instant. Applications act between `run_until` calls: `send` stamps the
datagram with the current virtual time; `recv` returns datagrams with their
modelled arrival time. `run_until_idle()` runs until no packet is queued or
in propagation; changes scheduled after that time stay pending.

`Simulation::set_params(d, params)` and `set_up(d, up)` apply at the current
time. After `run_until(T)` the current time is `T` and the events at `T`
have been processed, so such a change applies to transmissions starting at
`T` or later that were not yet decided; to change a link before anything
else happens at `T`, schedule it in the timeline.

Each link direction reports a lower bound of its next release
(`next_wakeup`): the earliest arrival among packets in propagation, and for
the next transmission `start + tx_time + min(delay + jitter)` (with a queue
discipline that may drop the head: the selection time plus the minimum
propagation). Transmission starts are processed lazily when the direction is
next touched; because admission and changes first advance the direction to
their time, this gives exactly the same results as processing every
transmission start as an event.

## 11. The real-time driver

### Threads and placement

`gns::Network::start(topology, config)` starts worker threads (plain OS
threads, no async runtime). Each link direction belongs to one worker, which
owns it exclusively; nothing else touches it, so it needs no lock.

A packet crosses from one worker to another (a hand-off through an inbox)
whenever two consecutive directions of its path belong to different workers.
Hand-offs cost time and are the only source of late admissions, so
placement keeps paths on one worker where it can:

* Directions are grouped into units that a path crosses without a hand-off:
  a router's unit holds every direction leaving the router and the
  directions from attached hosts towards it; a link between two hosts is a
  unit of its own. Units joined by links form connected groups.
* `Placement::Auto` (default): when there are at least as many groups as
  workers, whole groups go to workers, largest first, each to the least
  loaded worker. Otherwise the workers are shared among groups in proportion
  to their weight (at least one each) and each group's units, in
  breadth-first order, are cut into contiguous chunks of about equal weight.
  Every unit weighs the same.
* `Placement::Weighted(load)`: the same with a weight per direction (for
  example the expected packet rate); `gns::placement::expected_load` derives
  it from flow specifications by following their routes, and `gns run` uses
  it.
* `Placement::RoundRobin`: link `l` on worker `l % workers` (both directions
  of a link together).
* `RtConfig::link_workers`: an explicit worker per link (pinning).

`workers = 0` (the default) chooses the number automatically: one per unit
that may carry traffic, at most 4 and at most a quarter of the available
processors, at least 1. `Network::config().workers` and
`Network::placement()` report the choice.

`RtConfig` defaults: workers automatic, placement `Auto`, spin 0, adaptive
spin on, maximum nap 1 ms, linger 1 s, timer slack 1 ns, inbox capacity
262144 packets per worker.

Each worker has an inbox: a mutex-protected vector that producers append to
and the worker swaps out in one operation (batch hand-off), a `pending` flag,
a `sleeping` flag, and a bounded capacity. Producers are application threads
(sending) and other workers (forwarding). Producers append whole batches under
one lock and unpark the worker only if it is parked or about to park (the two
flags are sequentially consistent, so no wake-up is lost; a stress test
checks this). Control messages (parameter and state changes, report
requests, observation settings) use a separate list in the same inbox.

Worker loop, with one clock reading `now` per iteration:

1. if the inbox is pending, swap out packets and control messages; offer each
   packet to its direction at the packet's logical time, sorted by time,
   applying before each admission the worker's scheduled changes due at or
   before its time;
2. apply the scheduled changes due by `now`;
3. for every direction whose `next_wakeup <= now` (a heap ordered by wake-up
   time): poll it at `now`; record the release error `now - arrival` of
   every released packet; run the far node's forwarding; offer the packet to
   a local direction, append it to the outgoing batch for the owning worker,
   or append it to the delivery batch of a socket;
4. take a time-series sample if one is due;
5. flush outgoing batches (one lock and at most one wake-up per destination
   worker) and delivery batches (one lock and at most one wake-up per socket);
6. answer control messages: at this point no packet of this worker is held
   outside its link directions, so its report is consistent;
7. wait until the earliest of: the next wake-up of its directions, its next
   scheduled change, its next sample, or the inbox becoming pending.

`Network::set_params(d, params)` and `set_up(d, up)` are sent to the owning
worker, applied at that worker's clock when it handles the message (normally
within microseconds), and acknowledged before the call returns. Changes that
must happen at an exact time belong in the timeline.

### Logical timestamps

Every packet in transit carries its logical time: the time the sender called
`send`, or the modelled arrival time at the previous hop. A direction admits
the packet at that logical time, not at the time the worker gets to it. Errors
therefore do not accumulate along a path: a packet released 30 us late by hop
1 is admitted to hop 2 at its intended time, and only the last hop's release
error is visible to the receiver. An admission is exact unless the direction
has already decided something later (section 5, decision horizon); then it is
admitted at the horizon and counted as late. Late admissions are the
real-time driver's second error source, besides release error; both are
reported, and both enter the validity check (section 13).

### Waiting

A worker with a deadline sleeps in naps of at most `max_nap` (1 ms) until
`deadline - spin`, then spins (checking its inbox) until the deadline. Short
naps keep the processor in shallow idle states, whose exit latency is a few
microseconds, instead of letting it reach deep states that can take hundreds
of microseconds to leave. Timed sleeps on Linux are late by the thread's
timer slack (50 us by default for normal threads); `timer_slack` (Linux
only, one isolated `prctl(PR_SET_TIMERSLACK)` call, the only `unsafe` code in
the project) lowers it to 1 ns for worker threads.

* `spin = 0` (default): the worker sleeps until each deadline. Releases are
  late by the timed wake-up's own lateness: 1 to 3 us at the median and 2 to
  5 us at the 99th percentile on the measured machine
  (`docs/measurements.md`), and a worker whose link is busy at 1 Gbit/s
  (1200-byte datagrams) uses a quarter to a half of a core.
* `spin > 0`: sub-microsecond releases, at the cost of spinning; with
  deadlines closer together than `spin` (any busy link) the worker never
  sleeps and occupies a core. With `adaptive_spin` (default) the budget
  follows the largest oversleep of the last 32 naps (plus a quarter and
  2 us), between 5 us and `spin`, so that sparse traffic spins only as long
  as the machine's wake-ups need.
* With nothing scheduled, a worker keeps napping for `linger` (1 s) after
  its last activity, so that a packet arriving after a pause is admitted
  within microseconds; then it parks until a producer wakes it. Napping
  costs a fraction of a percent of a core.

Not fixed by any of these: the wake-up of the receiving application thread.
gns delivers the datagram on time to the socket, then wakes the waiting
thread through a condition variable or waker; that thread's scheduling
latency (tens to hundreds of microseconds when it was asleep) adds to what
the application observes. It is reported separately as receiver lateness
(section 13).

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

Any run with overload drops is not a valid model run (section 13);
`overload_drops(&snapshot)` returns the total.

### Failures and shutdown

A worker that panics is caught: its message is kept (`Network::failure()`),
its inbox stops accepting control messages so that no request waits for it,
and every later validity check reports the run as invalid. The other workers
keep running; the failed worker's directions no longer move.

`Network::stop(&self)` stops the network through a shared reference: it
takes a final snapshot, stops and joins the workers, and wakes every
receiver. It is idempotent: later calls and `snapshot()` return the same
final snapshot. `shutdown(self)` does the same and consumes the handle;
dropping the `Network` stops it too. After the stop, sends fail with
`NotConnected` ("network is stopped"); receives return the datagrams already
queued, then fail with the same error, and a blocked receiver or a pending
`poll_recv` is woken to see it. A socket bound after the stop fails the same
way.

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
ordinary drop in the model (`queue_full` on that direction), exactly as for
any other queue.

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

ECN: `set_ecn(codepoint)` sets the socket's default codepoint (Not-ECT
unless set), used by `send_to`, `send_bytes_to` and transmits whose `ecn` is
`None`; an explicit codepoint wins. An application whose transport cannot
pass a codepoint per packet can still opt in to ECN marking this way.

All datagrams of one call carry the same send timestamp and are handed off
as one batch. `src_ip` must be an address of the host. Errors returned to the
caller: closed socket or stopped network (`NotConnected`), address family
mismatch, foreign source address, segment size 0, more than 64 segments,
a datagram above the UDP maximum (counted as `send_errors`);
`NetworkUnreachable` for `send_to` / `send_bytes_to` without a route. For
segmented sends, "no route" is counted per datagram (`no_route`) and the
call succeeds, like a GSO send of which every segment is lost.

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
per socket per worker loop iteration, however many datagrams arrived. When
the network stops, every waiter is woken (section 11).

Receive buffer: bounded in payload bytes (`DEFAULT_RECV_BUFFER` = 4 MiB,
`set_recv_buffer_size`); overflow is dropped and counted (`rx_buffer_full`).

Per-socket counters (`stats()`): datagrams and bytes sent and received, drops
by reason (`no_route`, `overload`, `rx_buffer_full`), send errors.

These shapes follow the batch receive / segmented transmit interfaces of
common QUIC implementations, so that an adapter can implement a QUIC
library's socket trait with no copy on send (`send_segments`) and one copy on
receive (into the caller's buffers).

### Boundary for attachments that are not built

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

### Counters

All plain integers owned by one thread (atomics for socket counters):

* per link direction: packets and bytes offered, transmitted, delivered;
  drops by reason; duplicates created, corrupted, reordered; ECN marks;
  queue depth now and maximum (packets and bytes); packets and bytes in
  propagation; whether the direction is down; histogram of modelled one-way
  delay (offer to arrival); real time only: histogram of release error,
  late admissions with the admission-lag histogram, late changes.
* per node: packets received, forwarded, delivered (to sockets), originated;
  drops by reason; for hosts, the summed counters of closed sockets.
* per socket: datagrams and bytes sent and received; drops by reason; send
  errors.

Drop reasons: `queue_full`, `aqm`, `mtu_exceeded`, `loss`,
`in_flight_limit`, `link_down` (link direction); `overload` (node or socket,
simulator overload); `no_route`, `hop_limit_exceeded`, `not_local`,
`no_socket`, `checksum` (node; `no_route` also on the sending socket);
`rx_buffer_full` (node and socket). Drop counters serialise, and print with
`{:?}`, as a map of the non-zero reasons by name.

Conservation (tested, and checked by `gns validate`): for every direction,
`offered + duplicates = delivered + drops + queued + in_flight`; per node and
end to end, every packet sent is delivered, dropped with a reason, or still in
some queue.

### Snapshots

`snapshot()` on either driver returns a `serde`-serialisable `Snapshot`
(`time_ns`, `links`, `nodes`, `sockets`). `sockets` lists the open sockets;
closed ones are summed per host in `closed_sockets` (section 9). In real time
the snapshot is assembled from reports that each worker sends between two
loop iterations; it is consistent per worker, not across workers (a packet in
a hand-off between workers is in neither report). After the network drains,
all counters are final and the conservation laws hold exactly. After
`stop()`, `snapshot()` returns the final snapshot.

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

### Packet capture

Capture points are link directions (packets as released at the far end, at
their arrival time) and hosts (packets the host sends, at the send time,
marked outbound; packets that reach it, at the arrival time, marked
inbound; local deliveries do not pass a capture point). `PcapngWriter`
writes one interface per point, synthesises IPv4/IPv6 and UDP headers (with
valid checksums; corrupted packets get a checksum that does not verify),
nanosecond timestamps and the pcapng direction flag (link type raw IP); the
file opens in Wireshark. `set_snaplen(n)` truncates stored packets to `n`
bytes (the original length is kept); `set_limit(bytes)` stops writing when
the file would exceed the size, and counts the packets not written.

* Virtual time: `Simulation::set_capture_at(points, sink)`; the sink is
  called synchronously, in event order.
* Real time: `Network::start_capture(points, sink, buffer)` returns a
  `CaptureHandle`. Workers check a per-point flag (a vector lookup; with no
  capture running, one `Option` check per packet) and pass captured packets
  to a writer thread through a bounded channel (`buffer` packets, default
  65536) without waiting; a packet that finds the channel full is counted as
  dropped (`CaptureHandle::dropped()`), never waited for. `finish()` stops
  the capture and returns the counts of captured, dropped and not written
  (size limit) packets. Records carry exact model timestamps, but records
  from different workers are written in the order the writer receives them,
  not sorted by time.

### Time series

A sampler records, for chosen directions, one `Sample` per interval: the
interval's end time and length, packets offered and delivered, delivered
bytes and throughput, queue depth at the end and its maximum during the
interval (packets and bytes), drops by reason, ECN marks, the mean and
maximum modelled delay of the packets delivered in the interval, and whether
the direction was down. Samples serialise to JSON (one object per line) or
CSV (`Sample::csv_header`, `csv_row`).

* Virtual time: `Simulation::set_sampling(interval, dirs)` samples at the
  multiples of `interval` after the current time (`interval`,
  `2 * interval`, ... when called at time 0), after every event at that
  time, so the samples are exact.
* Real time: `Network::start_sampling(interval, dirs)`; each worker samples
  its own directions when its clock passes `start + k * interval`, where
  `start` is the network time of the call. The sample is labelled with that
  time; its counts include what happened until the worker took it,
  normally a few microseconds later (the direction is first advanced to the
  worker's time). A worker that falls more than an interval behind takes
  one sample for the whole gap. `take_samples()` returns the samples so
  far, sorted by time and direction.

### Per-flow counters

`Simulation::set_flow_accounting(limit)` and
`Network::set_flow_accounting(Some(limit))` count, per 5-tuple, packets and
bytes sent and delivered, drops by reason, and the delay of delivered
packets (minimum, mean, maximum). Memory is bounded: the first `limit`
distinct flows (default 4096) are kept individually, later ones are summed
in one `other` entry. In real time each worker keeps its own table;
`Network::flows(limit)` merges them. Not counted per flow: overload drops of
a sending socket (they are per socket) and datagrams a host sends to itself.

### Run validity

`Network::validity(&snapshot, &thresholds)` returns a `Validity`: whether the
run is valid, the list of problems, and the numbers behind them. A real-time
run is valid when:

* no worker failed;
* there were no overload drops;
* late admissions are at most `late_admission_fraction` of offered packets
  (default 0.1 %);
* no change was applied late;
* the release error over all directions has p99 at most
  `release_error_p99` (default 200 us) and p99.9 at most
  `release_error_p999` (default 1 ms).

The defaults are chosen so that a run on an ordinary, moderately loaded
machine passes and a run whose timing is visibly distorted (packets
released hundreds of microseconds late, many late admissions) fails; tighten
them when the application is sensitive at a finer scale. `gns run` prints
the summary after every real-time run (`--valid-p99`, `--valid-p999`,
`--valid-late`; `--require-valid` makes an invalid run exit with an error).
Virtual-time runs are exact and need no check.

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
qdisc = "fq_codel"         # or { kind = "codel", target = "5ms", ecn = true }
[link.a_to_b]              # one direction
rate = "2mbit"
burst = "16KiB"            # token bucket

[[route]]                  # optional static route
node = "r1"
prefix = "10.9.0.0/16"
via = "r2"                 # neighbour name, or interface = "eth1"

[[event]]                  # scheduled change (section 5, timeline)
at = "2s"
link = "alice--r1"         # or direction = "alice->r1"
set = { delay = "50ms" }   # or down = "2s", up = true, ramp = { ... }

[[flow]]                   # traffic for `gns run`
from = "alice"
to = "bob"
rate = "100mbit"           # IP-level rate, or "max"
size = 1200                # UDP payload bytes
```

Link keys: `rate`, `delay`, `jitter`, `jitter_distribution`,
`jitter_correlation`, `jitter_reorders`, `loss`, `duplicate`, `corrupt`,
`reorder`, `reorder_delay`, `queue`, `qdisc`, `burst`, `mtu`, `overhead`,
`max_in_flight`, `cost`, plus `profile` on the link.

Merge order for each direction, later wins: built-in defaults, `[defaults]`,
the profile's base chain (base first; at each level its keys for both
directions, then its `a_to_b`/`b_to_a`), the link's keys, the link's
`a_to_b`/`b_to_a`. A user profile may not shadow a built-in name; cyclic
bases are an error.

Validation is strict: unknown keys, unknown nodes, duplicate names or
addresses, bad units, static routes whose `via` is not a neighbour, events
with unknown targets or invalid resulting parameters, and parameter values
out of range are errors. Errors name the offending key path (for example
`link[3].a_to_b.loss: ...` or `event[2]: ...`) or the line and column from
the TOML parser.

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
profiles and per-direction overrides (including `qdisc` and `burst`), static
routes, events, defaults, custom profiles, locations and settings. The file
is parsed into the same builder (tested: a file and the equivalent builder
calls give identical topologies).

### Built-in profiles

`docs/profiles.md` lists every value with its source or the assumption behind
it, and which profiles count Ethernet framing. Access profiles are
asymmetric and assume that `a` is the subscriber side (a->b is the uplink).
`gns profiles` prints the resolved values.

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

A flow sends datagrams from one host to another: at a constant bit rate
(`rate = "50mbit"`, an IP-level rate) or as fast as possible
(`rate = "max"`), with a payload `size` (default 1200), `start`, optional
`duration`, port (default 9000 + flow index) and address family
(`ipv6 = true`). Arrivals and sizes:

| key | values | meaning |
|-----|--------|---------|
| `arrivals` | `"paced"` (default) | packet k at `start + k * ip_size * 8 / rate` with exact integer carry |
| | `"poisson"` | exponential gaps with the same mean rate |
| | `"on-off"` with `on = "100ms"`, `off = "400ms"` | paced at `rate` during on periods (the first starts at `start`), silent during off periods; mean rate `rate * on / (on + off)` |
| `sizes` | `"fixed"` (default) | every payload `size` bytes |
| | `"exponential"` | payload `24 + floor(X)` bytes with `X` exponential of mean `size - 24`, at most 65507 (mean about `size`); the pacing uses each packet's actual IP size, so the bit rate is kept |

Random arrivals and sizes draw from a stream per flow seeded by the global
seed and the flow index, the same in both drivers.

Every payload starts with a 24-byte header: `"GNS1"`, flow index (u32), sequence
number (u64), send time in ns (u64), big-endian; the rest is filler.

The sink counts unique datagrams (duplicates by a bitset of sequence
numbers), reordered datagrams (a datagram whose sequence number is below the
highest seen so far, in the sense of RFC 4737), malformed payloads, one-way
latency (receive time minus the send time in the header) and, in real time,
receiver lateness (receive time minus modelled arrival). Rates are IP-level;
the receive rate is computed over the receive window and excludes the first
datagram's bytes.

* Virtual time (`gns_core::traffic::run_virtual`, `run_virtual_observed` with
  capture, sampling and flow accounting): sends until `duration`, then runs
  until the network is idle; receive time = modelled arrival. `"max"` means
  the first hop's rate (the fastest a sender can usefully send).
* Real time (`gns::flows::run_flows`): constant-rate flows are multiplexed
  over sender threads (default 2), which sleep and spin to each due time and
  send every due datagram of a fixed-size flow as one segmented transmit (up
  to 32), each with the current time. Each `"max"` flow gets its own sender
  thread using `OverloadPolicy::Wait`, so its rate is the simulator's own
  ceiling. Receivers are multiplexed over threads (default 2) that use
  `poll_recv_bytes` with a thread-unparking waker. Receive buffers are 64 MiB
  so that the measurement is not limited by the receiving threads. Flows
  start 20 ms after setup, or at `RunOptions::begin_at` (network time);
  after the senders stop, the runner waits until the network is idle (up to
  10 s).

### Command line

* `gns check FILE`: validate; print nodes, interfaces and addresses, links
  with the resolved parameters of each direction, every node's routes, the
  timeline and the flows.
* `gns diagram FILE [--format mermaid|dot]`: print the topology as a Mermaid
  flowchart (default) or a Graphviz DOT graph, built from the resolved
  topology (profiles, defaults and geographic delays applied). Hosts are
  shown with their addresses and routers as hexagons; each link label gives
  the rate, the one-way delay and, when set, jitter, loss, the queue limit
  (on router-router links and on links whose directions differ), a queue
  discipline other than drop-tail, and "scheduled changes" when the timeline
  modifies that direction. Node identifiers and labels are escaped for
  Mermaid. `examples/README.md` is generated from this output and checked by
  the `examples_page` test.
* `gns run FILE [--virtual] [--duration D] [--flow SPEC]... [--seed N]
  [--links] [--json]`: run the flows of the file (or given with `--flow
  "FROM->TO,rate=R,size=N,start=D,duration=D,port=P,ipv6,poisson,on=D,off=D,sizes=exponential,name=X"`)
  in real time (default) or virtual time; print per-flow sent, received,
  loss, duplicates, reordering, receive rate, latency percentiles and, in
  real time, receiver lateness and the validity summary; per-direction
  statistics with `--links`; JSON with the full snapshot with `--json`.
  Real-time options: `--workers N` (0 automatic), `--placement
  flows|auto|round-robin` (default `flows`: weighted by the flows' expected
  load), `--spin D`, `--fixed-spin`, `--max-nap D`, `--linger D`,
  `--timer-slack D|default`, the validity thresholds. Observation in both
  modes: `--capture LIST` (directions and hosts) with `--capture-file`,
  `--snaplen`, `--capture-limit`; `--series PATH` (CSV if the name ends in
  `.csv`, else JSON lines) with `--interval` and `--series-links`;
  `--flow-stats` with `--flow-limit`.
* `gns validate [--quick] [--no-real-time] [--json]`: the validation suite
  (section 19); exits with an error if a check fails.
* `gns bench throughput|timing|shared`: the simulator's own throughput
  ceiling, timing accuracy and CPU cost, and its behaviour with many flows
  (`docs/measurements.md`).
* `gns profiles`: built-in profiles with resolved values.

## 16. Not modelled

* Packet processing time and capacity of nodes (zero, unlimited).
* Fragmentation, ICMP (no Packet Too Big, no Time Exceeded).
* Link-layer behaviour: no ARP, no MAC, no shared media, no retransmissions
  at layer 2 (losses are end results).
* Queue disciplines other than drop-tail, CoDel and FQ-CoDel (no RED, PIE,
  CAKE, priority queues); no L4S marking.
* Cross traffic other than the traffic the user sends.
* Routing protocol dynamics: routes are static during a run (section 8).
* NAT and firewalls: out of scope; connectivity is taken as given.
* IPv4-mapped IPv6 sockets.
* Socket send buffers (`SO_SNDBUF`) and sender-side blocking (section 18).

## 17. Design decisions

* Node-level addresses on multi-link nodes go on `eth0` and are owned by the
  node (weak host model); routing is per address, so this changes nothing on
  the wire and makes router-heavy topologies short to write.
* No per-node mutable state: forwarding is a stateless function. NAT and
  firewalls are out of scope.
* Sends never block. A sender that blocks distorts timing for every other
  flow on the same thread, and real UDP sends on non-blocking sockets do not
  wait either; overload is counted, with `OverloadPolicy::Wait` only for
  generators that want the simulator's ceiling. Every send is non-blocking,
  so there is no separate `try_send_to`.
* Late admissions are judged against the decision horizon, not against the
  time a direction was last polled. Polling decides nothing about later
  admissions, so judging against it counted (and distorted) packets that
  could still be admitted exactly.
* A change at `T` applies to transmissions starting at `T`; both drivers
  apply timeline changes before anything else at the same time. This makes
  "the parameters at time T" a single well-defined set.
* Links that go down black-hole traffic; routes are not recomputed. A
  routing model would need convergence times and policies of its own, and
  the black hole is what real networks show first.
* The default spin budget is 0. With 1 ns timer slack and naps of at most
  1 ms, sleeping until each deadline releases packets a few microseconds
  late, which is far below the round trips the simulator is used for, while
  a 50 us budget kept a core busy for every worker with a busy link.
  Microsecond precision is one setting away (`spin`).
* Placement keeps paths on one worker (by router) instead of distributing
  links round-robin, which put consecutive hops on different workers and
  made every hop a hand-off; the worker count is chosen from the topology.
* Closed sockets leave the snapshot and their counters are summed per host,
  so that applications that open many short-lived sockets do not grow
  memory or snapshots without bound.
* The sender socket buffer model was not built: it needs a feedback path
  from the first-hop worker to every socket and changes when sends fail,
  which would complicate the never-blocking send contract for an effect
  that paced senders (QUIC) rarely meet.

## 18. Open questions

* Socket send-buffer backpressure: real UDP senders block (or get
  `EAGAIN`) when the bytes they have queued in the local qdisc exceed
  `SO_SNDBUF`. gns sends never block; a sender that outruns its first link
  loses packets at that link's queue. QUIC paces its sends, so this matters
  mostly for unpaced senders.
* Should duplicate copies count against the queue (netem re-enqueues them)?
* Jitter under the FIFO rule distorts the configured distribution when packets
  are dense; an alternative is a slowly varying delay process (correlated
  jitter applied to time rather than to packets).
* Phase effects: constant-rate flows arriving in lockstep at a full drop-tail
  queue share the drops unevenly (the classic phase effect of drop-tail
  queues). The model is exact, but which flow loses depends on arrival times
  to within a transmission time, so real-time runs (whose senders cannot
  hold that phase) split the same total drops differently from virtual
  time. FQ-CoDel or Poisson arrivals remove the effect.
* Hand-off cost: a path that crosses workers is slower per hop than one that
  stays on a worker (`docs/measurements.md`); placement avoids it for
  router-centred topologies, but long chains split over several workers
  still pay it. Admitting each received batch in time order costs 12 to
  20 % of the throughput of hand-off-bound runs; admitting in arrival
  order would be faster but would turn interleaved batches from several
  producers into late admissions.
* Inbox overflow between workers: with `OverloadPolicy::Wait` senders stop
  while any inbox is more than a quarter full, but packets already inside
  the network can converge on one worker's inbox from several others and
  overflow it, so an as-fast-as-possible run can still drop packets as
  `overload` at a hand-off (seen in hand-off-bound benchmark runs). Waiting
  at hand-offs would remove this at the risk of workers waiting on each
  other; such runs are reported as invalid meanwhile.

## 19. Validation

`gns validate` (and `docs/validation.md`, which lists every check with its
tolerance and the results) compares:

* queueing delay of a single link fed by Poisson arrivals with fixed and
  shifted-exponential sizes against the Pollaczek-Khinchine formula (M/D/1,
  M/G/1);
* Gilbert and Gilbert-Elliott loss rates, burst and gap lengths, and
  Bernoulli loss through a link, against their closed forms;
* jitter distributions against their definitions (Kolmogorov-Smirnov
  distance) and the correlation of correlated jitter;
* every example topology's flows in real time against virtual time: loss
  and median latency per flow, aggregate drops and delivered bytes on
  overloaded directions, conservation, and the validity of the real-time
  run.

Reference figures from QUIC over comparable real paths, for comparison once
an application runs over the simulator: one QUIC stream over a link with
18 ms one-way delay carried 32.6 MiB/s, limited by the stream flow-control
window divided by the round-trip time; eight streams over the same link
limited to 1 Gbit/s with a 4 MiB queue carried 116 MiB/s.
`examples/shared-bottleneck.toml` has the same bottleneck (1 Gbit/s, 18 ms,
4 MiB queue) shared by several clients and servers.
