import { describe, expect, it } from "vitest";
import table from "../src/data/model-pricing.json";
import { ratesInEffect, upcomingChanges } from "./pricing-periods.mjs";

const entry = {
  input: 4,
  earlierRates: [
    { until: "2026-11-30", input: 1 },
    { until: "2026-12-31", input: 2 },
  ],
};

describe("ratesInEffect", () => {
  it("uses the first period that has not ended, the end day included", () => {
    expect(ratesInEffect(entry, "2026-01-01").input).toBe(1);
    expect(ratesInEffect(entry, "2026-11-30").input).toBe(1);
    expect(ratesInEffect(entry, "2026-12-01").input).toBe(2);
    expect(ratesInEffect(entry, "2026-12-31").input).toBe(2);
  });

  it("uses the entry's own rates after the last period, and when it has none", () => {
    expect(ratesInEffect(entry, "2027-01-01")).toBe(entry);
    const plain = { input: 7 };
    expect(ratesInEffect(plain, "2026-11-30")).toBe(plain);
  });
});

describe("upcomingChanges", () => {
  it("lists the periods that have not ended, with what follows them", () => {
    const models = { a: entry, plain: { input: 1 } };
    const [first, second] = upcomingChanges(models, "2026-11-30");
    expect(first).toMatchObject({ key: "a", until: "2026-11-30", from: "2026-12-01" });
    expect(first.before.input).toBe(1);
    expect(first.after.input).toBe(2);
    expect(second).toMatchObject({ until: "2026-12-31", from: "2027-01-01" });
    expect(second.after).toBe(entry);
    expect(upcomingChanges(models, "2026-12-01").map((c) => c.until)).toEqual(["2026-12-31"]);
    expect(upcomingChanges(models, "2027-01-01")).toEqual([]);
  });

  it("orders by date, then model", () => {
    const models = {
      b: { earlierRates: [{ until: "2026-12-31" }] },
      c: { earlierRates: [{ until: "2026-11-30" }] },
      a: { earlierRates: [{ until: "2026-12-31" }] },
    };
    expect(upcomingChanges(models, "2026-11-01").map((c) => c.key)).toEqual(["c", "a", "b"]);
  });

  it("reads the real table", () => {
    expect(upcomingChanges(table.models, "2026-01-01").length).toBeGreaterThan(0);
    // gemini-4-carbon: the promotional rate holds through 2026-11-30.
    expect(ratesInEffect(table.models["gemini-4-carbon"], "2026-11-30").input).toBe(2);
    expect(ratesInEffect(table.models["gemini-4-carbon"], "2026-12-01").input).toBe(4);
  });
});
