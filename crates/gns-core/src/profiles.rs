//! Named link profiles. The built-in values and their sources are listed in
//! `docs/profiles.md`; keep the two in sync.

use crate::params::{JitterDistribution, LinkOverrides, Selector};
use crate::units::{QueueLimit, Rate};
use std::time::Duration;

/// A reusable set of link parameters. Access profiles are asymmetric and
/// assume that endpoint `a` is the subscriber side (a->b is the uplink).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Profile {
    /// Name used in `profile = "..."`.
    pub name: String,
    /// One-line description.
    pub description: String,
    /// Profile this one extends (applied first).
    pub base: Option<String>,
    /// Parameters for both directions.
    pub both: LinkOverrides,
    /// Parameters for a->b only (applied after `both`).
    pub a_to_b: LinkOverrides,
    /// Parameters for b->a only (applied after `both`).
    pub b_to_a: LinkOverrides,
}

impl Profile {
    /// A profile with parameters for both directions.
    pub fn new(name: &str, description: &str, both: LinkOverrides) -> Profile {
        Profile {
            name: name.into(),
            description: description.into(),
            base: None,
            both,
            a_to_b: LinkOverrides::default(),
            b_to_a: LinkOverrides::default(),
        }
    }

    /// Sets the a->b (uplink) parameters.
    pub fn up(mut self, o: LinkOverrides) -> Profile {
        self.a_to_b = o;
        self
    }

    /// Sets the b->a (downlink) parameters.
    pub fn down(mut self, o: LinkOverrides) -> Profile {
        self.b_to_a = o;
        self
    }
}

fn ms(v: u64) -> Duration {
    Duration::from_millis(v)
}

fn us(v: u64) -> Duration {
    Duration::from_micros(v)
}

fn o() -> LinkOverrides {
    LinkOverrides::default()
}

/// Names of the built-in profiles.
pub const BUILTIN_NAMES: &[&str] = &[
    "lan",
    "datacenter",
    "metro-fibre",
    "transatlantic",
    "transpacific",
    "dsl",
    "cable",
    "lte",
    "3g",
    "geo-satellite",
    "wifi-bad",
];

/// All built-in profiles.
pub fn builtin_profiles() -> Vec<Profile> {
    use JitterDistribution::Normal;
    vec![
        Profile::new(
            "lan",
            "switched gigabit Ethernet",
            o().rate(Rate::gbit(1))
                .delay(us(50))
                .overhead(38)
                .queue(QueueLimit::Packets(1000)),
        ),
        Profile::new(
            "datacenter",
            "10 Gbit/s data-centre fabric with jumbo frames",
            o().rate(Rate::gbit(10))
                .delay(us(25))
                .overhead(38)
                .mtu(9000)
                .queue(QueueLimit::Packets(1000)),
        ),
        Profile::new(
            "metro-fibre",
            "1 Gbit/s regional fibre path of about 200 km",
            o().rate(Rate::gbit(1))
                .delay(ms(1))
                .queue(QueueLimit::Time(10_000_000)),
        ),
        Profile::new(
            "transatlantic",
            "1 Gbit/s London - New York class path, 74 ms round trip",
            o().rate(Rate::gbit(1))
                .delay(ms(37))
                .queue(QueueLimit::Time(20_000_000)),
        ),
        Profile::new(
            "transpacific",
            "1 Gbit/s Los Angeles - Tokyo class path, 110 ms round trip",
            o().rate(Rate::gbit(1))
                .delay(ms(55))
                .queue(QueueLimit::Time(20_000_000)),
        ),
        Profile::new(
            "dsl",
            "ADSL2+ subscriber line, 16/1 Mbit/s",
            o().delay(ms(10)),
        )
        .up(o().rate(Rate::mbit(1)).queue(QueueLimit::Time(250_000_000)))
        .down(
            o().rate(Rate::mbit(16))
                .queue(QueueLimit::Time(100_000_000)),
        ),
        Profile::new(
            "cable",
            "DOCSIS 3.0 subscriber line, 100/10 Mbit/s",
            o().delay(ms(7)).jitter(ms(1)).jitter_distribution(Normal),
        )
        .up(o()
            .rate(Rate::mbit(10))
            .queue(QueueLimit::Time(100_000_000)))
        .down(
            o().rate(Rate::mbit(100))
                .queue(QueueLimit::Time(50_000_000)),
        ),
        Profile::new(
            "lte",
            "LTE radio access, 30/10 Mbit/s",
            o().delay(ms(20))
                .jitter(ms(4))
                .jitter_distribution(Normal)
                .jitter_correlation(0.5)
                .loss(Selector::bernoulli(0.0005)),
        )
        .up(o()
            .rate(Rate::mbit(10))
            .queue(QueueLimit::Time(100_000_000)))
        .down(
            o().rate(Rate::mbit(30))
                .queue(QueueLimit::Time(200_000_000)),
        ),
        Profile::new(
            "3g",
            "HSPA radio access, 4/1 Mbit/s",
            o().delay(ms(50))
                .jitter(ms(15))
                .jitter_distribution(Normal)
                .jitter_correlation(0.5)
                .loss(Selector::bernoulli(0.002)),
        )
        .up(o().rate(Rate::mbit(1)).queue(QueueLimit::Time(200_000_000)))
        .down(o().rate(Rate::mbit(4)).queue(QueueLimit::Time(300_000_000))),
        Profile::new(
            "geo-satellite",
            "geostationary satellite broadband, 25/3 Mbit/s, about 560 ms round trip",
            o().delay(ms(280))
                .jitter(ms(5))
                .jitter_distribution(Normal)
                .loss(Selector::bernoulli(0.001)),
        )
        .up(o().rate(Rate::mbit(3)).queue(QueueLimit::Time(200_000_000)))
        .down(
            o().rate(Rate::mbit(25))
                .queue(QueueLimit::Time(200_000_000)),
        ),
        Profile::new(
            "wifi-bad",
            "congested Wi-Fi: 20 Mbit/s, bursty loss, correlated jitter",
            o().rate(Rate::mbit(20))
                .delay(ms(3))
                .jitter(ms(5))
                .jitter_distribution(Normal)
                .jitter_correlation(0.5)
                .queue(QueueLimit::Packets(100))
                .loss(Selector::GilbertElliott {
                    p: 0.01,
                    r: 0.25,
                    loss_good: 0.001,
                    loss_bad: 0.3,
                }),
        ),
    ]
}

/// Looks up a built-in profile.
pub fn builtin(name: &str) -> Option<Profile> {
    builtin_profiles().into_iter().find(|p| p.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_table() {
        let names: Vec<String> = builtin_profiles().into_iter().map(|p| p.name).collect();
        assert_eq!(names, BUILTIN_NAMES);
    }
}
