import { useTranslation } from "react-i18next";
import { cn } from "@/lib/utils";
import { getModelLifecycle } from "./AnalyticsDashboard/utils/calculations";

interface ModelLifecycleBadgeProps {
  model: string;
  /** Drop the date from the label for dense rows; the tooltip keeps it. */
  compact?: boolean;
  className?: string;
}

/**
 * Small pill shown next to a model id when the provider has retired it or
 * announced a shutdown within the notice window. Renders nothing for active
 * or unknown models so callers can drop it in unconditionally.
 */
export const ModelLifecycleBadge: React.FC<ModelLifecycleBadgeProps> = ({ model, compact = false, className }) => {
  const { t } = useTranslation();
  const lifecycle = getModelLifecycle(model);
  if (!lifecycle || lifecycle.status === "active") return null;

  const retired = lifecycle.status === "retired";
  const { deprecatedAt: date, replacedBy, routedTo } = lifecycle;
  const label = compact
    ? retired
      ? t("common.modelLifecycle.retiredShort", "retired")
      : t("common.modelLifecycle.retiringShort", "retiring")
    : retired
      ? t("common.modelLifecycle.retired", { date, defaultValue: "retired {{date}}" })
      : t("common.modelLifecycle.retiring", { date, defaultValue: "retires {{date}}" });
  const hint = [
    routedTo
      ? retired
        ? t("common.modelLifecycle.retiredRoutedHint", { date, model: routedTo, defaultValue: "Since {{date}} the provider sends requests for this model to {{model}}; they still work." })
        : t("common.modelLifecycle.retiringRoutedHint", { date, model: routedTo, defaultValue: "From {{date}} the provider will send requests for this model to {{model}}; they will still work." })
      : retired
        ? t("common.modelLifecycle.retiredHint", { date, defaultValue: "The provider shut this model down on {{date}}. New requests to it fail." })
        : t("common.modelLifecycle.retiringHint", { date, defaultValue: "The provider will shut this model down on {{date}}." }),
    replacedBy && replacedBy !== routedTo
      ? t("common.modelLifecycle.replacement", { model: replacedBy, defaultValue: "Recommended replacement: {{model}}" })
      : null,
  ].filter(Boolean).join(" ");

  return (
    <span
      title={hint}
      // The title is mouse-only; give assistive tech the same sentence.
      aria-label={`${label}. ${hint}`}
      className={cn(
        "inline-flex shrink-0 items-center px-1.5 py-0.5 rounded text-caption uppercase tracking-wide whitespace-nowrap",
        // Rerouted requests still succeed, so only a real shutdown is red.
        retired && !routedTo
          ? "bg-red-500/10 text-red-700 dark:text-red-300"
          : "bg-amber-500/10 text-amber-700 dark:text-amber-300",
        className,
      )}
    >
      {label}
    </span>
  );
};
