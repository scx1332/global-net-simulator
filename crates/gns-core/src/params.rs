//! Parameters of a link direction, selection models, jitter, and partial
//! overrides used by profiles, the configuration file and the builder.

use crate::qdisc::QueueDiscipline;
use crate::units::{
    DurationValue, PercentValue, QueueLimit, QueueLimitValue, Rate, RateValue, SizeValue,
    format_duration, format_percent, format_size, parse_duration, parse_percent,
};
use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::Duration;

/// Jitter distribution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JitterDistribution {
    /// Uniform in `[-J, +J]`.
    #[default]
    Uniform,
    /// Normal with standard deviation `J`, clamped at `±3J`.
    Normal,
}

/// Jitter parameters (see design section 7).
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Jitter {
    /// Amplitude `J` in nanoseconds.
    pub amount: u64,
    /// Distribution of the offset.
    pub distribution: JitterDistribution,
    /// Correlation of successive samples, in `[0, 1)`.
    pub correlation: f64,
    /// If true, packets may be reordered by jitter (netem behaviour).
    pub reorders: bool,
}

/// Selection model: decides for each packet reaching a stage whether the
/// stage's effect (loss, duplication, corruption, reordering) applies.
#[derive(Clone, Debug, PartialEq, Default)]
pub enum Selector {
    /// Never.
    #[default]
    None,
    /// Independently with probability `p`.
    Bernoulli {
        /// Probability in `[0, 1]`.
        p: f64,
    },
    /// Two-state Markov chain (design section 6).
    GilbertElliott {
        /// Probability of moving Good -> Bad after a packet.
        p: f64,
        /// Probability of moving Bad -> Good after a packet.
        r: f64,
        /// Probability of the effect in Good.
        loss_good: f64,
        /// Probability of the effect in Bad.
        loss_bad: f64,
    },
    /// Packets number n, 2n, 3n, ... (numbered from 1).
    EveryNth {
        /// Period, at least 1.
        n: u64,
    },
    /// Exactly the listed packet numbers (from 1), sorted and unique.
    List {
        /// Packet numbers.
        packets: Vec<u64>,
    },
}

impl Selector {
    /// Bernoulli selection with probability `p`.
    pub fn bernoulli(p: f64) -> Selector {
        if p <= 0.0 {
            Selector::None
        } else {
            Selector::Bernoulli { p }
        }
    }

    /// The simple Gilbert model (no effect in Good, always in Bad).
    pub fn gilbert(p: f64, r: f64) -> Selector {
        Selector::GilbertElliott {
            p,
            r,
            loss_good: 0.0,
            loss_bad: 1.0,
        }
    }

    /// Explicit list of packet numbers (sorted and deduplicated here).
    pub fn list(mut packets: Vec<u64>) -> Selector {
        packets.sort_unstable();
        packets.dedup();
        Selector::List { packets }
    }

    /// True if the model never selects a packet.
    pub fn is_none(&self) -> bool {
        match self {
            Selector::None => true,
            Selector::Bernoulli { p } => *p <= 0.0,
            Selector::GilbertElliott {
                p,
                loss_good,
                loss_bad,
                ..
            } => *loss_good <= 0.0 && (*p <= 0.0 || *loss_bad <= 0.0),
            Selector::EveryNth { .. } => false,
            Selector::List { packets } => packets.is_empty(),
        }
    }

    /// Long-run fraction of packets selected (for documentation and tests).
    pub fn mean_rate(&self) -> f64 {
        match self {
            Selector::None => 0.0,
            Selector::Bernoulli { p } => *p,
            Selector::GilbertElliott {
                p,
                r,
                loss_good,
                loss_bad,
            } => {
                if p + r == 0.0 {
                    *loss_good
                } else {
                    loss_good * r / (p + r) + loss_bad * p / (p + r)
                }
            }
            Selector::EveryNth { n } => 1.0 / *n as f64,
            Selector::List { .. } => 0.0,
        }
    }

    fn validate(&self) -> Result<(), String> {
        let prob = |name: &str, v: f64| {
            if (0.0..=1.0).contains(&v) {
                Ok(())
            } else {
                Err(format!("{name} must be within 0%..100%"))
            }
        };
        match self {
            Selector::None => Ok(()),
            Selector::Bernoulli { p } => prob("p", *p),
            Selector::GilbertElliott {
                p,
                r,
                loss_good,
                loss_bad,
            } => {
                prob("p", *p)?;
                prob("r", *r)?;
                prob("loss_good", *loss_good)?;
                prob("loss_bad", *loss_bad)
            }
            Selector::EveryNth { n } => {
                if *n == 0 {
                    Err("n must be at least 1".into())
                } else {
                    Ok(())
                }
            }
            Selector::List { packets } => {
                if packets.contains(&0) {
                    Err("packet numbers start at 1".into())
                } else {
                    Ok(())
                }
            }
        }
    }
}

