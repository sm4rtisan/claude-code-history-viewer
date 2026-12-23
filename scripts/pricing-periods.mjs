/**
 * Dated rate periods of src/data/model-pricing.json (`earlierRates`).
 *
 * An entry's own rates are the ones after the last `until`; every period of
 * `earlierRates` applied up to and including its `until` (UTC calendar day,
 * `YYYY-MM-DD`) and replaces the entry's rates whole. See
 * docs/pricing-sources/README.md.
 */

/**
 * The rates of `entry` in effect on the UTC day `day`: the first period whose
 * `until` is on or after it, else the entry's own rates. ISO dates compare as
 * strings.
 *
 * @template {{ earlierRates?: Array<{ until: string }> }} T
 * @param {T} entry
 * @param {string} day `YYYY-MM-DD`, UTC
 */
export function ratesInEffect(entry, day) {
  return entry.earlierRates?.find((period) => day <= period.until) ?? entry;
}

/** The ISO day after `day`. */
const nextDay = (day) => new Date(Date.parse(`${day}T00:00:00Z`) + 86_400_000).toISOString().slice(0, 10);

/**
 * Scheduled changes still to come on UTC day `day`: every period that has not
 * ended yet (`until >= day`), as the hand-over from its rates (`before`) to the
 * next period's, or to the entry's own after the last one (`after`). The change
 * takes effect on `from`, the day after `until`.
 *
 * @param {Record<string, { earlierRates?: Array<{ until: string }> }>} models
 * @param {string} day `YYYY-MM-DD`, UTC
 */
export function upcomingChanges(models, day) {
  const changes = [];
  for (const [key, entry] of Object.entries(models)) {
    const periods = entry.earlierRates ?? [];
    periods.forEach((period, index) => {
      if (period.until < day) return;
      changes.push({
        key,
        until: period.until,
        from: nextDay(period.until),
        before: period,
        after: periods[index + 1] ?? entry,
      });
    });
  }
  return changes.sort((a, b) => a.until.localeCompare(b.until) || a.key.localeCompare(b.key));
}
