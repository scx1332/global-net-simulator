//! Scheduled changes of link directions (design section 5, timeline).
//!
//! A timeline is a list of events given in the configuration (`[[event]]`)
//! or the builder ([`TopologyBuilder::event`]). Building the topology
//! expands every event into primitive [`Change`]s (parameter overrides,
//! down, up) at exact times, sorted by time; both drivers apply the same
//! changes with [`LinkDirection::set_params`] and
//! [`LinkDirection::set_up`].
//!
//! [`TopologyBuilder::event`]: crate::TopologyBuilder::event
//! [`LinkDirection::set_params`]: crate::LinkDirection::set_params
//! [`LinkDirection::set_up`]: crate::LinkDirection::set_up

use crate::params::{DelaySpec, LinkOverrides, LinkParams, MAX_DURATION, Selector};
use crate::topology::DirId;
use crate::units::{
    DurationValue, PercentValue, QueueLimit, QueueLimitValue, Rate, RateValue, format_duration,
};
use std::fmt;

/// What an event applies to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// Both directions of a link, by link name (`"a--b"`).
    Link(String),
    /// One direction: `"from->to"` or `"<link>:a->b"`.
    Direction(String),
}

/// Start and end values of the parameters a ramp changes. Every parameter
/// given changes linearly from the first value to the second.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ramp {
    /// Propagation delay (ns).
    pub delay: Option<(u64, u64)>,
    /// Jitter amplitude (ns).
    pub jitter: Option<(u64, u64)>,
    /// Rate (bit/s, both finite).
    pub rate: Option<(u64, u64)>,
    /// Bernoulli loss probability.
    pub loss: Option<(f64, f64)>,
    /// Queue limit (both of the same kind).
    pub queue: Option<(QueueLimit, QueueLimit)>,
}

impl Ramp {
    fn is_empty(&self) -> bool {
        *self == Ramp::default()
    }

    /// Overrides for step `k` of `steps`.
    fn at_step(&self, k: u64, steps: u64) -> LinkOverrides {
        let lerp = |a: u64, b: u64| -> u64 {
            let (a, b) = (a as i128, b as i128);
            let v = a + ((b - a) * k as i128 * 2 + steps as i128).div_euclid(2 * steps as i128);
            v as u64
        };
        let mut o = LinkOverrides::default();
        if let Some((a, b)) = self.delay {
            o.delay = Some(DelaySpec::Fixed(lerp(a, b)));
        }
        if let Some((a, b)) = self.jitter {
            o.jitter = Some(DurationValue(lerp(a, b)));
        }
        if let Some((a, b)) = self.rate {
            o.rate = Some(RateValue(Rate::bps(lerp(a, b).max(1))));
        }
        if let Some((a, b)) = self.loss {
            let p = a + (b - a) * k as f64 / steps as f64;
            o.loss = Some(Selector::bernoulli(p));
        }
        if let Some((a, b)) = self.queue {
            let q = match (a, b) {
                (QueueLimit::Packets(x), QueueLimit::Packets(y)) => QueueLimit::Packets(lerp(x, y)),
                (QueueLimit::Bytes(x), QueueLimit::Bytes(y)) => QueueLimit::Bytes(lerp(x, y)),
                (QueueLimit::Time(x), QueueLimit::Time(y)) => QueueLimit::Time(lerp(x, y)),
                _ => unreachable!("validated"),
            };
            o.queue = Some(QueueLimitValue(q));
        }
        o
    }

    fn validate(&self) -> Result<(), String> {
        if self.is_empty() {
            return Err("a ramp needs at least one parameter".into());
        }
        if let Some((a, b)) = self.loss
            && !((0.0..=1.0).contains(&a) && (0.0..=1.0).contains(&b))
        {
            return Err("ramp loss must be within 0%..100%".into());
        }
        if let Some((a, b)) = self.rate
            && (a == 0 || b == 0)
        {
            return Err("ramp rates must be finite and non-zero".into());
        }
        if let Some((a, b)) = self.queue
            && std::mem::discriminant(&a) != std::mem::discriminant(&b)
        {
            return Err("ramp queue limits must have the same unit".into());
        }
        for v in [self.delay, self.jitter].into_iter().flatten() {
            if v.0 > MAX_DURATION || v.1 > MAX_DURATION {
                return Err("ramp durations must be at most one day".into());
            }
        }
        Ok(())
    }
}

