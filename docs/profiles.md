# Built-in link profiles

A profile is a named set of link parameters (`profile = "lte"` on a link).
User profiles in `[profiles.NAME]` can extend a built-in one with `base`.
`gns profiles` prints the resolved values of each direction. The values are
defined in `crates/gns-core/src/profiles.rs`; this file must match it.

Conventions:

* Delays are one way, per direction. A round trip over a profile is twice
  the delay plus serialization and queueing.
* Rates are serialization rates of the frame: the IP packet (payload, UDP
  and IP headers) plus `overhead` (design section 4). With `overhead = 0` a
  link of rate R carries R bit/s of IP packets, about 2.5 % more UDP payload
  (1200-byte datagrams over IPv4) than an Ethernet link of the same nominal
  rate, whose rate also covers 38 bytes of framing per packet.
* Ethernet framing (`overhead = 38`: preamble and start delimiter 8, header
  14, FCS 4, inter-frame gap 12) is set only where the profile is an
  Ethernet link whose nominal rate is the line rate: `lan` and
  `datacenter`. The other profiles do not set it: their rate is the capacity
  available to IP traffic on a path or access line, not a line rate
  (`metro-fibre`, `transatlantic`, `transpacific`), or the access technology
  has its own framing that 38 bytes would not describe (`dsl`, `cable`,
  `lte`, `3g`, `geo-satellite`, `wifi-bad`). Set `overhead` on a link to
  count framing where it matters.
* Access profiles (`dsl`, `cable`, `lte`, `3g`, `geo-satellite`) are
  asymmetric: endpoint `a` is the subscriber, `a->b` the uplink.
* Parameters not listed keep the built-in defaults: rate unlimited, no
  jitter, no loss, queue `1000p`, MTU 1500, overhead 0.

The profiles are representative classes, not measurements of a particular
network. Each value is marked with what it rests on:

* **physics**: follows from the speed of light and a distance;
* **standard**: fixed or bounded by a published standard;
* **geo**: equals or follows this project's geographic model (design section
  14: great circle times 1.3 at 204 190 km/s);
* **assumption**: a choice within the range commonly reported for the
  technology. Change it if you know your network.

## References

* [802.3] IEEE 802.3, Ethernet. Per frame beyond the IP packet: preamble and
  start delimiter 8 bytes, MAC header 14, frame check sequence 4, minimum
  inter-packet gap 12: 38 bytes.
* [fibre] Standard single-mode fibre (ITU-T G.652 class) has a group index of
  about 1.468 at 1550 nm, so light travels at about 299 792 / 1.468 =
  204 190 km/s, or 4.9 us per km.
* [G.992.5] ITU-T G.992.5, ADSL2+: downstream up to about 24 Mbit/s,
  upstream about 1 Mbit/s (Annex A).
* [DOCSIS] CableLabs DOCSIS 3.0 physical layer specification: channel
  bonding gives several hundred Mbit/s downstream; service tiers are set by
  the operator.
* [25.913] 3GPP TR 25.913, requirements for evolved UTRA (LTE): radio
  user-plane latency target under 5 ms one way in an unloaded cell.
* [bloat] J. Gettys, K. Nichols, "Bufferbloat: Dark Buffers in the Internet",
  ACM Queue 9(11), 2011: access-network buffers holding hundreds of
  milliseconds to seconds of traffic.
* [GEO] Geostationary orbit altitude 35 786 km. Ground to satellite to ground:
  238.7 ms at the sub-satellite point, 257.6 ms at 30 degrees elevation
  (computed from the speed of light).

## Values

### `lan`: switched gigabit Ethernet

| parameter | value | basis |
|-----------|-------|-------|
| rate | 1 gbit | standard [802.3] (1000BASE-T) |
| overhead | 38 B | standard [802.3] |
| delay | 50 us | assumption: one switch hop plus host stack latency; the cable itself is under 1 us per 100 m |
| queue | 1000p | assumption: the default transmit queue length of a Linux interface |

### `datacenter`: 10 Gbit/s fabric with jumbo frames

| parameter | value | basis |
|-----------|-------|-------|
| rate | 10 gbit | standard [802.3] (10GBASE-R) |
| overhead | 38 B | standard [802.3] |
| mtu | 9000 | assumption: the common jumbo-frame setting (IEEE 802.3 itself stops at 1500-byte payloads) |
| delay | 25 us | assumption: one or two switch hops in a rack row |
| queue | 1000p | assumption, as `lan` |

### `metro-fibre`: regional fibre path

| parameter | value | basis |
|-----------|-------|-------|
| delay | 1 ms | physics [fibre]: about 204 km of fibre |
| rate | 1 gbit | assumption: the capacity available to the simulated traffic, not the fibre's |
| queue | 10 ms | assumption: router buffer of 10 ms at the link rate (1.25 MB at 1 Gbit/s) |

