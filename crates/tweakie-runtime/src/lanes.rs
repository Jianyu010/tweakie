//! Picks the lane for an ask and the budget it may spend (#170 §7). The Quick lane is what the
//! panel runs today: the smallest hunt that still names the screen. The Deep lane is defined with
//! a larger budget for when more producers (adapters, OCR) join the ladder; nothing selects it
//! yet. The Job lane waits for the job flow (#50).

use std::time::Duration;

use tweakie_contracts::{Budget, TargetModel};

/// How much a question may spend and what the model behind it can take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    Quick,
    Deep,
}

impl Lane {
    /// The hunt's budget (spec §6 rule 9). The token cap is the bundle's fit: at today's
    /// `TargetModel::image_tokens`, Quick holds the current screen, up to three earlier or tail
    /// screens and a long selection; a budget that cannot hold every always-on image drops the
    /// oldest ones (the hunted screen ranks first) rather than the screen the user is on.
    pub fn budget(self) -> Budget {
        match self {
            Lane::Quick => Budget {
                time: Some(Duration::from_secs(2)),
                tokens: Some(10_000),
                cost_micro_usd: None,
                actions: None,
            },
            Lane::Deep => Budget {
                time: Some(Duration::from_secs(10)),
                tokens: Some(32_000),
                cost_micro_usd: None,
                actions: None,
            },
        }
    }

    /// The target the bundle is fitted to. `image_tokens` stays the contract's conservative
    /// default until a provider reports its model's own price.
    pub fn target(self, supports_images: bool) -> TargetModel {
        TargetModel {
            supports_images,
            ..TargetModel::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_spends_more_than_quick() {
        let (quick, deep) = (Lane::Quick.budget(), Lane::Deep.budget());
        assert!(deep.tokens > quick.tokens);
        assert!(deep.time > quick.time);
        assert_eq!(quick.cost_micro_usd, None, "a read costs no API budget");
        assert_eq!(quick.actions, None, "hunting acts on nothing");
    }

    #[test]
    fn the_target_follows_the_model() {
        assert!(!Lane::Quick.target(false).supports_images);
        assert_eq!(
            Lane::Quick.target(true).image_tokens,
            TargetModel::default().image_tokens
        );
    }
}