/// What an event does.
// Events are few and built once, from the configuration: the size of the
// `Set` variant does not matter and boxing it would only complicate
// construction.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum EventAction {
    /// Applies parameter overrides on top of the parameters in force.
    Set(LinkOverrides),
    /// Takes the target down, for `duration` if given (then up again).
    Down {
        /// How long the target stays down; `None`: until an `Up` event.
        duration: Option<u64>,
    },
    /// Brings the target up.
    Up,
    /// Changes parameters linearly in `steps` equal steps over `duration`:
    /// step `k` (0..=steps) at `at + k * duration / steps`.
    Ramp {
        /// Start and end values.
        ramp: Ramp,
        /// Length of the ramp (ns).
        duration: u64,
        /// Number of steps (at least 1).
        steps: u32,
    },
}

/// A scheduled event.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    /// Time of the (first) occurrence, ns from the start.
    pub at: u64,
    /// Target link or direction.
    pub target: Target,
    /// Action.
    pub action: EventAction,
    /// Number of occurrences (at least 1).
    pub repeat: u32,
    /// Period between occurrences (ns); required when `repeat > 1`.
    pub every: u64,
}

impl Event {
    /// A single occurrence of `action` at `at` on `target`.
    pub fn new(at: u64, target: Target, action: EventAction) -> Event {
        Event {
            at,
            target,
            action,
            repeat: 1,
            every: 0,
        }
    }

    /// Repeats the event `count` times, `every` ns apart.
    pub fn repeat(mut self, count: u32, every: u64) -> Event {
        self.repeat = count;
        self.every = every;
        self
    }
}

/// A primitive change of one direction.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Overrides applied on top of the parameters in force.
    Set(Box<LinkOverrides>),
    /// Direction goes down.
    Down,
    /// Direction comes up.
    Up,
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Action::Down => f.write_str("down"),
            Action::Up => f.write_str("up"),
            Action::Set(o) => {
                let mut p = LinkParams::default();
                // Display only the fields that are set.
                let _ = o.apply_to(&mut p, &|| Err(String::new()));
                let mut parts = Vec::new();
                if o.delay.is_some() {
                    parts.push(format!("delay {}", format_duration(p.delay)));
                }
                if o.jitter.is_some() {
                    parts.push(format!("jitter {}", format_duration(p.jitter.amount)));
                }
                if o.rate.is_some() {
                    parts.push(format!("rate {}", p.rate));
                }
                if o.queue.is_some() {
                    parts.push(format!("queue {}", p.queue));
                }
                if o.loss.is_some() {
                    parts.push(format!("loss {}", p.loss));
                }
                if parts.is_empty() {
                    parts.push("set parameters".into());
                } else if parts.len() < count_set(o) {
                    parts.push("...".into());
                }
                f.write_str(&parts.join(", "))
            }
        }
    }
}

fn count_set(o: &LinkOverrides) -> usize {
    let mut n = 0;
    macro_rules! c { ($($f:ident),*) => { $( if o.$f.is_some() { n += 1; } )* }; }
    c!(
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
    n
}

/// A change at a time.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    /// Model time (ns).
    pub time: u64,
    /// Direction.
    pub dir: DirId,
    /// What happens.
    pub action: Action,
}

/// Every change of a run, sorted by time (ties: in declaration order, and
/// for one event in step order).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Timeline {
    changes: Vec<Change>,
    events: Vec<(Vec<DirId>, Event)>,
}

impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "at {}: ", format_duration(self.at))?;
        match &self.action {
            EventAction::Set(o) => write!(f, "set {}", Action::Set(Box::new(o.clone())))?,
            EventAction::Down { duration: None } => f.write_str("down")?,
            EventAction::Down { duration: Some(d) } => {
                write!(f, "down for {}", format_duration(*d))?
            }
            EventAction::Up => f.write_str("up")?,
            EventAction::Ramp {
                ramp,
                duration,
                steps,
            } => {
                let mut parts = Vec::new();
                if let Some((a, b)) = ramp.delay {
                    parts.push(format!(
                        "delay {} to {}",
                        format_duration(a),
                        format_duration(b)
                    ));
                }
                if let Some((a, b)) = ramp.jitter {
                    parts.push(format!(
                        "jitter {} to {}",
                        format_duration(a),
                        format_duration(b)
                    ));
                }
                if let Some((a, b)) = ramp.rate {
                    parts.push(format!("rate {} to {}", Rate::bps(a), Rate::bps(b)));
                }
                if let Some((a, b)) = ramp.loss {
                    parts.push(format!("loss {:.3}% to {:.3}%", a * 100.0, b * 100.0));
                }
                if let Some((a, b)) = ramp.queue {
                    parts.push(format!("queue {a} to {b}"));
                }
                write!(
                    f,
                    "ramp {} over {} in {steps} steps",
                    parts.join(", "),
                    format_duration(*duration)
                )?;
            }
        }
        if self.repeat > 1 {
            write!(
                f,
                ", {} times every {}",
                self.repeat,
                format_duration(self.every)
            )?;
        }
        Ok(())
    }
}

