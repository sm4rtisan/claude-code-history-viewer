import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { render, screen } from "@testing-library/react";

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    // Echo the key and the interpolated values so the test can tell the
    // sentences apart without depending on locale wording.
    t: (key: string, options?: Record<string, unknown>) =>
      [key, options?.replacement, options?.model].filter(Boolean).join(" "),
    i18n: { language: "en" },
  }),
}));

import { GeneralSection } from "./GeneralSection";

const renderWithModel = (model: string) =>
  render(
    <GeneralSection
      settings={{ model }}
      isExpanded
      onToggle={() => {}}
      onChange={() => {}}
      readOnly={false}
    />
  );

// #909: a retired model whose requests the provider reroutes must not be
// reported as failing.
describe("GeneralSection model retirement warning", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date(2026, 11, 8, 12));
  });
  afterEach(() => vi.useRealTimers());

  it("says a shut-down model's requests fail", () => {
    renderWithModel("gpt-5-codex");
    const alert = screen.getByRole("alert");
    expect(alert.textContent).toContain("settingsManager.general.modelRetired ");
    expect(alert.className).toContain("bg-red-500/10");
  });

  it("says a rerouted model's requests go to the routing target", () => {
    renderWithModel("gemini-2.5-pro");
    const alert = screen.getByRole("alert");
    expect(alert.textContent).toContain("settingsManager.general.modelRetiredRouted gemini-3.8-flash");
    expect(alert.textContent).not.toContain("settingsManager.general.modelRetired ");
    // The target is the replacement, so it is not repeated as a second sentence.
    expect(alert.textContent).not.toContain("settingsManager.general.modelReplacement");
    expect(alert.className).toContain("bg-amber-500/10");
    // Switching away from the retired id stays available.
    expect(screen.getByRole("button", { name: /settingsManager\.general\.modelSwitch/ })).toBeTruthy();
  });

  it("announces an upcoming reroute", () => {
    renderWithModel("gemini-4-argon");
    expect(screen.getByRole("alert").textContent).toContain(
      "settingsManager.general.modelRetiringRouted gemini-4-carbon"
    );
  });
});
