# Example topologies

One diagram per example. Rounded boxes are hosts (with their addresses),
hexagons are routers. A label gives the rate and the one-way delay of a
link; thick lines are links between routers, with their queue limit. Where
the two directions of a link differ, each direction has its own arrow.

The diagrams and tables are generated from the output of `gns check`, which
prints every resolved parameter and the routes.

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

| flow | from | to | settings |
|---|---|---|---|
| client->server#0 | client | server | rate 50 Mbit/s size 1200 bytes |
| server->client#1 | server | client | rate 1 Mbit/s size 100 bytes ipv6 |

```
gns check examples/two-hosts.toml
gns run examples/two-hosts.toml --virtual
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

| flow | from | to | settings |
|---|---|---|---|
| steady | alice | bob | rate 40 Mbit/s size 1200 bytes |
| burst | alice | bob | rate 100 Mbit/s size 1200 bytes |
| reverse | bob | alice | rate 5 Mbit/s size 200 bytes |

```
gns check examples/transatlantic.toml
gns run examples/transatlantic.toml --virtual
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
    c4 ---|"20 Mbit/s · 3 ms ± 5 ms · bursty loss"| site_a
    site_a ===|"1 Gbit/s · 18 ms<br/>queue 4 MiB"| site_b
    site_b ---|"10 Gbit/s · 25 µs"| s1
    site_b ---|"10 Gbit/s · 25 µs"| s2
    site_b ---|"10 Gbit/s · 25 µs"| s3
    site_b ---|"10 Gbit/s · 25 µs"| s4
    classDef host fill:#e8f1fb,stroke:#3b6ea5,color:#1b2b3a
    classDef router fill:#fdf3e1,stroke:#b07a1e,color:#3a2b10
```

Built-in traffic of this example:

| flow | from | to | settings |
|---|---|---|---|
| s1->c1 | s1 | c1 | rate 250 Mbit/s size 1200 bytes |
| s2->c2 | s2 | c2 | rate 250 Mbit/s size 1200 bytes |
| s3->c3 | s3 | c3 | rate 250 Mbit/s size 1200 bytes |
| s4->c4 | s4 | c4 | rate 10 Mbit/s size 1200 bytes |
| surge s1->c2 | s1 | c2 | rate 400 Mbit/s size 1200 bytes |
| c1->s1 | c1 | s1 | rate 2 Mbit/s size 100 bytes |
| c2->s2 | c2 | s2 | rate 2 Mbit/s size 100 bytes |
| c3->s3 | c3 | s3 | rate 2 Mbit/s size 100 bytes |
| c4->s4 | c4 | s4 | rate 2 Mbit/s size 100 bytes |

```
gns check examples/shared-bottleneck.toml
gns run examples/shared-bottleneck.toml --virtual
```

## mobile

A phone on a lossy LTE uplink talking to a server in a data centre.

```mermaid
flowchart LR
    phone(["phone<br/>10.10.0.2"]):::host
    server(["server<br/>10.20.0.2"]):::host
    tower_gw{{"tower-gw"}}:::router
    dc_edge{{"dc-edge"}}:::router
    phone -->|"10 Mbit/s · 20 ms ± 4 ms · bursty loss<br/>queue 100 ms"| tower_gw
    tower_gw -->|"30 Mbit/s · 20 ms ± 4 ms · loss 0.05%<br/>queue 200 ms"| phone
    tower_gw ===|"1 Gbit/s · 4 ms<br/>queue 10 ms"| dc_edge
    dc_edge ---|"10 Gbit/s · 25 µs"| server
    classDef host fill:#e8f1fb,stroke:#3b6ea5,color:#1b2b3a
    classDef router fill:#fdf3e1,stroke:#b07a1e,color:#3a2b10
```

Built-in traffic of this example:

| flow | from | to | settings |
|---|---|---|---|
| upload | phone | server | rate 8 Mbit/s size 1200 bytes |
| download | server | phone | rate 20 Mbit/s size 1200 bytes |

```
gns check examples/mobile.toml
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

| flow | from | to | settings |
|---|---|---|---|
| h-fra->h-nyc#0 | h-fra | h-nyc | rate 20 Mbit/s size 1200 bytes |
| h-fra->h-syd#1 | h-fra | h-syd | rate 20 Mbit/s size 1200 bytes |
| h-tyo->h-sao#2 | h-tyo | h-sao | rate 20 Mbit/s size 1200 bytes |
| h-syd->h-fra#3 | h-syd | h-fra | rate 20 Mbit/s size 1200 bytes |

```
gns check examples/world.toml
gns run examples/world.toml --virtual
```