impl Timeline {
    /// The events the changes were expanded from, with their directions,
    /// in declaration order.
    pub fn events(&self) -> &[(Vec<DirId>, Event)] {
        &self.events
    }

    /// True if some event changes direction `d`.
    pub fn touches(&self, d: DirId) -> bool {
        self.events.iter().any(|(dirs, _)| dirs.contains(&d))
    }

    /// All changes in the order they are applied.
    pub fn changes(&self) -> &[Change] {
        &self.changes
    }

    /// True if nothing is scheduled.
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// Changes of the given directions only, in order.
    pub fn filter(&self, keep: impl Fn(DirId) -> bool) -> Vec<Change> {
        self.changes
            .iter()
            .filter(|c| keep(c.dir))
            .cloned()
            .collect()
    }

    /// Expands `events` (already resolved to direction lists) into changes.
    /// `base` gives the configured parameters of each direction, used to
    /// check that every resulting parameter set is valid.
    pub(crate) fn build(
        events: &[(Vec<DirId>, Event)],
        base: &dyn Fn(DirId) -> LinkParams,
        geo: &dyn Fn(DirId) -> Result<u64, String>,
    ) -> Result<Timeline, (usize, String)> {
        let mut keyed: Vec<(u64, usize, u64, Change)> = Vec::new();
        for (i, (dirs, ev)) in events.iter().enumerate() {
            let err = |m: String| (i, m);
            if ev.repeat == 0 {
                return Err(err("repeat must be at least 1".into()));
            }
            let span = match &ev.action {
                EventAction::Down { duration } => duration.unwrap_or(0),
                EventAction::Ramp { duration, .. } => *duration,
                _ => 0,
            };
            if ev.repeat > 1 {
                if ev.every == 0 {
                    return Err(err("repeat needs `every`".into()));
                }
                if ev.every <= span {
                    return Err(err(format!(
                        "every ({}) must be longer than the event ({})",
                        format_duration(ev.every),
                        format_duration(span)
                    )));
                }
            }
            let last = (ev.repeat as u128 - 1) * ev.every as u128 + ev.at as u128 + span as u128;
            if last > u64::MAX as u128 / 2 {
                return Err(err("the event ends too late".into()));
            }
            let mut steps: Vec<(u64, Action)> = Vec::new();
            match &ev.action {
                EventAction::Set(o) => {
                    if o.is_empty() {
                        return Err(err("`set` changes nothing".into()));
                    }
                    steps.push((0, Action::Set(Box::new(o.clone()))));
                }
                EventAction::Down { duration } => {
                    steps.push((0, Action::Down));
                    if let Some(d) = duration {
                        if *d == 0 {
                            return Err(err("down duration must be positive".into()));
                        }
                        steps.push((*d, Action::Up));
                    }
                }
                EventAction::Up => steps.push((0, Action::Up)),
                EventAction::Ramp {
                    ramp,
                    duration,
                    steps: n,
                } => {
                    ramp.validate().map_err(err)?;
                    if *n == 0 {
                        return Err(err("a ramp needs at least one step".into()));
                    }
                    if *duration == 0 {
                        return Err(err("a ramp needs a positive duration".into()));
                    }
                    let n = *n as u64;
                    for k in 0..=n {
                        let off = (*duration as u128 * k as u128 / n as u128) as u64;
                        steps.push((off, Action::Set(Box::new(ramp.at_step(k, n)))));
                    }
                }
            }
            for r in 0..ev.repeat as u64 {
                let t0 = ev.at + r * ev.every;
                for (k, (off, action)) in steps.iter().enumerate() {
                    for &dir in dirs {
                        let mut action = action.clone();
                        if let Action::Set(o) = &mut action
                            && let Some(DelaySpec::Geo { extra }) = o.delay
                        {
                            let d = geo(dir).map_err(err)?;
                            o.delay = Some(DelaySpec::Fixed(d.saturating_add(extra)));
                        }
                        keyed.push((
                            t0 + off,
                            i,
                            r * steps.len() as u64 + k as u64,
                            Change {
                                time: t0 + off,
                                dir,
                                action,
                            },
                        ));
                    }
                }
            }
        }
        keyed.sort_by_key(|(t, i, k, c)| (*t, *i, *k, c.dir));
        // Check that every parameter set reached is valid.
        let mut params: std::collections::HashMap<DirId, LinkParams> = Default::default();
        for (_, i, _, c) in &keyed {
            if let Action::Set(o) = &c.action {
                let p = params.entry(c.dir).or_insert_with(|| base(c.dir));
                o.apply_to(p, &|| Err("geo".into())).map_err(|e| (*i, e))?;
                p.validate().map_err(|e| (*i, e))?;
            }
        }
        Ok(Timeline {
            changes: keyed.into_iter().map(|(_, _, _, c)| c).collect(),
            events: events.to_vec(),
        })
    }
}

