//! Assignment of link directions to worker threads (design section 11,
//! placement).
//!
//! A packet crosses from one worker to another (a hand-off through an
//! inbox) whenever two consecutive directions of its path belong to
//! different workers. Hand-offs cost time and are the only source of late
//! admissions, so directions are grouped into units that a path crosses
//! without a hand-off:
//!
//! - a router's unit holds every direction leaving the router and the
//!   directions from attached hosts towards it;
//! - a link between two hosts is a unit of its own.
//!
//! Units are then assigned to workers: whole connected groups of units
//! when there are at least as many groups as workers, otherwise each
//! group's units are split in breadth-first order into contiguous chunks
//! of about equal expected load.

use gns_core::traffic::{FlowRate, FlowSpec, resolve_flow};
use gns_core::{DirId, NodeKind, Topology};
use std::collections::VecDeque;

/// How directions are assigned to workers when
/// [`RtConfig::link_workers`](crate::RtConfig::link_workers) is not given.
#[derive(Clone, Debug, PartialEq, Default)]
pub enum Placement {
    /// Group directions by router (see the module documentation) and
    /// balance the groups, all directions weighing the same.
    #[default]
    Auto,
    /// Like `Auto`, with the expected load of each direction (any unit, for
    /// example packets per second), indexed by direction.
    Weighted(Vec<f64>),
    /// Link `l` goes to worker `l % workers`.
    RoundRobin,
}

/// Largest number of workers chosen automatically.
pub const AUTO_WORKERS_MAX: usize = 4;

/// Units of directions and the adjacency between units.
fn units(topo: &Topology) -> (Vec<usize>, usize, Vec<Vec<usize>>) {
    let n_dirs = topo.direction_count();
    let mut unit_of_node = vec![usize::MAX; topo.nodes.len()];
    let mut count = 0;
    for (n, node) in topo.nodes.iter().enumerate() {
        if node.kind == NodeKind::Router {
            unit_of_node[n] = count;
            count += 1;
        }
    }
    let mut unit = vec![0; n_dirs];
    for l in 0..topo.links.len() {
        let (a, b) = (topo.dir_from(2 * l), topo.dir_to(2 * l));
        let host_host =
            topo.nodes[a].kind == NodeKind::Host && topo.nodes[b].kind == NodeKind::Host;
        let link_unit = if host_host {
            count += 1;
            count - 1
        } else {
            usize::MAX
        };
        for d in [2 * l, 2 * l + 1] {
            let from = topo.dir_from(d);
            let to = topo.dir_to(d);
            unit[d] = if topo.nodes[from].kind == NodeKind::Router {
                unit_of_node[from]
            } else if topo.nodes[to].kind == NodeKind::Router {
                unit_of_node[to]
            } else {
                link_unit
            };
        }
    }
    let mut adj = vec![Vec::new(); count];
    for l in 0..topo.links.len() {
        let (x, y) = (unit[2 * l], unit[2 * l + 1]);
        if x != y {
            adj[x].push(y);
            adj[y].push(x);
        }
    }
    (unit, count, adj)
}

/// Number of workers chosen when the configuration asks for automatic
/// selection: one per unit that may carry traffic, at most
/// [`AUTO_WORKERS_MAX`] and at most a quarter of the available processors
/// (at least one).
pub fn auto_workers(topo: &Topology, load: Option<&[f64]>) -> usize {
    let (unit, count, _) = units(topo);
    let mut busy = vec![false; count];
    for (d, &u) in unit.iter().enumerate() {
        if load.is_none_or(|l| l.get(d).copied().unwrap_or(0.0) > 0.0) {
            busy[u] = true;
        }
    }
    let busy = busy.iter().filter(|b| **b).count().max(1);
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    busy.min(AUTO_WORKERS_MAX).min((cpus / 4).max(1))
}

