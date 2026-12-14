# Example topologies

One diagram per example file in this directory, printed by
`gns diagram examples/<name>.toml` from the resolved topology (profiles,
defaults and geographic delays applied). Rounded boxes are hosts with their
addresses, hexagons are routers. A link label gives the rate and the one-way
delay, then the jitter (±), the loss and the other impairments when set;
"bursty loss" is a Gilbert-Elliott model, shown with its long-run mean.
Thick lines are links between routers; their labels add the queue limit. A
queue discipline other than drop-tail is named on the link. Where the two
directions of a link differ, each direction has its own arrow and queue
limit. "scheduled changes" marks a link or direction that the example's
timeline changes during the run; the events are listed below the diagram.

This page is generated. After changing an example, regenerate it with

```
GNS_UPDATE_EXAMPLES=1 cargo test -p gns-cli --test examples_page
```

## two-hosts

Two hosts and one link: the smallest useful topology.

```mermaid
flowchart LR
    client(["client<br/>10.0.0.1<br/>fd00::1"]):::host
    server(["server<br/>10.0.0.2<br/>fd00::2"]):::host
    client ---|"100 Mbit/s · 10 ms"| server
    classDef host fill:#e8f1fb,stroke:#3b6ea5,color:#1b2b3a
    classDef router fill:#fdf3e1,stroke:#b07a1e,color:#3a2b10
```

Built-in traffic of this example:

| flow | from | to | rate | payload | active |
|---|---|---|---|---|---|
| client->server#0 | client | server | 50 Mbit/s | 1200 bytes | whole run |
| server->client#1 | server | client | 1 Mbit/s | 100 bytes over IPv6 | whole run |

```
gns check examples/two-hosts.toml
gns run examples/two-hosts.toml --virtual
gns run examples/two-hosts.toml --duration 3s
```

## transatlantic

Two hosts behind routers, with a slow bottleneck in the middle of a transatlantic path.

```mermaid
flowchart LR
    alice(["alice<br/>10.1.0.10"]):::host
    bob(["bob<br/>10.2.0.10"]):::host
    r_fra{{"r-fra"}}:::router
    r_lon{{"r-lon"}}:::router
    r_nyc{{"r-nyc"}}:::router
    alice ---|"1 Gbit/s · 50 µs"| r_fra
    r_fra ===|"1 Gbit/s · 6 ms<br/>queue 10 ms"| r_lon
    r_lon ===|"100 Mbit/s · 37 ms<br/>queue 4 MiB"| r_nyc
    r_nyc ---|"1 Gbit/s · 50 µs"| bob
    classDef host fill:#e8f1fb,stroke:#3b6ea5,color:#1b2b3a
    classDef router fill:#fdf3e1,stroke:#b07a1e,color:#3a2b10
```

Built-in traffic of this example:

| flow | from | to | rate | payload | active |
|---|---|---|---|---|---|
| steady | alice | bob | 40 Mbit/s | 1200 bytes | whole run |
| burst | alice | bob | 100 Mbit/s | 1200 bytes | 1 s to 2 s |
| reverse | bob | alice | 5 Mbit/s | 200 bytes | whole run |

```
gns check examples/transatlantic.toml
gns run examples/transatlantic.toml --virtual
gns run examples/transatlantic.toml --duration 3s --links
```

## shared-bottleneck

Several clients and several servers sharing one long, fast bottleneck.