impl fmt::Display for Selector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Selector::None => f.write_str("none"),
            Selector::Bernoulli { p } => f.write_str(&format_percent(*p)),
            Selector::GilbertElliott {
                p,
                r,
                loss_good,
                loss_bad,
            } => write!(
                f,
                "gilbert-elliott(p={}, r={}, loss_good={}, loss_bad={})",
                format_percent(*p),
                format_percent(*r),
                format_percent(*loss_good),
                format_percent(*loss_bad)
            ),
            Selector::EveryNth { n } => write!(f, "every-nth({n})"),
            Selector::List { packets } => write!(f, "list{packets:?}"),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "model", rename_all = "kebab-case", deny_unknown_fields)]
enum SelectorTable {
    None,
    Bernoulli {
        p: PercentValue,
    },
    GilbertElliott {
        p: PercentValue,
        r: PercentValue,
        loss_good: Option<PercentValue>,
        loss_bad: Option<PercentValue>,
    },
    EveryNth {
        n: u64,
    },
    List {
        packets: Vec<u64>,
    },
}

impl<'de> Deserialize<'de> for Selector {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Selector;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a percentage such as \"1%\" or a table with a `model` key")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Selector, E> {
                parse_percent(v).map(Selector::bernoulli).map_err(E::custom)
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Selector, A::Error> {
                let t = SelectorTable::deserialize(de::value::MapAccessDeserializer::new(map))?;
                let s = match t {
                    SelectorTable::None => Selector::None,
                    SelectorTable::Bernoulli { p } => Selector::Bernoulli { p: p.0 },
                    SelectorTable::GilbertElliott {
                        p,
                        r,
                        loss_good,
                        loss_bad,
                    } => Selector::GilbertElliott {
                        p: p.0,
                        r: r.0,
                        loss_good: loss_good.map(|v| v.0).unwrap_or(0.0),
                        loss_bad: loss_bad.map(|v| v.0).unwrap_or(1.0),
                    },
                    SelectorTable::EveryNth { n } => Selector::EveryNth { n },
                    SelectorTable::List { packets } => Selector::list(packets),
                };
                s.validate().map_err(de::Error::custom)?;
                Ok(s)
            }
        }
        d.deserialize_any(V)
    }
}

/// Propagation delay specification: fixed, or derived from geography.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DelaySpec {
    /// Fixed delay in nanoseconds.
    Fixed(u64),
    /// Great-circle distance between the endpoints plus `extra` nanoseconds.
    Geo {
        /// Additional fixed delay.
        extra: u64,
    },
}

impl<'de> Deserialize<'de> for DelaySpec {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = DelaySpec;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a duration such as \"36ms\", or \"geo\" / \"geo+2ms\"")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<DelaySpec, E> {
                let t = v.trim();
                if t == "geo" {
                    return Ok(DelaySpec::Geo { extra: 0 });
                }
                if let Some(rest) = t.strip_prefix("geo+") {
                    return parse_duration(rest)
                        .map(|extra| DelaySpec::Geo { extra })
                        .map_err(E::custom);
                }
                parse_duration(t).map(DelaySpec::Fixed).map_err(E::custom)
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<DelaySpec, E> {
                if v == 0 {
                    Ok(DelaySpec::Fixed(0))
                } else {
                    Err(E::custom(format!(
                        "bare number {v} is ambiguous: write a duration such as \"36ms\""
                    )))
                }
            }
        }
        d.deserialize_any(V)
    }
}

/// Default MTU (bytes of IP packet).
pub const DEFAULT_MTU: u32 = 1500;
/// Largest MTU accepted (the largest IPv4 packet).
pub const MAX_MTU: u32 = 65_535;
/// Largest duration accepted for a delay, jitter amplitude, reorder
/// hold-back, time queue limit or CoDel parameter: one day. Bounding them
/// keeps every time computation of a run far from `u64` overflow.
pub const MAX_DURATION: u64 = 86_400 * 1_000_000_000;

