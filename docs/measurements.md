# Measurements

Date: 2026-12-14.
Machine: 13th Gen Intel(R) Core(TM) i9-13900, 24 cores, 32 logical CPUs.
Build: rustc 1.100.0 (stable), profile `bench-fast` (release with thin LTO
and one codegen unit).

The machine was shared: another workload used up to 16 logical CPUs during
these measurements, and the runs here used at most 12 threads. Nothing was
pinned to cores and the CPU frequency was not fixed. Every configuration was
run at least twice; tables give the range over the runs (`a-b`), or one
value where the runs agreed to the precision shown. Medians repeat within a
few percent; tails (p99.9, maximum) and receiver lateness do not, and are
given as ranges for that reason.

"Before" is commit `a7084de`, built with the same profile from a separate
copy of the tree (`git archive a7084de`), run in the same session. Its
defaults were 2 workers, links on worker `l % workers` and a 50 us spin;
the current defaults are an automatic worker count, placement by router
(design section 11) and no spin.

Build once:

```
cargo build --profile bench-fast -p gns-cli
```

## 1. Throughput ceiling

```
./target/bench-fast/gns bench throughput --hops 1,4 --sizes 64,1200 --workers 1,2,4 \
    --duration 1s --placement round-robin
./target/bench-fast/gns bench throughput --hops 1,4 --sizes 64,1200 --workers 0,1,2,4 \
    --duration 1s --placement auto
```

Each flow sends as fast as possible (`OverloadPolicy::Wait`, batches of 32
datagrams) from a host through a chain of `hops` links (with `hops - 1`
routers) to another host. Flows use independent chains; the number of flows
is `min(workers, 4)`, with one receiving thread per flow, so the thread
count is `workers + 2 * flows` (12 at most). Links have unlimited rate and
no delay, so the only limit is the simulator. Payload bytes are never copied
or read by the simulator, so a packet costs about the same whatever its
size. The table gives packets arriving at the destination hosts, in
millions per second (Mpps):

| hops | size | workers | before (round robin) | round robin | auto placement |
|-----:|-----:|--------:|---------------------:|------------:|---------------:|
| 1 | 64   | 1 | 7.89-7.96   | 7.30-7.32   | 6.71-7.14   |
| 1 | 64   | 2 | 12.48-14.49 | 12.32-12.60 | 12.75-12.90 |
| 1 | 64   | 4 | 22.98-23.01 | 20.67-22.33 | 20.31-22.50 |
| 1 | 1200 | 1 | 5.33-5.37   | 4.95-5.52   | 4.79-5.35   |
| 1 | 1200 | 2 | 9.79-9.95   | 9.00-10.09  | 9.76-10.05  |
| 1 | 1200 | 4 | 18.41-19.51 | 19.18-19.58 | 18.56-19.97 |
| 4 | 64   | 1 | 2.60-2.61   | 2.51-2.58   | 2.58        |
| 4 | 64   | 2 | 2.83-3.10   | 2.86-2.90   | 4.77-4.86   |
| 4 | 64   | 4 | 5.32-5.58   | 4.44-4.68   | 8.28-8.72   |
| 4 | 1200 | 1 | 2.44-2.54   | 2.39-2.61   | 2.37-2.54   |
| 4 | 1200 | 2 | 2.94-3.25   | 2.58-2.63   | 4.53-4.83   |
| 4 | 1200 | 4 | 5.20-5.44   | 4.44-4.58   | 7.56-7.95   |

The auto rows with 4 workers include the runs with `--workers 0`, which
chose 4 (one per independent chain). The runs in the table had no overload
drops. In other runs made while investigating the hand-off cost (below),
two of eight round-robin runs with 4 hops and 4 workers had some (5408 and
9024 packets: a worker-to-worker inbox filled up). The senders stop while
any inbox is more than a quarter full, but packets already inside the
network can converge on one inbox from several workers. At 4 hops and 1200 bytes the single receiving thread per flow does
not keep up (the excess is counted as `rx_buffer_full`); the network rate
is the one shown.

Reading:

* One worker forwards 5 to 7 million packets per second through one hop
  and about 2.5 million through four hops. 1 Gbit/s of 1200-byte datagrams
  is about 102 000 packets per second, so a single worker has a margin of
  about 25 (four hops) to 50 (one hop).
* With the placement by router, each chain stays on one worker: four-hop
  chains run 1.4 to 1.7 times faster than with the previous default, and
  throughput scales with workers as for one hop.
