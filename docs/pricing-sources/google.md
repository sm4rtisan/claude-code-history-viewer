# Google Gemini API Pricing Verification

**Verified on:** 2026-09-02

## 2026-11-30: dated rate periods

Checked on 2026-11-30 against https://ai.google.dev/gemini-api/docs/pricing (read as markdown). Every number below matched the table; none differed. `verifiedAt` and `auditedAt` are unchanged because this was a check of the scheduled changes only, not a full audit.

Google changes these rates on fixed dates, so the table keeps the old rates as `earlierRates` (see [README.md](README.md#dated-rates-earlierrates)) and a request is priced at the rate in effect on its UTC day:

| Model ID | Through (inclusive, UTC) | Input / output / cache read (USD/1M) | From the next day |
|---|---|---|---|
| gemini-4-carbon, gemini-4-argon | 2026-11-30 | 2.00 / 10.00 / 0.10 | 4.00 / 20.00 / 0.20 |
| gemini-3.8-flash, gemini-3.7-flash, gemini-3.6-flash | 2026-12-31 | 0.75 / 3.75 / 0.075 | 1.50 / 7.50 / 0.15 |
| gemini-2.5-pro | 2026-11-30 | 1.25 / 10.00 / 0.125 (above 200k: 2.50 / 15.00 / 0.25) | gemini-3.8-flash's rates: 0.75 / 3.75 / 0.075 through 2026-12-31, then 1.50 / 7.50 / 0.15 |
| gemini-2.5-flash | 2026-11-30 | 0.30 / 2.50 / 0.03 | gemini-3.5-flash-lite's rates: 0.30 / 2.50 / 0.03 (no change today; the period keeps the own rates apart so a later change to gemini-3.5-flash-lite does not reprice older requests) |

- The pricing page says that from 2026-12-01 requests to `gemini-2.5-pro` and `gemini-2.5-flash` are routed to `gemini-3.8-flash` and `gemini-3.5-flash-lite` and billed at their rates. The table prices the routed requests under the model id that was requested, so the history of `gemini-2.5-pro` keeps its old 200k long-context tier up to 2026-11-30 and has none after it (`gemini-3.8-flash` has no long-context tier).
- Only the Standard rate is tabulated; the page's Batch, Flex and Priority rows move on the same dates (for example Priority $3.60 → $7.20 input for the Gemini 4 models) and are not priced by the table.
- `gemini-3.7-flash` is not on the pricing page any more (the page lists 3.8 and 3.6 Flash); its row follows the schedule recorded on 2026-09-02 until the page says otherwise.

## Sources

- https://ai.google.dev/gemini-api/docs/pricing (accessed 2026-09-02)
- https://ai.google.dev/gemini-api/docs/models (accessed 2026-09-02)
- https://ai.google.dev/gemini-api/docs/deprecations (accessed 2026-09-02)
- https://ai.google.dev/gemini-api/docs/models/gemini-3.7-flash (accessed 2026-09-02)
- https://ai.google.dev/gemini-api/docs/models/gemini-3.6-flash (accessed 2026-09-02)
- https://ai.google.dev/gemini-api/docs/models/gemini-3.5-flash (accessed 2026-09-02)
- https://ai.google.dev/gemini-api/docs/models/gemini-3.5-flash-lite (accessed 2026-09-02)
- https://ai.google.dev/gemini-api/docs/models/gemini-3.1-pro-preview (accessed 2026-09-02)
- https://ai.google.dev/gemini-api/docs/models/gemini-3-flash-preview (accessed 2026-09-02)
- https://ai.google.dev/gemini-api/docs/models/gemini-3.1-flash-lite (accessed 2026-09-02)
- https://ai.google.dev/gemini-api/docs/models/gemini-2.5-pro (accessed 2026-09-02)
- https://ai.google.dev/gemini-api/docs/models/gemini-2.5-flash (accessed 2026-09-02)

## Verified prices

| Model ID | Input (USD/1M) | Output (USD/1M) | Cache Read (USD/1M) | Cache Write 5m (USD/1M) | Cache Write 1h (USD/1M) | Long-context threshold & rates | Service tiers | Deprecation/retirement date | Source URL |
|---|---|---|---|---|---|---|---|---|---|
| gemini-3.7-flash | 0.75 | 3.75 | 0.075 | - | - | None | Standard, Batch, Flex, Priority | No shutdown announced | https://ai.google.dev/gemini-api/docs/pricing |
| gemini-3.6-flash | 0.75 | 3.75 | 0.075 | - | - | None | Standard, Batch, Flex, Priority | No shutdown announced | https://ai.google.dev/gemini-api/docs/pricing |
| gemini-3.5-flash | 1.50 | 9.00 | 0.15 | - | - | None | Standard, Batch, Flex, Priority | No shutdown announced | https://ai.google.dev/gemini-api/docs/pricing |
| gemini-3.5-flash-lite | 0.30 | 2.50 | 0.03 | - | - | None | Standard | No shutdown announced | https://ai.google.dev/gemini-api/docs/models/gemini-3.5-flash-lite |
| gemini-3.1-pro-preview | 2.00 | 12.00 | 0.20 | - | - | >200K tokens: 4.00 input, 18.00 output | Standard, Batch, Flex, Priority | No shutdown announced | https://ai.google.dev/gemini-api/docs/pricing |
| gemini-3-flash-preview | 0.50 | 3.00 | 0.05 | - | - | None | Standard, Batch, Flex, Priority | No shutdown announced | https://ai.google.dev/gemini-api/docs/pricing |
| gemini-3.1-flash-lite | 0.25 | 1.50 | 0.025 | - | - | None | Standard | 2027-05-07 | https://ai.google.dev/gemini-api/docs/deprecations |
| gemini-2.5-pro | 1.25 | 10.00 | 0.125 | - | - | >200K tokens: 2.50 input, 15.00 output | Standard, Batch, Flex, Priority | No shutdown announced | https://ai.google.dev/gemini-api/docs/pricing |
| gemini-2.5-flash | 0.30 | 2.50 | 0.03 | - | - | None | Standard, Batch, Flex, Priority | No shutdown announced | https://ai.google.dev/gemini-api/docs/pricing |
| gemini-2.5-flash-lite | 0.10 | 0.40 | 0.01 | - | - | None | Standard | No shutdown announced | https://ai.google.dev/gemini-api/docs/models/gemini-2.5-flash-lite |

## Discrepancies vs current table

### gemini-3.7-flash
- **Status:** OK
- **Current:** 0.75 input, 3.75 output, 0.075 cache read
- **Verified:** 0.75 input, 3.75 output, 0.075 cache read
- **Notes:** Prices valid through 2026-12-31 (promotional rates); increase to 1.50 input, 7.50 output, 0.15 cache read starting 2027-01-01

### gemini-3.6-flash
- **Status:** OK
- **Current:** 0.75 input, 3.75 output, 0.075 cache read
- **Verified:** 0.75 input, 3.75 output, 0.075 cache read
- **Notes:** Prices valid through 2026-12-31 (promotional rates); increase to 1.50 input, 7.50 output, 0.15 cache read starting 2027-01-01

### gemini-3.5-flash
- **Status:** OK
- **Current:** 1.50 input, 9.00 output, 0.15 cache read
- **Verified:** 1.50 input, 9.00 output, 0.15 cache read

### gemini-3.5-flash-lite
- **Status:** OK
- **Current:** 0.30 input, 2.50 output, 0.03 cache read
- **Verified:** 0.30 input, 2.50 output, 0.03 cache read

### gemini-3.1-pro-preview
- **Status:** OK
- **Current:** 2.00 input, 12.00 output, 0.20 cache read; >200K: 4.00 input, 18.00 output
- **Verified:** 2.00 input, 12.00 output, 0.20 cache read; >200K: 4.00 input, 18.00 output

### gemini-3-flash-preview
- **Status:** OK
- **Current:** 0.50 input, 3.00 output, 0.05 cache read
- **Verified:** 0.50 input, 3.00 output, 0.05 cache read
- **Notes:** Status is "Preview" with no shutdown date announced; recommended migration to gemini-3.6-flash

### gemini-3.1-flash-lite
- **Status:** OK (pricing verified; deprecation updated)
- **Current:** 0.25 input, 1.50 output, 0.025 cache read
- **Verified:** 0.25 input, 1.50 output, 0.025 cache read
- **Notes:** Scheduled shutdown: 2027-05-07; recommended replacement is gemini-3.5-flash-lite

### gemini-2.5-pro
- **Status:** OK
- **Current:** 1.25 input, 10.00 output, 0.125 cache read; >200K: 2.50 input, 15.00 output
- **Verified:** 1.25 input, 10.00 output, 0.125 cache read; >200K: 2.50 input, 15.00 output
- **Notes:** Included thinking tokens at no extra cost; asynchronous batch processing available at 50% discount

### gemini-2.5-flash
- **Status:** OK
- **Current:** 0.30 input, 2.50 output, 0.03 cache read
- **Verified:** 0.30 input, 2.50 output, 0.03 cache read
- **Notes:** Output price includes thinking tokens; batch and flex inference modes available

### gemini-2.5-flash-lite
- **Status:** OK
- **Current:** 0.10 input, 0.40 output, 0.01 cache read
- **Verified:** 0.10 input, 0.40 output, 0.01 cache read
- **Notes:** Most cost-efficient multimodal model in the 2.5 family

## Notes

### Promotional pricing and expiry
- **Gemini 3.7 Flash and 3.6 Flash:** Current promotional paid-tier rates ($0.75 input, $3.75 output, $0.075 cache read) are **valid through 2026-12-31**. Starting 2027-01-01, rates will increase to $1.50 input, $7.50 output, and $0.15 cache read. This matches the comment in the current table stating "promotional paid-tier rates are valid through 2026-12-31".

### Cache pricing structure
- Google Gemini models publish cache read pricing but do not separately bill cache write (storage) operations. Instead, they charge a separate hourly storage rate for cached tokens ($0.50–$1.00 per 1M tokens per hour depending on model tier and promotion status).
- Our current table structure uses `cacheWrite` fields which are not applicable to Google's Gemini models; Google only specifies `cacheRead` and storage fees.

### Output tokens and thinking
- All Gemini models with thinking capability (2.5 Pro, 2.5 Flash, 3.1 Pro Preview, 3-Flash Preview) include thinking tokens in the output price—there is no separate billing for reasoning/thinking tokens vs. regular output tokens.

### Tiered pricing (long-context)
- **Gemini 3.1 Pro Preview and Gemini 2.5 Pro** both use context-length-based tiering:
  - Prompts ≤200K tokens use the base rate
  - Prompts >200K tokens trigger the higher tier for **the entire request** (not just tokens above the threshold)

### Model deprecation and recommended migrations
- **gemini-3.1-flash-lite:** Scheduled for shutdown on 2027-05-07. Recommended replacement is `gemini-3.5-flash-lite` (higher performance) or continue using the stable version.
- **gemini-3-flash-preview:** No shutdown date announced, but Google recommends migrating to `gemini-3.6-flash` for general availability and stability.
- **Gemini 2.0 models:** Already deprecated and shut down as of 2026-06-01.

### Service tiers
- Gemini 3.7 Flash, 3.6 Flash, and 3.5 Flash support additional service tiers: **Batch** (50% discount), **Flex**, and **Priority** (higher rates for faster processing).
- Gemini 3.5 Flash-Lite and 3.1 Flash-Lite support Standard tier only.
- All 2.5 models support Standard, Batch, Flex, and Priority tiers.

## 2026-10-01 update (pricing watch #596)

- **Added `gemini-3.8-flash`** (https://ai.google.dev/gemini-api/docs/pricing): "$0.75 through December 31, 2026. $1.50 starting January 1, 2027." / output "$3.75 … $7.50" / cache "$0.075 … $0.15"; no long-context tier. Same shape and promotional note as `gemini-3.7-flash`. Priority ($1.35 / $6.75 / $0.135) not stored.

## 2026-10-10 update (pricing watch)

- **`gemini-nano-banana-2.1` excluded, not priced.** https://ai.google.dev/gemini-api/docs/pricing: "An update to Nano Banana 2 (Gemini 3.1 Flash Image), built for high-efficiency image generation…"; input "$1.50 (text/image/video)", output "$7.50 (text and thinking)" / "$30.00 (images)". Image output tokens can't be told apart from text output in token-only usage, so the id is added to `TOKEN_UNSUPPORTED_MODEL_PATTERNS` (`/^gemini-nano-banana(?:-|$)/`); the existing `-image` pattern did not catch it. OpenRouter's $1.5/$7.5 is the text rate only. The watch keeps listing it under new models until its 45-day window closes (~2026-11-20).

## 2026-11-18 update (pricing watch #647)

- **`gemini-3.8-flash`: unchanged.** https://ai.google.dev/gemini-api/docs/pricing#gemini-3.8-flash, Standard, paid tier: input "$0.75 through December 31, 2026. $1.50 starting January 1, 2027."; output "$3.75 through December 31, 2026. $7.50 starting January 1, 2027."; context caching "$0.075 through December 31, 2026. $0.15 starting January 1, 2027.". OpenRouter's $0.825 / $4.125 / $0.0825 is a flat 10% above the official rate; recorded as known feed differences.

## 2026-11-22 full audit (pricing watch #647)

Every Gemini entry re-checked against https://ai.google.dev/gemini-api/docs/pricing (Standard, paid tier), https://ai.google.dev/gemini-api/docs/models and https://ai.google.dev/gemini-api/docs/deprecations.

- **Rates unchanged**: 3.8 Flash and 3.6 Flash (0.75 / 3.75 / 0.075 through 2026-12-31), 3.5 Flash-Lite (0.30 / 2.50 / 0.03), 3.1 Flash-Lite (0.25 / 1.50 / 0.025), 3.1 Pro Preview (2 / 12 / 0.20; >200k 4 / 18 / 0.40), 3 Flash Preview (0.50 / 3 / 0.05), 2.5 Pro (1.25 / 10 / 0.125; >200k 2.50 / 15 / 0.25), 2.5 Flash (0.30 / 2.50 / 0.03), 2.5 Flash-Lite (0.10 / 0.40 / 0.01).
- **`gemini-2.5-pro` / `gemini-2.5-flash` retire 2026-12-01**: "Effective December 1, 2026, all API requests to `gemini-2.5-pro` will automatically route to `gemini-3.8-flash` and be billed at Gemini 3.8 Flash rates" (2.5 Flash → `gemini-3.5-flash-lite`). Recorded `deprecatedAt: 2026-12-01` with those `replacedBy`. `gemini-2.5-flash-lite` "is not deprecated".
- **`gemini-3.7-flash` / `gemini-3.5-flash`**: not on the pricing page; the deprecations page says their endpoints "automatically route API requests to `gemini-3.8-flash`" / "`gemini-3.6-flash`". Kept at their recorded rates and dates.
- **Added Gemini 4** (not on the Free tier; implicit caching only): `gemini-4-carbon` and `gemini-4-argon` "$2.00 through November 30, 2026. $4.00 starting December 1, 2026." input, $10 → $20 output, $0.10 → $0.20 caching — recorded at the current rate with the December rate in `note`, as for 3.8 Flash; `gemini-4-neon` 3 / 15 / 0.15; `gemini-4-hydrogen` 1.50 / 7.50 / 0.075. No long-context tier is published.
- **Not added**: Gemini Omni Flash (`gemini-omni-1.1/1.2-flash`, video generation), Nano Banana 2.1 (image), TTS and Live models — not coding-assistant chat models.

## 2026-12-08 update (pricing watch #647)

- **`gemini-4-argon` retires 2026-12-15.** https://ai.google.dev/gemini-api/docs/deprecations (now served from aistudio.google.com/docs/deprecations), "Gemini 4 models": `gemini-4-argon`, released October 13, 2026, shutdown December 15, 2026, replacement `gemini-4-carbon`; "API requests to gemini-4-argon will automatically route to gemini-4-carbon" at Gemini 4 Carbon rates. Recorded `deprecatedAt: 2026-12-15`, `replacedBy: gemini-4-carbon`. The pricing page lists both at $4.00 / $20.00 / $0.20 (Standard, paid tier), so the routed period needs no new `earlierRates` item. LiteLLM reported the date first.
- **`gemini-omni-1.1-flash` / `gemini-omni-1.2-flash`** are still listed by the watch as new models; they stay excluded (video generation, see the 2026-11-22 audit) and drop out of the 45-day window in December.