/// Converts a `Duration` to nanoseconds, saturating at `u64::MAX` (values
/// that large are then rejected by validation).
pub fn duration_ns(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}
/// Default reorder hold-back.
pub const DEFAULT_REORDER_DELAY: u64 = 1_000_000;
/// Default safety bound of frame bytes in propagation per direction.
pub const DEFAULT_MAX_IN_FLIGHT: u64 = 256 << 20;

/// Resolved parameters of one link direction (design section 5).
#[derive(Clone, Debug, PartialEq)]
pub struct LinkParams {
    /// One-way propagation delay (ns).
    pub delay: u64,
    /// Jitter added to the delay.
    pub jitter: Jitter,
    /// Serialization rate of frames: the IP packet (payload, UDP and IP
    /// headers) plus `overhead`. With `overhead` 0 no link-layer framing is
    /// counted, so a 1 Gbit/s link carries 1 Gbit/s of IP packets, about
    /// 2.5 % more UDP payload (1200-byte datagrams, IPv4) than 1 Gbit/s
    /// Ethernet; set `overhead` to 38 to model Ethernet's line rate.
    pub rate: Rate,
    /// Link-layer bytes added to every IP packet for serialization, token
    /// bucket and byte-queue accounting (default 0; Ethernet: 38 =
    /// preamble 8, header 14, FCS 4, inter-frame gap 12). Not part of the
    /// MTU check.
    pub overhead: u32,
    /// Egress queue limit.
    pub queue: QueueLimit,
    /// Largest IP packet accepted.
    pub mtu: u32,
    /// Loss selection.
    pub loss: Selector,
    /// Duplication selection.
    pub duplicate: Selector,
    /// Corruption selection.
    pub corrupt: Selector,
    /// Reordering selection.
    pub reorder: Selector,
    /// Extra delay of reordered packets (ns).
    pub reorder_delay: u64,
    /// Safety bound of frame bytes in propagation.
    pub max_in_flight: u64,
    /// Routing cost; `None` means `1 + delay in microseconds`.
    pub cost: Option<u64>,
    /// Queue discipline of the egress queue.
    pub qdisc: QueueDiscipline,
    /// Token bucket depth in bytes (tbf's `burst`); 0 means no bucket: every
    /// frame is serialized at exactly `rate`.
    pub burst: u64,
}

impl Default for LinkParams {
    fn default() -> Self {
        LinkParams {
            delay: 0,
            jitter: Jitter::default(),
            rate: Rate::Unlimited,
            overhead: 0,
            queue: QueueLimit::default(),
            mtu: DEFAULT_MTU,
            loss: Selector::None,
            duplicate: Selector::None,
            corrupt: Selector::None,
            reorder: Selector::None,
            reorder_delay: DEFAULT_REORDER_DELAY,
            max_in_flight: DEFAULT_MAX_IN_FLIGHT,
            cost: None,
            qdisc: QueueDiscipline::DropTail,
            burst: 0,
        }
    }
}

impl LinkParams {
    /// Effective routing cost of this direction.
    pub fn routing_cost(&self) -> u64 {
        self.cost.unwrap_or(1 + self.delay / 1_000)
    }

    /// Lower bound of `delay + jitter` (clamped at 0).
    pub fn min_propagation(&self) -> u64 {
        let spread = match self.jitter.distribution {
            JitterDistribution::Uniform => self.jitter.amount,
            JitterDistribution::Normal => self.jitter.amount.saturating_mul(3),
        };
        self.delay.saturating_sub(spread)
    }

    /// Largest frame (an MTU-sized IP packet plus overhead).
    pub fn max_frame(&self) -> u64 {
        self.mtu as u64 + self.overhead as u64
    }

