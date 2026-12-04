#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cost {
    Reported(f64),
    Estimated(f64),
}

impl Cost {
    #[must_use]
    pub fn usd(self) -> f64 {
        match self {
            Self::Reported(usd) | Self::Estimated(usd) => usd,
        }
    }

    #[must_use]
    pub fn is_estimated(self) -> bool {
        matches!(self, Self::Estimated(_))
    }
}

impl std::ops::Add for Cost {
    type Output = Self;

    fn add(self, rhs: Self) -> Self {
        let total = self.usd() + rhs.usd();
        if self.is_estimated() || rhs.is_estimated() {
            Self::Estimated(total)
        } else {
            Self::Reported(total)
        }
    }
}

pub(super) mod fields {
    use super::Cost;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Fields {
        cost: Option<f64>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cost_is_estimate: bool,
    }

    pub(in crate::history) fn serialize<S: Serializer>(
        cost: &Option<Cost>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        Fields {
            cost: cost.map(Cost::usd),
            cost_is_estimate: cost.is_some_and(Cost::is_estimated),
        }
        .serialize(serializer)
    }

    pub(in crate::history) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Cost>, D::Error> {
        let fields = Fields::deserialize(deserializer)?;
        Ok(fields.cost.map(if fields.cost_is_estimate {
            Cost::Estimated
        } else {
            Cost::Reported
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::Cost::{Estimated, Reported};
    use crate::history::Usage;
    use serde_json::json;

    #[test]
    fn costs_round_trip_in_usage_events_and_propagate_estimates() {
        for (value, expected) in [
            (json!({"cost": 0}), Some(Reported(0.0))),
            (
                json!({"cost": 0.25, "cost_is_estimate": true}),
                Some(Estimated(0.25)),
            ),
            (json!({"cost": null}), None),
        ] {
            let mut event = value;
            event["input_tokens"] = 1.into();
            event["output_tokens"] = 2.into();
            let usage: Usage = serde_json::from_value(event.clone()).unwrap();
            assert_eq!(usage.cost, expected);
            let encoded = serde_json::to_value(usage).unwrap();
            assert_eq!(encoded["cost"].as_f64(), event["cost"].as_f64());
            assert_eq!(
                encoded.get("cost_is_estimate"),
                event.get("cost_is_estimate")
            );
        }
        assert_eq!(Reported(0.25) + Reported(0.5), Reported(0.75));
        assert_eq!(Estimated(0.25) + Reported(0.5), Estimated(0.75));
        assert_eq!(Reported(0.25) + Estimated(0.5), Estimated(0.75));
    }
}
