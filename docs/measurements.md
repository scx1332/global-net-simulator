# Measurements

Date: 2026-12-14.
Machine: 13th Gen Intel(R) Core(TM) i9-13900, 24 cores, 32 logical CPUs.
Build: rustc 1.100.0 (stable), profile `bench-fast` (release with thin LTO
and one codegen unit).

Every number here is from a single short run (1 to 4 seconds) on a machine
that was not isolated for benchmarking: other processes could run, the CPU
frequency was not fixed, and nothing was pinned to cores. Medians repeat
within a few percent between runs; tails (p99.9, maximum) do not, and the
saturated timing rows below were repeated to show their spread. No run used
more than 16 threads.

Build once:

```
cargo build --profile bench-fast -p gns-cli
```

## 1. Throughput ceiling

```
./target/bench-fast/gns bench throughput --duration 1s
./target/bench-fast/gns bench throughput --duration 1s --placement per-flow
```

Each flow sends as fast as possible (`OverloadPolicy::Wait`, batches of 32
datagrams) from a host through a chain of `hops` links (with `hops - 1`
routers) to another host. Flows use independent chains; the number of flows
is `min(workers, 4)`, with one receiving thread per flow, so the thread count
is `workers + 2 * flows` (16 at most). Links have unlimited rate and no delay,
so the only limit is the simulator. Columns:

* net: packets arriving at the destination hosts per second (the simulator's
  forwarding rate);
* app: packets read by the receiving threads (lower when a single receiving
  thread could not keep up; the difference is counted as `rx_buffer_full`);
* Gbit/s counts IP packets (payload + 28 bytes);
* overload: simulator overload drops (0 in every run).

Payload bytes are never copied or read by the simulator: a packet costs the
same whatever its size, and Gbit/s grows with the packet size. The generator
writes each payload once and the receiver reads only the 24-byte header; an
application that copies payloads pays for that separately.

### Default placement (link `l` on worker `l % workers`)

In the chain topology this puts consecutive hops of a flow on different
workers, so every hop is a hand-off between threads: the worst case.

| hops | size | workers | flows | net Mpps | net Gbit/s | app Mpps | rx drops |
|-----:|-----:|--------:|------:|---------:|-----------:|---------:|---------:|
| 1 | 64   | 1 | 1 |  7.87 |   5.79 |  7.87 | 0 |
| 1 | 64   | 2 | 2 | 13.09 |   9.63 | 13.09 | 0 |
| 1 | 64   | 4 | 4 | 22.17 |  16.32 | 22.17 | 0 |
| 1 | 64   | 8 | 4 | 23.22 |  17.09 | 23.22 | 0 |
| 1 | 1200 | 1 | 1 |  5.52 |  54.20 |  5.52 | 0 |
| 1 | 1200 | 2 | 2 | 10.10 |  99.24 | 10.10 | 0 |
| 1 | 1200 | 4 | 4 | 19.80 | 194.49 | 19.80 | 0 |
| 1 | 1200 | 8 | 4 | 19.16 | 188.26 | 19.16 | 0 |
| 1 | 9000 | 1 | 1 |  2.91 | 209.79 |  2.91 | 0 |
| 1 | 9000 | 2 | 2 |  5.80 | 418.74 |  5.80 | 0 |
| 1 | 9000 | 4 | 4 | 12.38 | 894.36 | 12.38 | 0 |
| 1 | 9000 | 8 | 4 | 11.86 | 856.20 | 11.86 | 0 |
| 2 | 64   | 1 | 1 |  4.14 |   3.05 |  4.14 | 0 |
| 2 | 64   | 2 | 2 |  6.26 |   4.60 |  6.26 | 0 |
| 2 | 64   | 4 | 4 |  9.77 |   7.19 |  9.77 | 0 |
| 2 | 64   | 8 | 4 | 18.40 |  13.54 | 18.40 | 0 |
| 2 | 1200 | 1 | 1 |  4.47 |  43.92 |  4.47 | 0 |
| 2 | 1200 | 2 | 2 |  5.39 |  52.96 |  5.39 | 0 |
| 2 | 1200 | 4 | 4 |  8.29 |  81.43 |  8.29 | 0 |
| 2 | 1200 | 8 | 4 | 19.48 | 191.34 | 19.48 | 0 |
| 2 | 9000 | 1 | 1 |  2.87 | 207.37 |  2.87 | 0 |
| 2 | 9000 | 2 | 2 |  5.59 | 403.41 |  5.59 | 0 |
| 2 | 9000 | 4 | 4 | 11.16 | 806.04 | 11.16 | 0 |
| 2 | 9000 | 8 | 4 | 11.15 | 805.17 | 11.15 | 0 |
| 4 | 64   | 1 | 1 |  2.44 |   1.80 |  2.44 | 0 |
| 4 | 64   | 2 | 2 |  3.26 |   2.40 |  3.26 | 0 |
| 4 | 64   | 4 | 4 |  5.16 |   3.80 |  5.16 | 0 |
| 4 | 64   | 8 | 4 |  7.64 |   5.62 |  7.64 | 0 |
| 4 | 1200 | 1 | 1 |  2.54 |  24.92 |  2.18 | 356860 |
| 4 | 1200 | 2 | 2 |  3.04 |  29.81 |  2.99 | 45384 |
| 4 | 1200 | 4 | 4 |  5.24 |  51.48 |  5.24 | 0 |
| 4 | 1200 | 8 | 4 |  7.96 |  78.24 |  7.93 | 35908 |
| 4 | 9000 | 1 | 1 |  2.69 | 194.09 |  2.69 | 0 |
| 4 | 9000 | 2 | 2 |  4.11 | 296.69 |  4.11 | 0 |
| 4 | 9000 | 4 | 4 |  7.29 | 526.14 |  7.29 | 0 |
| 4 | 9000 | 8 | 4 |  9.27 | 669.25 |  9.27 | 0 |

