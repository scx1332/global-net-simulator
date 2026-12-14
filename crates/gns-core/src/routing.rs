//! Prefixes, routing tables with longest-prefix match, and automatic route
//! computation (design section 8).

use serde::Serialize;
use std::collections::HashMap;
use std::fmt;
use std::net::IpAddr;
use std::str::FromStr;

/// An IP prefix (network address and length). The address is stored masked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Prefix {
    addr: IpAddr,
    len: u8,
}

fn mask_v4(a: u32, len: u8) -> u32 {
    if len == 0 {
        0
    } else {
        a & (u32::MAX << (32 - len as u32))
    }
}

fn mask_v6(a: u128, len: u8) -> u128 {
    if len == 0 {
        0
    } else {
        a & (u128::MAX << (128 - len as u32))
    }
}

impl Prefix {
    /// Prefix of `addr` with `len` bits; host bits are cleared.
    pub fn new(addr: IpAddr, len: u8) -> Result<Prefix, String> {
        let max = if addr.is_ipv4() { 32 } else { 128 };
        if len > max {
            return Err(format!("prefix length {len} exceeds {max}"));
        }
        let addr = match addr {
            IpAddr::V4(a) => IpAddr::V4(mask_v4(u32::from(a), len).into()),
            IpAddr::V6(a) => IpAddr::V6(mask_v6(u128::from(a), len).into()),
        };
        Ok(Prefix { addr, len })
    }

    /// Host prefix (`/32` or `/128`).
    pub fn host(addr: IpAddr) -> Prefix {
        Prefix {
            addr,
            len: if addr.is_ipv4() { 32 } else { 128 },
        }
    }

    /// Network address.
    pub fn addr(&self) -> IpAddr {
        self.addr
    }

    /// Prefix length.
    pub fn len(&self) -> u8 {
        self.len
    }

    /// True for a zero-length prefix (default route).
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// True if `ip` is inside the prefix.
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip) {
            (IpAddr::V4(n), IpAddr::V4(a)) => mask_v4(u32::from(a), self.len) == u32::from(n),
            (IpAddr::V6(n), IpAddr::V6(a)) => mask_v6(u128::from(a), self.len) == u128::from(n),
            _ => false,
        }
    }
}

impl fmt::Display for Prefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.len)
    }
}

impl FromStr for Prefix {
    type Err = String;
    fn from_str(s: &str) -> Result<Prefix, String> {
        let (a, l) = match s.split_once('/') {
            Some((a, l)) => (a, Some(l)),
            None => (s, None),
        };
        let addr: IpAddr = a
            .trim()
            .parse()
            .map_err(|_| format!("invalid address in prefix '{s}'"))?;
        let len = match l {
            Some(l) => l
                .trim()
                .parse::<u8>()
                .map_err(|_| format!("invalid length in prefix '{s}'"))?,
            None => {
                if addr.is_ipv4() {
                    32
                } else {
                    128
                }
            }
        };
        Prefix::new(addr, len)
    }
}

/// Where a route came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RouteOrigin {
    /// Computed from the topology.
    Auto,
    /// Given in the configuration.
    Static,
}

/// One routing table entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route {
    /// Destination prefix.
    pub prefix: Prefix,
    /// Egress interface.
    pub iface: usize,
    /// Path cost (automatic routes; 0 for static routes).
    pub cost: u64,
    /// Origin.
    pub origin: RouteOrigin,
}

/// Routing table of one node: longest-prefix match over one hash map per
/// prefix length present.
#[derive(Clone, Debug, Default)]
pub struct RoutingTable {
    v4: Vec<(u8, HashMap<u32, Route>)>,
    v6: Vec<(u8, HashMap<u128, Route>)>,
}

impl RoutingTable {
    /// Empty table.
    pub fn new() -> RoutingTable {
        RoutingTable::default()
    }

