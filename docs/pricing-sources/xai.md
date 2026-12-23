# xAI Pricing Verification – 2026-09-02

## Sources

- https://docs.x.ai/developers/models (fetched 2026-09-02; text API pricing table + alias rules)
- https://docs.x.ai/developers/models/grok-4.6 (fetched 2026-09-02)
- https://docs.x.ai/developers/models/grok-4.5 (fetched 2026-09-02; lists aliases `grok-4.5-latest`, `grok-build-latest`)
- https://docs.x.ai/developers/models/grok-4.3 (fetched 2026-09-02)
- https://docs.x.ai/developers/models/grok-code-fast-1 (fetched 2026-09-02; page title "Grok Build 0.1", lists aliases `grok-code-fast-1`, `grok-code-fast`, `grok-code-fast-1-0825`)
- https://docs.x.ai/developers/models/grok-4 — redirects to the models index; grok-4 is no longer documented.

## Verified prices

All rates USD per 1M tokens. xAI publishes no cache-write charge; cached prompt tokens are billed at the "cached input" rate. Long-context pricing applies to **every token in the request** once the prompt reaches 200k tokens (`minContextTokens: 200000`).

| model id | input | output | cache read | cache write 5m | cache write 1h | ≥200k prompt | service tiers | deprecation | source |
|---|---|---|---|---|---|---|---|---|---|
| grok-4.6 | 2.00 | 6.00 | 0.50 | - | - | 4.00 / 12.00 / 1.00 | - | none published | models/grok-4.6 |
| grok-4.5 | 2.00 | 6.00 | 0.30 | - | - | 4.00 / 12.00 / 0.60 | - | none published | models/grok-4.5 |
| grok-build-latest | alias of grok-4.5 | | | | | | | | models/grok-4.5 |
| grok-4.3 | 1.25 | 2.50 | 0.20 | - | - | 2.50 / 5.00 / 0.40 | - | none published | models/grok-4.3 |
| grok-4.20-0309-reasoning | 1.25 | 2.50 | 0.20 | - | - | 2.50 / 5.00 / 0.40 | - | none published | models index |
| grok-4.20-0309-non-reasoning | 1.25 | 2.50 | 0.20 | - | - | 2.50 / 5.00 / 0.40 | - | none published | models index |
| grok-4.20-multi-agent-0309 | 1.25 | 2.50 | 0.20 | - | - | 2.50 / 5.00 / 0.40 | - | none published | models index |
| grok-build-0.1 | 1.00 | 2.00 | 0.20 | - | - | 2.00 / 4.00 / 0.40 | - | none published | models/grok-code-fast-1 |
| grok-code-fast-1 / grok-code-fast / grok-code-fast-1-0825 | aliases of grok-build-0.1 | | | | | | | | models/grok-code-fast-1 |
| grok-4 | 3.00 | 15.00 | 0.75 | - | - | UNVERIFIED | - | no longer documented; LiteLLM records 2026-05-15 | last published rate |

## Discrepancies vs current table

- grok-4.6, grok-4.5, grok-build-latest, grok-4.3, grok-4.20-*: **OK** (rates match). Threshold corrected 200,001 → 200,000 because xAI bills the higher rate once the prompt *reaches* 200k.
- grok-build-0.1: **OK**.
- grok-code-fast-1, grok-code-fast, grok-code-fast-1-0825: **MISMATCH** — table had 1.25 / 2.50 / 0.20 (grok-4.3 rates). They are aliases of grok-build-0.1 → 1.00 / 2.00 / 0.20 (long: 2.00 / 4.00 / 0.40).
- grok-4.5-build: **NOT LISTED** anywhere on docs.x.ai → removed. `grok-4.5-build…` ids still resolve to grok-4.5 through prefix matching.
- grok-build: **NOT LISTED** → removed. Concrete ids (`grok-build-0.1`, `grok-build-latest`) are priced explicitly.
- grok-4: **NOT LISTED** (page redirects). Kept at its last published rate with `deprecatedAt: 2026-05-15` so historical sessions stay priced.

## Notes

- Aliases: `<model>` → latest stable, `<model>-latest` → latest version, `<model>-<date>` → pinned snapshot.
- No Batch API discount is modelled; only grok-4.3 documents one (20%).
- Imagine/voice models are per-image / per-second / per-character and are excluded from the token table.

## 2026-10-01 update (pricing watch #596)

- **Added `grok-4.7`** (https://docs.x.ai/developers/models/grok-4.7): "Input Tokens $2.00 … Cached tokens $0.50 … Output Tokens $6.00", with "different rates for requests which exceed the 200K context window" — long 4.00 / 1.00 / 12.00, threshold 200000. The OpenRouter feed's $1.6/$4.8 does not match the official page.
- `grok-4.20-multi-agent-0309` re-confirmed (1.25 / 0.2 / 2.5, long 2.5 / 0.4 / 5).

## 2026-11-22 full audit (pricing watch #647)

Every xAI entry re-checked against https://docs.x.ai/developers/models and the `grok-4.5` / `grok-build-0.1` model pages.

- **Rates unchanged** for grok-4.7, 4.6, 4.5 (aliases `grok-4.5-latest`, `grok-build-latest`), 4.3, 4.20-0309-reasoning / non-reasoning / multi-agent and grok-build-0.1, including the ≥200k rows.
- **`grok-code-fast-1`, `grok-code-fast`, `grok-code-fast-1-0825`**: https://docs.x.ai/developers/models/grok-code-fast-1 now redirects to the models index and the `grok-build-0.1` page lists no aliases. Kept at the grok-build-0.1 rate with their 2026-09-02 `verifiedAt`. LiteLLM's 2026-05-15 shutdown for `grok-code-fast-1` (grok-4's date) and 2026-11-19 for `grok-build-0.1` are not published by xAI, which still lists grok-build-0.1 with pricing; both recorded as known feed differences.

## 2026-11-29 update (pricing watch #647)

Targeted check against https://docs.x.ai/developers/models, https://docs.x.ai/developers/release-notes and https://docs.x.ai/developers/migration/may-15-retirement. This corrects the 2026-11-22 audit: both LiteLLM shutdown dates were right.

- **`grok-build-0.1` ended 2026-11-19.** Release notes, November: "`grok-build-0.1` reached end of life on November 19, 2026 and is no longer served on the API." It is no longer on the models pricing table, and `models/grok-build-0.1` returns 404. Recorded `deprecatedAt: 2026-11-19`; no replacement is named, so no `replacedBy`. Rates kept as its last published rate (1.00 / 2.00 / 0.20, ≥200k 2.00 / 4.00 / 0.40).
- **`grok-code-fast-1` retired 2026-05-15.** The May 15 retirement guide lists `grok-code-fast-1` among the retired slugs: "After May 15, requests to `grok-code-fast-1` are routed to `grok-build-0.1`." Recorded `deprecatedAt: 2026-05-15` on `grok-code-fast-1` and its aliases `grok-code-fast` / `grok-code-fast-1-0825`. They have no `replacedBy`, because the named target has since ended. Rates unchanged (grok-build-0.1's).
- Removed both entries from `known-feed-differences.json`.