```mermaid
flowchart LR
    c1(["c1<br/>10.1.0.1"]):::host
    c2(["c2<br/>10.1.0.2"]):::host
    c3(["c3<br/>10.1.0.3"]):::host
    c4(["c4<br/>10.1.0.4"]):::host
    s1(["s1<br/>10.2.0.1"]):::host
    s2(["s2<br/>10.2.0.2"]):::host
    s3(["s3<br/>10.2.0.3"]):::host
    s4(["s4<br/>10.2.0.4"]):::host
    site_a{{"site-a"}}:::router
    site_b{{"site-b"}}:::router
    c1 ---|"1 Gbit/s · 50 µs"| site_a
    c2 ---|"1 Gbit/s · 50 µs"| site_a
    c3 ---|"1 Gbit/s · 50 µs"| site_a
    c4 ---|"20 Mbit/s · 3 ms ± 5 ms · bursty loss 1.25#37;"| site_a
    site_a ===|"1 Gbit/s · 18 ms<br/>queue 4 MiB"| site_b
    site_b ---|"10 Gbit/s · 25 µs"| s1
    site_b ---|"10 Gbit/s · 25 µs"| s2
    site_b ---|"10 Gbit/s · 25 µs"| s3
    site_b ---|"10 Gbit/s · 25 µs"| s4
    classDef host fill:#e8f1fb,stroke:#3b6ea5,color:#1b2b3a
    classDef router fill:#fdf3e1,stroke:#b07a1e,color:#3a2b10
```

Built-in traffic of this example:

| flow | from | to | rate | payload | active |
|---|---|---|---|---|---|
| s1->c1 | s1 | c1 | 250 Mbit/s | 1200 bytes | whole run |
| s2->c2 | s2 | c2 | 250 Mbit/s | 1200 bytes | whole run |
| s3->c3 | s3 | c3 | 250 Mbit/s | 1200 bytes | whole run |
| s4->c4 | s4 | c4 | 10 Mbit/s | 1200 bytes | whole run |
| surge s1->c2 | s1 | c2 | 400 Mbit/s | 1200 bytes | 1 s to 1.5 s |
| c1->s1 | c1 | s1 | 2 Mbit/s | 100 bytes | whole run |
| c2->s2 | c2 | s2 | 2 Mbit/s | 100 bytes | whole run |
| c3->s3 | c3 | s3 | 2 Mbit/s | 100 bytes | whole run |
| c4->s4 | c4 | s4 | 2 Mbit/s | 100 bytes | whole run |

```
gns check examples/shared-bottleneck.toml
gns run examples/shared-bottleneck.toml --virtual --links
gns run examples/shared-bottleneck.toml --workers 4 --links
```

## mobile

A phone on a lossy LTE uplink talking to a server in a data centre.

```mermaid
flowchart LR
    phone(["phone<br/>10.10.0.2"]):::host
    server(["server<br/>10.20.0.2"]):::host
    tower_gw{{"tower-gw"}}:::router
    dc_edge{{"dc-edge"}}:::router
    phone -->|"10 Mbit/s · 20 ms ± 4 ms · bursty loss 1.07#37;<br/>queue 100 ms"| tower_gw
    tower_gw -->|"30 Mbit/s · 20 ms ± 4 ms · loss 0.05#37;<br/>queue 200 ms"| phone
    tower_gw ===|"1 Gbit/s · 4 ms<br/>queue 10 ms"| dc_edge
    dc_edge ---|"10 Gbit/s · 25 µs"| server
    classDef host fill:#e8f1fb,stroke:#3b6ea5,color:#1b2b3a
    classDef router fill:#fdf3e1,stroke:#b07a1e,color:#3a2b10
```

Built-in traffic of this example:

| flow | from | to | rate | payload | active |
|---|---|---|---|---|---|
| upload | phone | server | 8 Mbit/s | 1200 bytes | whole run |
| download | server | phone | 20 Mbit/s | 1200 bytes | whole run |

```
gns run examples/mobile.toml --virtual
```

## world

A small world in geographic mode: one backbone router per city, links whose propagation delay comes from the great-circle distance (delay = distance * route_factor / fibre_speed, see docs/design.md, 14), and one host per city on a metro access link.

