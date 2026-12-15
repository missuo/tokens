//! Attribute existing Codex messages, never count the gateway as another client.
use super::{CostSource, UnifiedMessage};
use crate::{
    pricing::PricingService,
    speed::{InferenceSpeed, SpeedSource},
};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, path::PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct Route {
    pub requested: String,
    pub tier: String,
}

impl Route {
    pub fn nonstandard_tier(&self) -> Option<&str> {
        match self.tier.as_str() {
            "" | "default" | "standard" => None,
            tier => Some(tier),
        }
    }
}

pub(crate) fn is_route(model: &str) -> bool {
    model.starts_with("group/") || model.starts_with("auto/")
}

// Only the response object ID sent to the client is shared with Codex.
// `rid` is the upstream request ID, not an alternative join key.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Record {
    response_id: String,
    agent: String,
    source: String,
    status: u16,
    rejected: bool,
    err: String,
    req: String,
    provider: String,
    model: String,
    served: String,
    tier_served: String,
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.contains("://")
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._/:+".contains(&c))
}

impl Record {
    fn apply(self, message: &mut UnifiedMessage, pricing: Option<&PricingService>) {
        // Magpie logs auto/glm-5.3 as group/auto-glm-5-3 (autoref_test.go).
        // This checks a response-ID match, never derives the served model.
        let requested = &message.model_id;
        let same_route = self.req == *requested
            || requested.strip_prefix("auto/").is_some_and(|name| {
                self.req == format!("group/auto-{}", name.to_ascii_lowercase().replace('.', "-"))
            });
        let model = if self.served.is_empty() {
            self.model
        } else {
            self.served
        };
        if self.agent != "codex"
            || !self.source.is_empty()
            || self.rejected
            || !self.err.is_empty()
            || !(200..300).contains(&self.status)
            || !same_route
            || !identifier(requested)
            || requested.ends_with('/')
            || !identifier(&self.provider)
            || !identifier(&model)
            || crate::pricing::lookup::is_routing_label(&model)
        {
            return;
        }
        let requested = std::mem::replace(&mut message.model_id, model);
        message.provider_id = self.provider;
        if !self.tier_served.is_empty() {
            message.inference_speed =
                InferenceSpeed::codex(Some(&self.tier_served)).map(|speed| InferenceSpeed {
                    source: SpeedSource::Reported,
                    ..speed
                });
        }
        message.route = Some(Box::new(Route {
            requested,
            tier: self.tier_served,
        }));
        if !message.has_authoritative_cost() {
            message.cost = 0.0;
            message.cost_source = CostSource::Unknown;
            crate::apply_pricing_if_available(message, pricing);
        }
    }
}

#[test]
fn canonical_auto_group_keeps_original_route_and_reported_cost() {
    let mut msg = UnifiedMessage::new(
        "codex",
        "auto/gpt-6.1-sol",
        "magpie",
        "session",
        0,
        Default::default(),
        1.25,
    );
    msg.mark_provider_reported_cost();
    let record = |req: &str| Record {
        agent: "codex".into(),
        provider: "codex".into(),
        status: 200,
        req: req.into(),
        served: "gpt-6-astra".into(),
        ..Default::default()
    };
    record("group/another").apply(&mut msg, None);
    assert!(msg.route.is_none());
    record("group/auto-gpt-6-1-sol").apply(&mut msg, None);
    assert_eq!(msg.model_id, "gpt-6-astra");
    assert_eq!(msg.route.unwrap().requested, "auto/gpt-6.1-sol");
    assert_eq!(msg.cost, 1.25);
}

/// Rollout copies share a dedup key. Conflicting evidence for the same key
/// must stay ambiguous across cache hits, appends and cross-file merges.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Responses(HashMap<String, Option<String>>);

impl Responses {
    pub fn record(&mut self, key: String, id: Option<String>) {
        self.0
            .entry(key)
            .and_modify(|prior| {
                if *prior != id {
                    *prior = None;
                }
            })
            .or_insert(id);
    }

    pub fn merge(&mut self, other: Self) {
        for (key, id) in other.0 {
            self.record(key, id);
        }
    }

    pub fn resolve(
        self,
        messages: &mut [UnifiedMessage],
        home: &str,
        use_env: bool,
        pricing: Option<&PricingService>,
    ) {
        if self.0.is_empty() {
            return;
        }
        let config = use_env
            .then(|| std::env::var_os("XDG_CONFIG_HOME"))
            .flatten()
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| PathBuf::from(home).join(".config"));
        let path = config.join("magpie/usage.jsonl");
        if !path.is_file() {
            return;
        }

        let mut candidates = HashMap::new();
        for (index, message) in messages.iter().enumerate() {
            let Some(Some(id)) = message.dedup_key.as_ref().and_then(|k| self.0.get(k)) else {
                continue;
            };
            if !id.trim().is_empty() {
                candidates
                    .entry(id.as_str())
                    .and_modify(|slot| *slot = None)
                    .or_insert(Some(index));
            }
        }
        if candidates.is_empty() {
            return;
        }
        let mut matches = HashMap::new();
        super::utils::for_each_json_line(&path, &mut |_, line| {
            let Ok(row) = serde_json::from_str::<Record>(line) else {
                return;
            };
            if let Some(&Some(index)) = candidates.get(row.response_id.as_str()) {
                matches
                    .entry(index)
                    .and_modify(|slot| *slot = None)
                    .or_insert(Some(row));
            }
        });
        for (index, row) in matches {
            if let Some(row) = row {
                row.apply(&mut messages[index], pricing);
            }
        }
    }
}