    /// Checks the internal consistency of the parameters.
    pub fn validate(&self) -> Result<(), String> {
        if !(0.0..1.0).contains(&self.jitter.correlation) {
            return Err("jitter_correlation must be below 100%".into());
        }
        if self.mtu < 68 {
            return Err(format!("mtu {} is below the IPv4 minimum of 68", self.mtu));
        }
        if self.mtu > MAX_MTU {
            return Err(format!("mtu {} exceeds {MAX_MTU}", self.mtu));
        }
        for (name, v) in [
            ("delay", self.delay),
            ("jitter", self.jitter.amount),
            ("reorder_delay", self.reorder_delay),
        ] {
            if v > MAX_DURATION {
                return Err(format!("{name} {} exceeds one day", format_duration(v)));
            }
        }
        if let QueueLimit::Time(t) = self.queue
            && t > MAX_DURATION
        {
            return Err(format!(
                "queue time limit {} exceeds one day",
                format_duration(t)
            ));
        }
        if self.burst > 0 {
            if self.rate == Rate::Unlimited {
                return Err("burst needs a finite rate".into());
            }
            if self.burst < self.max_frame() {
                return Err(format!(
                    "burst {} is smaller than one maximum-size frame ({} bytes: mtu + overhead)",
                    format_size(self.burst),
                    self.max_frame()
                ));
            }
        }
        self.qdisc.validate().map_err(|e| format!("qdisc: {e}"))?;
        for (name, s) in [
            ("loss", &self.loss),
            ("duplicate", &self.duplicate),
            ("corrupt", &self.corrupt),
            ("reorder", &self.reorder),
        ] {
            s.validate().map_err(|e| format!("{name}: {e}"))?;
        }
        Ok(())
    }

    /// One-line human summary.
    pub fn summary(&self) -> String {
        let mut parts = vec![format!("delay {}", format_duration(self.delay))];
        if self.jitter.amount > 0 {
            let mut j = format!(
                "jitter {} {:?}",
                format_duration(self.jitter.amount),
                self.jitter.distribution
            )
            .to_lowercase();
            if self.jitter.correlation > 0.0 {
                j.push_str(&format!(
                    " corr {}",
                    format_percent(self.jitter.correlation)
                ));
            }
            if self.jitter.reorders {
                j.push_str(" (reorders)");
            }
            parts.push(j);
        }
        parts.push(format!("rate {}", self.rate));
        if self.burst > 0 {
            parts.push(format!("burst {}", format_size(self.burst)));
        }
        if self.overhead > 0 {
            parts.push(format!("overhead {}B", self.overhead));
        }
        parts.push(format!("queue {}", self.queue));
        if self.qdisc != QueueDiscipline::DropTail {
            parts.push(format!("qdisc {}", self.qdisc));
        }
        parts.push(format!("mtu {}", self.mtu));
        for (name, s) in [
            ("loss", &self.loss),
            ("duplicate", &self.duplicate),
            ("corrupt", &self.corrupt),
            ("reorder", &self.reorder),
        ] {
            if !s.is_none() {
                parts.push(format!("{name} {s}"));
            }
        }
        if !self.reorder.is_none() {
            parts.push(format!(
                "reorder_delay {}",
                format_duration(self.reorder_delay)
            ));
        }
        if self.max_in_flight != DEFAULT_MAX_IN_FLIGHT {
            parts.push(format!("max_in_flight {}", format_size(self.max_in_flight)));
        }
        if let Some(c) = self.cost {
            parts.push(format!("cost {c}"));
        }
        parts.join(", ")
    }
}

/// Partial link parameters: every field optional. Used by `[defaults]`,
/// profiles, links and link directions in the configuration file, and by the
/// builder API. Later layers override earlier ones field by field.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkOverrides {
    /// See [`LinkParams::delay`]; may be geographic.
    pub delay: Option<DelaySpec>,
    /// Jitter amplitude.
    pub jitter: Option<DurationValue>,
    /// Jitter distribution.
    pub jitter_distribution: Option<JitterDistribution>,
    /// Jitter correlation.
    pub jitter_correlation: Option<PercentValue>,
    /// Whether jitter may reorder.
    pub jitter_reorders: Option<bool>,
    /// Serialization rate of frames (IP packet plus `overhead`; see
    /// [`LinkParams::rate`]).
    pub rate: Option<RateValue>,
    /// Link-layer bytes per frame (see [`LinkParams::overhead`]).
    pub overhead: Option<u32>,
    /// Queue limit.
    pub queue: Option<QueueLimitValue>,
    /// MTU.
    pub mtu: Option<u32>,
    /// Loss model.
    pub loss: Option<Selector>,
    /// Duplication model.
    pub duplicate: Option<Selector>,
    /// Corruption model.
    pub corrupt: Option<Selector>,
    /// Reordering model.
    pub reorder: Option<Selector>,
    /// Hold-back of reordered packets.
    pub reorder_delay: Option<DurationValue>,
    /// Safety bound of bytes in propagation.
    pub max_in_flight: Option<SizeValue>,
    /// Routing cost.
    pub cost: Option<u64>,
    /// Queue discipline.
    pub qdisc: Option<QueueDiscipline>,
    /// Token bucket depth.
    pub burst: Option<SizeValue>,
}