```mermaid
flowchart LR
    h_fra(["h-fra<br/>10.0.1.1"]):::host
    h_nyc(["h-nyc<br/>10.0.2.1"]):::host
    h_tyo(["h-tyo<br/>10.0.3.1"]):::host
    h_syd(["h-syd<br/>10.0.4.1"]):::host
    h_sao(["h-sao<br/>10.0.5.1"]):::host
    fra{{"fra"}}:::router
    lon{{"lon"}}:::router
    nyc{{"nyc"}}:::router
    sfo{{"sfo"}}:::router
    tyo{{"tyo"}}:::router
    sin{{"sin"}}:::router
    syd{{"syd"}}:::router
    sao{{"sao"}}:::router
    fra ===|"10 Gbit/s · 4.6 ms<br/>queue 10 ms"| lon
    lon ===|"10 Gbit/s · 36.0 ms<br/>queue 10 ms"| nyc
    fra ===|"10 Gbit/s · 40.0 ms<br/>queue 10 ms"| nyc
    nyc ===|"10 Gbit/s · 26.8 ms<br/>queue 10 ms"| sfo
    sfo ===|"10 Gbit/s · 53.2 ms<br/>queue 10 ms"| tyo
    tyo ===|"10 Gbit/s · 34.3 ms<br/>queue 10 ms"| sin
    sin ===|"10 Gbit/s · 40.6 ms<br/>queue 10 ms"| syd
    sfo ===|"10 Gbit/s · 76.6 ms<br/>queue 10 ms"| syd
    fra ===|"10 Gbit/s · 65.8 ms<br/>queue 10 ms"| sin
    nyc ===|"10 Gbit/s · 49.4 ms<br/>queue 10 ms"| sao
    lon ===|"10 Gbit/s · 61.0 ms<br/>queue 10 ms"| sao
    h_fra ---|"1 Gbit/s · 1 ms"| fra
    h_nyc ---|"1 Gbit/s · 1 ms"| nyc
    h_tyo ---|"1 Gbit/s · 1 ms"| tyo
    h_syd ---|"1 Gbit/s · 1 ms"| syd
    h_sao ---|"1 Gbit/s · 1 ms"| sao
    classDef host fill:#e8f1fb,stroke:#3b6ea5,color:#1b2b3a
    classDef router fill:#fdf3e1,stroke:#b07a1e,color:#3a2b10
```

Built-in traffic of this example:

| flow | from | to | rate | payload | active |
|---|---|---|---|---|---|
| h-fra->h-nyc#0 | h-fra | h-nyc | 20 Mbit/s | 1200 bytes | whole run |
| h-fra->h-syd#1 | h-fra | h-syd | 20 Mbit/s | 1200 bytes | whole run |
| h-tyo->h-sao#2 | h-tyo | h-sao | 20 Mbit/s | 1200 bytes | whole run |
| h-syd->h-fra#3 | h-syd | h-fra | 20 Mbit/s | 1200 bytes | whole run |

```
gns check examples/world.toml       # shows computed delays and routes
gns run examples/world.toml --virtual
```

## delay-step

A path whose propagation delay steps from 20 ms to 120 ms and back, as when a route changes to a longer path.

```mermaid
flowchart LR
    client(["client<br/>10.0.1.1"]):::host
    server(["server<br/>10.0.2.1"]):::host
    r1{{"r1"}}:::router
    r2{{"r2"}}:::router
    client ---|"1 Gbit/s · 50 µs"| r1
    r1 ===|"200 Mbit/s · 20 ms<br/>queue 50 ms<br/>scheduled changes"| r2
    r2 ---|"1 Gbit/s · 50 µs"| server
    classDef host fill:#e8f1fb,stroke:#3b6ea5,color:#1b2b3a
    classDef router fill:#fdf3e1,stroke:#b07a1e,color:#3a2b10
```

Scheduled changes:

| link or direction | event |
|---|---|
| `r1--r2` | `at 1s: set delay 120ms` |
| `r1--r2` | `at 3s: set delay 20ms` |

Built-in traffic of this example:

| flow | from | to | rate | payload | active |
|---|---|---|---|---|---|
| request | client | server | 1 Mbit/s | 200 bytes | whole run |
| stream | server | client | 20 Mbit/s | 1200 bytes | whole run |

```
gns check examples/delay-step.toml
gns run examples/delay-step.toml --virtual --series target/delay-step.csv
```

## fq-codel

