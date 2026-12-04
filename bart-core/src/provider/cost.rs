use crate::history::Cost;
use serde::Deserialize;
use serde_json::Value;

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(from = "Value")]
pub(super) struct Money {
    reported: Option<f64>,
    estimated: Option<f64>,
    byok: Option<bool>,
    upstream: Option<f64>,
    prompt: Option<f64>,
    completion: Option<f64>,
}

pub(super) fn amount(value: &Value) -> Option<f64> {
    value.as_f64().filter(|v| v.is_finite() && *v >= 0.0)
}

pub(super) fn from_headers(headers: &reqwest::header::HeaderMap) -> Option<Cost> {
    headers
        .get("x-litellm-response-cost")
        .and_then(|v| v.to_str().ok()?.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(Cost::Estimated)
}

impl From<Value> for Money {
    fn from(usage: Value) -> Self {
        let cost = &usage["cost"];
        let details = &usage["cost_details"];
        Self {
            reported: amount(cost)
                .or_else(|| amount(&cost["total_cost"]))
                .or_else(|| {
                    let ticks = &usage["cost_in_usd_ticks"];
                    let ticks = ticks
                        .as_u64()
                        .or_else(|| ticks.as_str()?.parse::<u64>().ok())?;
                    Some(ticks as f64 / 10_000_000_000.0)
                }),
            estimated: amount(&usage["estimated_cost"]),
            byok: usage["is_byok"].as_bool(),
            upstream: amount(&details["upstream_inference_cost"]),
            prompt: amount(&details["upstream_inference_prompt_cost"]),
            completion: amount(&details["upstream_inference_completions_cost"]),
        }
    }
}

impl Money {
    pub(super) fn updated(self, later: Self) -> Self {
        Self {
            reported: later.reported.or(self.reported),
            estimated: later.estimated.or(self.estimated),
            byok: later.byok.or(self.byok),
            upstream: later.upstream.or(self.upstream),
            prompt: later.prompt.or(self.prompt),
            completion: later.completion.or(self.completion),
        }
    }

    pub(super) fn charge(self) -> Option<Cost> {
        let upstream = self
            .upstream
            .or_else(|| Some(self.prompt? + self.completion?).filter(|n| n.is_finite()));
        match (self.reported, upstream) {
            (Some(debit), Some(inference)) if self.byok == Some(true) => {
                let total = debit + inference;
                total.is_finite().then_some(Cost::Estimated(total))
            }
            (Some(debit), _) => Some(Cost::Reported(debit)),
            (None, _) => upstream.or(self.estimated).map(Cost::Estimated),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Cost::{Estimated, Reported};
    use serde_json::json;

    #[test]
    fn monetary_fields_produce_one_optional_usd_amount() {
        for (usage, expected) in [
            (
                json!({"cost_in_usd_ticks":"1000000"}),
                Some(Reported(0.0001)),
            ),
            (
                json!({"cost":{"total_cost":0.01},"estimated_cost":1}),
                Some(Reported(0.01)),
            ),
            (
                json!({"cost":0.125,"is_byok":true,"cost_details":{"upstream_inference_cost":0.25,"upstream_inference_prompt_cost":0.1,"upstream_inference_completions_cost":0.3,"server_tool_cost":0.02}}),
                Some(Estimated(0.375)),
            ),
            (
                json!({"cost":0,"cost_details":{"upstream_inference_cost":0.1}}),
                Some(Reported(0.0)),
            ),
            (
                json!({"cost_details":{"upstream_inference_prompt_cost":0.125,"upstream_inference_completions_cost":0.25}}),
                Some(Estimated(0.375)),
            ),
            (json!({"estimated_cost":0.05}), Some(Estimated(0.05))),
            (json!({"cost":null,"inference_usage":100}), None),
            (json!({"cost":-1}), None),
        ] {
            assert_eq!(Money::from(usage).charge(), expected);
        }
    }
}
