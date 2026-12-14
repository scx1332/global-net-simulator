//! Configuration file, builder equivalence, profiles and geographic mode,
//! including error cases.

use gns_core::geo::{GeoSettings, city};
use gns_core::traffic::FlowRate;
use gns_core::units::QueueLimit;
use gns_core::{
    LinkOverrides, Rate, Selector, Simulation, Topology, TopologyBuilder, parse_config,
};
use std::path::PathBuf;
use std::time::Duration;

fn build(src: &str) -> Result<Topology, String> {
    parse_config(src)
        .and_then(|c| c.build())
        .map_err(|e| e.to_string())
}

fn err(src: &str) -> String {
    match build(src) {
        Ok(_) => panic!("expected an error for:\n{src}"),
        Err(e) => e,
    }
}

const PAIR: &str = r#"
[[host]]
name = "a"
ip = "10.0.0.1"
[[host]]
name = "b"
ip = "10.0.0.2"
"#;

fn with_link(link: &str) -> String {
    format!("{PAIR}\n[[link]]\na = \"a\"\nb = \"b\"\n{link}\n")
}

#[test]
fn examples_parse_and_build() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    let mut n = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "toml") {
            let cfg =
                gns_core::load_config(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            let topo = cfg
                .build()
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert!(!cfg.flows.is_empty(), "{}", path.display());
            // Every flow has a route.
            for f in &cfg.flows {
                let from = topo.node_id(&f.from).unwrap();
                let to = topo.node_id(&f.to).unwrap();
                let dst = topo.node_addrs(to).find(|a| a.is_ipv6() == f.ipv6).unwrap();
                assert!(
                    topo.route(from, dst).is_some(),
                    "{}: {}",
                    path.display(),
                    f.name
                );
            }
            assert!(!topo.describe().is_empty());
            n += 1;
        }
    }
    assert!(n >= 4);
}

#[test]
fn parameters_and_merge_order() {
    let src = format!(
        r#"
[defaults]
rate = "1gbit"
mtu = 9000
loss = "1%"

[profiles.slow]
base = "dsl"
loss = "2%"
[profiles.slow.b_to_a]
rate = "8mbit"

{PAIR}

[[link]]
a = "a"
b = "b"
profile = "slow"
delay = "5ms"
jitter = "1ms"
jitter_distribution = "normal"
jitter_correlation = "25%"
queue = "64KiB"
[link.a_to_b]
loss = {{ model = "every-nth", n = 10 }}
reorder = "1%"
reorder_delay = "2ms"
overhead = 38
"#
    );
    let t = build(&src).unwrap();
    let ab = &t.links[0].params[0];
    let ba = &t.links[0].params[1];
    // a->b: dsl uplink rate (1 mbit), link-level delay and queue, own loss.
    assert_eq!(ab.rate, Rate::mbit(1));
    assert_eq!(ab.delay, 5_000_000);
    assert_eq!(ab.queue, QueueLimit::Bytes(65536));
    assert_eq!(ab.mtu, 9000);
    assert_eq!(ab.loss, Selector::EveryNth { n: 10 });
    assert_eq!(ab.reorder, Selector::Bernoulli { p: 0.01 });
    assert_eq!(ab.reorder_delay, 2_000_000);
    assert_eq!(ab.overhead, 38);
    assert_eq!(ab.jitter.amount, 1_000_000);
    assert_eq!(ab.jitter.correlation, 0.25);
    // b->a: profile's own direction override beats its base.
    assert_eq!(ba.rate, Rate::mbit(8));
    assert_eq!(ba.loss, Selector::Bernoulli { p: 0.02 });
    assert_eq!(ba.overhead, 0);
}