    /// Inserts a route. A static route replaces an existing route with the
    /// same prefix; an automatic route never replaces a static one.
    pub fn insert(&mut self, route: Route) {
        fn ins<K: std::hash::Hash + Eq>(
            levels: &mut Vec<(u8, HashMap<K, Route>)>,
            len: u8,
            key: K,
            route: Route,
        ) {
            let pos = match levels.iter().position(|(l, _)| *l == len) {
                Some(p) => p,
                None => {
                    levels.push((len, HashMap::new()));
                    levels.sort_by_key(|l| std::cmp::Reverse(l.0));
                    levels
                        .iter()
                        .position(|(l, _)| *l == len)
                        .expect("just inserted")
                }
            };
            let map = &mut levels[pos].1;
            match map.get(&key) {
                Some(existing)
                    if existing.origin == RouteOrigin::Static
                        && route.origin == RouteOrigin::Auto => {}
                _ => {
                    map.insert(key, route);
                }
            }
        }
        match route.prefix.addr {
            IpAddr::V4(a) => ins(&mut self.v4, route.prefix.len, u32::from(a), route),
            IpAddr::V6(a) => ins(&mut self.v6, route.prefix.len, u128::from(a), route),
        }
    }

    /// Longest-prefix match.
    pub fn lookup(&self, ip: IpAddr) -> Option<&Route> {
        match ip {
            IpAddr::V4(a) => {
                let a = u32::from(a);
                self.v4.iter().find_map(|(len, m)| m.get(&mask_v4(a, *len)))
            }
            IpAddr::V6(a) => {
                let a = u128::from(a);
                self.v6.iter().find_map(|(len, m)| m.get(&mask_v6(a, *len)))
            }
        }
    }

    /// All routes, sorted by address family, prefix length (longest first)
    /// and address.
    pub fn routes(&self) -> Vec<Route> {
        let mut v: Vec<Route> = self
            .v4
            .iter()
            .flat_map(|(_, m)| m.values().copied())
            .chain(self.v6.iter().flat_map(|(_, m)| m.values().copied()))
            .collect();
        v.sort_by(|a, b| {
            (
                a.prefix.addr.is_ipv6(),
                std::cmp::Reverse(a.prefix.len),
                a.prefix.addr,
            )
                .cmp(&(
                    b.prefix.addr.is_ipv6(),
                    std::cmp::Reverse(b.prefix.len),
                    b.prefix.addr,
                ))
        });
        v
    }

    /// Number of routes.
    pub fn len(&self) -> usize {
        self.v4.iter().map(|(_, m)| m.len()).sum::<usize>()
            + self.v6.iter().map(|(_, m)| m.len()).sum::<usize>()
    }

    /// True if the table has no routes.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A directed edge for path computation: a link direction.
#[derive(Clone, Copy, Debug)]
pub struct Edge {
    /// Sending node.
    pub from: usize,
    /// Receiving node.
    pub to: usize,
    /// Egress interface at `from`.
    pub iface: usize,
    /// Link index (tie breaker).
    pub link: usize,
    /// Cost.
    pub cost: u64,
}

/// Best path from a source to a node: (cost, hops, first-hop link, first-hop
/// interface). Compared lexicographically on the first three.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PathLabel {
    /// Sum of direction costs.
    pub cost: u64,
    /// Number of hops.
    pub hops: u32,
    /// Index of the first link on the path.
    pub first_link: usize,
    /// Egress interface of the first hop at the source.
    pub first_iface: usize,
}

impl PathLabel {
    fn key(&self) -> (u64, u32, usize) {
        (self.cost, self.hops, self.first_link)
    }
}

