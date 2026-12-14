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
use crate::topology::{ConfigError, Topology, TopologyBuilder, Via};
use crate::traffic::{FlowRate, FlowSpec};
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
