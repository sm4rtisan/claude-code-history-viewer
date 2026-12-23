import { describe, expect, it } from "vitest";
import pricingTable from "../../../data/model-pricing.json";
import type { ModelContextStats } from "../../../types";
import { calculateModelPrice } from "./calculations";
import {
  calculateGlobalCostSummary,
  calculateRetirementImpact,
  type ModelUsageLike,
} from "./globalCalculations";

const M = 1_000_000;
const CARBON = "gemini-4-carbon";
const PRO = "gemini-2.5-pro";

const carbon = pricingTable.models[CARBON];
const pro = pricingTable.models[PRO];
const carbonEarlier = carbon.earlierRates[0];
const proFirst = pro.earlierRates[0];
const proRouted = pro.earlierRates[1];
const flash = pricingTable.models["gemini-3.8-flash"];

/** One bucket of `input` 1M tokens, in the period `ratesUntil` names. */
const bucket = (overrides: Partial<ModelContextStats> = {}): ModelContextStats => ({
  min_context_tokens: 0,
  token_count: M,
  input_tokens: M,
  output_tokens: 0,
  cache_creation_tokens: 0,
  cache_read_tokens: 0,
  reasoning_tokens: 0,
  ...overrides,
});

const usage = (
  modelName: string,
  buckets: ModelContextStats[],
  overrides: Partial<ModelUsageLike> = {},
): ModelUsageLike => ({
  model_name: modelName,
  token_count: buckets.reduce((n, b) => n + b.token_count, 0),
  input_tokens: buckets.reduce((n, b) => n + b.input_tokens, 0),
  output_tokens: 0,
  cache_creation_tokens: 0,
  cache_read_tokens: 0,
  context_breakdown: buckets,
  ...overrides,
});

describe("calculateModelPrice with a rate period", () => {
  it("prices at the period `ratesUntil` names", () => {
    expect(calculateModelPrice(CARBON, M, 0, 0, 0, { ratesUntil: carbonEarlier.until })).toBe(
      carbonEarlier.input,
    );
    expect(carbonEarlier.input).not.toBe(carbon.input);
  });

  it("prices at the model's own rates without `ratesUntil`", () => {
    expect(calculateModelPrice(CARBON, M, 0, 0, 0)).toBe(carbon.input);
    expect(calculateModelPrice(CARBON, M, 0, 0, 0, { ratesUntil: undefined })).toBe(carbon.input);
  });

  it("prices at the own rates when the model has no such period", () => {
    expect(calculateModelPrice(CARBON, M, 0, 0, 0, { ratesUntil: "1999-01-01" })).toBe(carbon.input);
    // A model without any periods ignores `ratesUntil`.
    expect(calculateModelPrice("claude-haiku-5-5", M, 0, 0, 0, { ratesUntil: "2026-11-30" })).toBe(
      calculateModelPrice("claude-haiku-5-5", M, 0, 0, 0),
    );
  });

  it("selects context tiers inside the period, which replaces the own tiers whole", () => {
    const longContext = proFirst.contextTiers[0].minContextTokens;
    const at = (ratesUntil: string | undefined, contextTokens: number) =>
      calculateModelPrice(PRO, M, 0, 0, 0, { ratesUntil, contextTokens });

    expect(at(proFirst.until, 0)).toBe(proFirst.input);
    expect(at(proFirst.until, longContext)).toBe(proFirst.contextTiers[0].input);
    // The routed period and the own rates have no long-context tier.
    expect(at(proRouted.until, longContext)).toBe(proRouted.input);
    expect(at(undefined, longContext)).toBe(pro.input);
    // The own rates are the post-routing gemini-3.8-flash rates.
    expect(pro.input).toBe(flash.input);
  });
});

describe("calculateGlobalCostSummary with rate periods", () => {
  it("prices buckets of two periods separately and sums them", () => {
    const summary = calculateGlobalCostSummary(
      [
        usage(CARBON, [
          bucket({ rates_until: carbonEarlier.until }),
          bucket({ input_tokens: 2 * M, token_count: 2 * M }),
        ]),
      ],
      3 * M,
    );
    expect(summary.totalEstimatedCost).toBeCloseTo(carbonEarlier.input + 2 * carbon.input, 12);
    // Neither period's rate applied to all the tokens.
    expect(summary.totalEstimatedCost).not.toBeCloseTo(3 * carbonEarlier.input, 6);
    expect(summary.totalEstimatedCost).not.toBeCloseTo(3 * carbon.input, 6);
  });

  it("splits one-hour cache writes by period too", () => {
    const withWrite = (ratesUntil?: string) =>
      calculateGlobalCostSummary(
        [
          usage("claude-sonnet-4-5", [
            bucket({
              rates_until: ratesUntil,
              input_tokens: 0,
              token_count: M,
              cache_creation_tokens: M,
              cache_creation_tokens_5m: 0,
              cache_creation_tokens_1h: M,
            }),
          ]),
        ],
        M,
      ).totalEstimatedCost;
    // No period of this model: the one-hour write is the same either way.
    expect(withWrite("2026-11-30")).toBe(withWrite());
  });
});

describe("calculateRetirementImpact with rate periods", () => {
  const retired = new Date(Date.UTC(2026, 11, 15, 12));

  it("prices the retiring model in each bucket's period and the replacement at current rates", () => {
    const [row] = calculateRetirementImpact(
      [
        usage(PRO, [
          bucket({ rates_until: proFirst.until }),
          bucket({ rates_until: proRouted.until }),
          bucket(),
        ]),
      ],
      retired,
    );
    expect(row?.replacedBy).toBe("gemini-3.8-flash");
    expect(row?.currentCost).toBeCloseTo(proFirst.input + proRouted.input + pro.input, 12);
    // The replacement bills all 3M tokens at gemini-3.8-flash's current rate.
    expect(row?.replacementCost).toBeCloseTo(3 * flash.input, 12);
  });
});
