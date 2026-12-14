//! The resolved, validated topology and the builder that produces it.

use crate::geo::{GeoPoint, GeoSettings, city};
use crate::link::{DirectionSeed, LinkDirection};
use crate::packet::HeaderSizes;
use crate::params::{LinkOverrides, LinkParams};
use crate::profiles::{self, Profile};
use crate::rng::fnv1a;
use crate::routing::{Edge, Prefix, Route, RouteOrigin, RoutingTable, shortest_paths};
use crate::timeline::{Event, Target, Timeline};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr};

/// Index of a node in [`Topology::nodes`].
pub type NodeId = usize;
/// Index of an interface in [`Topology::interfaces`].
pub type IfaceId = usize;
/// Index of a link in [`Topology::links`].
pub type LinkId = usize;
/// Index of a link direction: `2 * link + side` (side 0: a->b, 1: b->a).
pub type DirId = usize;

/// An error in a topology description; `path` names the offending item,
/// for example `link[3].a_to_b.loss`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    /// Location of the error.
    pub path: String,
    /// What is wrong.
    pub message: String,
}

impl ConfigError {
    /// New error.
    pub fn new(path: impl Into<String>, message: impl Into<String>) -> ConfigError {
        ConfigError {
            path: path.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.path.is_empty() {
            f.write_str(&self.message)
        } else {
            write!(f, "{}: {}", self.path, self.message)
        }
    }
}

impl std::error::Error for ConfigError {}

/// Kind of a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    /// Traffic endpoint with sockets; does not forward.
    Host,
    /// Forwards by longest-prefix match.
    Router,
}

impl NodeKind {
    /// `"host"` or `"router"`.
    pub fn name(self) -> &'static str {
        match self {
            NodeKind::Host => "host",
            NodeKind::Router => "router",
        }
    }
}

/// A node of the resolved topology.
#[derive(Clone, Debug)]
pub struct Node {
    /// Unique name.
    pub name: String,
    /// Kind.
    pub kind: NodeKind,
    /// Interfaces in declaration order (`eth0`, `eth1`, ...).
    pub interfaces: Vec<IfaceId>,
    /// Geographic location, if given.
    pub location: Option<GeoPoint>,
    /// Hosts: drop corrupted datagrams (UDP checksum verification).
    pub udp_checksum: bool,
}

/// An interface: one end of a link.
#[derive(Clone, Debug)]
pub struct Interface {
    /// Owning node.
    pub node: NodeId,
    /// `ethN`.
    pub name: String,
    /// Link this interface belongs to.
    pub link: LinkId,
    /// 0 if this is end `a` of the link, 1 if end `b`.
    pub side: usize,
    /// Addresses.
    pub addrs: Vec<IpAddr>,
}

impl Interface {
    /// Direction that leaves the node through this interface.
    pub fn egress(&self) -> DirId {
        2 * self.link + self.side
    }
    /// Direction that arrives at the node through this interface.
    pub fn ingress(&self) -> DirId {
        2 * self.link + (1 - self.side)
    }
}

/// A point-to-point link.
#[derive(Clone, Debug)]
pub struct Link {
    /// Unique name (default `a--b`, with `#k` for parallel links).
    pub name: String,
    /// Interfaces at ends a and b.
    pub ends: [IfaceId; 2],
    /// Parameters of a->b and b->a.
    pub params: [LinkParams; 2],
    /// Stable key for random stream derivation.
    pub key: u64,
}

/// Global settings.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// Global random seed.
    pub seed: u64,
    /// Header sizes for IP size computation.
    pub headers: HeaderSizes,
    /// Geographic delay formula.
    pub geo: GeoSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            seed: 1,
            headers: HeaderSizes::default(),
            geo: GeoSettings::default(),
        }
    }
}

/// A resolved and validated topology with routing tables.
#[derive(Clone, Debug)]
pub struct Topology {
    /// Global settings.
    pub settings: Settings,
    /// Nodes.
    pub nodes: Vec<Node>,
    /// Interfaces.
    pub interfaces: Vec<Interface>,
    /// Links.
    pub links: Vec<Link>,
    /// Routing table of each node.
    pub routes: Vec<RoutingTable>,
    /// Scheduled changes of link directions.
    pub timeline: Timeline,
    node_by_name: HashMap<String, NodeId>,
    addr_owner: HashMap<IpAddr, (NodeId, IfaceId)>,
}