### `transatlantic`: London - New York class path

| parameter | value | basis |
|-----------|-------|-------|
| delay | 37 ms (74 ms round trip) | geo: London - New York is 5570 km great circle, 35.5 ms with the default route factor; 1.5 ms added for landing stations and backhaul (assumption) |
| rate | 1 gbit | assumption, as `metro-fibre` |
| queue | 20 ms | assumption: 2.5 MB at 1 Gbit/s |

### `transpacific`: Los Angeles - Tokyo class path

| parameter | value | basis |
|-----------|-------|-------|
| delay | 55 ms (110 ms round trip) | geo: Los Angeles - Tokyo is 8819 km great circle, 56.2 ms with the default route factor; rounded down because trans-Pacific cables run close to the great circle (assumption) |
| rate | 1 gbit | assumption |
| queue | 20 ms | assumption |

### `dsl`: ADSL2+ subscriber line

| parameter | value | basis |
|-----------|-------|-------|
| rate up / down | 1 mbit / 16 mbit | standard [G.992.5] upper bounds; 16 Mbit/s is a common product below the 24 Mbit/s maximum (assumption) |
| delay | 10 ms | assumption: interleaving on the line (several ms) plus access network to the first IP router |
| queue up / down | 250 ms / 100 ms | assumption within [bloat]: modem and access-concentrator buffers |

### `cable`: DOCSIS 3.0 subscriber line

| parameter | value | basis |
|-----------|-------|-------|
| rate up / down | 10 mbit / 100 mbit | assumption: a common service tier within [DOCSIS] |
| delay | 7 ms | assumption: request-grant upstream scheduling and the cable plant to the first IP router |
| jitter | 1 ms, normal | assumption: variation from upstream scheduling |
| queue up / down | 100 ms / 50 ms | assumption within [bloat] |

### `lte`: LTE radio access

| parameter | value | basis |
|-----------|-------|-------|
| rate up / down | 10 mbit / 30 mbit | assumption: a typical share of a loaded cell; peak rates are far higher |
| delay | 20 ms | assumption: the 5 ms radio target of [25.913] plus scheduling, core network and the path to the first IP router |
| jitter | 4 ms, normal, correlation 50 % | assumption: scheduling and HARQ retransmission variation, correlated because radio conditions change slowly |
| loss | 0.05 % Bernoulli | assumption: residual loss after link-layer retransmission is small |
| queue up / down | 100 ms / 200 ms | assumption within [bloat]: per-user radio buffers are large |

### `3g`: HSPA radio access

| parameter | value | basis |
|-----------|-------|-------|
| rate up / down | 1 mbit / 4 mbit | assumption: typical achieved HSPA rates, well below peak |
| delay | 50 ms | assumption: older radio and core network |
| jitter | 15 ms, normal, correlation 50 % | assumption |
| loss | 0.2 % Bernoulli | assumption |
| queue up / down | 200 ms / 300 ms | assumption within [bloat] |

### `geo-satellite`: geostationary satellite broadband

| parameter | value | basis |
|-----------|-------|-------|
| delay | 280 ms (about 560 ms round trip) | physics [GEO]: 239 to 258 ms of propagation for one ground-satellite-ground hop, plus ground segment and terrestrial backhaul (assumption) |
| rate up / down | 3 mbit / 25 mbit | assumption: a common consumer plan |
| jitter | 5 ms, normal | assumption: scheduling on the shared satellite channel |
| loss | 0.1 % Bernoulli | assumption: weather fades are not modelled |
| queue | 200 ms both ways | assumption within [bloat] |

### `wifi-bad`: congested Wi-Fi

| parameter | value | basis |
|-----------|-------|-------|
| rate | 20 mbit both ways | assumption: a congested 2.4 GHz channel shared by several stations |
| delay | 3 ms | assumption: medium access contention |
| jitter | 5 ms, normal, correlation 50 % | assumption: contention and retransmission bursts |
| queue | 100p | assumption: a small driver queue |
| loss | Gilbert-Elliott p 1 %, r 25 %, loss in Good 0.1 %, loss in Bad 30 % | assumption: bursts of interference. Derived: Bad 3.85 % of packets, mean Bad period 4 packets, mean loss 1.25 % |

## Notes

* Long-haul profiles give the rate available to the simulated traffic. Real
  backbones are much faster but shared; set `rate` to the share you want to
  model.
* None of the profiles model link-layer retransmission delay explicitly; it
  is part of the jitter where noted.
* For paths between named cities prefer `delay = "geo"` (or `"geo+1ms"`)
  with node locations over the fixed long-haul profiles.