* Per packet, the single-worker path is 8 to 16 % slower than before for
  64-byte packets (decision horizon, queue disciplines, timeline and
  observation checks on every packet); for 1200-byte packets the difference
  is within the spread of the runs.
* Round-robin placement, where every hop is a hand-off between workers, is
  12 to 20 % slower than before at 4 workers and with 1200-byte packets at
  2 workers (about equal with 64-byte packets at 2 workers). The cause is the
  admission of each received batch in time order (design section 11):
  disabling the ordering restored the previous rates in a comparison run,
  sorting indices instead of packets recovered only part of the loss, and
  the order is kept because it makes admissions exact when batches from
  several producers interleave. Round robin is no longer the default.

## 2. Timing accuracy and CPU cost

```
./target/bench-fast/gns bench timing --loads idle,5pps,sparse,10mbit,1gbit \
    --spins 0,50us --modes adaptive,fixed --duration 1s
./target/bench-fast/gns bench timing --rate 1gbit --loads 1gbit --spins 0,50us \
    --modes adaptive --duration 1s
```

One link of 5 ms delay, one worker, one constant-rate flow of 1200-byte
payloads (1228-byte IP packets): `5pps` and `sparse` (50 packets per second)
are sparse traffic, `10mbit` is about 1000 packets per second, `1gbit` about
102 000. With `--rate 1gbit` the link itself is limited to 1 Gbit/s, so the
flow keeps the transmitter busy. Timer slack 1 ns, maximum nap 1 ms,
linger 1 s (the defaults).