### Per-flow placement (all links of flow `f` on worker `f % workers`)

No hand-offs between workers. With 8 workers and 4 flows, 4 workers are idle.

| hops | size | workers | flows | net Mpps | net Gbit/s | app Mpps | rx drops |
|-----:|-----:|--------:|------:|---------:|-----------:|---------:|---------:|
| 1 | 64   | 1 | 1 |  7.04 |   5.18 |  7.04 | 0 |
| 1 | 64   | 2 | 2 | 14.55 |  10.71 | 14.55 | 0 |
| 1 | 64   | 4 | 4 | 22.00 |  16.19 | 22.00 | 0 |
| 1 | 1200 | 1 | 1 |  4.93 |  48.46 |  4.93 | 0 |
| 1 | 1200 | 2 | 2 |  9.84 |  96.69 |  9.84 | 0 |
| 1 | 1200 | 4 | 4 | 20.18 | 198.25 | 20.18 | 0 |
| 1 | 9000 | 4 | 4 | 12.10 | 873.74 | 12.10 | 0 |
| 2 | 64   | 1 | 1 |  4.43 |   3.26 |  4.43 | 0 |
| 2 | 64   | 2 | 2 |  8.31 |   6.12 |  8.31 | 0 |
| 2 | 64   | 4 | 4 | 14.09 |  10.37 | 14.09 | 0 |
| 2 | 1200 | 1 | 1 |  4.17 |  40.97 |  3.79 | 380624 |
| 2 | 1200 | 2 | 2 |  8.47 |  83.17 |  8.10 | 362676 |
| 2 | 1200 | 4 | 4 | 18.77 | 184.41 | 18.72 | 54004 |
| 2 | 9000 | 4 | 4 | 11.93 | 861.82 | 11.93 | 0 |
| 4 | 64   | 1 | 1 |  2.59 |   1.90 |  2.59 | 0 |
| 4 | 64   | 2 | 2 |  4.68 |   3.44 |  4.68 | 0 |
| 4 | 64   | 4 | 4 |  8.01 |   5.89 |  8.01 | 0 |
| 4 | 1200 | 1 | 1 |  2.41 |  23.65 |  2.07 | 337540 |
| 4 | 1200 | 2 | 2 |  4.74 |  46.52 |  4.12 | 614468 |
| 4 | 1200 | 4 | 4 |  7.73 |  75.91 |  7.26 | 471300 |
| 4 | 9000 | 4 | 4 | 10.59 | 764.47 | 10.59 | 0 |

(Rows with 8 workers and the remaining 9000-byte rows are in the command
output and are within a few percent of the 4-worker rows or of the default
placement.)

Reading:

* One worker forwards 5 to 8 million packets per second through one hop and
  about 2.5 million through four hops. 1 Gbit/s of 1200-byte datagrams is
  about 102 000 packets per second, so a single worker has a margin of about
  25 (four hops) to 50 (one hop).
* Throughput scales with workers when flows are independent: 4 workers move
  about 20 million packets per second through one hop.
