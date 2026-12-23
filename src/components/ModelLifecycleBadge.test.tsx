import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { render, screen } from "@testing-library/react";

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (_key: string, options?: { defaultValue?: string } & Record<string, unknown>) =>
      (options?.defaultValue ?? _key).replace(/\{\{(\w+)\}\}/g, (_m, name: string) => String(options?.[name] ?? "")),
  }),
}));

import { ModelLifecycleBadge } from "./ModelLifecycleBadge";

describe("ModelLifecycleBadge", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date(2026, 8, 2, 12));
  });
  afterEach(() => vi.useRealTimers());

  it("renders nothing for an active model", () => {
    const { container } = render(<ModelLifecycleBadge model="claude-sonnet-4-6" />);
    expect(container).toBeEmptyDOMElement();
  });

  it("renders nothing for an unknown model", () => {
    const { container } = render(<ModelLifecycleBadge model="mystery-9000" />);
    expect(container).toBeEmptyDOMElement();
  });

  it("labels a retired model with its date and names the replacement in the hint", () => {
    render(<ModelLifecycleBadge model="gpt-5-codex" />);
    const badge = screen.getByText("retired 2026-07-23");
    expect(badge.getAttribute("title")).toContain("2026-07-23");
    expect(badge.getAttribute("title")).toContain("gpt-5.6-sol");
  });

  it("labels an upcoming shutdown as retiring", () => {
    render(<ModelLifecycleBadge model="gpt-4.1-nano" />);
    expect(screen.getByText("retires 2026-10-23")).toBeTruthy();
  });

  it("marks a shutdown in red and says new requests fail", () => {
    render(<ModelLifecycleBadge model="gpt-5-codex" />);
    const badge = screen.getByText("retired 2026-07-23");
    expect(badge.getAttribute("title")).toContain("fail");
    expect(badge.className).toContain("bg-red-500/10");
  });

  it("describes a rerouted retirement as routing, not failing", () => {
    vi.setSystemTime(new Date(2026, 11, 8, 12));
    render(<ModelLifecycleBadge model="gemini-2.5-pro" />);
    const badge = screen.getByText("retired 2026-12-01");
    const hint = badge.getAttribute("title") ?? "";
    expect(hint).toContain("gemini-3.8-flash");
    expect(hint).toContain("still work");
    expect(hint).not.toContain("fail");
    // The routing target is the replacement; it is not named twice.
    expect(hint).not.toContain("Recommended replacement");
    expect(badge.getAttribute("aria-label")).toContain(hint);
    expect(badge.className).toContain("bg-amber-500/10");
  });

  it("announces an upcoming reroute before the date", () => {
    vi.setSystemTime(new Date(2026, 11, 8, 12));
    render(<ModelLifecycleBadge model="gemini-4-argon" />);
    const hint = screen.getByText("retires 2026-12-15").getAttribute("title") ?? "";
    expect(hint).toContain("will send requests for this model to gemini-4-carbon");
  });
});