impl Topology {
    /// Node by name.
    pub fn node_id(&self, name: &str) -> Option<NodeId> {
        self.node_by_name.get(name).copied()
    }

    /// Node and interface owning `ip`.
    pub fn owner(&self, ip: IpAddr) -> Option<(NodeId, IfaceId)> {
        self.addr_owner.get(&ip).copied()
    }

    /// True if `ip` is an address of `node`.
    pub fn is_local(&self, node: NodeId, ip: IpAddr) -> bool {
        self.addr_owner.get(&ip).is_some_and(|(n, _)| *n == node)
    }

    /// Addresses of the node named `name`, in interface order (`None`: no
    /// such node).
    pub fn addrs_of(&self, name: &str) -> Option<Vec<IpAddr>> {
        self.node_id(name).map(|n| self.node_addrs(n).collect())
    }

    /// First IPv4 address of the node named `name`.
    pub fn ipv4_of(&self, name: &str) -> Option<std::net::Ipv4Addr> {
        self.addrs_of(name)?.into_iter().find_map(|a| match a {
            IpAddr::V4(v) => Some(v),
            IpAddr::V6(_) => None,
        })
    }

    /// First IPv6 address of the node named `name`.
    pub fn ipv6_of(&self, name: &str) -> Option<std::net::Ipv6Addr> {
        self.addrs_of(name)?.into_iter().find_map(|a| match a {
            IpAddr::V6(v) => Some(v),
            IpAddr::V4(_) => None,
        })
    }

