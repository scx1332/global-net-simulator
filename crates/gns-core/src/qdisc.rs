//! Queue disciplines of a link direction's egress queue (design section 5):
//! drop-tail FIFO, CoDel (RFC 8289) and FQ-CoDel (RFC 8290).
//!
//! The queue is sans-IO like the rest of the link: the direction enqueues a
//! packet at its admission time and asks the discipline for the next packet
//! at the time the transmitter becomes free (the selection time). CoDel's
//! decisions are made at the selection time, from the sojourn time
//! `selection - admission`.

use crate::packet::{Ecn, Packet};
use crate::rng::splitmix64;
use crate::stats::DropReason;
use crate::units::{format_duration, parse_duration};
use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::net::IpAddr;

/// CoDel's default target sojourn time (RFC 8289: 5 ms).
pub const CODEL_TARGET: u64 = 5_000_000;
/// CoDel's default interval (RFC 8289: 100 ms).
pub const CODEL_INTERVAL: u64 = 100_000_000;
/// FQ-CoDel's default number of flow queues (RFC 8290: 1024).
pub const FQ_FLOWS: u32 = 1024;

/// Parameters of CoDel (RFC 8289).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct CodelParams {
    /// Acceptable standing queue delay (ns), default 5 ms.
    pub target: u64,
    /// Interval over which the minimum sojourn time must stay above the
    /// target before dropping starts (ns), default 100 ms.
    pub interval: u64,
    /// Mark ECN-capable packets (CE) instead of dropping them.
    pub ecn: bool,
}

/// Parameters of FQ-CoDel (RFC 8290).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct FqCodelParams {
    /// CoDel parameters applied to every flow queue.
    pub codel: CodelParams,
    /// Number of flow queues (hash buckets), default 1024.
    pub flows: u32,
    /// Deficit round-robin quantum in frame bytes; 0 means one maximum-size
    /// frame (MTU + overhead).
    pub quantum: u32,
}

/// Queue discipline of a direction's egress queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QueueDiscipline {
    /// First in, first out; arrivals beyond the queue limit are dropped.
    #[default]
    DropTail,
    /// One FIFO managed by CoDel.
    Codel(CodelParams),
    /// Flow queues served by deficit round robin, each managed by CoDel.
    FqCodel(FqCodelParams),
}

impl QueueDiscipline {
    /// CoDel with the RFC 8289 defaults (5 ms, 100 ms) and ECN marking off.
    pub fn codel() -> QueueDiscipline {
        QueueDiscipline::Codel(CodelParams {
            target: CODEL_TARGET,
            interval: CODEL_INTERVAL,
            ecn: false,
        })
    }

    /// FQ-CoDel with the RFC 8290 defaults (1024 flows, quantum one frame,
    /// 5 ms, 100 ms) and ECN marking on.
    pub fn fq_codel() -> QueueDiscipline {
        QueueDiscipline::FqCodel(FqCodelParams {
            codel: CodelParams {
                target: CODEL_TARGET,
                interval: CODEL_INTERVAL,
                ecn: true,
            },
            flows: FQ_FLOWS,
            quantum: 0,
        })
    }

    /// Short name.
    pub fn name(&self) -> &'static str {
        match self {
            QueueDiscipline::DropTail => "drop_tail",
            QueueDiscipline::Codel(_) => "codel",
            QueueDiscipline::FqCodel(_) => "fq_codel",
        }
    }

    /// Checks the parameters.
    pub fn validate(&self) -> Result<(), String> {
        let codel = |c: &CodelParams| {
            if c.target == 0 || c.interval == 0 {
                Err("codel target and interval must be positive".to_string())
            } else if c.target > crate::params::MAX_DURATION
                || c.interval > crate::params::MAX_DURATION
            {
                Err("codel target and interval must be at most one day".to_string())
            } else {
                Ok(())
            }
        };
        match self {
            QueueDiscipline::DropTail => Ok(()),
            QueueDiscipline::Codel(c) => codel(c),
            QueueDiscipline::FqCodel(f) => {
                codel(&f.codel)?;
                if f.flows == 0 || f.flows > 65_536 {
                    return Err("fq_codel flows must be within 1..65536".into());
                }
                Ok(())
            }
        }
    }
}

