//! Table-wide pricing drift matrix (`AN0b` review, ADR 0003 §3).
//!
//! The golden reconciliation file pins the ranking mirror to the frontend on
//! the sessions of a few scenarios. This matrix covers the table: for every
//! model in `src/data/model-pricing.json`, its base rates (every token class,
//! with and without a context breakdown), each context tier at and just below
//! its threshold, each service tier and its context tiers, and a dated,
//! decorated form of its name; the same rows again for every `earlierRates`
//! period of the model (a bucket whose `rates_until` names the period); plus
//! the bucket rules that do not depend on a model (source cost,
//! source-cost-only providers, token-unsupported models, name forms,
//! an unknown period). Each case is priced with [`bucket_cost`] and written to
//! `src/test/fixtures/usageBreakdown.pricingMatrix.json`;
//! `usageBreakdown.pricingMatrix.test.ts` rebuilds every case and requires
//! `summarizeBucketCost` to produce the same `f64`.
//!
//! A price-table change makes the stored file stale (here, compared as text)
//! and the frontend's prices differ from it (there). Regenerate with
//! `CCHV_UPDATE_GOLDEN=1 cargo test --lib pricing_matrix -- --test-threads=1`.

use super::{bucket_cost, matches_model_key, price_table, Pricing, SOURCE_COST_ONLY_PROVIDER_IDS};
use crate::commands::stats::usage_breakdown::{PricedModelStats, PricingSource};
use crate::models::{ModelContextStats, ModelStats};
use serde::Serialize;
use std::path::PathBuf;

/// The tokens of every context bucket of a case: each rate of a row adds a
/// distinct amount (reasoning bills at the output rate, the 1-hour writes at
/// the 1-hour rate or the default write rate).
#[derive(Debug, Clone, Copy, Serialize)]
struct Tokens {
    input: u64,
    output: u64,
    cache_creation_5m: u64,
    cache_creation_1h: u64,
    cache_read: u64,
    reasoning: u64,
}

const TOKENS: Tokens = Tokens {
    input: 1_234_567,
    output: 234_567,
    cache_creation_5m: 34_567,
    cache_creation_1h: 4_567,
    cache_read: 567_891,
    reasoning: 6_789,
};

impl Tokens {
    fn total(self) -> u64 {
        self.input
            + self.output
            + self.cache_creation_5m
            + self.cache_creation_1h
            + self.cache_read
            + self.reasoning
    }
}

/// How many rate rows of each kind the table has; the frontend test counts
/// the live table the same way, so a new model, period or tier fails there
/// until the file is regenerated. The `earlier_rate_*` counts are the rows of
/// the `earlierRates` periods, the others those of the models' own rates.
#[derive(Debug, Serialize)]
struct Coverage {
    models: usize,
    context_tiers: usize,
    service_tiers: usize,
    service_tier_context_tiers: usize,
    earlier_rates: usize,
    earlier_rate_context_tiers: usize,
    earlier_rate_service_tiers: usize,
    earlier_rate_service_tier_context_tiers: usize,
}

/// One bucket to price. Every context bucket holds [`TOKENS`]; without
/// `contexts` the bucket has totals only (the default-tier path).
#[derive(Debug, Clone, Serialize)]
struct Case {
    rule: String,
    model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tier: Option<String>,
    /// `rates_until` of every context bucket: the earlier period to price in.
    #[serde(skip_serializing_if = "Option::is_none")]
    rates_until: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    contexts: Option<Vec<u64>>,
    #[serde(skip_serializing_if = "is_estimate")]
    pricing_source: PricingSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_usd: Option<f64>,
    /// [`bucket_cost`] of the bucket; `None` = no price.
    cost: Option<f64>,
}

// serde's `skip_serializing_if` passes a reference.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_estimate(source: &PricingSource) -> bool {
    *source == PricingSource::Estimate
}