/// Dijkstra from `source` over `edges`. Nodes for which `forwards` is false
/// (hosts) can end a path but not be crossed. Returns the best label of every
/// node (`None`: unreachable or the source itself).
pub fn shortest_paths(
    nodes: usize,
    edges: &[Edge],
    source: usize,
    forwards: &dyn Fn(usize) -> bool,
) -> Vec<Option<PathLabel>> {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;
    type Heap = BinaryHeap<Reverse<((u64, u32, usize), usize)>>;

    let mut out_edges: Vec<Vec<&Edge>> = vec![Vec::new(); nodes];
    for e in edges {
        out_edges[e.from].push(e);
    }
    let mut best: Vec<Option<PathLabel>> = vec![None; nodes];
    let mut done = vec![false; nodes];
    let mut heap = BinaryHeap::new();
    done[source] = true;
    let relax = |e: &Edge, label: PathLabel, best: &mut Vec<Option<PathLabel>>, heap: &mut Heap| {
        if e.to == source {
            return;
        }
        let better = match best[e.to] {
            None => true,
            Some(b) => label.key() < b.key(),
        };
        if better {
            best[e.to] = Some(label);
            heap.push(Reverse((label.key(), e.to)));
        }
    };
    for e in &out_edges[source] {
        let label = PathLabel {
            cost: e.cost,
            hops: 1,
            first_link: e.link,
            first_iface: e.iface,
        };
        relax(e, label, &mut best, &mut heap);
    }
    while let Some(Reverse((key, n))) = heap.pop() {
        if done[n] {
            continue;
        }
        let label = best[n].expect("labelled");
        if label.key() != key {
            continue;
        }
        done[n] = true;
        if !forwards(n) {
            continue;
        }
        for e in &out_edges[n] {
            if done[e.to] {
                continue;
            }
            let next = PathLabel {
                cost: label.cost.saturating_add(e.cost),
                hops: label.hops + 1,
                first_link: label.first_link,
                first_iface: label.first_iface,
            };
            relax(e, next, &mut best, &mut heap);
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(p: &str, iface: usize, origin: RouteOrigin) -> Route {
        Route {
            prefix: p.parse().unwrap(),
            iface,
            cost: 0,
            origin,
        }
    }

    #[test]
    fn longest_prefix_match() {
        let mut t = RoutingTable::new();
        t.insert(r("0.0.0.0/0", 0, RouteOrigin::Static));
        t.insert(r("10.0.0.0/8", 1, RouteOrigin::Static));
        t.insert(r("10.1.0.0/16", 2, RouteOrigin::Static));
        t.insert(r("10.1.2.3/32", 3, RouteOrigin::Auto));
        t.insert(r("fd00::/8", 4, RouteOrigin::Static));
        let look = |s: &str| t.lookup(s.parse().unwrap()).map(|r| r.iface);
        assert_eq!(look("10.1.2.3"), Some(3));
        assert_eq!(look("10.1.2.4"), Some(2));
        assert_eq!(look("10.2.0.1"), Some(1));
        assert_eq!(look("192.0.2.1"), Some(0));
        assert_eq!(look("fd12::1"), Some(4));
        assert_eq!(look("2001:db8::1"), None);
        assert_eq!(t.len(), 5);
    }

    #[test]
    fn static_beats_auto_at_equal_length() {
        let mut t = RoutingTable::new();
        t.insert(r("10.0.0.1/32", 1, RouteOrigin::Static));
        t.insert(r("10.0.0.1/32", 2, RouteOrigin::Auto));
        assert_eq!(t.lookup("10.0.0.1".parse().unwrap()).unwrap().iface, 1);
        t.insert(r("10.0.0.2/32", 2, RouteOrigin::Auto));
        t.insert(r("10.0.0.2/32", 3, RouteOrigin::Static));
        assert_eq!(t.lookup("10.0.0.2".parse().unwrap()).unwrap().iface, 3);
    }

    #[test]
    fn prefix_parsing() {
        let p: Prefix = "10.1.2.3/16".parse().unwrap();
        assert_eq!(p.to_string(), "10.1.0.0/16");
        assert!(p.contains("10.1.200.1".parse().unwrap()));
        assert!(!p.contains("10.2.0.1".parse().unwrap()));
        assert!("10.0.0.0/33".parse::<Prefix>().is_err());
        assert_eq!("fd00::1".parse::<Prefix>().unwrap().len(), 128);
    }

    #[test]
    fn dijkstra_prefers_low_cost_then_fewer_hops() {
        // 0 -- 1 -- 3 (cost 1 + 1) and 0 -- 2 -- 3 (cost 1 + 1) and 0 -- 3 (cost 2)
        let e = |from, to, link, cost| Edge {
            from,
            to,
            iface: link,
            link,
            cost,
        };
        let edges = [
            e(0, 1, 0, 1),
            e(1, 3, 1, 1),
            e(0, 2, 2, 1),
            e(2, 3, 3, 1),
            e(0, 3, 4, 2),
        ];
        let best = shortest_paths(4, &edges, 0, &|_| true);
        let to3 = best[3].unwrap();
        assert_eq!((to3.cost, to3.hops, to3.first_link), (2, 1, 4));
        // Without the direct link, the tie goes to the lower first-hop link.
        let best = shortest_paths(4, &edges[..4], 0, &|_| true);
        assert_eq!(best[3].unwrap().first_link, 0);
        // Node 1 does not forward: path must go through 2.
        let best = shortest_paths(4, &edges[..4], 0, &|n| n != 1);
        assert_eq!(best[3].unwrap().first_link, 2);
    }
}