    /// All addresses of a node, in interface order.
    pub fn node_addrs(&self, node: NodeId) -> impl Iterator<Item = IpAddr> + '_ {
        self.nodes[node]
            .interfaces
            .iter()
            .flat_map(|&i| self.interfaces[i].addrs.iter().copied())
    }

    /// Number of link directions.
    pub fn direction_count(&self) -> usize {
        2 * self.links.len()
    }

    /// Parameters of a direction.
    pub fn dir_params(&self, d: DirId) -> &LinkParams {
        &self.links[d / 2].params[d % 2]
    }

    /// Node that sends on direction `d`.
    pub fn dir_from(&self, d: DirId) -> NodeId {
        self.interfaces[self.links[d / 2].ends[d % 2]].node
    }

    /// Interface at the receiving end of direction `d`.
    pub fn dir_ingress_iface(&self, d: DirId) -> IfaceId {
        self.links[d / 2].ends[1 - d % 2]
    }

    /// Node that receives from direction `d`.
    pub fn dir_to(&self, d: DirId) -> NodeId {
        self.interfaces[self.dir_ingress_iface(d)].node
    }

    /// `"a->b"` name of a direction, with node names.
    pub fn dir_name(&self, d: DirId) -> String {
        format!(
            "{}->{}",
            self.nodes[self.dir_from(d)].name,
            self.nodes[self.dir_to(d)].name
        )
    }

    /// Finds a direction by `"from->to"` (first link between the two nodes)
    /// or `"<link name>:a->b"` / `"<link name>:b->a"`.
    pub fn find_direction(&self, name: &str) -> Option<DirId> {
        if let Some((link, side)) = name.rsplit_once(':') {
            let l = self.links.iter().position(|l| l.name == link)?;
            return match side {
                "a->b" => Some(2 * l),
                "b->a" => Some(2 * l + 1),
                _ => None,
            };
        }
        let (from, to) = name.split_once("->")?;
        (0..self.direction_count()).find(|&d| {
            self.nodes[self.dir_from(d)].name == from && self.nodes[self.dir_to(d)].name == to
        })
    }

    /// Random stream seed of a direction.
    pub fn dir_seed(&self, d: DirId) -> DirectionSeed {
        DirectionSeed {
            global: self.settings.seed,
            link_key: self.links[d / 2].key,
            direction: (d % 2) as u64,
        }
    }

    /// Fresh state machines for every direction, in direction order.
    pub fn new_directions(&self) -> Vec<LinkDirection> {
        (0..self.direction_count())
            .map(|d| LinkDirection::new(self.dir_params(d).clone(), self.dir_seed(d)))
            .collect()
    }

    /// Egress direction from `node` towards `dst`.
    pub fn route(&self, node: NodeId, dst: IpAddr) -> Option<DirId> {
        self.routes[node]
            .lookup(dst)
            .map(|r| self.interfaces[r.iface].egress())
    }

    /// Source address a socket on `node` bound to an unspecified address
    /// uses towards `dst`: the first address of the egress interface of the
    /// same family, else the node's first address of that family.
    pub fn source_addr(&self, node: NodeId, dst: IpAddr) -> Option<IpAddr> {
        let fam = |a: &IpAddr| a.is_ipv6() == dst.is_ipv6();
        if let Some(r) = self.routes[node].lookup(dst)
            && let Some(a) = self.interfaces[r.iface].addrs.iter().find(|a| fam(a))
        {
            return Some(*a);
        }
        self.node_addrs(node).find(|a| fam(a))
    }

    /// Sum of the configured propagation delays along the routed path from
    /// `from` to the owner of `dst` (no jitter, no serialization), or `None`
    /// if there is no route. Used to size drain times.
    pub fn path_delay(&self, from: NodeId, dst: IpAddr) -> Option<u64> {
        let mut node = from;
        let mut total = 0u64;
        for _ in 0..self.nodes.len() + 1 {
            if self.is_local(node, dst) {
                return Some(total);
            }
            let d = self.route(node, dst)?;
            let p = self.dir_params(d);
            total +=
                p.delay + p.jitter.amount * 3 + p.reorder_delay * u64::from(!p.reorder.is_none());
            node = self.dir_to(d);
        }
        None
    }

    /// Human-readable description: nodes, interfaces, links, routes.
    pub fn describe(&self) -> String {
        use std::fmt::Write;
        let mut s = String::new();
        let _ = writeln!(s, "seed {}", self.settings.seed);
        let _ = writeln!(s, "\nnodes:");
        for n in &self.nodes {
            let loc = n
                .location
                .map(|p| format!(" at ({:.2}, {:.2})", p.lat, p.lon))
                .unwrap_or_default();
            let _ = writeln!(s, "  {} {}{}", n.kind.name(), n.name, loc);
            for &i in &n.interfaces {
                let ifc = &self.interfaces[i];
                let peer = self.links[ifc.link].ends[1 - ifc.side];
                let addrs: Vec<String> = ifc.addrs.iter().map(|a| a.to_string()).collect();
                let _ = writeln!(
                    s,
                    "    {} -> {} ({}) {}",
                    ifc.name,
                    self.nodes[self.interfaces[peer].node].name,
                    self.links[ifc.link].name,
                    if addrs.is_empty() {
                        "(no address)".to_string()
                    } else {
                        addrs.join(", ")
                    }
                );
            }
        }
        let _ = writeln!(s, "\nlinks:");
        for (l, link) in self.links.iter().enumerate() {
            let _ = writeln!(s, "  {}", link.name);
            for side in 0..2 {
                let _ = writeln!(
                    s,
                    "    {:<24} {}",
                    self.dir_name(2 * l + side),
                    link.params[side].summary()
                );
            }
        }
        if !self.timeline.events().is_empty() {
            let _ = writeln!(s, "\ntimeline:");
            for (dirs, e) in self.timeline.events() {
                let target = if dirs.len() == 2 && dirs[0] / 2 == dirs[1] / 2 {
                    self.links[dirs[0] / 2].name.clone()
                } else {
                    dirs.iter()
                        .map(|&d| self.dir_name(d))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let _ = writeln!(s, "  {target} {e}");
            }
        }
        let _ = writeln!(s, "\nroutes:");
        for (n, node) in self.nodes.iter().enumerate() {
            let _ = writeln!(s, "  {}:", node.name);
            let routes = self.routes[n].routes();
            if routes.is_empty() {
                let _ = writeln!(s, "    (none)");
            }
            for r in routes {
                let ifc = &self.interfaces[r.iface];
                let next = self.dir_to(ifc.egress());
                let origin = match r.origin {
                    RouteOrigin::Auto => format!("cost {}", r.cost),
                    RouteOrigin::Static => "static".to_string(),
                };
                let _ = writeln!(
                    s,
                    "    {:<28} via {} ({}) {}",
                    r.prefix.to_string(),
                    self.nodes[next].name,
                    ifc.name,
                    origin
                );
            }
        }
        s
    }
}