impl fmt::Display for QueueDiscipline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let codel = |c: &CodelParams| {
            format!(
                "target {}, interval {}{}",
                format_duration(c.target),
                format_duration(c.interval),
                if c.ecn { ", ecn" } else { "" }
            )
        };
        match self {
            QueueDiscipline::DropTail => f.write_str("drop_tail"),
            QueueDiscipline::Codel(c) => write!(f, "codel({})", codel(c)),
            QueueDiscipline::FqCodel(q) => {
                write!(f, "fq_codel({}, flows {}", codel(&q.codel), q.flows)?;
                if q.quantum > 0 {
                    write!(f, ", quantum {}", q.quantum)?;
                }
                f.write_str(")")
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QdiscTable {
    kind: String,
    target: Option<String>,
    interval: Option<String>,
    ecn: Option<bool>,
    flows: Option<u32>,
    quantum: Option<u32>,
}

fn qdisc_from_table(t: QdiscTable) -> Result<QueueDiscipline, String> {
    let mut q = qdisc_from_name(&t.kind)?;
    let dur = |v: &Option<String>, name: &str| -> Result<Option<u64>, String> {
        v.as_deref()
            .map(|s| parse_duration(s).map_err(|e| format!("{name}: {e}")))
            .transpose()
    };
    let target = dur(&t.target, "target")?;
    let interval = dur(&t.interval, "interval")?;
    match &mut q {
        QueueDiscipline::DropTail => {
            if target.is_some()
                || interval.is_some()
                || t.ecn.is_some()
                || t.flows.is_some()
                || t.quantum.is_some()
            {
                return Err("drop_tail takes no parameters".into());
            }
        }
        QueueDiscipline::Codel(c) => {
            if t.flows.is_some() || t.quantum.is_some() {
                return Err("flows and quantum belong to fq_codel".into());
            }
            c.target = target.unwrap_or(c.target);
            c.interval = interval.unwrap_or(c.interval);
            c.ecn = t.ecn.unwrap_or(c.ecn);
        }
        QueueDiscipline::FqCodel(f) => {
            f.codel.target = target.unwrap_or(f.codel.target);
            f.codel.interval = interval.unwrap_or(f.codel.interval);
            f.codel.ecn = t.ecn.unwrap_or(f.codel.ecn);
            f.flows = t.flows.unwrap_or(f.flows);
            f.quantum = t.quantum.unwrap_or(f.quantum);
        }
    }
    q.validate()?;
    Ok(q)
}

fn qdisc_from_name(s: &str) -> Result<QueueDiscipline, String> {
    match s.trim() {
        "drop_tail" | "droptail" | "fifo" => Ok(QueueDiscipline::DropTail),
        "codel" => Ok(QueueDiscipline::codel()),
        "fq_codel" | "fq-codel" => Ok(QueueDiscipline::fq_codel()),
        other => Err(format!(
            "unknown queue discipline '{other}' (use drop_tail, codel or fq_codel)"
        )),
    }
}

impl<'de> Deserialize<'de> for QueueDiscipline {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = QueueDiscipline;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("\"drop_tail\", \"codel\", \"fq_codel\" or a table with a `kind` key")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<QueueDiscipline, E> {
                qdisc_from_name(v).map_err(E::custom)
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<QueueDiscipline, A::Error> {
                let t = QdiscTable::deserialize(de::value::MapAccessDeserializer::new(map))?;
                qdisc_from_table(t).map_err(de::Error::custom)
            }
        }
        d.deserialize_any(V)
    }
}

/// A packet waiting in the queue.
#[derive(Debug)]
pub(crate) struct Queued {
    /// Admission time.
    pub at: u64,
    /// Frame bytes (IP size plus overhead).
    pub frame: u64,
    /// Admission order, for stable migration between disciplines.
    pub seq: u64,
    pub packet: Packet,
}

/// What a selection produced besides the selected packet.
#[derive(Debug, Default)]
pub(crate) struct SelectOutcome {
    /// Packets dropped by the discipline at selection (CoDel drops).
    pub dropped: Vec<(DropReason, Queued)>,
    /// Packets marked CE instead of being dropped.
    pub marked: u64,
}

/// CoDel state variables (RFC 8289 section 5).
#[derive(Clone, Copy, Debug, Default)]
struct CodelVars {
    /// Time the sojourn time first stayed above the target for an interval
    /// (0: below target).
    first_above_time: u64,
    /// Time of the next drop while in the dropping state.
    drop_next: u64,
    /// Drops (or marks) since entering the dropping state.
    count: u64,
    /// `count` when the dropping state was last entered.
    lastcount: u64,
    dropping: bool,
}

/// `t + interval / sqrt(count)` (RFC 8289 control law), rounded down.
fn control_law(t: u64, interval: u64, count: u64) -> u64 {
    let step = (interval as f64 / (count.max(1) as f64).sqrt()) as u64;
    t.saturating_add(step)
}

/// Marks `p` CE if it is ECN-capable; returns whether it was (Linux
/// `INET_ECN_set_ce`: an already-marked packet counts as marked).
fn mark_ce(p: &mut Packet) -> bool {
    match p.ecn {
        Ecn::NotEct => false,
        Ecn::Ect0 | Ecn::Ect1 | Ecn::Ce => {
            p.ecn = Ecn::Ce;
            true
        }
    }
}

impl CodelVars {
    /// RFC 8289 `dodequeue` decision for a packet just taken from the
    /// queue at `now`. `backlog` is the queue's byte count after the
    /// dequeue; `max_frame` is one maximum-size frame.
    fn ok_to_drop(
        &mut self,
        p: &CodelParams,
        now: u64,
        sojourn: u64,
        backlog: u64,
        max_frame: u64,
    ) -> bool {
        if sojourn < p.target || backlog <= max_frame {
            self.first_above_time = 0;
            return false;
        }
        if self.first_above_time == 0 {
            self.first_above_time = now.saturating_add(p.interval);
            false
        } else {
            now >= self.first_above_time
        }
    }
}

/// Runs CoDel's dequeue (RFC 8289 section 5.5, with ECN marking as in
/// Linux) over a FIFO. `take` removes the head of the FIFO and returns it
/// with the remaining backlog in bytes.
fn codel_dequeue(
    vars: &mut CodelVars,
    p: &CodelParams,
    now: u64,
    max_frame: u64,
    out: &mut SelectOutcome,
    take: &mut dyn FnMut() -> Option<(Queued, u64)>,
) -> Option<Queued> {
    let mut next = |vars: &mut CodelVars| -> Option<(Queued, bool)> {
        match take() {
            None => {
                vars.first_above_time = 0;
                None
            }
            Some((q, backlog)) => {
                let sojourn = now.saturating_sub(q.at);
                let ok = vars.ok_to_drop(p, now, sojourn, backlog, max_frame);
                Some((q, ok))
            }
        }
    };
    let (mut head, mut ok) = match next(vars) {
        None => {
            vars.dropping = false;
            return None;
        }
        Some(x) => x,
    };
    if vars.dropping {
        if !ok {
            vars.dropping = false;
        } else {
            while vars.dropping && now >= vars.drop_next {
                vars.count += 1;
                if p.ecn && mark_ce(&mut head.packet) {
                    out.marked += 1;
                    vars.drop_next = control_law(vars.drop_next, p.interval, vars.count);
                    return Some(head);
                }
                out.dropped.push((DropReason::Aqm, head));
                match next(vars) {
                    None => {
                        vars.dropping = false;
                        return None;
                    }
                    Some((h, o)) => {
                        head = h;
                        ok = o;
                    }
                }
                if !ok {
                    vars.dropping = false;
                } else {
                    vars.drop_next = control_law(vars.drop_next, p.interval, vars.count);
                }
            }
        }
    } else if ok {
        if p.ecn && mark_ce(&mut head.packet) {
            out.marked += 1;
        } else {
            out.dropped.push((DropReason::Aqm, head));
            match next(vars) {
                None => {
                    // Linux enters the dropping state even when the queue
                    // empties; the next dequeue leaves it at once.
                    enter_dropping(vars, p, now);
                    return None;
                }
                Some((h, _)) => head = h,
            }
        }
        enter_dropping(vars, p, now);
    }
    Some(head)
}

fn enter_dropping(vars: &mut CodelVars, p: &CodelParams, now: u64) {
    vars.dropping = true;
    let delta = vars.count.saturating_sub(vars.lastcount);
    // Re-entering soon after the last dropping state: resume near the drop
    // rate that controlled the queue then (RFC 8289, Linux variant).
    let recent = (now as i128 - vars.drop_next as i128) < 16 * p.interval as i128;
    vars.count = if delta > 1 && recent { delta } else { 1 };
    vars.drop_next = control_law(now, p.interval, vars.count);
    vars.lastcount = vars.count;
}

/// One flow queue of FQ-CoDel.
#[derive(Debug, Default)]
struct FqFlow {
    q: VecDeque<Queued>,
    bytes: u64,
    deficit: i64,
    vars: CodelVars,
    /// 0: in no list, 1: new flows, 2: old flows.
    list: u8,
}

#[derive(Debug)]
struct FqState {
    p: FqCodelParams,
    key: u64,
    flows: HashMap<u32, FqFlow>,
    new_flows: VecDeque<u32>,
    old_flows: VecDeque<u32>,
}

impl FqState {
    fn bucket(&self, p: &Packet) -> u32 {
        // A keyed hash of the 5-tuple, as fq_codel's perturbed jhash.
        let ip = |a: IpAddr| -> u64 {
            match a {
                IpAddr::V4(v) => u32::from(v) as u64,
                IpAddr::V6(v) => {
                    let x = u128::from(v);
                    (x as u64) ^ ((x >> 64) as u64).rotate_left(17)
                }
            }
        };
        let mut s = self.key ^ ip(p.src.ip());
        let a = splitmix64(&mut s);
        let mut s = a ^ ip(p.dst.ip());
        let b = splitmix64(&mut s);
        let mut s = b
            ^ ((p.src.port() as u64) << 32
                | (p.dst.port() as u64) << 8
                | p.protocol.number() as u64);
        let h = splitmix64(&mut s);
        (((h >> 32) * self.p.flows as u64) >> 32) as u32
    }
}

#[derive(Debug)]
enum State {
    Fifo {
        q: VecDeque<Queued>,
        codel: Option<(CodelParams, CodelVars)>,
    },
    Fq(Box<FqState>),
}

/// State of a direction's queue discipline.
#[derive(Debug)]
pub(crate) struct Qdisc {
    state: State,
    len: usize,
    bytes: u64,
    /// One maximum-size frame: CoDel's "maxpacket" and the default FQ
    /// quantum.
    max_frame: u64,
    /// Admission time of the oldest queued packet when it was enqueued into
    /// an empty queue; a lower bound of the oldest admission time otherwise
    /// (see `earliest_at`).
    first_at: u64,
}

impl Qdisc {
    pub fn new(d: &QueueDiscipline, key: u64, max_frame: u64) -> Qdisc {
        let state = match d {
            QueueDiscipline::DropTail => State::Fifo {
                q: VecDeque::new(),
                codel: None,
            },
            QueueDiscipline::Codel(p) => State::Fifo {
                q: VecDeque::new(),
                codel: Some((*p, CodelVars::default())),
            },
            QueueDiscipline::FqCodel(p) => State::Fq(Box::new(FqState {
                p: *p,
                key,
                flows: HashMap::new(),
                new_flows: VecDeque::new(),
                old_flows: VecDeque::new(),
            })),
        };
        Qdisc {
            state,
            len: 0,
            bytes: 0,
            max_frame,
            first_at: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// True for disciplines whose next selection is not simply the FIFO
    /// head (their wake-up bound cannot use the head's size).
    pub fn is_fifo_droptail(&self) -> bool {
        matches!(self.state, State::Fifo { codel: None, .. })
    }

    /// Head of a FIFO discipline.
    pub fn fifo_head(&self) -> Option<&Queued> {
        match &self.state {
            State::Fifo { q, .. } => q.front(),
            State::Fq(_) => None,
        }
    }

    /// Admission time of the oldest queued packet, or a lower bound of it
    /// that is exact whenever the oldest packet arrived after the
    /// transmitter became free (the only case in which it decides the
    /// selection time).
    pub fn earliest_at(&self) -> Option<u64> {
        if self.len == 0 {
            return None;
        }
        Some(match &self.state {
            State::Fifo { q, .. } => q.front().map_or(self.first_at, |h| h.at),
            State::Fq(_) => self.first_at,
        })
    }

    /// Changes parameters of the same kind in place (state is kept).
    /// Returns false if the kind differs.
    pub fn update(&mut self, d: &QueueDiscipline, max_frame: u64) -> bool {
        self.max_frame = max_frame;
        match (&mut self.state, d) {
            (State::Fifo { codel: None, .. }, QueueDiscipline::DropTail) => true,
            (
                State::Fifo {
                    codel: Some((p, _)),
                    ..
                },
                QueueDiscipline::Codel(n),
            ) => {
                *p = *n;
                true
            }
            (State::Fq(s), QueueDiscipline::FqCodel(n)) if s.p.flows == n.flows => {
                s.p = *n;
                true
            }
            _ => false,
        }
    }

    /// Removes every queued packet, in admission order.
    pub fn drain(&mut self) -> Vec<Queued> {
        let mut all: Vec<Queued> = match &mut self.state {
            State::Fifo { q, .. } => q.drain(..).collect(),
            State::Fq(s) => {
                s.new_flows.clear();
                s.old_flows.clear();
                s.flows.drain().flat_map(|(_, f)| f.q.into_iter()).collect()
            }
        };
        all.sort_by_key(|q| q.seq);
        self.len = 0;
        self.bytes = 0;
        all
    }

    /// Effective DRR quantum.
    fn quantum(&self) -> i64 {
        match &self.state {
            State::Fq(s) if s.p.quantum > 0 => s.p.quantum as i64,
            _ => self.max_frame as i64,
        }
    }

    /// Adds a packet. FQ-CoDel enforces the limit itself after enqueueing,
    /// by dropping from the head of the flow queue with the most bytes
    /// while `over_limit(len, bytes)` holds; the caller has already applied
    /// the limit for the other disciplines. Returns the packets dropped to
    /// make room.
    pub fn enqueue(
        &mut self,
        q: Queued,
        over_limit: &mut dyn FnMut(usize, u64) -> bool,
    ) -> Vec<Queued> {
        let quantum = self.quantum();
        if self.len == 0 {
            self.first_at = q.at;
        }
        self.len += 1;
        self.bytes += q.frame;
        match &mut self.state {
            State::Fifo { q: fifo, .. } => {
                fifo.push_back(q);
                Vec::new()
            }
            State::Fq(s) => {
                let b = s.bucket(&q.packet);
                let f = s.flows.entry(b).or_default();
                f.bytes += q.frame;
                f.q.push_back(q);
                if f.list == 0 {
                    f.list = 1;
                    f.deficit = quantum;
                    s.new_flows.push_back(b);
                }
                let mut dropped = Vec::new();
                while self.len > 0 && over_limit(self.len, self.bytes) {
                    // RFC 8290 section 4.1: drop from the head of the queue
                    // with the largest byte count.
                    let fat = s
                        .flows
                        .iter()
                        .filter(|(_, f)| !f.q.is_empty())
                        .max_by_key(|(k, f)| (f.bytes, std::cmp::Reverse(**k)))
                        .map(|(k, _)| *k)
                        .expect("non-empty queue has a flow");
                    let f = s.flows.get_mut(&fat).expect("flow");
                    let d = f.q.pop_front().expect("non-empty");
                    f.bytes -= d.frame;
                    self.len -= 1;
                    self.bytes -= d.frame;
                    dropped.push(d);
                }
                dropped
            }
        }
    }

    /// Selects the next packet to transmit at time `now`, applying CoDel.
    pub fn select(&mut self, now: u64, out: &mut SelectOutcome) -> Option<Queued> {
        let quantum = self.quantum();
        let max_frame = self.max_frame;
        let len = &mut self.len;
        let bytes = &mut self.bytes;
        let r = match &mut self.state {
            State::Fifo { q, codel: None } => {
                let h = q.pop_front();
                if let Some(h) = &h {
                    *len -= 1;
                    *bytes -= h.frame;
                }
                h
            }
            State::Fifo {
                q,
                codel: Some((p, vars)),
            } => {
                let mut take = || {
                    let h = q.pop_front()?;
                    *len -= 1;
                    *bytes -= h.frame;
                    Some((h, *bytes))
                };
                codel_dequeue(vars, p, now, max_frame, out, &mut take)
            }
            State::Fq(s) => {
                loop {
                    let from_new = !s.new_flows.is_empty();
                    let Some(&b) = (if from_new {
                        s.new_flows.front()
                    } else {
                        s.old_flows.front()
                    }) else {
                        break None;
                    };
                    let f = s.flows.get_mut(&b).expect("listed flow exists");
                    if f.deficit <= 0 {
                        f.deficit += quantum;
                        f.list = 2;
                        if from_new {
                            s.new_flows.pop_front();
                        } else {
                            s.old_flows.pop_front();
                        }
                        s.old_flows.push_back(b);
                        continue;
                    }
                    let p = s.p.codel;
                    let fq = &mut f.q;
                    let fbytes = &mut f.bytes;
                    let mut take = || {
                        let h = fq.pop_front()?;
                        *fbytes -= h.frame;
                        *len -= 1;
                        *bytes -= h.frame;
                        // fq_codel judges against the whole backlog.
                        Some((h, *bytes))
                    };
                    let got = codel_dequeue(&mut f.vars, &p, now, max_frame, out, &mut take);
                    match got {
                        None => {
                            if from_new {
                                s.new_flows.pop_front();
                            } else {
                                s.old_flows.pop_front();
                            }
                            if from_new && !s.old_flows.is_empty() {
                                // Force a pass through the old flows to
                                // prevent starvation (RFC 8290 section 4.2).
                                f.list = 2;
                                s.old_flows.push_back(b);
                            } else {
                                f.list = 0;
                            }
                        }
                        Some(h) => {
                            f.deficit -= h.frame as i64;
                            break Some(h);
                        }
                    }
                }
            }
        };
        if self.len == 0 {
            self.first_at = 0;
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::HeaderSizes;
    use bytes::Bytes;

    fn pkt(src_port: u16, size: usize, ecn: Ecn) -> Packet {
        let mut p = Packet::udp(
            format!("10.0.0.1:{src_port}").parse().unwrap(),
            "10.0.0.2:9".parse().unwrap(),
            Bytes::from(vec![0u8; size]),
            &HeaderSizes::default(),
            0,
        );
        p.ecn = ecn;
        p
    }

    fn q(at: u64, seq: u64, src_port: u16, ecn: Ecn) -> Queued {
        let packet = pkt(src_port, 972, ecn);
        Queued {
            at,
            frame: packet.ip_size as u64,
            seq,
            packet,
        }
    }

    #[test]
    fn control_law_spacing() {
        assert_eq!(control_law(0, 100_000_000, 1), 100_000_000);
        assert_eq!(control_law(0, 100_000_000, 4), 50_000_000);
        assert_eq!(control_law(10, 100_000_000, 100), 10_000_010);
    }

    #[test]
    fn codel_drops_only_after_a_full_interval_above_target() {
        let p = CodelParams {
            target: 5_000_000,
            interval: 100_000_000,
            ecn: false,
        };
        let mut d = Qdisc::new(&QueueDiscipline::Codel(p), 0, 1000);
        let mut never = |_: usize, _: u64| false;
        // A standing queue: 20 packets admitted at time 0.
        for i in 0..20 {
            d.enqueue(q(0, i, 1, Ecn::NotEct), &mut never);
        }
        let mut out = SelectOutcome::default();
        // Sojourn 10 ms > target: first_above_time is set, no drop.
        assert!(d.select(10_000_000, &mut out).is_some());
        assert!(out.dropped.is_empty());
        // Still within the interval: no drop.
        assert!(d.select(109_000_000, &mut out).is_some());
        assert!(out.dropped.is_empty());
        // One interval after the first time above target: drop, enter the
        // dropping state with count 1.
        assert!(d.select(110_000_000, &mut out).is_some());
        assert_eq!(out.dropped.len(), 1);
    }
}