/// Builder-friendly constructors of ramp end points.
impl Ramp {
    /// Ramp of the delay.
    pub fn delay(mut self, from: std::time::Duration, to: std::time::Duration) -> Ramp {
        self.delay = Some((
            crate::params::duration_ns(from),
            crate::params::duration_ns(to),
        ));
        self
    }
    /// Ramp of the jitter amplitude.
    pub fn jitter(mut self, from: std::time::Duration, to: std::time::Duration) -> Ramp {
        self.jitter = Some((
            crate::params::duration_ns(from),
            crate::params::duration_ns(to),
        ));
        self
    }
    /// Ramp of the rate (both finite).
    pub fn rate(mut self, from: Rate, to: Rate) -> Ramp {
        self.rate = Some((from.as_bps().unwrap_or(0), to.as_bps().unwrap_or(0)));
        self
    }
    /// Ramp of the Bernoulli loss probability.
    pub fn loss(mut self, from: f64, to: f64) -> Ramp {
        self.loss = Some((from, to));
        self
    }
    /// Ramp of the queue limit.
    pub fn queue(mut self, from: QueueLimit, to: QueueLimit) -> Ramp {
        self.queue = Some((from, to));
        self
    }
}

/// Parses ramp end points from the configuration (`[a, b]` per key).
pub(crate) fn parse_ramp(t: &toml::Table) -> Result<Ramp, String> {
    use serde::Deserialize;
    let mut r = Ramp::default();
    for (k, v) in t {
        let pair = |v: &toml::Value| -> Result<(toml::Value, toml::Value), String> {
            match v.as_array() {
                Some(a) if a.len() == 2 => Ok((a[0].clone(), a[1].clone())),
                _ => Err(format!("ramp.{k}: expected [from, to]")),
            }
        };
        let (a, b) = pair(v)?;
        let e = |e: toml::de::Error| format!("ramp.{k}: {}", e.to_string().trim());
        match k.as_str() {
            "delay" => {
                r.delay = Some((
                    DurationValue::deserialize(a).map_err(e)?.0,
                    DurationValue::deserialize(b).map_err(e)?.0,
                ))
            }
            "jitter" => {
                r.jitter = Some((
                    DurationValue::deserialize(a).map_err(e)?.0,
                    DurationValue::deserialize(b).map_err(e)?.0,
                ))
            }
            "rate" => {
                let x = RateValue::deserialize(a).map_err(e)?.0;
                let y = RateValue::deserialize(b).map_err(e)?.0;
                r.rate = Some((x.as_bps().unwrap_or(0), y.as_bps().unwrap_or(0)));
            }
            "loss" => {
                r.loss = Some((
                    PercentValue::deserialize(a).map_err(e)?.0,
                    PercentValue::deserialize(b).map_err(e)?.0,
                ))
            }
            "queue" => {
                r.queue = Some((
                    QueueLimitValue::deserialize(a).map_err(e)?.0,
                    QueueLimitValue::deserialize(b).map_err(e)?.0,
                ))
            }
            other => {
                return Err(format!(
                    "ramp.{other}: not rampable (delay, jitter, rate, loss, queue)"
                ));
            }
        }
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ramp_steps_interpolate_and_round() {
        let r = Ramp::default().rate(Rate::bps(10), Rate::bps(20));
        let v: Vec<u64> = (0..=4)
            .map(|k| r.at_step(k, 4).rate.unwrap().0.as_bps().unwrap())
            .collect();
        assert_eq!(v, [10, 13, 15, 18, 20]); // 12.5 and 17.5 round up
        let r = Ramp::default().delay(
            std::time::Duration::from_millis(120),
            std::time::Duration::from_millis(20),
        );
        assert_eq!(r.at_step(1, 2).delay, Some(DelaySpec::Fixed(70_000_000)));
    }
}
