# Validation

`gns validate` compares the simulator with results that do not come from
the simulator itself: closed-form queueing and loss formulas, the
definitions of the jitter distributions, and (for the real-time driver) the
virtual-time driver. It prints one line per check with the expected value,
the measured value and the tolerance, and exits with an error if any check
fails.

```
cargo build --release -p gns-cli
./target/release/gns validate            # every check, about 40 s
./target/release/gns validate --quick    # smaller samples, two examples, about 2 s
./target/release/gns validate --no-real-time --json
```

Run it on a release build. The real-time checks need the machine to keep
up: on a heavily loaded machine they can fail through the validity check
(late releases), which is the intended outcome, since such a run is not a
valid model run either.

The exact behaviour of each pipeline stage (serialization, queue limits,
CoDel's drop schedule, FQ-CoDel's scheduling, the token bucket, link state,
timeline changes, conservation) is fixed by the tests in
`crates/gns-core/tests` with hand-computed expected times; the checks here
are statistical and end to end.

## Checks against closed forms

Tolerances are four standard errors unless stated otherwise: a correct
model fails such a check with probability below 1e-4. The random streams
are seeded, so these checks give the same numbers on every run of a build.

### Queueing delay: M/D/1 and M/G/1

One link direction at 100 Mbit/s with an unlimited queue, fed by a Poisson
flow (`arrivals = "poisson"`) with load `rho` of 0.5 and 0.8 (by the nominal
528-byte IP packet). Payloads are fixed at 500 bytes (M/D/1) or
shifted-exponential with mean 500 bytes (`sizes = "exponential"`: M/G/1
with service times close to exponential). The waiting time of each packet
is its modelled delay minus its own serialization time. 1 000 000 packets
(100 000 with `--quick`); the first 1 % are discarded because the queue
starts empty.

Expected: the Pollaczek-Khinchine mean waiting time

```
W = lambda * E[S^2] / (2 * (1 - lambda * E[S]))
```

with `lambda` the configured arrival rate and `E[S]`, `E[S^2]` the sample
moments of the service times actually drawn (so the check does not depend
on how closely the size distribution matches the exponential).

Tolerance: four standard errors of the mean, estimated by batch means (20
batches), because successive waiting times are strongly correlated.

### Loss models

* Gilbert model (`p` 1 %, `r` 25 %, loss only in Bad), 2 000 000 packets
  (200 000 quick):
  * loss rate `p / (p + r)` = 3.846 %; the standard error includes the
    Markov factor `(1 + l) / (1 - l)` with `l = 1 - p - r`, the lag
    correlation of the state chain;
  * mean burst length `1 / r` = 4 packets (bursts are geometric, standard
    deviation `sqrt(1 - r) / r`);
  * mean gap length `1 / p` = 100 packets (standard deviation
    `sqrt(1 - p) / p`).
* Gilbert-Elliott model (`p` 2 %, `r` 20 %, loss 1 % in Good and 50 % in
  Bad): loss rate `(1 - pi_B) * 0.01 + pi_B * 0.5` with `pi_B = p / (p + r)`,
  5.455 %; standard error with the Markov factor of the state chain (an
  upper bound).
* Bernoulli loss of 3 % through a link direction, 2 000 000 packets: the
  `loss` drop count against `n * 0.03`, binomial standard error.

### Jitter

* Uniform and normal jitter of 1 ms on a 10 ms delay, through a link
  direction with `jitter_reorders = true` (so that the FIFO rule does not
  reshape the distribution), packets 100 us apart, 400 000 packets (50 000
  quick). The Kolmogorov-Smirnov distance between the measured
  `(delay - 10 ms) / 1 ms` and the defined distribution (uniform on
  [-1, 1]; standard normal clamped at +-3) must be below the critical value
  at the 0.1 % level, `sqrt(-ln(0.0005) / 2) / sqrt(n)`.
* Correlated normal jitter (correlation 0.6): the lag-1 autocorrelation of
  the samples must be within `4 * (1 - rho^2) / sqrt(n) + 0.005` of 0.6
  (the sampling error of the estimate, plus an allowance for the clamping
  at 3 standard deviations, which lowers the correlation by about 0.2 %).

## Real time against virtual time

For every example topology in `examples/` (only `two-hosts` and `outage`
with `--quick`), the constant-rate flows are run for 2 s (0.6 s quick) in
virtual time and in real time with the default `RtConfig`, at the
configured rates and at half of them (configured rates only with
`--quick`). Real-time flows start at 100 ms of network time and the
virtual-time flows are shifted by the same amount, so that timeline events
fall at the same point of the traffic. The checks per run:

| check | expected | tolerance |
|-------|----------|-----------|
| conservation | `offered + duplicated = delivered + dropped + queued + in flight` on every direction, in both runs | exact |
| real-time run valid | the validity check of design section 13 with default thresholds | none |
| queue drops on an overloaded direction | the virtual run's queue and AQM drops as a fraction of offered packets | 1 percentage point |
| delivered on an overloaded direction | the virtual run's delivered bits | 1 % + 0.1 Mbit |
| loss of each flow that crosses no overloaded direction | the virtual run's loss ratio | `4 * sqrt(p (1 - p) / n) + 3 / n + 0.2` percentage points |
| median latency of each such flow | the virtual run's median one-way latency | 0.2 ms + 2 % |

A direction is overloaded when a queue dropped packets there in either run.
Flows that cross one are compared in aggregate, per direction, because of
the phase effect of drop-tail queues: when constant-rate flows arrive in
lockstep at a full queue, which flow loses a packet depends on arrival
times to within one transmission time. Virtual time holds that phase
exactly; real-time senders cannot, so per-flow loss differs (by tens of
percent of the drops in `shared-bottleneck`) while the totals agree.

The loss tolerance has two terms besides the binomial one: random losses
are the same packets in both runs only while every direction sees its
packets in the same order, and a few packets sent within microseconds of a
timeline change can fall on either side of it in real time. The latency
tolerance covers the receiving thread's wake-up, which the real-time
latency includes (tens of microseconds, rarely more than a millisecond),
and the histogram resolution (0.4 %).

## Results

Two full runs on the machine of `docs/measurements.md` (release build,
shared with another workload): 144 checks each, none failed, 40.6 and
40.7 s. `--quick`: 24 checks, none failed, 1.6 s.

The closed-form checks use seeded streams and gave identical numbers in
both runs:

| check | expected | measured | tolerance |
|-------|---------:|---------:|----------:|
| M/D/1 mean wait, rho 0.5 | 21.12 us | 21.20 us | 0.22 us |
| M/D/1 mean wait, rho 0.8 | 84.48 us | 84.83 us | 2.50 us |
| M/G/1 (shifted exponential sizes) mean wait, rho 0.5 | 38.17 us | 38.23 us | 0.73 us |
| M/G/1 (shifted exponential sizes) mean wait, rho 0.8 | 153.2 us | 154.0 us | 6.1 us |
| Gilbert loss rate (p 1 %, r 25 %) | 3.846 % | 3.810 % | 0.141 % |
| Gilbert mean burst length | 4.000 | 3.984 | 0.100 |
| Gilbert mean gap length | 100.0 | 100.6 | 2.9 |
| Gilbert-Elliott loss rate (p 2 %, r 20 %, 1 % / 50 %) | 5.455 % | 5.418 % | 0.183 % |
| Bernoulli 3 % through a link | 3.000 % | 3.013 % | 0.048 % |
| uniform jitter, KS distance | 0 | 0.00139 | < 0.00308 |
| normal jitter, KS distance | 0 | 0.00135 | < 0.00308 |
| jitter correlation 0.6, lag-1 autocorrelation | 0.6000 | 0.5996 | 0.0090 |

Real time against virtual time, per run (9 examples, each at two rates):

| check | count | largest deviation, as a fraction of the tolerance (both runs) |
|-------|------:|------------------------------------------|
| conservation | 18 | exact in every run |
| real-time run valid | 18 | all valid |
| queue drops on an overloaded direction | 4 | 0.01 (`transatlantic`, r-lon->r-nyc: 3.585 % virtual, 3.591 % real time) |
| delivered on an overloaded direction | 4 | equal to the four digits printed |
| loss per flow | 44 | equal to the four digits printed: the same packets were lost |
| median latency per flow | 44 | 0.32 (`fq-codel` at half rate, voice: 10.13 ms virtual, 10.26 ms real time) |

The largest latency difference is a flow that shares an FQ-CoDel queue
with a bulk flow: a voice packet waits for the bulk packet being
transmitted (up to 98 us at 100 Mbit/s), and how long depends on the
relative phase of the two flows, which real time does not hold exactly.
For the other flows the real-time median exceeds the virtual one by the
receiving thread's wake-up, tens of microseconds.

## What this does not validate

* Congestion control: no check runs a responsive sender (QUIC, TCP) over
  the simulator; CoDel and FQ-CoDel are checked against their
  specifications by the tests, not against measured behaviour of real
  queues.
* Real-time accuracy on other machines and under other loads: the
  real-time checks pass or fail on the machine they run on.
* The built-in profiles: their values are documented with their sources in
  `docs/profiles.md`, not measured.
