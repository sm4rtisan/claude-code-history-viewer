# Model pricing sources

`src/data/model-pricing.json` is the only pricing table the app uses (USD per 1M tokens). Every entry names the official page it was read from (`source`) and the date it was confirmed (`verifiedAt`); `auditedAt` at the top is the last full audit. The per-provider files here are the audit notes for that date: which pages were read, what each model costs, what disagreed with the table, and billing rules that affect the calculation.

| provider | notes | official page |
|---|---|---|
| Anthropic | [anthropic.md](anthropic.md) | https://platform.claude.com/docs/en/about-claude/pricing |
| OpenAI | [openai.md](openai.md) | https://developers.openai.com/api/docs/pricing |
| Google Gemini | [google.md](google.md) | https://ai.google.dev/gemini-api/docs/pricing |
| xAI | [xai.md](xai.md) | https://docs.x.ai/developers/models |
| MiniMax | [minimax.md](minimax.md) | https://platform.minimax.io/docs/guides/pricing-paygo |

## How updates happen

1. **Weekly watch.** `.github/workflows/pricing-watch.yml` runs `node scripts/check-model-pricing.mjs`, which compares the rates in effect today (UTC) with the LiteLLM and OpenRouter price feeds and upserts the "📊 Model pricing watch" issue when rates drift, a shutdown date is near, or a provider lists a model we do not price. It also lists the scheduled rate changes (`earlierRates` periods that have not ended yet) in a section that is not counted as a finding. Run it locally the same way; `--fail-on-diff` makes it exit 1.
2. **Verify on the official page.** The feeds are corroboration only — they round, apply their own discounts (OpenRouter), or lag (LiteLLM still lists a Claude Sonnet 4.5 long-context tier the official page does not have). Open the provider page linked above and read the number there.
3. **Edit the JSON by hand** in a reviewed PR: update the rate, set `verifiedAt` to today, keep `source` pointing at the page you read, and add a `note` when the value needs context (promotional price, alias, rate not on the main table). Bump `auditedAt` only after re-checking every entry.
4. **Record confirmed feed artifacts.** When the official page shows a feed value is wrong (a Batch row, a reseller discount, a stale tier), add it to [`known-feed-differences.json`](known-feed-differences.json) with the feed value, the reason and the date. The watch then lists it under "Known feed differences" instead of counting it, until the feed reports a different value.
5. **Append to the provider file** what changed and why, so the next audit can see the history.

## Dated rates (`earlierRates`)

Providers change list prices on a fixed date (a promotion ends, a deprecated model is routed to another). The table keeps one rate set per model for the rates **now**, and the rate sets that applied before as `earlierRates`, so a request is priced at the rate in effect on the day it was made, not at whatever the table says today:

```json
"gemini-4-carbon": {
  "input": 4, "output": 20, "cacheRead": 0.2, "cacheWrite": null,
  "earlierRates": [
    { "until": "2026-11-30", "input": 2, "output": 10, "cacheRead": 0.1, "cacheWrite": null }
  ]
}
```

- The entry's own rates are the rates **after** the last `until` — the current or latest known rates, and what a request with no timestamp is priced at.
- Each `earlierRates` item is a full rate set (`input`, `output`, `cacheRead`, `cacheWrite`, and optionally `cacheWriteOneHour`, `contextTiers`, `serviceTiers`) plus `until`, the **last day** it applied. It replaces the entry's rates whole, its own context and service tiers included. It has no `provider`, `source` or `note` of its own.
- Items are sorted ascending by `until`, dates strictly increasing (`modelPricingTable.test.ts` checks it). A request belongs to the first period whose `until` is on or after the request's day; later than every `until` it uses the entry's own rates.
- **Days are UTC.** A request stamped `2026-11-30T23:30:00-05:00` is 1 December in UTC, so it is billed at the rates from 1 December. Providers bill on UTC days; the app never uses the local time zone for this.

To record a scheduled change once the provider has published the new rate:

1. Read the old and the new rate, and the first day of the new one, on the official page. The `until` is the **day before** the new rate starts (`$4.00 starting December 1, 2026` → `until: "2026-11-30"`). If the page publishes only the end of a promotion and not the rate after it (`gpt-5.6-sol`: "promotional pricing is available until November 30, 2026"), change nothing but the `note`: an unknown rate is never guessed.
2. Move the current rates into a new `earlierRates` item with that `until`, then put the new rates at the top level. For a second change, add another item with a later `until`; keep earlier ones, they price older history.
3. Describe the schedule in the entry's `note` and, for a model that is routed to another one on a date, price the routed period at the target's rates (`gemini-2.5-pro`: its own rates until 2026-11-30, `gemini-3.8-flash`'s through 2026-12-31, then `gemini-3.8-flash`'s new rate at the top level). Aliases (`gpt-daybreak-blue-latest` …) must get the same `earlierRates` as the model they follow.
4. If an `earlierRates` period has `contextTiers` for a model that `context_tier_min_tokens` in `stats.rs` does not list yet, add it there.
5. Regenerate the pricing matrix, which pins every period row on both the Rust and the TypeScript side: `CCHV_UPDATE_GOLDEN=1 cargo test --lib pricing_matrix -- --test-threads=1` from `src-tauri`.

Never delete an `earlierRates` item because its date has passed: it prices the sessions recorded then. Costs are cut into buckets by period when usage is aggregated (`ModelContextStats.rates_until` in the backend), so no cache needs clearing when the table changes — the table is compiled in, and every cache lives in memory for one run.

## Rules the table follows

- Only official first-party API prices. Subscription products and proxies (Cursor, Copilot, OpenCode, …) are never estimated; see `SOURCE_COST_ONLY_PROVIDER_IDS` in `calculations.ts`.
- A retired model keeps its last published rate with `deprecatedAt` set, so historical sessions stay priced. Unknown ids resolve to "unavailable" — never a default price.
- `cacheWrite: null` means the provider publishes no per-token cache-write charge (Google bills cache storage per hour; xAI and most OpenAI models publish none).
- `contextTiers[].minContextTokens` is the first token count billed at the long rate, using the provider's own definition: xAI and OpenAI "reach" the threshold (200000 / 272000); Google and MiniMax bill above it (200001 / 512001); Anthropic Claude Haiku 5.5 bills prompts over 100,000 (100001). `src-tauri/src/commands/stats.rs::context_tier_min_tokens` keeps its own list of these thresholds for aggregate stats — update it when adding a model with `contextTiers`.
- `serviceTiers.fast` holds fast/priority rates; `calculations.ts` maps a reported `service_tier` of `priority` to `fast`.
- `deprecatedAt` is a provider-announced shutdown date (past or future); `replacedBy` is the replacement the same announcement recommends. `routedTo` is set only when the provider keeps serving the model's requests after that date by sending them to another model ("requests to `gemini-2.5-pro` will automatically route to `gemini-3.8-flash`"). Leave it out when requests fail, or when the routing target has itself ended (`grok-code-fast-1`). With `routedTo`, the badge and the Settings warning say the requests now go to that model instead of saying they fail, and the badge is amber, not red. `routedTo` needs `deprecatedAt` and a priced, non-retired target (`modelPricingTable.test.ts`). Price the routed period at the target's rates, as described under Dated rates. `getModelLifecycle()` turns these into `retired` / `retiring` (within 90 days) / `active`, shown as a badge next to model ids in message details and the Global Overview, and as a warning in Settings Manager when `settings.model` names a retiring model. Anthropic's "not sooner than" dates are tentative and are **not** recorded — only confirmed retirements go in.
- Keys are lowercase model ids and match by exact id or `<key>-…` / `<key>@…` / `<key>:…` prefix, longest key first. Add an explicit key whenever a longer id has a different price than the prefix it would otherwise match (e.g. `claude-fable-5-1`, `minimax-m2.7-highspeed`).