* release error: worker release time minus modelled arrival time (the
  simulator's own error);
* receiver lateness: time the receiving thread read the datagram minus
  modelled arrival (adds delivery to the socket and the receiving thread's
  wake-up, which the simulator does not control);
* CPU: whole process (sender and receiver threads included) and the worker
  thread alone, in percent of one core.

All times in microseconds.

| load | spin | release error p50 / p99 / p99.9 | receiver lateness p50 / p99 | process CPU % | worker CPU % |
|------|-----:|---------------------------------|-----------------------------|--------------:|-------------:|
| idle | 0 | - | - | 0 | 0 |
| 5pps | 0 | 6.7-7.2 / 7.7-8.0 / - | 104-107 / 134-141 | 1 | 0 |
| 5pps | 50us | 0.2 / 0.2-2.0 / - | 101-105 / 113-134 | 1 | 0 |
| sparse | 0 | 6.8-6.9 / 7.9-9.3 / - | 110 / 131-143 | 1-2 | 0 |
| sparse | 50us | 0.2 / 0.2 / - | 99-104 / 123-125 | 1 | 0 |
| 10mbit | 0 | 2.5-6.4 / 4.5-11.8 / 5.5-14.7 | 6.7-17.7 / 52-78 | 3-5 | 0 |
| 10mbit | 50us | 0.1 / 0.1 / 0.2-0.3 | 4.2-4.4 / 5.8-39 | 7-8 | 0-1 |
| 1gbit | 0 | 1.6-3.2 / 2.0-5.2 / 3.7-817 | 3.6-6.4 / 4.9-13.7 | 136-147 | 23-30 |
| 1gbit | 50us | 0.1 / 0.1 / 0.2 | 2.0-2.6 / 2.7-4.1 | 209-211 | 96 |
| 1gbit, link at 1 Gbit/s | 0 | 1.1-2.0 / 2.3-3.1 / 3.4-9.6 | 3.3-5.1 / 5.6-9.1 | 138-166 | 23-51 |
| 1gbit, link at 1 Gbit/s | 50us | 0.1 / 0.1-0.2 / 0.9-2.0 | 2.0-2.6 / 3.2-6.8 | 209-213 | 96-97 |

Spin rows are with the adaptive budget; a fixed 50 us budget gave the same
release errors and the same worker CPU at 1 Gbit/s, and 5 % instead of
under 1 % of a core at 10 Mbit/s. Ranges cover two runs, five for the
1 Gbit/s rows. Two earlier runs (before a change to batch admission that
does not touch this single-worker path) released sparse traffic without
spin 2.5 to 4.5 us late at the median, so the median varies between runs by
more than the table shows.

Before, same commands without the options that did not exist (one link
without a rate limit; process CPU only):

| load | spin | release error p50 / p99 / p99.9 | receiver lateness p50 / p99 | process CPU % |
|------|-----:|---------------------------------|-----------------------------|--------------:|
| sparse | 0 | 61-107 / 119-137 / - | 160-217 / 189-335 | 0 |
| sparse | 50us (default) | 52-63 / 161-176 / - | 149-152 / 279-293 | 1 |
| 10mbit | 0 | 2.1-2.4 / 7.9-8.5 / 10.7-22.7 | 5.9-6.3 / 56-71 | 2-3 |
| 10mbit | 50us (default) | 0.1 / 0.1-0.3 / 0.6-2.4 | 2.9-3.9 / 36-72 | 11-12 |
| 1gbit | 0 | 1.6 / 3.4 / 5.4-13.9 | 3.5-3.7 / 6.3-8.1 | 136 |
| 1gbit | 50us (default) | 0.1 / 0.1-7.7 / 0.2-24.4 | 2.1-2.6 / 3.7-11.7 | 207-214 |

Reading:

* A link kept busy at 1 Gbit/s with 1200-byte datagrams costs the worker
  23 to 51 % of a core with the default (no spin), and releases packets 1
  to 3 us late at the median and 2 to 5 us at p99. A 50 us spin brings the
  release error to 0.1 us and costs a full core (96 to 97 %), which is what
  the previous default cost on any busy link.
* Sparse traffic is released 2.5 to 7 us late at the median, against 50
  to 110 us before: the workers now sleep in naps of at most 1 ms, which keep
  the processor out of deep idle states, instead of one long sleep. A spin
  budget brings sparse releases to 0.2 us, and the adaptive budget spins
  only as long as the observed wake-up delays need (under 2 % of a core at
  50 packets per second).
* An idle network costs nothing measurable: workers nap for 1 s after the
  last packet, then park until a packet arrives.
* Receiver lateness for sparse traffic stays at 60 to 140 us whatever the
  worker does: it is the receiving thread's own wake-up from sleep, which
  an application can only avoid by keeping its receiving thread awake.
* Single runs show occasional outliers in the tail (one run in five had a
  p99.9 of 817 us with no spin at 1 Gbit/s); the validity check of every
  `gns run` reports them.

## 3. Many flows through a shared link

```
./target/bench-fast/gns bench shared --flows 16,64,256 --total 1gbit --phase staggered \
    --workers 0,4 --duration 1s
./target/bench-fast/gns bench shared --flows 16,64,256 --total 1gbit --phase aligned \
    --workers 0,4 --duration 1s
```

`n` client hosts on one router, `n` server hosts on another, one shared link
of 18 ms between the routers (unlimited rates, so nothing queues), `n`
constant-rate flows of 1200-byte payloads from client `i` to server `i`
(2 `n` sockets), the aggregate 1 Gbit/s split evenly; 2 sending and 2
receiving threads. With `staggered` flow `i` starts `i / n` of a packet
interval after flow 0, so the aggregate is evenly spaced; with `aligned`
all flows send at the same instants, in bursts of `n` packets. Received
equals sent with no losses and no overload drops in every row.

Before: 4 workers, round robin (each flow crosses three directions on
three workers), 50 us spin. Now: automatic worker count (it chose 2: one
per router) or 4 workers, placement by router (each router's directions on
one worker, so the shared link is one hand-off), no spin. Release error is
merged over all directions; receiver lateness p50 is the median over flows,
p99 the worst flow's. Times in microseconds.

| phase | flows | configuration | late admissions % | release error p50 / p99 | receiver lateness p50 / worst p99 | process CPU % |
|-------|------:|---------------|------------------:|------------------------:|----------------------------------:|--------------:|
| staggered | 16  | before    | 0.03-0.04 | 0.1 / 0.2 | 2.7-2.9 / 4.1-4.8 | 597-599 |
| staggered | 16  | now, auto | 0.02-0.05 | 1.4-1.5 / 2.9-3.2 | 4.3-4.4 / 6.7-7.2 | 274-276 |
| staggered | 16  | now, 4    | 0-0.01    | 1.3-1.4 / 3.0-3.2 | 4.0-4.5 / 6.9-7.2 | 275-278 |
| staggered | 64  | before    | 0.03-0.07 | 0.1 / 0.2 | 2.7-3.1 / 5.8-5.9 | 609-611 |
| staggered | 64  | now, auto | 0.04-0.06 | 1.4 / 2.6-2.7 | 4.3-4.4 / 7.5-26 | 285-286 |
| staggered | 64  | now, 4    | 0.04-0.06 | 1.4-1.5 / 2.6-3.3 | 4.1-4.2 / 6.6-14 | 285-286 |
| staggered | 256 | before    | 0.04-0.11 | 0.2 / 0.4 | 4.0-4.4 / 81-108 | 654-655 |
| staggered | 256 | now, auto | 0-0.09    | 1.4-1.5 / 3.1-3.3 | 5.4-5.7 / 42-87 | 327-332 |
| staggered | 256 | now, 4    | 0-0.08    | 1.4-1.5 / 3.3-3.4 | 5.7-5.9 / 76-265 | 330-333 |
| aligned   | 16  | before    | 7.29-8.14 | 0.1 / 0.9 | 1.7-2.0 / 28-35 | 242-244 |
| aligned   | 16  | now, auto | 0.03      | 1.1-1.3 / 8.9-9.6 | 8.4-8.6 / 32-41 | 130-131 |
| aligned   | 16  | now, 4    | 0-0.02    | 1.1-1.2 / 8.4-8.7 | 7.1-7.7 / 24-31 | 123-124 |
| aligned   | 64  | before    | 11.77-11.95 | 0.5-0.8 / 11.4-13.0 | 6.6-8.2 / 91-92 | 120-137 |
| aligned   | 64  | now, auto | 0.06      | 1.3-1.7 / 23-26 | 18-25 / 138-190 | 101-117 |
| aligned   | 64  | now, 4    | 0.04-0.06 | 1.4-1.7 / 22-27 | 21-26 / 69-192 | 102-117 |
| aligned   | 256 | before    | 13.91-14.47 | 1.7 / 72-104 | 32-41 / 1724-3858 | 102-108 |
| aligned   | 256 | now, auto | 0-0.09    | 2.0-2.3 / 101-146 | 77-97 / 1823-7651 | 83-96 |
| aligned   | 256 | now, 4    | 0         | 2.1-2.2 / 86-111 | 73-86 / 2155-6210 | 91-96 |

(The aligned 256-flow row with automatic workers covers five runs. With
`aligned` each flow's packet count is rounded up, so up to `n` more packets
are sent than the nominal 101 792.)

Reading:

* Late admissions: before, 7 to 14 % of admissions were counted late with
  aligned traffic; now at most 0.1 %. Most of the difference is how
  lateness is judged (against the direction's last decision instead of its
  last poll, design section 5); the rest is the placement, which removes
  two of the three hand-offs of each path.
* The process uses half the CPU it used before for evenly spaced traffic
  and somewhat less for bursts, at the cost of releasing packets 1.4 us
  instead of 0.1 us late at the median; a 50 us spin restores the
  sub-microsecond release error.
* Bursts of simultaneous packets cost accuracy, before and now: the 256
  packets of an aligned burst all cross the shared direction, whose worker
  releases them one after another, so the last ones are released about
  100 us late (p99 86 to 146 us now, 72 to 104 us before). This is the
  per-packet processing time multiplied by the burst size; spreading the
  work over more workers does not help, because one direction is always
  served by one worker. The receiving threads, which serve 256 sockets
  each, add milliseconds for the worst flow. Real traffic is rarely this
  synchronised, but QUIC senders that pace poorly can produce bursts; the
  release-error histogram and the validity check show when this happens.

## 4. Virtual time versus real time

`gns validate` runs every example's flows in both drivers and compares
them; the checks, tolerances and results are in `docs/validation.md`. In
two full runs all 144 checks passed: per-flow losses were identical
(the same packets were lost), median latencies agreed within 0.13 ms,
aggregate queue drops on overloaded directions within 0.01 percentage
points, and every real-time run was valid.

## 5. What is measured and what is assumed

Measured here: forwarding rates of the real-time driver on this machine;
release error, receiver lateness and CPU use for the listed loads and
settings; late admissions and release error with many flows; agreement of
the two drivers on the example topologies.

Established by tests rather than measured: the exactness of the model in
virtual time (serialization, queue limits, queue disciplines, token bucket,
link state and timeline changes, delays, impairment rates and their
statistics, conservation, determinism).

Not measured: behaviour on other CPUs or operating systems, with more than
12 threads, on an idle or isolated machine, over runs longer than a few
seconds, at 10 Gbit/s aggregate in this revision, and with real QUIC
traffic (design section 19). The idle-state explanation for the
sparse-traffic numbers is inferred from the effect of the nap length, not
measured directly; the cause of the slower round-robin hand-offs was
located by disabling the ordering, not by profiling.