impl LinkOverrides {
    /// Copies every field that is set in `other` over `self`.
    pub fn merge(&mut self, other: &LinkOverrides) {
        macro_rules! take {
            ($($f:ident),*) => { $( if other.$f.is_some() { self.$f = other.$f.clone(); } )* };
        }
        take!(
            delay,
            jitter,
            jitter_distribution,
            jitter_correlation,
            jitter_reorders,
            rate,
            overhead,
            queue,
            mtu,
            loss,
            duplicate,
            corrupt,
            reorder,
            reorder_delay,
            max_in_flight,
            cost,
            qdisc,
            burst
        );
    }

    /// True if no field is set.
    pub fn is_empty(&self) -> bool {
        *self == LinkOverrides::default()
    }

    /// Applies the set fields to `p`. `geo_delay` resolves a geographic
    /// delay specification (distance-derived delay in ns) or reports why it
    /// cannot.
    pub fn apply_to(
        &self,
        p: &mut LinkParams,
        geo_delay: &dyn Fn() -> Result<u64, String>,
    ) -> Result<(), String> {
        if let Some(d) = self.delay {
            p.delay = match d {
                DelaySpec::Fixed(v) => v,
                DelaySpec::Geo { extra } => geo_delay()?.saturating_add(extra),
            };
        }
        if let Some(v) = self.jitter {
            p.jitter.amount = v.0;
        }
        if let Some(v) = self.jitter_distribution {
            p.jitter.distribution = v;
        }
        if let Some(v) = self.jitter_correlation {
            p.jitter.correlation = v.0;
        }
        if let Some(v) = self.jitter_reorders {
            p.jitter.reorders = v;
        }
        if let Some(v) = self.rate {
            p.rate = v.0;
        }
        if let Some(v) = self.overhead {
            p.overhead = v;
        }
        if let Some(v) = self.queue {
            p.queue = v.0;
        }
        if let Some(v) = self.mtu {
            p.mtu = v;
        }
        if let Some(v) = &self.loss {
            p.loss = v.clone();
        }
        if let Some(v) = &self.duplicate {
            p.duplicate = v.clone();
        }
        if let Some(v) = &self.corrupt {
            p.corrupt = v.clone();
        }
        if let Some(v) = &self.reorder {
            p.reorder = v.clone();
        }
        if let Some(v) = self.reorder_delay {
            p.reorder_delay = v.0;
        }
        if let Some(v) = self.max_in_flight {
            p.max_in_flight = v.0;
        }
        if let Some(v) = self.cost {
            p.cost = Some(v);
        }
        if let Some(v) = self.qdisc {
            p.qdisc = v;
        }
        if let Some(v) = self.burst {
            p.burst = v.0;
        }
        Ok(())
    }

    // Builder-style setters with typed values.