impl Case {
    fn new(rule: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            rule: rule.into(),
            model: model.into(),
            provider: None,
            tier: None,
            rates_until: None,
            contexts: Some(vec![0]),
            pricing_source: PricingSource::Estimate,
            cost_usd: None,
            cost: None,
        }
    }

    fn contexts(mut self, contexts: Vec<u64>) -> Self {
        self.contexts = Some(contexts);
        self
    }

    fn totals_only(mut self) -> Self {
        self.contexts = None;
        self
    }

    fn tier(mut self, tier: &str) -> Self {
        self.tier = Some(tier.to_string());
        self
    }

    fn period(mut self, rates_until: Option<&str>) -> Self {
        self.rates_until = rates_until.map(str::to_string);
        self
    }

    fn provider(mut self, provider: &str) -> Self {
        self.provider = Some(provider.to_string());
        self
    }

    fn source(mut self, cost_usd: Option<f64>) -> Self {
        self.pricing_source = PricingSource::Source;
        self.cost_usd = cost_usd;
        self
    }

    fn reported_cost(mut self, cost_usd: f64) -> Self {
        self.cost_usd = Some(cost_usd);
        self
    }

    fn bucket(&self) -> PricedModelStats {
        let breakdown: Vec<ModelContextStats> = self
            .contexts
            .iter()
            .flatten()
            .map(|&min_context_tokens| ModelContextStats {
                min_context_tokens,
                rates_until: self.rates_until.clone(),
                token_count: TOKENS.total(),
                input_tokens: TOKENS.input,
                output_tokens: TOKENS.output,
                cache_creation_tokens: TOKENS.cache_creation_5m + TOKENS.cache_creation_1h,
                cache_creation_tokens_5m: TOKENS.cache_creation_5m,
                cache_creation_tokens_1h: TOKENS.cache_creation_1h,
                cache_read_tokens: TOKENS.cache_read,
                reasoning_tokens: TOKENS.reasoning,
            })
            .collect();
        let n = breakdown.len().max(1) as u64;
        PricedModelStats {
            pricing_source: self.pricing_source,
            stats: ModelStats {
                provider_id: self.provider.clone(),
                model_name: self.model.clone(),
                service_tier: self.tier.clone(),
                message_count: 1,
                token_count: TOKENS.total() * n,
                input_tokens: TOKENS.input * n,
                output_tokens: TOKENS.output * n,
                cache_creation_tokens: (TOKENS.cache_creation_5m + TOKENS.cache_creation_1h) * n,
                cache_read_tokens: TOKENS.cache_read * n,
                reasoning_tokens: TOKENS.reasoning * n,
                cost_usd: self.cost_usd,
                context_breakdown: breakdown,
            },
        }
    }
}

fn tier_thresholds(pricing: &Pricing) -> Vec<u64> {
    pricing
        .context_tiers
        .iter()
        .map(|tier| tier.min_context_tokens.unwrap_or(0))
        .collect()
}

/// A tier name no row has.
const UNKNOWN_TIER: &str = "matrix-unknown-tier";

/// Every rate row of one model: its own rates (`period` is `None`) or those
/// of one of its `earlierRates` periods, priced through a bucket whose
/// `rates_until` is that period's `until`.
fn model_cases(key: &str, row: &Pricing, period: Option<&str>) -> Vec<Case> {
    let label = period.map_or_else(|| key.to_string(), |until| format!("{key} until {until}"));
    let case = |rule: &str| Case::new(format!("{label}: {rule}"), key).period(period);
    let mut cases = vec![case("base rates")];
    if period.is_none() {
        cases.push(case("totals without a breakdown").totals_only());
        cases.push(Case::new(
            format!("{key}: dated, decorated name"),
            format!(" Models/{}-20990101[1m] ", key.to_uppercase()),
        ));
    }
    let base_thresholds = tier_thresholds(row);
    for &min in &base_thresholds {
        cases.push(case(&format!("context tier from {min}")).contexts(vec![min]));
        cases.push(
            case(&format!("just below context tier {min}")).contexts(vec![min.saturating_sub(1)]),
        );
    }
    if !base_thresholds.is_empty() {
        let every = std::iter::once(0)
            .chain(base_thresholds.iter().copied())
            .collect();
        cases.push(case("every context tier in one list").contexts(every));
    }

    let mut service_tiers: Vec<(&String, &Pricing)> = row.service_tiers.iter().collect();
    service_tiers.sort_by(|a, b| a.0.cmp(b.0));
    for (name, service) in &service_tiers {
        cases.push(case(&format!("service tier {name}")).tier(name));
        if name.as_str() == "fast" {
            cases.push(case("priority is the fast tier").tier(" Priority "));
        }
        let service_thresholds = tier_thresholds(service);
        for &min in &service_thresholds {
            cases.push(
                case(&format!("service tier {name}, context tier from {min}"))
                    .tier(name)
                    .contexts(vec![min]),
            );
            cases.push(
                case(&format!(
                    "service tier {name}, just below context tier {min}"
                ))
                .tier(name)
                .contexts(vec![min.saturating_sub(1)]),
            );
        }
        // The service tier's rows replace the base rows, context tiers included.
        let mut every: Vec<u64> = std::iter::once(0)
            .chain(base_thresholds.iter().copied())
            .chain(service_thresholds)
            .collect();
        every.sort_unstable();
        every.dedup();
        cases.push(
            case(&format!("service tier {name} over every context tier"))
                .tier(name)
                .contexts(every),
        );
    }
    if !service_tiers.is_empty() {
        cases.push(case("an unknown service tier is the base rates").tier(UNKNOWN_TIER));
    }
    cases
}