/// Location of a node in the builder.
#[derive(Clone, Debug, PartialEq)]
pub enum Location {
    /// Coordinates.
    Point(GeoPoint),
    /// Name from the built-in city table.
    City(String),
}

#[derive(Clone, Debug)]
struct NodeDef {
    name: String,
    kind: NodeKind,
    addrs: Vec<IpAddr>,
    location: Option<Location>,
    udp_checksum: bool,
}

/// One end of a link in the builder.
#[derive(Clone, Debug, Default)]
struct EndDef {
    node: String,
    addrs: Vec<IpAddr>,
}

#[derive(Clone, Debug, Default)]
struct LinkDef {
    name: Option<String>,
    ends: [EndDef; 2],
    profile: Option<String>,
    both: LinkOverrides,
    dirs: [LinkOverrides; 2],
}

/// Next hop of a static route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Via {
    /// The interface towards this neighbour (must be unique).
    Neighbor(String),
    /// The node's interface with this name (`ethN`).
    Interface(String),
}

#[derive(Clone, Debug)]
struct RouteDef {
    node: String,
    prefix: Prefix,
    via: Via,
}

/// Builds a [`Topology`]. Has the same power as the configuration file,
/// which is parsed into a builder.
#[derive(Clone, Debug, Default)]
pub struct TopologyBuilder {
    settings: Settings,
    defaults: LinkOverrides,
    profiles: Vec<Profile>,
    nodes: Vec<NodeDef>,
    links: Vec<LinkDef>,
    routes: Vec<RouteDef>,
    events: Vec<Event>,
}

/// Handle to set properties of a node being built.
#[derive(Debug)]
pub struct NodeBuilder<'a>(&'a mut NodeDef);

impl NodeBuilder<'_> {
    /// Adds an address (assigned to the node's first interface, `eth0`).
    pub fn ip(self, ip: IpAddr) -> Self {
        self.0.addrs.push(ip);
        self
    }
    /// Sets the location.
    pub fn location(self, p: GeoPoint) -> Self {
        self.0.location = Some(Location::Point(p));
        self
    }
    /// Sets the location from the built-in city table.
    pub fn city(self, name: &str) -> Self {
        self.0.location = Some(Location::City(name.into()));
        self
    }
    /// Hosts: whether corrupted datagrams are dropped (default true).
    pub fn udp_checksum(self, on: bool) -> Self {
        self.0.udp_checksum = on;
        self
    }
}

/// Handle to set properties of a link being built.
#[derive(Debug)]
pub struct LinkBuilder<'a>(&'a mut LinkDef);

impl LinkBuilder<'_> {
    /// Sets the link name.
    pub fn name(self, name: &str) -> Self {
        self.0.name = Some(name.into());
        self
    }
    /// Uses a named profile (built-in or added with
    /// [`TopologyBuilder::profile`]).
    pub fn profile(self, name: &str) -> Self {
        self.0.profile = Some(name.into());
        self
    }
    /// Parameters for both directions (merged over earlier calls).
    pub fn params(self, o: LinkOverrides) -> Self {
        self.0.both.merge(&o);
        self
    }
    /// Parameters for a->b.
    pub fn a_to_b(self, o: LinkOverrides) -> Self {
        self.0.dirs[0].merge(&o);
        self
    }
    /// Parameters for b->a.
    pub fn b_to_a(self, o: LinkOverrides) -> Self {
        self.0.dirs[1].merge(&o);
        self
    }
    /// Address of the interface at end a.
    pub fn a_ip(self, ip: IpAddr) -> Self {
        self.0.ends[0].addrs.push(ip);
        self
    }
    /// Address of the interface at end b.
    pub fn b_ip(self, ip: IpAddr) -> Self {
        self.0.ends[1].addrs.push(ip);
        self
    }
}

fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

impl TopologyBuilder {
    /// Empty builder with default settings (seed 1).
    pub fn new() -> TopologyBuilder {
        TopologyBuilder::default()
    }