    /// Sets a fixed propagation delay.
    pub fn delay(mut self, d: Duration) -> Self {
        self.delay = Some(DelaySpec::Fixed(duration_ns(d)));
        self
    }
    /// Derives the delay from the endpoints' locations, plus `extra`.
    pub fn geo_delay(mut self, extra: Duration) -> Self {
        self.delay = Some(DelaySpec::Geo {
            extra: duration_ns(extra),
        });
        self
    }
    /// Sets the jitter amplitude.
    pub fn jitter(mut self, j: Duration) -> Self {
        self.jitter = Some(DurationValue(duration_ns(j)));
        self
    }
    /// Sets the jitter distribution.
    pub fn jitter_distribution(mut self, d: JitterDistribution) -> Self {
        self.jitter_distribution = Some(d);
        self
    }
    /// Sets the jitter correlation (`0.0..1.0`).
    pub fn jitter_correlation(mut self, c: f64) -> Self {
        self.jitter_correlation = Some(PercentValue(c));
        self
    }
    /// Allows or forbids reordering by jitter.
    pub fn jitter_reorders(mut self, r: bool) -> Self {
        self.jitter_reorders = Some(r);
        self
    }
    /// Sets the rate: serialization of IP packets plus `overhead` (see
    /// [`LinkParams::rate`]).
    pub fn rate(mut self, r: Rate) -> Self {
        self.rate = Some(RateValue(r));
        self
    }
    /// Sets the link-layer bytes counted per frame (38 for Ethernet; see
    /// [`LinkParams::overhead`]).
    pub fn overhead(mut self, bytes: u32) -> Self {
        self.overhead = Some(bytes);
        self
    }
    /// Sets the queue limit.
    pub fn queue(mut self, q: QueueLimit) -> Self {
        self.queue = Some(QueueLimitValue(q));
        self
    }
    /// Sets the MTU.
    pub fn mtu(mut self, mtu: u32) -> Self {
        self.mtu = Some(mtu);
        self
    }
    /// Sets the loss model.
    pub fn loss(mut self, s: Selector) -> Self {
        self.loss = Some(s);
        self
    }
    /// Sets the duplication model.
    pub fn duplicate(mut self, s: Selector) -> Self {
        self.duplicate = Some(s);
        self
    }
    /// Sets the corruption model.
    pub fn corrupt(mut self, s: Selector) -> Self {
        self.corrupt = Some(s);
        self
    }
    /// Sets the reordering model.
    pub fn reorder(mut self, s: Selector) -> Self {
        self.reorder = Some(s);
        self
    }
    /// Sets the reorder hold-back.
    pub fn reorder_delay(mut self, d: Duration) -> Self {
        self.reorder_delay = Some(DurationValue(duration_ns(d)));
        self
    }
    /// Sets the in-flight safety bound.
    pub fn max_in_flight(mut self, bytes: u64) -> Self {
        self.max_in_flight = Some(SizeValue(bytes));
        self
    }
    /// Sets the routing cost.
    pub fn cost(mut self, c: u64) -> Self {
        self.cost = Some(c);
        self
    }
    /// Sets the queue discipline.
    pub fn qdisc(mut self, q: QueueDiscipline) -> Self {
        self.qdisc = Some(q);
        self
    }
    /// Sets the token bucket depth in bytes (0: no bucket).
    pub fn burst(mut self, bytes: u64) -> Self {
        self.burst = Some(SizeValue(bytes));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct W {
        s: Selector,
    }

    fn sel(src: &str) -> Result<Selector, String> {
        toml::from_str::<W>(src)
            .map(|w| w.s)
            .map_err(|e| e.to_string())
    }

    #[test]
    fn selector_forms() {
        assert_eq!(sel(r#"s = "1%""#), Ok(Selector::Bernoulli { p: 0.01 }));
        assert_eq!(sel(r#"s = "0%""#), Ok(Selector::None));
        assert_eq!(
            sel(r#"s = { model = "every-nth", n = 5 }"#),
            Ok(Selector::EveryNth { n: 5 })
        );
        assert_eq!(
            sel(r#"s = { model = "list", packets = [5, 1, 5] }"#),
            Ok(Selector::List {
                packets: vec![1, 5]
            })
        );
        assert_eq!(
            sel(r#"s = { model = "gilbert-elliott", p = "1%", r = "25%" }"#),
            Ok(Selector::GilbertElliott {
                p: 0.01,
                r: 0.25,
                loss_good: 0.0,
                loss_bad: 1.0
            })
        );
        assert!(
            sel(r#"s = { model = "every-nth", n = 0 }"#)
                .unwrap_err()
                .contains("at least 1")
        );
        assert!(sel(r#"s = { model = "bernoulli", p = "1%", q = 1 }"#).is_err());
        assert!(sel(r#"s = { model = "pareto" }"#).is_err());
        assert!(sel(r#"s = 0.01"#).is_err());
    }

    #[test]
    fn gilbert_elliott_mean() {
        let s = Selector::gilbert(0.01, 0.25);
        let expected = 0.01 / 0.26;
        assert!((s.mean_rate() - expected).abs() < 1e-12);
    }

    #[test]
    fn overrides_merge_and_apply() {
        let mut base = LinkOverrides::default()
            .delay(Duration::from_millis(10))
            .rate(Rate::mbit(10));
        base.merge(&LinkOverrides::default().rate(Rate::mbit(20)));
        let mut p = LinkParams::default();
        base.apply_to(&mut p, &|| Err("no geo".into())).unwrap();
        assert_eq!(p.delay, 10_000_000);
        assert_eq!(p.rate, Rate::Bps(20_000_000));
        let g = LinkOverrides::default().geo_delay(Duration::from_millis(1));
        assert_eq!(g.apply_to(&mut p, &|| Ok(5)), Ok(()));
        assert_eq!(p.delay, 1_000_005);
        assert!(g.apply_to(&mut p, &|| Err("no location".into())).is_err());
    }
}