/// A key that starts with a shorter key priced differently (`claude-opus-4-5`
/// and `claude-opus-4`), so a name resolved to the wrong key changes the
/// price instead of landing on equal rates.
fn discriminating_key() -> &'static str {
    let models = &price_table().models;
    let mut keys: Vec<&'static String> = models.keys().collect();
    keys.sort();
    keys.iter()
        .copied()
        .find(|long| {
            keys.iter().any(|short| {
                short.len() < long.len()
                    && matches_model_key(long, short)
                    && (models[*short].input, models[*short].output)
                        != (models[*long].input, models[*long].output)
            })
        })
        .expect("a key that starts with a differently priced shorter key")
}

/// Rules that do not depend on one model, on [`discriminating_key`].
fn bucket_rule_cases() -> Vec<Case> {
    let key = discriminating_key();
    let periodic_key = periodic_key();
    let mut cases = Vec::new();
    for provider in SOURCE_COST_ONLY_PROVIDER_IDS {
        cases.push(
            Case::new(format!("provider {provider} has no estimate"), key).provider(provider),
        );
    }
    cases.extend([
        Case::new("a provider id is trimmed and lower-cased", key).provider(" Cursor "),
        Case::new("another provider is priced from the table", key).provider("claude"),
        Case::new("a source cost is the price", key).source(Some(1.234_567)),
        Case::new("a source cost needs no table row", "matrix-unknown-model").source(Some(0.5)),
        Case::new("a source cost of a source-cost-only provider", key)
            .provider("cursor")
            .source(Some(2.5)),
        Case::new(
            "a source bucket without a cost is priced from the table",
            key,
        )
        .source(None),
        Case::new("an estimate bucket ignores a reported cost", key).reported_cost(9.0),
        Case::new("an empty service tier is the base rates", key).tier("   "),
        Case::new("an unknown model has no price", "matrix-unknown-model"),
        Case::new(
            "a period the model does not have is the base rates",
            periodic_key,
        )
        .period(Some("1999-01-01")),
    ]);
    for model in [
        format!("openrouter/anthropic/{key}"),
        format!("{key}@20250929"),
        format!("{key}:latest"),
        format!("models/models/{key}"),
        format!("{key}[1m][2m]"),
        format!("{key}[a]b]"),
        format!("not-{key}"),
        format!("{key}x"),
        format!("{key}-"),
    ] {
        cases.push(Case::new(format!("name form {model}"), model));
    }
    for model in [
        "gemini-2.5-flash-preview-tts",
        "gemini-2.5-pro-preview-tts-0520",
        "gemini-2.5-flash-native-audio-dialog",
        "gemini-2.5-flash-image",
        "gemini-3-pro-image-preview",
        "gemini-2.0-flash-live-001",
        "gemini-omni-flash",
        "gemini-nano-banana-2",
        "gemini-3.5-live-translate",
        "gemini-3.1-flash-live",
        "gpt-4o-audio-preview",
        "gpt-4o-mini-realtime-preview",
        "gpt-4.1-mini-tts",
        "gpt-realtime-mini",
        "gpt-image-1",
        "sora-2",
        "grok-imagine-video",
        "openai/gpt-4o-transcribe",
    ] {
        cases.push(Case::new(format!("token-unsupported model {model}"), model));
    }
    cases
}