#[test]
fn builder_and_file_are_equivalent() {
    let src = r#"
[simulation]
seed = 9
[[host]]
name = "a"
ip = ["10.0.0.1", "fd00::1"]
location = "London"
[[host]]
name = "b"
ip = "10.0.0.2"
location = { lat = 40.71, lon = -74.01 }
[[router]]
name = "r"
location = "Paris"
[[link]]
a = "a"
b = "r"
profile = "lan"
[[link]]
a = "r"
b = "b"
delay = "geo+1ms"
rate = "100mbit"
[link.b_to_a]
loss = { model = "gilbert-elliott", p = "1%", r = "10%" }
[[route]]
node = "r"
prefix = "192.0.2.0/24"
via = "b"
"#;
    let from_file = build(src).unwrap();
    let mut b = TopologyBuilder::new();
    b.seed(9);
    b.host("a")
        .ip("10.0.0.1".parse().unwrap())
        .ip("fd00::1".parse().unwrap())
        .city("London");
    b.host("b")
        .ip("10.0.0.2".parse().unwrap())
        .location(gns_core::geo::GeoPoint {
            lat: 40.71,
            lon: -74.01,
        });
    b.router("r").city("paris");
    b.link("a", "r").profile("lan");
    b.link("r", "b")
        .params(
            LinkOverrides::default()
                .geo_delay(Duration::from_millis(1))
                .rate(Rate::mbit(100)),
        )
        .b_to_a(LinkOverrides::default().loss(Selector::gilbert(0.01, 0.1)));
    b.route(
        "r",
        "192.0.2.0/24".parse().unwrap(),
        gns_core::Via::Neighbor("b".into()),
    );
    let from_builder = b.build().unwrap();
    assert_eq!(from_file.describe(), from_builder.describe());
    assert_eq!(from_file.links[1].params, from_builder.links[1].params);
}

#[test]
fn geographic_delay() {
    let src = r#"
[[router]]
name = "lon"
location = "London"
[[router]]
name = "nyc"
location = "New York"
[[link]]
a = "lon"
b = "nyc"
delay = "geo"
"#;
    let t = build(src).unwrap();
    let expected =
        GeoSettings::default().delay_ns(city("London").unwrap(), city("New York").unwrap());
    assert_eq!(t.links[0].params[0].delay, expected);
    assert_eq!(t.links[0].params[1].delay, expected);
    // A different route factor scales it.
    let t2 = build(&format!("[simulation.geo]\nroute_factor = 2.6\n{src}")).unwrap();
    let d2 = t2.links[0].params[0].delay as f64;
    assert!((d2 / expected as f64 - 2.0).abs() < 1e-6);
}

#[test]
fn flows_parse() {
    let c = parse_config(&format!(
        "{PAIR}\n[[link]]\na=\"a\"\nb=\"b\"\n[[flow]]\nfrom=\"a\"\nto=\"b\"\nrate=\"max\"\n\
         [[flow]]\nname=\"x\"\nfrom=\"b\"\nto=\"a\"\nrate=\"2mbit\"\nsize=100\nstart=\"1s\"\nduration=\"2s\"\nport=7000"
    ))
    .unwrap();
    assert_eq!(c.flows.len(), 2);
    assert_eq!(c.flows[0].rate, FlowRate::Max);
    assert_eq!(c.flows[1].rate, FlowRate::Cbr(2_000_000));
    assert_eq!(
        (c.flows[1].start, c.flows[1].duration, c.flows[1].port),
        (1_000_000_000, Some(2_000_000_000), 7000)
    );
}

