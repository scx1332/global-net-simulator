//! The TOML topology format (design section 14).
//!
//! Parsing produces a [`TopologyBuilder`] plus the flows of the file; all
//! semantic validation happens in [`TopologyBuilder::build`], so the file and
//! the builder API accept exactly the same topologies.

use crate::geo::{GeoPoint, GeoSettings};
use crate::packet::HeaderSizes;
use crate::params::LinkOverrides;
use crate::profiles::Profile;
use crate::routing::Prefix;
use crate::timeline::{Event, EventAction, Target, parse_ramp};
use crate::topology::{ConfigError, Topology, TopologyBuilder, Via};
use crate::traffic::{Arrivals, FlowRate, FlowSpec, Sizes};
use crate::units::{DurationValue, Rate};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::Path;

/// A parsed configuration file.
#[derive(Clone, Debug)]
pub struct Config {
    /// The topology, ready to build.
    pub builder: TopologyBuilder,
    /// Flows declared with `[[flow]]`.
    pub flows: Vec<FlowSpec>,
}

impl Config {
    /// Builds and validates the topology.
    pub fn build(&self) -> Result<Topology, ConfigError> {
        self.builder.build()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileSchema {
    simulation: Option<SimulationSection>,
    defaults: Option<toml::Table>,
    #[serde(default)]
    profiles: BTreeMap<String, toml::Table>,
    #[serde(default)]
    host: Vec<NodeSection>,
    #[serde(default)]
    router: Vec<NodeSection>,
    #[serde(default)]
    link: Vec<toml::Table>,
    #[serde(default)]
    route: Vec<RouteSection>,
    #[serde(default)]
    flow: Vec<FlowSection>,
    #[serde(default)]
    event: Vec<toml::Table>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SimulationSection {
    seed: Option<u64>,
    ipv4_header: Option<u32>,
    ipv6_header: Option<u32>,
    udp_header: Option<u32>,
    geo: Option<GeoSettings>,
}

#[derive(Clone, Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn into_vec(self) -> Vec<String> {
        match self {
            OneOrMany::One(s) => vec![s],
            OneOrMany::Many(v) => v,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LocationSection {
    City(String),
    Point(GeoPoint),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeSection {
    name: String,
    ip: Option<OneOrMany>,
    location: Option<LocationSection>,
    udp_checksum: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EndpointTable {
    node: String,
    ip: Option<OneOrMany>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Endpoint {
    Name(String),
    Table(EndpointTable),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteSection {
    node: String,
    prefix: String,
    via: Option<String>,
    interface: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FlowSection {
    name: Option<String>,
    from: String,
    to: String,
    rate: String,
    size: Option<usize>,
    start: Option<DurationValue>,
    duration: Option<DurationValue>,
    port: Option<u16>,
    ipv6: Option<bool>,
    arrivals: Option<String>,
    on: Option<DurationValue>,
    off: Option<DurationValue>,
    sizes: Option<String>,
}

fn parse_ips(v: Option<OneOrMany>, path: &str) -> Result<Vec<IpAddr>, ConfigError> {
    v.map(OneOrMany::into_vec)
        .unwrap_or_default()
        .iter()
        .map(|s| {
            s.parse::<IpAddr>().map_err(|_| {
                ConfigError::new(
                    path,
                    format!("invalid IP address '{s}' (no prefix length here)"),
                )
            })
        })
        .collect()
}

/// Deserialises a table of link parameters key by key, so that an error
/// names the offending key.
fn parse_overrides(t: &toml::Table, path: &str) -> Result<LinkOverrides, ConfigError> {
    let mut out = LinkOverrides::default();
    for (k, v) in t {
        let mut one = toml::Table::new();
        one.insert(k.clone(), v.clone());
        let o = LinkOverrides::deserialize(toml::Value::Table(one)).map_err(|e| {
            let msg = e.to_string();
            let msg = msg.trim();
            if msg.starts_with("unknown field") {
                ConfigError::new(
                    format!("{path}.{k}"),
                    format!("unknown link parameter '{k}' (see docs/design.md, section 5)"),
                )
            } else {
                ConfigError::new(format!("{path}.{k}"), msg.to_string())
            }
        })?;
        out.merge(&o);
    }
    Ok(out)
}

fn take_table(
    t: &mut toml::Table,
    key: &str,
    path: &str,
) -> Result<Option<toml::Table>, ConfigError> {
    match t.remove(key) {
        None => Ok(None),
        Some(toml::Value::Table(x)) => Ok(Some(x)),
        Some(_) => Err(ConfigError::new(
            format!("{path}.{key}"),
            "expected a table",
        )),
    }
}

fn take_string(t: &mut toml::Table, key: &str, path: &str) -> Result<Option<String>, ConfigError> {
    match t.remove(key) {
        None => Ok(None),
        Some(toml::Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(ConfigError::new(
            format!("{path}.{key}"),
            "expected a string",
        )),
    }
}

fn parse_endpoint(
    t: &mut toml::Table,
    key: &str,
    path: &str,
) -> Result<(String, Vec<IpAddr>), ConfigError> {
    let v = t
        .remove(key)
        .ok_or_else(|| ConfigError::new(path, format!("missing endpoint '{key}'")))?;
    let p = format!("{path}.{key}");
    let ep = Endpoint::deserialize(v).map_err(|_| {
        ConfigError::new(&p, "expected a node name or { node = \"..\", ip = [..] }")
    })?;
    match ep {
        Endpoint::Name(n) => Ok((n, vec![])),
        Endpoint::Table(e) => Ok((e.node, parse_ips(e.ip, &format!("{p}.ip"))?)),
    }
}

fn take_duration(t: &mut toml::Table, key: &str, path: &str) -> Result<Option<u64>, ConfigError> {
    match take_string(t, key, path)? {
        None => Ok(None),
        Some(s) => crate::units::parse_duration(&s)
            .map(Some)
            .map_err(|e| ConfigError::new(format!("{path}.{key}"), e)),
    }
}

/// Default ramp step length when `steps` is not given.
const RAMP_STEP: u64 = 10_000_000;
/// Largest number of ramp steps.
const MAX_RAMP_STEPS: u64 = 100_000;

fn parse_event(table: &toml::Table, path: &str) -> Result<Event, ConfigError> {
    let mut t = table.clone();
    let at =
        take_duration(&mut t, "at", path)?.ok_or_else(|| ConfigError::new(path, "missing 'at'"))?;
    let target = match (
        take_string(&mut t, "link", path)?,
        take_string(&mut t, "direction", path)?,
    ) {
        (Some(l), None) => Target::Link(l),
        (None, Some(d)) => Target::Direction(d),
        _ => {
            return Err(ConfigError::new(
                path,
                "give exactly one of 'link' and 'direction'",
            ));
        }
    };
    let repeat = match t.remove("repeat") {
        None => 1,
        Some(toml::Value::Integer(n)) if (1..=1_000_000).contains(&n) => n as u32,
        Some(_) => {
            return Err(ConfigError::new(
                format!("{path}.repeat"),
                "expected an integer within 1..1000000",
            ));
        }
    };
    let every = take_duration(&mut t, "every", path)?.unwrap_or(0);
    let duration = take_duration(&mut t, "duration", path)?;
    let steps = match t.remove("steps") {
        None => None,
        Some(toml::Value::Integer(n)) if (1..=MAX_RAMP_STEPS as i64).contains(&n) => Some(n as u32),
        Some(_) => {
            return Err(ConfigError::new(
                format!("{path}.steps"),
                format!("expected an integer within 1..{MAX_RAMP_STEPS}"),
            ));
        }
    };
    let set = take_table(&mut t, "set", path)?;
    let ramp = take_table(&mut t, "ramp", path)?;
    let down = t.remove("down");
    let up = t.remove("up");
    if let Some(k) = t.keys().next() {
        return Err(ConfigError::new(
            format!("{path}.{k}"),
            format!("unknown event key '{k}'"),
        ));
    }
    let actions =
        set.is_some() as u8 + ramp.is_some() as u8 + down.is_some() as u8 + up.is_some() as u8;
    if actions != 1 {
        return Err(ConfigError::new(
            path,
            "give exactly one of 'set', 'ramp', 'down' and 'up'",
        ));
    }
    let no_duration = |what: &str| -> Result<(), ConfigError> {
        if duration.is_some() || steps.is_some() {
            Err(ConfigError::new(
                path,
                format!("'duration' and 'steps' belong to 'ramp', not '{what}'"),
            ))
        } else {
            Ok(())
        }
    };
    let action = if let Some(x) = set {
        no_duration("set")?;
        EventAction::Set(parse_overrides(&x, &format!("{path}.set"))?)
    } else if let Some(x) = ramp {
        let ramp = parse_ramp(&x).map_err(|e| ConfigError::new(path, e))?;
        let duration = duration.ok_or_else(|| ConfigError::new(path, "a ramp needs 'duration'"))?;
        let steps =
            steps.unwrap_or_else(|| duration.div_ceil(RAMP_STEP).clamp(1, MAX_RAMP_STEPS) as u32);
        EventAction::Ramp {
            ramp,
            duration,
            steps,
        }
    } else if let Some(v) = down {
        if steps.is_some() {
            return Err(ConfigError::new(path, "'steps' belongs to 'ramp'"));
        }
        if duration.is_some() {
            return Err(ConfigError::new(
                path,
                "give the outage length as down = \"2s\"",
            ));
        }
        let duration = match v {
            toml::Value::Boolean(true) => None,
            toml::Value::String(s) => Some(
                crate::units::parse_duration(&s)
                    .map_err(|e| ConfigError::new(format!("{path}.down"), e))?,
            ),
            _ => {
                return Err(ConfigError::new(
                    format!("{path}.down"),
                    "expected true or a duration",
                ));
            }
        };
        EventAction::Down { duration }
    } else {
        no_duration("up")?;
        if up != Some(toml::Value::Boolean(true)) {
            return Err(ConfigError::new(format!("{path}.up"), "expected true"));
        }
        EventAction::Up
    };
    Ok(Event {
        at,
        target,
        action,
        repeat,
        every,
    })
}

/// Parses the arrival pattern of a flow: `"paced"`, `"poisson"` or
/// `"on_off"` (which needs the mean on and off periods).
pub fn parse_arrivals(s: &str, on: Option<u64>, off: Option<u64>) -> Result<Arrivals, String> {
    match (s.trim(), on, off) {
        ("paced", None, None) => Ok(Arrivals::Paced),
        ("poisson", None, None) => Ok(Arrivals::Poisson),
        ("on_off" | "on-off", Some(on), Some(off)) => Ok(Arrivals::OnOff { on, off }),
        ("on_off" | "on-off", _, _) => Err("on_off needs 'on' and 'off' durations".into()),
        ("paced" | "poisson", _, _) => Err("'on' and 'off' belong to on_off arrivals".into()),
        (other, _, _) => Err(format!(
            "unknown arrivals '{other}' (use paced, poisson or on_off)"
        )),
    }
}

/// Parses a payload size distribution: `"fixed"` or `"exponential"`.
pub fn parse_sizes(s: &str) -> Result<Sizes, String> {
    match s.trim() {
        "fixed" => Ok(Sizes::Fixed),
        "exponential" | "exp" => Ok(Sizes::Exponential),
        other => Err(format!(
            "unknown sizes '{other}' (use fixed or exponential)"
        )),
    }
}

/// Parses a rate for a flow: a rate or `"max"`.
pub fn parse_flow_rate(s: &str) -> Result<FlowRate, String> {
    if s.trim() == "max" {
        return Ok(FlowRate::Max);
    }
    match crate::units::parse_rate(s)? {
        Rate::Unlimited => Ok(FlowRate::Max),
        Rate::Bps(b) => Ok(FlowRate::Cbr(b)),
    }
}

/// Parses a configuration from TOML text.
pub fn parse_config(src: &str) -> Result<Config, ConfigError> {
    let file: FileSchema = toml::from_str(src)
        .map_err(|e| ConfigError::new("", e.to_string().trim_end().to_string()))?;
    let mut b = TopologyBuilder::new();

    if let Some(sim) = file.simulation {
        if let Some(seed) = sim.seed {
            b.seed(seed);
        }
        let d = HeaderSizes::default();
        b.headers(HeaderSizes {
            ipv4: sim.ipv4_header.unwrap_or(d.ipv4),
            ipv6: sim.ipv6_header.unwrap_or(d.ipv6),
            udp: sim.udp_header.unwrap_or(d.udp),
        });
        if let Some(g) = sim.geo {
            b.geo(g);
        }
    }
    if let Some(t) = &file.defaults {
        b.defaults(parse_overrides(t, "defaults")?);
    }
    for (name, table) in &file.profiles {
        let path = format!("profiles.{name}");
        let mut t = table.clone();
        let base = take_string(&mut t, "base", &path)?;
        let description = take_string(&mut t, "description", &path)?.unwrap_or_default();
        let a_to_b = take_table(&mut t, "a_to_b", &path)?;
        let b_to_a = take_table(&mut t, "b_to_a", &path)?;
        b.profile(Profile {
            name: name.clone(),
            description,
            base,
            both: parse_overrides(&t, &path)?,
            a_to_b: match a_to_b {
                Some(x) => parse_overrides(&x, &format!("{path}.a_to_b"))?,
                None => LinkOverrides::default(),
            },
            b_to_a: match b_to_a {
                Some(x) => parse_overrides(&x, &format!("{path}.b_to_a"))?,
                None => LinkOverrides::default(),
            },
        });
    }
    for (kind, list) in [("host", &file.host), ("router", &file.router)] {
        for (i, n) in list.iter().enumerate() {
            let path = format!("{kind}[{i}]");
            let ips = parse_ips(n.ip.clone(), &format!("{path}.ip"))?;
            let mut nb = if kind == "host" {
                b.host(&n.name)
            } else {
                b.router(&n.name)
            };
            for ip in ips {
                nb = nb.ip(ip);
            }
            nb = match &n.location {
                None => nb,
                Some(LocationSection::City(c)) => nb.city(c),
                Some(LocationSection::Point(p)) => nb.location(*p),
            };
            if let Some(c) = n.udp_checksum {
                if kind == "router" {
                    return Err(ConfigError::new(
                        format!("{path}.udp_checksum"),
                        "only hosts receive datagrams",
                    ));
                }
                nb.udp_checksum(c);
            }
        }
    }
    for (i, table) in file.link.iter().enumerate() {
        let path = format!("link[{i}]");
        let mut t = table.clone();
        let (a, a_ips) = parse_endpoint(&mut t, "a", &path)?;
        let (bn, b_ips) = parse_endpoint(&mut t, "b", &path)?;
        let name = take_string(&mut t, "name", &path)?;
        let profile = take_string(&mut t, "profile", &path)?;
        let a_to_b = take_table(&mut t, "a_to_b", &path)?;
        let b_to_a = take_table(&mut t, "b_to_a", &path)?;
        let both = parse_overrides(&t, &path)?;
        let mut lb = b.link(&a, &bn).params(both);
        if let Some(n) = name {
            lb = lb.name(&n);
        }
        if let Some(p) = profile {
            lb = lb.profile(&p);
        }
        if let Some(x) = a_to_b {
            lb = lb.a_to_b(parse_overrides(&x, &format!("{path}.a_to_b"))?);
        }
        if let Some(x) = b_to_a {
            lb = lb.b_to_a(parse_overrides(&x, &format!("{path}.b_to_a"))?);
        }
        for ip in a_ips {
            lb = lb.a_ip(ip);
        }
        for ip in b_ips {
            lb = lb.b_ip(ip);
        }
    }
    for (i, r) in file.route.iter().enumerate() {
        let path = format!("route[{i}]");
        let prefix: Prefix = r
            .prefix
            .parse()
            .map_err(|e| ConfigError::new(format!("{path}.prefix"), e))?;
        let via = match (&r.via, &r.interface) {
            (Some(v), None) => Via::Neighbor(v.clone()),
            (None, Some(i)) => Via::Interface(i.clone()),
            _ => {
                return Err(ConfigError::new(
                    path,
                    "give exactly one of 'via' and 'interface'",
                ));
            }
        };
        b.route(&r.node, prefix, via);
    }
    for (i, t) in file.event.iter().enumerate() {
        b.event(parse_event(t, &format!("event[{i}]"))?);
    }
    let mut flows = Vec::new();
    for (i, f) in file.flow.iter().enumerate() {
        let path = format!("flow[{i}]");
        let rate =
            parse_flow_rate(&f.rate).map_err(|e| ConfigError::new(format!("{path}.rate"), e))?;
        let spec = FlowSpec {
            name: f
                .name
                .clone()
                .unwrap_or_else(|| format!("{}->{}#{i}", f.from, f.to)),
            from: f.from.clone(),
            to: f.to.clone(),
            rate,
            size: f.size.unwrap_or(1200),
            start: f.start.map_or(0, |d| d.0),
            duration: f.duration.map(|d| d.0),
            port: f.port.unwrap_or(0),
            ipv6: f.ipv6.unwrap_or(false),
            arrivals: match (&f.arrivals, f.on, f.off) {
                (None, None, None) => Arrivals::Paced,
                (a, on, off) => parse_arrivals(
                    a.as_deref().unwrap_or("on_off"),
                    on.map(|d| d.0),
                    off.map(|d| d.0),
                )
                .map_err(|e| ConfigError::new(format!("{path}.arrivals"), e))?,
            },
            sizes: match &f.sizes {
                None => Sizes::Fixed,
                Some(s) => {
                    parse_sizes(s).map_err(|e| ConfigError::new(format!("{path}.sizes"), e))?
                }
            },
        };
        spec.validate().map_err(|e| ConfigError::new(&path, e))?;
        flows.push(spec);
    }
    Ok(Config { builder: b, flows })
}

/// Reads and parses a configuration file.
pub fn load_config(path: &Path) -> Result<Config, ConfigError> {
    let src = std::fs::read_to_string(path)
        .map_err(|e| ConfigError::new(path.display().to_string(), e.to_string()))?;
    parse_config(&src)
}