/// A model with `earlierRates`, the first by key.
fn periodic_key() -> &'static str {
    let mut keys: Vec<&'static String> = price_table()
        .models
        .iter()
        .filter(|(_, row)| !row.earlier_rates.is_empty())
        .map(|(key, _)| key)
        .collect();
    keys.sort();
    keys.first()
        .copied()
        .map(String::as_str)
        .expect("a model with earlierRates")
}

fn coverage() -> Coverage {
    let rows = price_table().models.values();
    let services: Vec<&Pricing> = rows
        .clone()
        .flat_map(|row| row.service_tiers.values())
        .collect();
    let periods: Vec<&Pricing> = rows
        .clone()
        .flat_map(|row| row.earlier_rates.iter())
        .collect();
    let period_services: Vec<&Pricing> = periods
        .iter()
        .flat_map(|period| period.service_tiers.values())
        .collect();
    Coverage {
        models: price_table().models.len(),
        context_tiers: rows.map(|row| row.context_tiers.len()).sum(),
        service_tiers: services.len(),
        service_tier_context_tiers: services.iter().map(|tier| tier.context_tiers.len()).sum(),
        earlier_rates: periods.len(),
        earlier_rate_context_tiers: periods.iter().map(|row| row.context_tiers.len()).sum(),
        earlier_rate_service_tiers: period_services.len(),
        earlier_rate_service_tier_context_tiers: period_services
            .iter()
            .map(|tier| tier.context_tiers.len())
            .sum(),
    }
}

fn matrix_cases() -> Vec<Case> {
    let table = price_table();
    let mut keys: Vec<&String> = table.models.keys().collect();
    keys.sort();
    let mut cases: Vec<Case> = keys
        .iter()
        .flat_map(|key| {
            let row = &table.models[*key];
            let periods = row.earlier_rates.iter().flat_map(|period| {
                let until = period.until.as_deref().expect("earlierRates.until");
                model_cases(key, period, Some(until))
            });
            model_cases(key, row, None).into_iter().chain(periods)
        })
        .chain(bucket_rule_cases())
        .collect();
    for case in &mut cases {
        case.cost = bucket_cost(&case.bucket());
    }
    cases
}

/// One-line JSON.
fn line<T: Serialize + ?Sized>(value: &T) -> String {
    serde_json::to_string(value).expect("serializable")
}

/// The fixture text: one case per line, so a price change diffs by rule.
fn matrix_text(cases: &[Case]) -> String {
    let body: Vec<String> = cases
        .iter()
        .map(|case| format!("    {}", line(case)))
        .collect();
    format!(
        "{{\n  \"_comment\": {},\n  \"tokens\": {},\n  \"coverage\": {},\n  \"cases\": [\n{}\n  ]\n}}\n",
        line(COMMENT),
        line(&TOKENS),
        line(&coverage()),
        body.join(",\n")
    )
}

const COMMENT: &str = "Generated by src-tauri/src/commands/stats/usage_breakdown/pricing_matrix_tests.rs: every rate row of src/data/model-pricing.json priced by ranking.rs. Do not edit by hand; regenerate with CCHV_UPDATE_GOLDEN=1.";

fn matrix_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../src/test/fixtures/usageBreakdown.pricingMatrix.json")
}

/// The stored matrix is the mirror's prices over the current table
/// (compared as text: `serde_json`'s default parser can read a computed float
/// back a unit in the last place off).
#[test]
fn pricing_matrix_fixture_matches_the_ranking_mirror() {
    let text = matrix_text(&matrix_cases());
    let path = matrix_path();
    if std::env::var_os("CCHV_UPDATE_GOLDEN").is_some_and(|v| v == "1") {
        std::fs::write(&path, &text).expect("write pricing matrix");
    }
    let stored = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| {
            panic!(
                "{}: {e} (regenerate with CCHV_UPDATE_GOLDEN=1)",
                path.display()
            )
        })
        .replace("\r\n", "\n");
    if let Some((line, (stored, built))) = stored
        .lines()
        .zip(text.lines())
        .enumerate()
        .find(|(_, (stored, built))| stored != built)
    {
        panic!(
            "{} is stale at line {}:\n  stored: {stored}\n  mirror: {built}\n(regenerate with CCHV_UPDATE_GOLDEN=1 if the table change is intended)",
            path.display(),
            line + 1
        );
    }
    assert_eq!(
        stored.lines().count(),
        text.lines().count(),
        "{} has a different number of cases (regenerate with CCHV_UPDATE_GOLDEN=1)",
        path.display()
    );
}