/// Worker of each direction.
pub fn assign(topo: &Topology, workers: usize, placement: &Placement) -> Vec<usize> {
    let workers = workers.max(1);
    let n_dirs = topo.direction_count();
    let load: Option<&[f64]> = match placement {
        Placement::RoundRobin => return (0..n_dirs).map(|d| (d / 2) % workers).collect(),
        Placement::Auto => None,
        Placement::Weighted(w) => Some(w),
    };
    let (unit, count, adj) = units(topo);
    if count == 0 {
        return vec![0; n_dirs];
    }
    let mut weight = vec![0.0f64; count];
    for (d, &u) in unit.iter().enumerate() {
        weight[u] += match load {
            None => 1.0,
            Some(l) => l.get(d).copied().unwrap_or(0.0).max(0.0),
        };
    }
    // A small floor keeps idle units from piling onto one worker.
    let total: f64 = weight.iter().sum();
    let floor = if total > 0.0 { total * 1e-6 } else { 1.0 };
    for w in &mut weight {
        *w += floor;
    }

    // Connected groups of units, each in breadth-first order.
    let mut group_of = vec![usize::MAX; count];
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for s in 0..count {
        if group_of[s] != usize::MAX {
            continue;
        }
        let g = groups.len();
        let mut order = Vec::new();
        let mut q = VecDeque::from([s]);
        group_of[s] = g;
        while let Some(u) = q.pop_front() {
            order.push(u);
            let mut next = adj[u].clone();
            next.sort_unstable();
            for v in next {
                if group_of[v] == usize::MAX {
                    group_of[v] = g;
                    q.push_back(v);
                }
            }
        }
        groups.push(order);
    }
    let gweight: Vec<f64> = groups
        .iter()
        .map(|g| g.iter().map(|&u| weight[u]).sum())
        .collect();

    let mut unit_worker = vec![0usize; count];
    let mut wload = vec![0.0f64; workers];
    if groups.len() >= workers {
        // Longest processing time first, whole groups.
        let mut idx: Vec<usize> = (0..groups.len()).collect();
        idx.sort_by(|&a, &b| gweight[b].total_cmp(&gweight[a]).then(a.cmp(&b)));
        for g in idx {
            let w = (0..workers)
                .min_by(|&a, &b| wload[a].total_cmp(&wload[b]).then(a.cmp(&b)))
                .expect("workers");
            wload[w] += gweight[g];
            for &u in &groups[g] {
                unit_worker[u] = w;
            }
        }
    } else {
        // Share the workers among groups in proportion to their weight
        // (largest remainders, at least one each), then cut each group's
        // breadth-first order into contiguous chunks.
        let gtotal: f64 = gweight.iter().sum();
        let spare = workers - groups.len();
        let exact: Vec<f64> = gweight.iter().map(|w| w / gtotal * spare as f64).collect();
        let mut share: Vec<usize> = exact.iter().map(|e| 1 + e.floor() as usize).collect();
        let mut left = workers - share.iter().sum::<usize>();
        let mut rem: Vec<usize> = (0..groups.len()).collect();
        rem.sort_by(|&a, &b| {
            (exact[b] - exact[b].floor())
                .total_cmp(&(exact[a] - exact[a].floor()))
                .then(a.cmp(&b))
        });
        for g in rem {
            if left == 0 {
                break;
            }
            share[g] += 1;
            left -= 1;
        }
        let mut next_worker = 0;
        for (g, order) in groups.iter().enumerate() {
            let k = share[g].min(order.len()).max(1);
            let target = gweight[g] / k as f64;
            let mut chunk = 0;
            let mut acc = 0.0;
            for (i, &u) in order.iter().enumerate() {
                let remaining_units = order.len() - i;
                let remaining_chunks = k - chunk;
                // Move to the next chunk when this one is full, but leave
                // at least one unit for every remaining chunk.
                if chunk + 1 < k
                    && (acc + weight[u] / 2.0 > target || remaining_units < remaining_chunks)
                    && acc > 0.0
                {
                    chunk += 1;
                    acc = 0.0;
                }
                acc += weight[u];
                unit_worker[u] = next_worker + chunk;
            }
            next_worker += share[g];
        }
    }
    unit.iter().map(|&u| unit_worker[u] % workers).collect()
}

/// Expected packet rate (packets per second) on every direction from a
/// set of flows, following the routes. Flows with rate `max` count with
/// the smallest finite rate on their path (or 1 packet per microsecond if
/// none). For [`Placement::Weighted`].
pub fn expected_load(topo: &Topology, flows: &[FlowSpec]) -> Vec<f64> {
    let mut load = vec![0.0; topo.direction_count()];
    for (i, f) in flows.iter().enumerate() {
        let Ok(ep) = resolve_flow(topo, f, i) else {
            continue;
        };
        let mut path: Vec<DirId> = Vec::new();
        let mut node = ep.from;
        while let Some(d) = topo.route(node, ep.dst.ip()) {
            if path.len() > 255 || path.contains(&d) {
                break;
            }
            path.push(d);
            node = topo.dir_to(d);
            if node == ep.to {
                break;
            }
        }
        let bits = (ep.ip_size * 8) as f64;
        let pps = match f.rate {
            FlowRate::Cbr(b) => b as f64 / bits,
            FlowRate::Max => path
                .iter()
                .filter_map(|&d| topo.dir_params(d).rate.as_bps())
                .min()
                .map_or(1e6, |b| b as f64 / bits),
        };
        for d in path {
            load[d] += pps;
        }
    }
    load
}

#[cfg(test)]
mod tests {
    use super::*;
    use gns_core::TopologyBuilder;

    fn dumbbell(clients: usize) -> Topology {
        let mut b = TopologyBuilder::new();
        b.router("left");
        b.router("right");
        b.link("left", "right");
        for i in 0..clients {
            b.host(&format!("c{i}"));
            b.host(&format!("s{i}"));
            b.link(&format!("c{i}"), "left");
            b.link(&format!("s{i}"), "right");
        }
        b.build().unwrap()
    }

    #[test]
    fn routers_keep_their_access_links() {
        let t = dumbbell(3);
        let a = assign(&t, 2, &Placement::Auto);
        let w = |name: &str| a[t.find_direction(name).unwrap()];
        // Directions towards and from a router's hosts stay with the router.
        assert_eq!(w("c0->left"), w("left->right"));
        assert_eq!(w("left->c2"), w("left->right"));
        assert_eq!(w("s1->right"), w("right->left"));
        assert_ne!(w("left->right"), w("right->left"));
    }

    #[test]
    fn disconnected_groups_stay_whole() {
        let mut b = TopologyBuilder::new();
        for i in 0..4 {
            b.host(&format!("a{i}"));
            b.host(&format!("b{i}"));
            b.link(&format!("a{i}"), &format!("b{i}"));
        }
        let t = b.build().unwrap();
        let a = assign(&t, 2, &Placement::Auto);
        for l in 0..4 {
            assert_eq!(a[2 * l], a[2 * l + 1]);
        }
        assert_eq!(a.iter().filter(|&&w| w == 0).count(), 4);
    }

    #[test]
    fn weighted_balances_load() {
        let mut b = TopologyBuilder::new();
        for i in 0..3 {
            b.host(&format!("a{i}"));
            b.host(&format!("b{i}"));
            b.link(&format!("a{i}"), &format!("b{i}"));
        }
        let t = b.build().unwrap();
        // Link 0 carries as much as links 1 and 2 together.
        let load = vec![2.0, 0.0, 1.0, 0.0, 1.0, 0.0];
        let a = assign(&t, 2, &Placement::Weighted(load));
        assert_ne!(a[0], a[2]);
        assert_eq!(a[2], a[4]);
    }
}