    /// Sets the global seed.
    pub fn seed(&mut self, seed: u64) -> &mut Self {
        self.settings.seed = seed;
        self
    }

    /// Sets the header sizes.
    pub fn headers(&mut self, h: HeaderSizes) -> &mut Self {
        self.settings.headers = h;
        self
    }

    /// Sets the geographic formula parameters.
    pub fn geo(&mut self, g: GeoSettings) -> &mut Self {
        self.settings.geo = g;
        self
    }

    /// Merges parameters into the defaults applied to every link.
    pub fn defaults(&mut self, o: LinkOverrides) -> &mut Self {
        self.defaults.merge(&o);
        self
    }

    /// Adds a custom profile.
    pub fn profile(&mut self, p: Profile) -> &mut Self {
        self.profiles.push(p);
        self
    }

    fn add_node(&mut self, name: &str, kind: NodeKind) -> NodeBuilder<'_> {
        self.nodes.push(NodeDef {
            name: name.into(),
            kind,
            addrs: Vec::new(),
            location: None,
            udp_checksum: true,
        });
        NodeBuilder(self.nodes.last_mut().expect("just pushed"))
    }

    /// Adds a host.
    pub fn host(&mut self, name: &str) -> NodeBuilder<'_> {
        self.add_node(name, NodeKind::Host)
    }

    /// Adds a router.
    pub fn router(&mut self, name: &str) -> NodeBuilder<'_> {
        self.add_node(name, NodeKind::Router)
    }

    /// Adds a link between two nodes (by name).
    pub fn link(&mut self, a: &str, b: &str) -> LinkBuilder<'_> {
        self.links.push(LinkDef {
            ends: [
                EndDef {
                    node: a.into(),
                    addrs: vec![],
                },
                EndDef {
                    node: b.into(),
                    addrs: vec![],
                },
            ],
            ..LinkDef::default()
        });
        LinkBuilder(self.links.last_mut().expect("just pushed"))
    }

    /// Adds a static route.
    pub fn route(&mut self, node: &str, prefix: Prefix, via: Via) -> &mut Self {
        self.routes.push(RouteDef {
            node: node.into(),
            prefix,
            via,
        });
        self
    }

    /// Schedules an event (design section 5, timeline).
    pub fn event(&mut self, e: Event) -> &mut Self {
        self.events.push(e);
        self
    }

    fn find_profile(&self, name: &str) -> Option<Profile> {
        self.profiles
            .iter()
            .find(|p| p.name == name)
            .cloned()
            .or_else(|| profiles::builtin(name))
    }

    /// Overrides of a profile chain for one side, base first.
    fn profile_layers(
        &self,
        name: &str,
        side: usize,
        path: &str,
    ) -> Result<Vec<LinkOverrides>, ConfigError> {
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut cur = Some(name.to_string());
        while let Some(n) = cur {
            if !seen.insert(n.clone()) {
                return Err(ConfigError::new(
                    path,
                    format!("profile '{n}' has a cyclic base"),
                ));
            }
            let p = self.find_profile(&n).ok_or_else(|| {
                ConfigError::new(
                    path,
                    format!(
                        "unknown profile '{n}' (built-in: {})",
                        profiles::BUILTIN_NAMES.join(", ")
                    ),
                )
            })?;
            cur = p.base.clone();
            chain.push(p);
        }
        let mut layers = Vec::new();
        for p in chain.iter().rev() {
            layers.push(p.both.clone());
            layers.push(if side == 0 {
                p.a_to_b.clone()
            } else {
                p.b_to_a.clone()
            });
        }
        Ok(layers)
    }

    /// Validates everything and computes routes.
    pub fn build(&self) -> Result<Topology, ConfigError> {
        self.settings
            .geo
            .validate()
            .map_err(|e| ConfigError::new("simulation.geo", e))?;
        for p in &self.profiles {
            let path = format!("profiles.{}", p.name);
            if !valid_name(&p.name) {
                return Err(ConfigError::new(path, "invalid profile name"));
            }
            if profiles::builtin(&p.name).is_some() {
                return Err(ConfigError::new(
                    path,
                    format!(
                        "profile '{}' would shadow the built-in profile of the same name; \
                         choose another name and use base = \"{}\"",
                        p.name, p.name
                    ),
                ));
            }
            if self.profiles.iter().filter(|q| q.name == p.name).count() > 1 {
                return Err(ConfigError::new(path, "duplicate profile name"));
            }
        }

        // Nodes.
        let mut nodes = Vec::with_capacity(self.nodes.len());
        let mut node_by_name = HashMap::new();
        let (mut hosts_seen, mut routers_seen) = (0, 0);
        for def in &self.nodes {
            let path = match def.kind {
                NodeKind::Host => {
                    hosts_seen += 1;
                    format!("host[{}]", hosts_seen - 1)
                }
                NodeKind::Router => {
                    routers_seen += 1;
                    format!("router[{}]", routers_seen - 1)
                }
            };
            if !valid_name(&def.name) {
                return Err(ConfigError::new(
                    format!("{path}.name"),
                    format!(
                        "invalid name '{}': use letters, digits, '-', '_' and '.'",
                        def.name
                    ),
                ));
            }
            if node_by_name.insert(def.name.clone(), nodes.len()).is_some() {
                return Err(ConfigError::new(
                    format!("{path}.name"),
                    format!("duplicate node name '{}'", def.name),
                ));
            }
            let location = match &def.location {
                None => None,
                Some(Location::Point(p)) => {
                    p.validate()
                        .map_err(|e| ConfigError::new(format!("{path}.location"), e))?;
                    Some(*p)
                }
                Some(Location::City(c)) => Some(city(c).ok_or_else(|| {
                    ConfigError::new(
                        format!("{path}.location"),
                        format!("unknown city '{c}'; give {{ lat = .., lon = .. }} instead"),
                    )
                })?),
            };
            nodes.push(Node {
                name: def.name.clone(),
                kind: def.kind,
                interfaces: Vec::new(),
                location,
                udp_checksum: def.udp_checksum,
            });
        }
        let node_path = |n: NodeId| -> String {
            let kind = self.nodes[n].kind;
            let idx = self.nodes[..n].iter().filter(|d| d.kind == kind).count();
            format!("{}[{}]", kind.name(), idx)
        };

        // Links and interfaces.
        let mut interfaces: Vec<Interface> = Vec::new();
        let mut links: Vec<Link> = Vec::new();
        let mut pair_count: HashMap<(String, String), u32> = HashMap::new();
        let mut link_names = HashSet::new();
        for (l, def) in self.links.iter().enumerate() {
            let path = format!("link[{l}]");
            let mut ends = [0usize; 2];
            let mut end_nodes = [0usize; 2];
            for (side, slot) in end_nodes.iter_mut().enumerate() {
                let key = if side == 0 { "a" } else { "b" };
                *slot = *node_by_name.get(&def.ends[side].node).ok_or_else(|| {
                    ConfigError::new(
                        format!("{path}.{key}"),
                        format!("unknown node '{}'", def.ends[side].node),
                    )
                })?;
            }
            if end_nodes[0] == end_nodes[1] {
                return Err(ConfigError::new(
                    path,
                    "a link must connect two different nodes",
                ));
            }
            for side in 0..2 {
                let n = end_nodes[side];
                let iface = interfaces.len();
                interfaces.push(Interface {
                    node: n,
                    name: format!("eth{}", nodes[n].interfaces.len()),
                    link: l,
                    side,
                    addrs: def.ends[side].addrs.clone(),
                });
                nodes[n].interfaces.push(iface);
                ends[side] = iface;
            }
            let (an, bn) = (
                nodes[end_nodes[0]].name.clone(),
                nodes[end_nodes[1]].name.clone(),
            );
            let ordinal = {
                let c = pair_count.entry((an.clone(), bn.clone())).or_insert(0);
                *c += 1;
                *c
            };
            let name = match &def.name {
                Some(n) => {
                    if !valid_name(n) {
                        return Err(ConfigError::new(
                            format!("{path}.name"),
                            "invalid link name",
                        ));
                    }
                    n.clone()
                }
                None if ordinal == 1 => format!("{an}--{bn}"),
                None => format!("{an}--{bn}#{ordinal}"),
            };
            if !link_names.insert(name.clone()) {
                return Err(ConfigError::new(
                    format!("{path}.name"),
                    format!("duplicate link name '{name}'"),
                ));
            }
            let key = fnv1a(format!("{an}|{bn}|{ordinal}").as_bytes());

            // Parameters.
            let geo_delay = || -> Result<u64, String> {
                let la = nodes[end_nodes[0]].location;
                let lb = nodes[end_nodes[1]].location;
                match (la, lb) {
                    (Some(a), Some(b)) => Ok(self.settings.geo.delay_ns(a, b)),
                    _ => Err(format!(
                        "delay = \"geo\" needs locations on both '{an}' and '{bn}'"
                    )),
                }
            };
            let mut params = [LinkParams::default(), LinkParams::default()];
            for (side, p) in params.iter_mut().enumerate() {
                let dir = if side == 0 { "a_to_b" } else { "b_to_a" };
                let mut layers: Vec<(String, LinkOverrides)> =
                    vec![("defaults".into(), self.defaults.clone())];
                if let Some(prof) = &def.profile {
                    for o in self.profile_layers(prof, side, &format!("{path}.profile"))? {
                        layers.push((format!("{path}.profile"), o));
                    }
                }
                layers.push((path.clone(), def.both.clone()));
                layers.push((format!("{path}.{dir}"), def.dirs[side].clone()));
                for (lpath, o) in &layers {
                    o.apply_to(p, &geo_delay)
                        .map_err(|e| ConfigError::new(lpath.clone(), e))?;
                }
                p.validate()
                    .map_err(|e| ConfigError::new(format!("{path}.{dir}"), e))?;
            }
            links.push(Link {
                name,
                ends,
                params,
                key,
            });
        }

        // Node-level addresses.
        for (n, def) in self.nodes.iter().enumerate() {
            if def.addrs.is_empty() {
                continue;
            }
            // Node-level addresses belong to the first interface (eth0); with
            // the weak host model the node accepts them on any interface.
            let Some(&first) = nodes[n].interfaces.first() else {
                return Err(ConfigError::new(
                    format!("{}.ip", node_path(n)),
                    format!("node '{}' has addresses but no links", def.name),
                ));
            };
            interfaces[first].addrs.extend(def.addrs.iter().copied());
        }

        // Address validation and ownership.
        let mut addr_owner: HashMap<IpAddr, (NodeId, IfaceId)> = HashMap::new();
        for (i, ifc) in interfaces.iter().enumerate() {
            for a in &ifc.addrs {
                let path = format!("{} ({})", node_path(ifc.node), nodes[ifc.node].name);
                if a.is_unspecified() || a.is_multicast() || a.is_loopback() {
                    return Err(ConfigError::new(
                        path,
                        format!("address {a} cannot be assigned to an interface"),
                    ));
                }
                if let Some((other, _)) = addr_owner.insert(*a, (ifc.node, i)) {
                    return Err(ConfigError::new(
                        path,
                        format!("address {a} is already used by '{}'", nodes[other].name),
                    ));
                }
            }
        }
        // Automatic addresses for hosts without any.
        let mut next_auto: u32 = u32::from(Ipv4Addr::new(10, 0, 0, 1));
        for (n, node) in nodes.iter().enumerate() {
            if node.kind != NodeKind::Host || node.interfaces.is_empty() {
                continue;
            }
            let has_addr = node
                .interfaces
                .iter()
                .any(|&i| !interfaces[i].addrs.is_empty());
            if has_addr {
                continue;
            }
            let addr = loop {
                let a = IpAddr::V4(Ipv4Addr::from(next_auto));
                next_auto += 1;
                if (next_auto & 0xFF) == 0xFF {
                    next_auto += 2; // skip .255 and .0
                }
                if !addr_owner.contains_key(&a) {
                    break a;
                }
            };
            let i = node.interfaces[0];
            interfaces[i].addrs.push(addr);
            addr_owner.insert(addr, (n, i));
        }

        // Automatic routes.
        let edges: Vec<Edge> = links
            .iter()
            .enumerate()
            .flat_map(|(l, link)| {
                let ifs = &interfaces;
                (0..2).map(move |side| Edge {
                    from: ifs[link.ends[side]].node,
                    to: ifs[link.ends[1 - side]].node,
                    iface: link.ends[side],
                    link: l,
                    cost: link.params[side].routing_cost(),
                })
            })
            .collect();
        let mut routes = vec![RoutingTable::new(); nodes.len()];
        for (src, table) in routes.iter_mut().enumerate() {
            let best = shortest_paths(nodes.len(), &edges, src, &|n| {
                nodes[n].kind == NodeKind::Router
            });
            for (dst, label) in best.iter().enumerate() {
                let Some(label) = label else { continue };
                for &i in &nodes[dst].interfaces {
                    for &a in &interfaces[i].addrs {
                        table.insert(Route {
                            prefix: Prefix::host(a),
                            iface: label.first_iface,
                            cost: label.cost,
                            origin: RouteOrigin::Auto,
                        });
                    }
                }
            }
        }

        // Static routes.
        for (k, r) in self.routes.iter().enumerate() {
            let path = format!("route[{k}]");
            let n = *node_by_name.get(&r.node).ok_or_else(|| {
                ConfigError::new(format!("{path}.node"), format!("unknown node '{}'", r.node))
            })?;
            let iface = match &r.via {
                Via::Interface(name) => *nodes[n]
                    .interfaces
                    .iter()
                    .find(|&&i| interfaces[i].name == *name)
                    .ok_or_else(|| {
                        ConfigError::new(
                            format!("{path}.interface"),
                            format!("node '{}' has no interface '{name}'", r.node),
                        )
                    })?,
                Via::Neighbor(nb) => {
                    let cands: Vec<IfaceId> = nodes[n]
                        .interfaces
                        .iter()
                        .copied()
                        .filter(|&i| {
                            let peer = links[interfaces[i].link].ends[1 - interfaces[i].side];
                            nodes[interfaces[peer].node].name == *nb
                        })
                        .collect();
                    match cands.len() {
                        1 => cands[0],
                        0 => {
                            return Err(ConfigError::new(
                                format!("{path}.via"),
                                format!("'{nb}' is not a neighbour of '{}'", r.node),
                            ));
                        }
                        _ => {
                            return Err(ConfigError::new(
                                format!("{path}.via"),
                                format!(
                                    "'{}' has several links to '{nb}'; use interface = \"ethN\"",
                                    r.node
                                ),
                            ));
                        }
                    }
                }
            };
            routes[n].insert(Route {
                prefix: r.prefix,
                iface,
                cost: 0,
                origin: RouteOrigin::Static,
            });
        }

        let mut topo = Topology {
            settings: self.settings.clone(),
            nodes,
            interfaces,
            links,
            routes,
            timeline: Timeline::default(),
            node_by_name,
            addr_owner,
        };

        // Timeline.
        let mut resolved = Vec::with_capacity(self.events.len());
        for (k, e) in self.events.iter().enumerate() {
            let path = format!("event[{k}]");
            let dirs = match &e.target {
                Target::Link(name) => {
                    let l = topo
                        .links
                        .iter()
                        .position(|l| l.name == *name)
                        .ok_or_else(|| {
                            ConfigError::new(
                                format!("{path}.link"),
                                format!("unknown link '{name}'"),
                            )
                        })?;
                    vec![2 * l, 2 * l + 1]
                }
                Target::Direction(name) => vec![topo.find_direction(name).ok_or_else(|| {
                    ConfigError::new(
                        format!("{path}.direction"),
                        format!("unknown direction '{name}' (use \"from->to\" or \"<link>:a->b\")"),
                    )
                })?],
            };
            resolved.push((dirs, e.clone()));
        }
        let geo = |d: DirId| -> Result<u64, String> {
            let (a, b) = (topo.dir_from(d), topo.dir_to(d));
            match (topo.nodes[a].location, topo.nodes[b].location) {
                (Some(x), Some(y)) => Ok(topo.settings.geo.delay_ns(x, y)),
                _ => Err("delay = \"geo\" needs locations on both ends".into()),
            }
        };
        let base = |d: DirId| topo.dir_params(d).clone();
        let timeline = Timeline::build(&resolved, &base, &geo)
            .map_err(|(k, m)| ConfigError::new(format!("event[{k}]"), m))?;
        topo.timeline = timeline;
        Ok(topo)
    }
}