/// Every model prices its own name, and a dated, decorated form of it
/// resolves to the same row, never to a shorter key it starts with.
#[test]
fn every_model_prices_its_own_name_and_its_dated_forms() {
    let cases = matrix_cases();
    let cost = |rule: &str| {
        cases
            .iter()
            .find(|case| case.rule == rule)
            .unwrap_or_else(|| panic!("no case {rule}"))
            .cost
    };
    let mut unpriced = Vec::new();
    let mut misrouted = Vec::new();
    for key in price_table().models.keys() {
        let base = cost(&format!("{key}: base rates"));
        if base.is_none() {
            unpriced.push(key.clone());
        }
        if cost(&format!("{key}: dated, decorated name")) != base {
            misrouted.push(key.clone());
        }
    }
    assert_eq!(unpriced, Vec::<String>::new());
    assert_eq!(misrouted, Vec::<String>::new());
}

/// The matrix holds one case per rate row it claims to cover, for the models'
/// own rates and for every earlier period.
#[test]
fn the_matrix_has_a_case_for_every_rate_row() {
    let cases = matrix_cases();
    let count = |needle: &str, earlier: bool| {
        cases
            .iter()
            .filter(|case| case.rule.contains(needle) && case.rule.contains(" until ") == earlier)
            .count()
    };
    let rows = |earlier: bool| {
        let service_tier_rows = cases
            .iter()
            .filter(|case| case.rule.contains(": service tier ") && !case.rule.contains(','))
            .filter(|case| !case.rule.contains(" over every "))
            .filter(|case| case.rule.contains(" until ") == earlier)
            .count();
        [
            count(": base rates", earlier),
            count(": context tier from ", earlier),
            count(": just below context tier ", earlier),
            service_tier_rows,
            count(", context tier from ", earlier),
            count(", just below context tier ", earlier),
        ]
    };
    let coverage = coverage();
    assert_eq!(
        rows(false),
        [
            coverage.models,
            coverage.context_tiers,
            coverage.context_tiers,
            coverage.service_tiers,
            coverage.service_tier_context_tiers,
            coverage.service_tier_context_tiers,
        ]
    );
    assert_eq!(
        rows(true),
        [
            coverage.earlier_rates,
            coverage.earlier_rate_context_tiers,
            coverage.earlier_rate_context_tiers,
            coverage.earlier_rate_service_tiers,
            coverage.earlier_rate_service_tier_context_tiers,
            coverage.earlier_rate_service_tier_context_tiers,
        ]
    );
}

/// An earlier period is priced at its own rates: a bucket in the period
/// differs from the same bucket at the model's own rates wherever the rates
/// differ, and the matrix holds both.
#[test]
fn earlier_periods_are_priced_apart_from_the_models_own_rates() {
    let cases = matrix_cases();
    let cost = |rule: &str| {
        cases
            .iter()
            .find(|case| case.rule == rule)
            .unwrap_or_else(|| panic!("no case {rule}"))
            .cost
    };
    let mut compared = 0;
    for (key, row) in &price_table().models {
        for period in &row.earlier_rates {
            let until = period.until.as_deref().expect("until");
            let earlier = cost(&format!("{key} until {until}: base rates"));
            let own = cost(&format!("{key}: base rates"));
            assert!(earlier.is_some() && own.is_some(), "{key}");
            let same_rates = (period.input, period.output, period.cache_read)
                == (row.input, row.output, row.cache_read);
            assert_eq!(earlier == own, same_rates, "{key} until {until}");
            compared += 1;
        }
    }
    assert!(compared > 0, "the table has earlier periods");
}