Flow queueing with CoDel on a shared bottleneck.

```mermaid
flowchart LR
    bulk(["bulk<br/>10.0.1.1"]):::host
    voice(["voice<br/>10.0.1.2"]):::host
    sink(["sink<br/>10.0.2.1"]):::host
    peer(["peer<br/>10.0.2.2"]):::host
    gw{{"gw"}}:::router
    isp{{"isp"}}:::router
    bulk ---|"1 Gbit/s · 50 µs"| gw
    voice ---|"1 Gbit/s · 50 µs"| gw
    gw ===|"100 Mbit/s · 10 ms<br/>queue 1000 packets · fq_codel"| isp
    isp ---|"1 Gbit/s · 50 µs"| sink
    isp ---|"1 Gbit/s · 50 µs"| peer
    classDef host fill:#e8f1fb,stroke:#3b6ea5,color:#1b2b3a
    classDef router fill:#fdf3e1,stroke:#b07a1e,color:#3a2b10
```

Built-in traffic of this example:

| flow | from | to | rate | payload | active |
|---|---|---|---|---|---|
| bulk | bulk | sink | 130 Mbit/s | 1200 bytes | whole run |
| voice | voice | peer | 200 kbit/s | 160 bytes | whole run |

```
gns check examples/fq-codel.toml
gns run examples/fq-codel.toml --virtual --links
```

## outage

A link that goes down for 2 seconds.

```mermaid
flowchart LR
    alice(["alice<br/>10.0.1.1"]):::host
    bob(["bob<br/>10.0.2.1"]):::host
    edge{{"edge"}}:::router
    core{{"core"}}:::router
    alice ---|"1 Gbit/s · 50 µs"| edge
    edge ===|"50 Mbit/s · 30 ms<br/>queue 100 ms<br/>scheduled changes"| core
    core ---|"1 Gbit/s · 50 µs"| bob
    classDef host fill:#e8f1fb,stroke:#3b6ea5,color:#1b2b3a
    classDef router fill:#fdf3e1,stroke:#b07a1e,color:#3a2b10
```

Scheduled changes:

| link or direction | event |
|---|---|
| `edge--core` | `at 1500ms: down for 2s` |

Built-in traffic of this example:

| flow | from | to | rate | payload | active |
|---|---|---|---|---|---|
| alice->bob | alice | bob | 10 Mbit/s | 1200 bytes | whole run |
| bob->alice | bob | alice | 1 Mbit/s | 200 bytes | whole run |

```
gns check examples/outage.toml
gns run examples/outage.toml --virtual --duration 5s --links
```

## sawtooth

A bottleneck whose rate follows a sawtooth: it falls linearly from 80 Mbit/s to 10 Mbit/s over 1.9 s, jumps back to 80 Mbit/s, and repeats every 2 s (like a radio link that degrades and recovers).

```mermaid
flowchart LR
    sender(["sender<br/>10.0.0.1"]):::host
    ue(["ue<br/>10.0.9.1"]):::host
    bs{{"bs"}}:::router
    sender ---|"1 Gbit/s · 50 µs"| bs
    bs -->|"80 Mbit/s · 15 ms<br/>queue 100 ms<br/>scheduled changes"| ue
    ue -->|"20 Mbit/s · 15 ms<br/>queue 100 ms"| bs
    classDef host fill:#e8f1fb,stroke:#3b6ea5,color:#1b2b3a
    classDef router fill:#fdf3e1,stroke:#b07a1e,color:#3a2b10
```

Scheduled changes:

| link or direction | event |
|---|---|
| `bs->ue` | `at 0: ramp rate 80mbit to 10mbit over 1900ms in 190 steps, 4 times every 2s` |

Built-in traffic of this example:

| flow | from | to | rate | payload | active |
|---|---|---|---|---|---|
| download | sender | ue | 30 Mbit/s | 1200 bytes | whole run |

```
gns check examples/sawtooth.toml
gns run examples/sawtooth.toml --virtual --duration 8s --series target/sawtooth.csv
```