* Cross-worker hand-offs cost: at 2 and 4 hops with 2 to 4 workers, per-flow
  placement is 1.3 to 2.3 times faster than the default placement.
* At 9000 bytes the sending thread, which builds each payload, limits a flow
  to about 3 million packets per second.
* The `rx drops` are the single receiving thread per flow not keeping up
  (the generator's receive buffer is 64 MiB); the network delivered those
  packets.

## 2. Timing accuracy

```
./target/bench-fast/gns bench timing --loads 10mbit,1gbit,max --duration 1s
./target/bench-fast/gns bench timing --loads sparse --spins 0,50us,200us,500us,1ms \
    --slacks default,1ns --duration 4s
```

One link of 5 ms delay, one worker, one constant-rate flow of 1200-byte
payloads (1228-byte IP packets). `sparse` is 50 packets per second, 10 Mbit/s
is about 1000, 1 Gbit/s about 102 000, `max` as fast as one sender can send.
Timer slack `default` keeps the operating system's (50 us); `1ns` sets it for
the worker threads.

* release error: worker release time minus modelled arrival time (the
  simulator's own error);
* receiver lateness: time the receiving thread read the datagram minus
  modelled arrival (adds delivery to the socket and the receiving thread's
  wake-up, which the simulator does not control).

All values in microseconds.

| load | spin | slack | packets | release error p50 / p90 / p99 / p99.9 / max | receiver lateness p50 / p99 / max | CPU % |
|------|-----:|------:|--------:|----------------------------------------------|-----------------------------------|------:|
| sparse | 0     | default | 200 | 213.5 / 246.3 / 281.6 / 284.4 / 284.4 | 306.2 / 386.0 / 403.5 | 1 |
| sparse | 0     | 1ns     | 200 | 163.3 / 187.9 / 225.8 / 277.0 / 277.0 | 247.3 / 359.4 / 420.3 | 1 |
| sparse | 50us  | default | 200 | 164.4 / 200.2 / 224.8 / 236.0 / 236.0 | 287.7 / 365.6 / 408.5 | 1 |
| sparse | 50us  | 1ns     | 200 | 107.8 / 138.8 / 174.6 / 184.3 / 184.3 | 186.9 / 273.4 / 318.0 | 1 |
| sparse | 200us | default | 200 | 16.6 / 47.0 / 75.0 / 107.3 / 107.3 | 131.6 / 244.2 / 263.7 | 1 |
| sparse | 200us | 1ns     | 200 | 0.7 / 1.2 / 13.9 / 38.5 / 38.5 | 40.3 / 101.6 / 136.9 | 1 |
| sparse | 500us | default | 200 | 1.4 / 1.5 / 1.8 / 1.8 / 1.8 | 83.7 / 145.9 / 212.2 | 4 |
| sparse | 500us | 1ns     | 200 | 0.7 / 1.2 / 1.7 / 5.8 / 5.8 | 120.6 / 150.0 / 153.4 | 4 |
| sparse | 1ms   | default | 200 | 0.7 / 0.8 / 1.3 / 1.6 / 1.6 | 111.9 / 140.8 / 158.1 | 9 |
| sparse | 1ms   | 1ns     | 200 | 0.6 / 0.8 / 1.5 / 4.6 / 4.6 | 116.5 / 142.8 / 154.6 | 10 |
| 10mbit | 0     | default | 1018 | 54.7 / 54.9 / 60.0 / 116.0 / 309.9 | 64.6 / 154.1 / 322.1 | 4 |
| 10mbit | 0     | 1ns     | 1018 | 6.5 / 7.6 / 11.9 / 65.8 / 80.3 | 17.2 / 103.2 / 131.5 | 5 |
| 10mbit | 50us  | default | 1018 | 8.3 / 10.2 / 12.8 / 21.4 / 149.3 | 19.6 / 106.2 / 174.8 | 9 |
| 10mbit | 50us  | 1ns     | 1018 | 0.3 / 0.3 / 3.4 / 47.5 / 71.2 | 11.6 / 72.4 / 105.2 | 12 |
| 1gbit  | 0     | default | 101792 | 2.3 / 2.4 / 5.2 / 44.9 / 75.0 | 4.2 / 10.9 / 158.7 | 134 |
| 1gbit  | 0     | 1ns     | 101792 | 1.6 / 1.7 / 2.0 / 5.6 / 52.6 | 3.5 / 4.9 / 149.4 | 135 |
| 1gbit  | 50us  | default | 101792 | 0.1 / 0.1 / 0.1 / 0.3 / 240.5 | 2.6 / 3.4 / 248.2 | 214 |
| 1gbit  | 50us  | 1ns     | 101792 | 0.1 / 0.1 / 0.1 / 0.4 / 34.2 | 2.0 / 3.8 / 185.1 | 211 |
| max    | 0     | default | 5779168 | 3.0 / 6.2 / 17.1 / 85.8 / 263.5 | 8.6 / 49.3 / 468.5 | 245 |
| max    | 0     | 1ns     | 5892640 | 1.9 / 4.0 / 6.0 / 2252.8 / 2989.0 | 7.0 / 14.5 / 5478.8 | 250 |
| max    | 50us  | default | 5809152 | 0.4 / 1.8 / 5.3 / 1421.3 / 2005.2 | 5.3 / 42.6 / 3309.2 | 252 |
| max    | 50us  | 1ns     | 5843840 | 0.3 / 1.7 / 431.1 / 4472.8 / 6959.8 | 5.1 / 3153.9 / 10099.1 | 254 |

A repeat of the `max` rows gave release error p99.9 / max of 51.7 / 432.0,
5963.8 / 10660.4, 82.9 / 243.9 and 62.0 / 294.9 us in the same order: at
saturation (one worker handling 5.8 million packets per second) the tails
are not reproducible. A saturated worker is outside the intended operating
range; size the number of workers so that they are not.

Reading:

* Loaded (1 Gbit/s, 100 000 packets per second): with the default spin of
  50 us the simulator releases packets 0.1 us late at the median and at the
  99th percentile; the receiving application sees them 2 to 3 us late at
  the median and below 4 us at the 99th percentile. Without spin, timer
  slack dominates (2.3 us median with the default slack, 1.6 us with 1 ns).
* 10 Mbit/s (about 1 ms between packets): the worker sleeps between packets.
  Default spin and slack: 0.3 us median, 3.4 us p99. The receiving thread
  also sleeps and is 12 us late at the median, 72 us at p99.
* Sparse (20 ms between packets): the worker's wake-up from deep idle takes
  about 100 to 280 us, longer than a 50 us spin, so the default configuration
  releases sparse packets about 110 us late at the median. A spin budget of
  200 us with 1 ns slack brings the median to 0.7 us; 500 us or more brings
  p99 under 2 us, at the cost of spinning up to that long before every
  release (the whole process used 4 to 10 % of a core at 50 packets per
  second, more at higher sparse rates).
* Receiver lateness for sparse traffic stays at 40 to 300 us whatever the
  worker does: it is the receiving thread's own wake-up from sleep. Spin in
  the simulator cannot remove it; an application that needs better must keep
  its own receiving thread awake.

## 3. Many flows through a shared link

```
./target/bench-fast/gns bench shared
./target/bench-fast/gns bench shared --phase aligned
```

`n` client hosts on one router, `n` server hosts on another, one shared link
of 18 ms between the routers (unlimited rates, so nothing queues), `n`
constant-rate flows of 1200-byte payloads from client `i` to server `i`
(2 `n` sockets), the aggregate rate split evenly. 4 workers, 2 sending and 2
receiving threads (8 threads), default spin and timer slack, 1 s per row.
With `staggered` (the default) flow `i` starts `i / n` of a packet interval
after flow 0, so the aggregate is evenly spaced; with `aligned` all flows
send at the same instants, in bursts of `n` packets. Each flow crosses three
link directions, usually on three different workers.

Received equals sent and there were no losses and no overload drops in any
row. Times in microseconds; release error is merged over all directions;
receiver lateness p50 is the median over flows, p99 the worst flow's.

| phase | flows | sockets | aggregate | packets/s | late admissions | admission lag p50 / p99 | release error p50 / p99 / max | receiver lateness p50 / p99 | CPU % |
|-------|------:|--------:|----------:|----------:|----------------:|------------------------:|------------------------------:|----------------------------:|------:|
| staggered | 16  | 32  | 1 Gbit/s  | 101 792   | 0.04 % | 5.5 / 251.4 | 0.1 / 0.2 / 375.3 | 2.6 / 5.2 | 596 |
| staggered | 16  | 32  | 10 Gbit/s | 1 017 915 | 8.60 % | 0.4 / 5.3   | 0.2 / 0.8 / 329.5 | 2.0 / 71.9 | 698 |
| staggered | 64  | 128 | 1 Gbit/s  | 101 792   | 0.04 % | 2.7 / 206.3 | 0.1 / 0.2 / 271.1 | 2.6 / 4.7 | 606 |
| staggered | 64  | 128 | 10 Gbit/s | 1 017 915 | 16.93 % | 0.6 / 2.5  | 0.4 / 1.2 / 1048.6 | 1.6 / 66.3 | 745 |
| staggered | 256 | 512 | 1 Gbit/s  | 101 792   | 0.04 % | 2.6 / 73.0  | 0.2 / 0.4 / 309.6 | 3.9 / 38.3 | 649 |
| staggered | 256 | 512 | 10 Gbit/s | 1 017 915 | 19.28 % | 0.8 / 2.3  | 0.4 / 1.3 / 644.4 | 2.9 / 91.4 | 760 |
| aligned   | 16  | 32  | 1 Gbit/s  | 101 792   | 8.14 % | 0.1 / 2.1   | 0.1 / 0.8 / 443.8 | 1.6 / 7.5 | 241 |
| aligned   | 16  | 32  | 10 Gbit/s | 1 017 915 | 14.02 % | 0.3 / 2.2  | 0.2 / 1.1 / 478.0 | 1.6 / 14.5 | 642 |
| aligned   | 64  | 128 | 1 Gbit/s  | 101 792   | 12.75 % | 1.5 / 24.1 | 0.8 / 7.4 / 757.3 | 7.9 / 104.7 | 132 |
| aligned   | 64  | 128 | 10 Gbit/s | 1 017 915 | 13.53 % | 0.6 / 6.5  | 0.4 / 2.4 / 405.5 | 3.7 / 115.5 | 690 |
| aligned   | 256 | 512 | 1 Gbit/s  | 101 792   | 14.23 % | 8.6 / 136.7 | 2.0 / 89.3 / 3176.5 | 58.8 / 2629.6 | 94 |
| aligned   | 256 | 512 | 10 Gbit/s | 1 017 915 | 15.37 % | 1.0 / 9.1  | 0.4 / 3.5 / 448.9 | 12.5 / 192.0 | 614 |

(Packets per second is the offered aggregate; with `aligned` each flow's
packet count is rounded up, so up to `n` more packets are sent.)

Reading:

* Hundreds of sockets and flows through one shared direction are handled
  without loss at 1 and 10 Gbit/s of 1200-byte datagrams. With evenly spaced
  traffic the simulator's release error stays at or below 1.3 us at p99 in
  every row.
* At 10 Gbit/s about 10 to 20 % of admissions are late, but by little
  (p50 under 1 us, p99 2 to 5 us): packets wait in a hand-off between
  workers while the receiving direction's clock moves on. At 1 Gbit/s with
  evenly spaced traffic late admissions are rare (0.04 %) but their tail is
  longer (p99 70 to 250 us), consistent with occasional wake-up delays of
  a sleeping worker.
* Bursts of simultaneous packets cost accuracy: 256 packets arriving at the
  same instant are processed one after the other across three workers, and
  the last of them are released 90 to 130 us late at p99 (two runs); the
  receiving threads, which serve 128 sockets each, add more (worst flow p99
  2.0 to 2.6 ms).
  Real traffic is rarely this synchronised, but QUIC senders that pace
  poorly can produce bursts; the release-error histogram shows when this
  happens.
* Receiver lateness tails differ between repeated runs by a factor of 2 to 4
  (for example 9.7 and 38.3 us for the worst flow at 256 flows, 1 Gbit/s,
  staggered); medians repeat.

## 4. Virtual time versus real time

```
for ex in two-hosts transatlantic mobile world shared-bottleneck; do
    ./target/bench-fast/gns run examples/$ex.toml --virtual --json > $ex.virtual.json
    ./target/bench-fast/gns run examples/$ex.toml --workers 4 --json > $ex.real.json
done
```

Each example runs its flows for 2 s, once in virtual time and once in real
time with 4 workers and default settings; the tables compare the JSON
reports. Latency is the one-way latency seen by the receiving application:
in virtual time the modelled arrival minus the send time; in real time the
receiving thread's clock minus the send time. Means are exact (histogram
percentiles are only within 0.4 %, about 0.2 ms at 40 ms). All real-time runs
drained and had no overload drops.

| example | flow | received virtual / real | mean latency ms virtual / real | difference us | receiver lateness mean / p50 / p99 us |
|---------|------|-------------------------|--------------------------------|--------------:|---------------------------------------|
| two-hosts | client->server | 10180 / 10180 | 10.098 / 10.110 | 11.3 | 9.6 / 8.3 / 24.8 |
| two-hosts | server->client (IPv6) | 1690 / 1690 | 10.012 / 10.032 | 20.4 | 18.6 / 14.5 / 101.6 |
| transatlantic | reverse | 5483 / 5483 | 43.124 / 43.131 | 6.9 | 5.7 / 3.3 / 37.0 |
| mobile | upload | 1607 / 1607 | 26.947 / 26.997 | 50.4 | 48.4 / 11.7 / 140.8 |
| mobile | download | 4072 / 4072 | 27.737 / 27.809 | 72.0 | 70.1 / 76.5 / 162.3 |
| world | h-fra->h-nyc | 4072 / 4072 | 42.013 / 42.027 | 14.3 | 7.7 / 6.5 / 62.1 |
| world | h-fra->h-syd | 4072 / 4072 | 108.492 / 108.498 | 6.0 | 9.1 / 7.7 / 73.0 |
| world | h-tyo->h-sao | 4072 / 4072 | 131.405 / 131.419 | 14.6 | 10.1 / 8.5 / 73.5 |
| world | h-syd->h-fra | 4072 / 4072 | 108.482 / 108.498 | 16.2 | 10.6 / 8.7 / 76.5 |
| shared-bottleneck | c1->s1 | 3907 / 3907 | 18.077 / 18.081 | 3.8 | 3.3 / 2.8 / 3.9 |
| shared-bottleneck | c4->s4 (Wi-Fi) | 3876 / 3876 | 26.221 / 26.224 | 3.4 | 2.0 / 1.7 / 5.9 |

For flows that do not overflow a queue, received counts are identical
(including the 22 random losses of the mobile uplink and the 31 of the
Wi-Fi uplink: the loss stream decides the same packets), and the mean
latency in real time exceeds the virtual one by 3 to 72 us, which is the
measured receiver lateness. The higher values (mobile, two-hosts IPv6 flow)
are flows of 800 to 2000 packets per second, where the receiving thread
sleeps between datagrams.

Flows that share an overflowing drop-tail queue:

| example | link drops virtual | link drops real | flow | received virtual / real |
|---------|--------------------|-----------------|------|-------------------------|
| transatlantic | queue_full 657 | queue_full 658 | steady | 7487 / 8143 |
| | | | burst | 10180 / 9523 |
| shared-bottleneck | queue_full 4731, loss 63 | queue_full 4731, loss 64 | s1->c1 | 50009 / 50889 |
| | | | s2->c2 | 50896 / 50839 |
| | | | s3->c3 | 49122 / 49204 |
| | | | s4->c4 | 1709 / 1950 |
| | | | surge s1->c2 | 18584 / 17437 |

The number of tail drops at the bottleneck agrees to within one packet, but
which flow loses them differs. In virtual time constant-rate flows arrive in
exact lockstep and the drops fall on whichever flow's packet comes last in
each instant; in real time the send times differ by microseconds and the
drops are spread differently. This is the phase effect of drop-tail queues
(design section 18), not a simulator error: per-flow loss at a shared
drop-tail queue under perfectly periodic traffic is not a robust quantity.

Real-time error sources in these runs:

| example | release error mean (us) | worst direction release error p99 (us) | late admissions | admission lag mean / max (us) |
|---------|------------------------:|---------------------------------------:|----------------:|------------------------------:|
| two-hosts | 0.36 | 4.3 | 0 of 11870 | - |
| transatlantic | 0.15 | 0.9 | 38 of 94570 (0.04 %) | 4.6 / 52.9 |
| mobile | 0.61 | 46.2 | 17 of 17059 (0.10 %) | 30.9 / 80.9 |
| world | 0.34 | 2.1 | 477 of 65152 (0.73 %) | 1.2 / 113.0 |
| shared-bottleneck | 0.14 | 1.2 | 8021 of 567340 (1.41 %) | 1.1 / 274.1 |

## 5. What is measured and what is assumed

Measured here: forwarding rates of the real-time driver on this machine;
release error, admission lag and receiver lateness for the listed loads,
flow counts and settings; agreement of flow counts and mean latencies between
the two drivers for the examples.

Established by tests rather than measured: the exactness of the model in
virtual time (serialization, queue limits, delays, impairment rates and
their statistics, conservation, determinism).

Not measured: behaviour on other CPUs or operating systems, with more than
16 threads, with CPU isolation or fixed frequency, over runs longer than a
few seconds, and with real QUIC traffic (design section 19). The idle-state
explanation for the sparse-traffic numbers is inferred from their size and
from the effect of the spin budget, not measured directly.
