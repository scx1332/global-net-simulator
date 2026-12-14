//! State machines of the selection models and the jitter process.

use crate::params::{Jitter, JitterDistribution, Selector};
use crate::rng::{Rng, normal_cdf};

/// Running state of a [`Selector`].
#[derive(Clone, Debug)]
pub struct SelectorState {
    model: Selector,
    /// Packets seen since the model was installed.
    count: u64,
    /// Gilbert-Elliott: true while in the Bad state.
    bad: bool,
    /// List model: index of the next listed packet number.
    list_pos: usize,
    rng: Rng,
}

impl SelectorState {
    /// New state for `model` drawing from `rng`.
    pub fn new(model: Selector, rng: Rng) -> SelectorState {
        SelectorState {
            model,
            count: 0,
            bad: false,
            list_pos: 0,
            rng,
        }
    }

    /// Installs a new model. If it differs from the current one, the model
    /// state and packet numbering restart; the random stream continues.
    pub fn set_model(&mut self, model: &Selector) {
        if *model != self.model {
            self.model = model.clone();
            self.count = 0;
            self.bad = false;
            self.list_pos = 0;
        }
    }

    /// True if the model can never select.
    pub fn is_none(&self) -> bool {
        self.model.is_none()
    }

    /// Decides for the next packet. Each call is one packet.
    pub fn select(&mut self) -> bool {
        self.count += 1;
        match &self.model {
            Selector::None => false,
            Selector::Bernoulli { p } => {
                let p = *p;
                self.rng.chance(p)
            }
            Selector::GilbertElliott {
                p,
                r,
                loss_good,
                loss_bad,
            } => {
                let (p, r, lg, lb) = (*p, *r, *loss_good, *loss_bad);
                // Both draws happen for every packet so that the stream
                // advances by a fixed amount per packet.
                let effect = self.rng.next_f64();
                let transition = self.rng.next_f64();
                let selected = effect < if self.bad { lb } else { lg };
                if self.bad {
                    if transition < r {
                        self.bad = false;
                    }
                } else if transition < p {
                    self.bad = true;
                }
                selected
            }
            Selector::EveryNth { n } => self.count.is_multiple_of(*n),
            Selector::List { packets } => {
                while self.list_pos < packets.len() && packets[self.list_pos] < self.count {
                    self.list_pos += 1;
                }
                if self.list_pos < packets.len() && packets[self.list_pos] == self.count {
                    self.list_pos += 1;
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Access to the random stream (used for corruption bit positions).
    pub fn rng(&mut self) -> &mut Rng {
        &mut self.rng
    }
}

/// Clamp of the normal distribution, in standard deviations.
pub const NORMAL_CLAMP: f64 = 3.0;

/// Running state of the jitter process.
#[derive(Clone, Debug)]
pub struct JitterState {
    params: Jitter,
    /// Previous latent Gaussian value (correlated mode).
    z: Option<f64>,
    rng: Rng,
}

impl JitterState {
    /// New jitter process.
    pub fn new(params: Jitter, rng: Rng) -> JitterState {
        JitterState {
            params,
            z: None,
            rng,
        }
    }

    /// Installs new parameters; the correlated process restarts if the
    /// distribution or correlation changed.
    pub fn set_params(&mut self, params: Jitter) {
        if params.distribution != self.params.distribution
            || params.correlation != self.params.correlation
        {
            self.z = None;
        }
        self.params = params;
    }

    /// Next jitter offset in nanoseconds (may be negative).
    pub fn sample(&mut self) -> i64 {
        let amount = self.params.amount as f64;
        if self.params.amount == 0 {
            return 0;
        }
        let rho = self.params.correlation;
        let unit = if rho <= 0.0 {
            match self.params.distribution {
                JitterDistribution::Uniform => 2.0 * self.rng.next_f64() - 1.0,
                JitterDistribution::Normal => self.rng.normal().clamp(-NORMAL_CLAMP, NORMAL_CLAMP),
            }
        } else {
            let e = self.rng.normal();
            let z = match self.z {
                None => e,
                Some(prev) => rho * prev + (1.0 - rho * rho).sqrt() * e,
            };
            self.z = Some(z);
            match self.params.distribution {
                JitterDistribution::Uniform => 2.0 * normal_cdf(z) - 1.0,
                JitterDistribution::Normal => z.clamp(-NORMAL_CLAMP, NORMAL_CLAMP),
            }
        };
        (unit * amount).round() as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_nth_and_list() {
        let mut s = SelectorState::new(Selector::EveryNth { n: 3 }, Rng::new(1));
        let picked: Vec<bool> = (0..7).map(|_| s.select()).collect();
        assert_eq!(picked, [false, false, true, false, false, true, false]);
        let mut s = SelectorState::new(Selector::list(vec![2, 5, 6]), Rng::new(1));
        let picked: Vec<u64> = (1..=8).filter(|_| s.select()).collect();
        assert_eq!(picked, [2, 5, 6]);
    }

    #[test]
    fn set_model_restarts_numbering_only_on_change() {
        let mut s = SelectorState::new(Selector::EveryNth { n: 2 }, Rng::new(1));
        assert!(!s.select());
        s.set_model(&Selector::EveryNth { n: 2 });
        assert!(s.select()); // same model: numbering continues
        s.set_model(&Selector::EveryNth { n: 3 });
        assert!(!s.select());
        assert!(!s.select());
        assert!(s.select());
    }
}