#[test]
fn automatic_addresses() {
    let t = build(
        "[[host]]\nname=\"a\"\n[[host]]\nname=\"b\"\nip=\"10.0.0.1\"\n[[host]]\nname=\"c\"\n\
         [[router]]\nname=\"r\"\n[[link]]\na=\"a\"\nb=\"r\"\n[[link]]\na=\"b\"\nb=\"r\"\n[[link]]\na=\"c\"\nb=\"r\"",
    )
    .unwrap();
    let addrs = |n: &str| {
        t.node_addrs(t.node_id(n).unwrap())
            .map(|a| a.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(addrs("a"), ["10.0.0.2"]); // 10.0.0.1 is taken by b
    assert_eq!(addrs("b"), ["10.0.0.1"]);
    assert_eq!(addrs("c"), ["10.0.0.3"]);
    assert!(addrs("r").is_empty());
}

#[test]
fn error_unknown_keys_name_the_key() {
    let e = err(&with_link("dely = \"5ms\""));
    assert!(
        e.contains("link[0].dely") && e.contains("unknown link parameter"),
        "{e}"
    );
    let e = err(&with_link("[link.a_to_b]\nrte = \"1mbit\""));
    assert!(e.contains("link[0].a_to_b.rte"), "{e}");
    let e = err(&format!(
        "{PAIR}\n[[host]]\nname = \"c\"\naddress = \"10.0.0.3\""
    ));
    assert!(
        e.contains("unknown field `address`") && e.contains("line"),
        "{e}"
    );
    let e = err("[simulation]\nsead = 1");
    assert!(e.contains("sead"), "{e}");
    let e = err("[defaults]\nlos = \"1%\"");
    assert!(e.contains("defaults.los"), "{e}");
    let e = err("[profiles.p]\nbase = \"lan\"\nrat = \"1gbit\"");
    assert!(e.contains("profiles.p.rat"), "{e}");
}

#[test]
fn error_bad_units_name_the_key() {
    let cases = [
        ("delay = \"5\"", "link[0].delay", "needs a unit"),
        ("delay = 5", "link[0].delay", "ambiguous"),
        ("rate = \"100mbps\"", "link[0].rate", "bytes per second"),
        ("rate = \"fast\"", "link[0].rate", "rate"),
        ("loss = \"1\"", "link[0].loss", "must end with '%'"),
        ("loss = 0.01", "link[0].loss", ""),
        ("loss = \"150%\"", "link[0].loss", "outside"),
        ("queue = \"1000\"", "link[0].queue", "needs a unit"),
        (
            "jitter_correlation = \"100%\"",
            "link[0].a_to_b",
            "below 100%",
        ),
        (
            "loss = { model = \"every-nth\", n = 0 }",
            "link[0].loss",
            "at least 1",
        ),
        (
            "loss = { model = \"pareto\" }",
            "link[0].loss",
            "unknown variant",
        ),
        (
            "jitter_distribution = \"pareto\"",
            "link[0].jitter_distribution",
            "unknown variant",
        ),
        ("mtu = 40", "link[0].a_to_b", "below the IPv4 minimum"),
        ("delay = \"geo\"", "link[0]", "needs locations"),
    ];
    for (line, path, msg) in cases {
        let e = err(&with_link(line));
        assert!(e.starts_with(path) && e.contains(msg), "{line}: {e}");
    }
}

#[test]
fn error_semantic() {
    let e = err(&format!("{PAIR}\n[[link]]\na = \"a\"\nb = \"c\""));
    assert!(
        e.contains("link[0].b") && e.contains("unknown node 'c'"),
        "{e}"
    );
    let e = err(&format!("{PAIR}\n[[link]]\na = \"a\"\nb = \"a\""));
    assert!(e.contains("two different nodes"), "{e}");
    let e = err(&format!("{PAIR}\n[[host]]\nname = \"a\""));
    assert!(
        e.contains("host[2].name") && e.contains("duplicate node name"),
        "{e}"
    );
    let e = err("[[host]]\nname = \"a b\"");
    assert!(e.contains("invalid name"), "{e}");
    let e = err(&format!(
        "{PAIR}\n[[host]]\nname=\"c\"\nip=\"10.0.0.1\"\n[[link]]\na=\"a\"\nb=\"b\"\n[[link]]\na=\"c\"\nb=\"b\""
    ));
    assert!(e.contains("already used by 'a'"), "{e}");
    let e = err("[[host]]\nname=\"a\"\nip=\"10.0.0.1\"");
    assert!(e.contains("host[0].ip") && e.contains("no links"), "{e}");
    let e = err("[[host]]\nname=\"a\"\nip=\"10.0.0.1/24\"");
    assert!(
        e.contains("host[0].ip") && e.contains("invalid IP address"),
        "{e}"
    );
    let e = err(
        "[[host]]\nname=\"a\"\nip=\"127.0.0.1\"\n[[host]]\nname=\"b\"\n[[link]]\na=\"a\"\nb=\"b\"",
    );
    assert!(e.contains("cannot be assigned"), "{e}");
    let e = err(&with_link("profile = \"warp\""));
    assert!(
        e.contains("link[0].profile") && e.contains("unknown profile 'warp'"),
        "{e}"
    );
    let e = err(&format!(
        "[profiles.dsl]\nrate = \"1mbit\"\n{}",
        with_link("profile = \"dsl\"")
    ));
    assert!(e.contains("profiles.dsl") && e.contains("shadow"), "{e}");
    let e = err(&format!(
        "[profiles.x]\nbase = \"y\"\n[profiles.y]\nbase = \"x\"\n{}",
        with_link("profile = \"x\"")
    ));
    assert!(e.contains("cyclic"), "{e}");
    let e = err("[[router]]\nname=\"r\"\nlocation=\"Atlantis\"");
    assert!(
        e.contains("router[0].location") && e.contains("unknown city"),
        "{e}"
    );
    let e = err("[[router]]\nname=\"r\"\nlocation={ lat = 100.0, lon = 0.0 }");
    assert!(e.contains("latitude"), "{e}");
    let e = err(&format!(
        "{}\n[[route]]\nnode=\"a\"\nprefix=\"0.0.0.0/0\"\nvia=\"z\"",
        with_link("")
    ));
    assert!(
        e.contains("route[0].via") && e.contains("not a neighbour"),
        "{e}"
    );
    let e = err(&format!(
        "{}\n[[route]]\nnode=\"a\"\nprefix=\"0.0.0.0/0\"",
        with_link("")
    ));
    assert!(e.contains("route[0]") && e.contains("exactly one"), "{e}");
    let e = err(&format!(
        "{}\n[[route]]\nnode=\"a\"\nprefix=\"10.0.0.0/40\"\nvia=\"b\"",
        with_link("")
    ));
    assert!(e.contains("route[0].prefix"), "{e}");
    let e = err(&format!(
        "{}\n[[flow]]\nfrom=\"a\"\nto=\"b\"\nrate=\"1mbit\"\nsize=10",
        with_link("")
    ));
    assert!(e.contains("flow[0]") && e.contains("header"), "{e}");
    let e = err(&format!(
        "{}\n[[flow]]\nfrom=\"a\"\nto=\"b\"\nrate=\"1mbps\"",
        with_link("")
    ));
    assert!(e.contains("flow[0].rate"), "{e}");
    let e = err("this is not toml");
    assert!(e.contains("line 1"), "{e}");
}

#[test]
fn builtin_profiles_build_and_run() {
    for name in gns_core::profiles::BUILTIN_NAMES {
        let t = build(&with_link(&format!("profile = \"{name}\"")))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut sim = Simulation::new(t);
        let tx = sim.bind("a", "0.0.0.0:1".parse().unwrap()).unwrap();
        sim.send(
            tx,
            "10.0.0.2:2".parse().unwrap(),
            bytes::Bytes::from_static(b"x"),
        )
        .unwrap();
        sim.run_until_idle();
    }
    // Asymmetric access profiles: a->b is the uplink.
    let t = build(&with_link("profile = \"dsl\"")).unwrap();
    assert_eq!(t.links[0].params[0].rate, Rate::mbit(1));
    assert_eq!(t.links[0].params[1].rate, Rate::mbit(16));
}
