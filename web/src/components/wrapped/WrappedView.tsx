"use client";

import { useMemo, useState } from "react";
import Link from "next/link";
import {
  ArrowLeftIcon,
  AwardIcon,
  BookOpenIcon,
  CalendarDaysIcon,
  CheckIcon,
  ClockIcon,
  CloudIcon,
  CopyIcon,
  DownloadIcon,
  FeatherIcon,
  FlameIcon,
  GaugeIcon,
  LaptopIcon,
  LayersIcon,
  MilestoneIcon,
  PlayIcon,
  PlugIcon,
  SparklesIcon,
  TrendingUpIcon,
  ZapIcon,
} from "lucide-react";
import { toast } from "react-toastify";
import { Avatar, AvatarFallback, AvatarImage } from "@/components/ui/avatar";
import { Button } from "@/components/ui/button";
import { VerifiedBadge } from "@/components/ui/VerifiedBadge";
import { CONTAINER } from "@/components/layout/Container";
import { useLocale, useT } from "@/components/layout/LocaleProvider";
import { SourceLogo } from "@/components/SourceLogo";
import { ModelIcon } from "@/components/profile/ModelIcon";
import { WrappedCalendarHeatmap } from "@/components/wrapped/WrappedCalendarHeatmap";
import { WrappedStoryModal } from "@/components/wrapped/WrappedStoryModal";
import { SOURCE_DISPLAY_NAMES } from "@/lib/constants";
import type { ClientType } from "@/lib/types";
import { localizeHref } from "@/lib/i18n/config";
import { formatDate } from "@/lib/i18n/format";
import { richText } from "@/lib/i18n/rich";
import { formatCurrency, formatDuration, formatNumber, formatPercent } from "@/lib/format";
import { wrappedOgImageUrl } from "@/lib/og/ogImage";
import type { WrappedProviderId, WrappedReport } from "@/lib/wrapped/types";
import { cn } from "@/lib/utils";

/** Reference dates for localized month/weekday labels pinned to UTC. */
const MONTH_REFS = Array.from({ length: 12 }, (_, m) => new Date(Date.UTC(2026, m, 15)));
const WEEKDAY_REFS = [7, 8, 9, 10, 11, 12, 13].map((d) => new Date(Date.UTC(2024, 0, d)));
const MON_TO_SUN_ORDER = [1, 2, 3, 4, 5, 6, 0] as const;

const PROVIDER_COLORS: Record<WrappedProviderId, string> = {
  anthropic: "bg-[#D97757]",
  openai: "bg-[#10A37F]",
  google: "bg-[#4285F4]",
  deepseek: "bg-[#4D6BFE]",
  xai: "bg-slate-600 dark:bg-slate-300",
  moonshot: "bg-[#6366F1]",
  zhipu: "bg-[#2563EB]",
  minimax: "bg-[#EC4899]",
  qwen: "bg-[#8B5CF6]",
  mistral: "bg-[#F97316]",
  other: "bg-muted-foreground/50",
};

function displayClientName(client: string): string {
  const key = client.toLowerCase() as ClientType;
  return Object.prototype.hasOwnProperty.call(SOURCE_DISPLAY_NAMES, key)
    ? SOURCE_DISPLAY_NAMES[key]
    : client;
}

function formatUtcCalendarDate(
  isoDate: string,
  locale: "en" | "zh-CN" | "ja",
  options: Intl.DateTimeFormatOptions = { month: "short", day: "numeric" },
): string {
  const date = new Date(`${isoDate}T12:00:00Z`);
  return formatDate(date, locale, { ...options, timeZone: "UTC" });
}

function XIcon({ className }: { className?: string }) {
  return (
    <svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true" className={className}>
      <path d="M18.244 2.25h3.308l-7.227 8.26 8.502 11.24H16.17l-5.214-6.817L4.99 21.75H1.68l7.73-8.835L1.254 2.25H8.08l4.713 6.231zm-1.161 17.52h1.833L7.084 4.126H5.117z" />
    </svg>
  );
}

function TokensCoverMark() {
  return (
    <svg viewBox="0 0 64 64" width={20} height={20} aria-hidden="true" className="shrink-0">
      <rect width={64} height={64} rx={14} fill="#2F6FDB" />
      <g stroke="#FFFFFF" strokeWidth={5.5} strokeLinecap="round" fill="none">
        <path d="M14 15h36" />
        <path d="M32 15v34" />
        <path d="M22 27h20" opacity={0.78} />
        <path d="M24.5 37h15" opacity={0.52} />
        <path d="M27 47h10" opacity={0.32} />
      </g>
    </svg>
  );
}

function WrappedTokenComposition({ report }: { report: WrappedReport }) {
  const t = useT();
  const locale = useLocale();
  const { totals } = report;

  const parts = useMemo(() => {
    const raw = [
      { key: "input", value: totals.inputTokens, className: "bg-chart-1" },
      { key: "output", value: totals.outputTokens, className: "bg-chart-2" },
      { key: "cacheRead", value: totals.cacheReadTokens, className: "bg-chart-3" },
      { key: "cacheWrite", value: totals.cacheWriteTokens, className: "bg-chart-4" },
      { key: "reasoning", value: totals.reasoningTokens, className: "bg-chart-5" },
    ].filter((p) => p.value > 0);
    const total = raw.reduce((s, p) => s + p.value, 0);
    return raw.map((p) => ({ ...p, share: total > 0 ? (p.value / total) * 100 : 0 }));
  }, [totals]);

  if (parts.length === 0) return null;

  return (
    <div className="flex flex-col gap-3 rounded-xl border bg-card p-5">
      <h3 className="text-sm font-semibold tracking-tight">
        {t("wrapped.toolkit.compositionHeading")}
      </h3>
      <div className="flex h-2 w-full overflow-hidden rounded-full bg-muted">
        {parts.map((p) => (
          <div
            key={p.key}
            className={p.className}
            style={{ width: `${p.share}%` }}
            title={`${t(`profile.tokens.${p.key}`)}: ${formatNumber(p.value, true, locale)}`}
          />
        ))}
      </div>
      <dl className="flex flex-wrap gap-x-6 gap-y-2">
        {parts.map((p) => (
          <div key={p.key} className="flex items-center gap-2">
            <span className={cn("size-2 rounded-full", p.className)} aria-hidden="true" />
            <dt className="text-xs text-muted-foreground">{t(`profile.tokens.${p.key}`)}</dt>
            <dd className="tabular text-xs font-medium">
              {formatNumber(p.value, true, locale)}{" "}
              <span className="font-normal text-muted-foreground">
                {formatPercent(p.share, locale)}
              </span>
            </dd>
          </div>
        ))}
      </dl>
    </div>
  );
}

function WrappedProviderBreakdown({ report }: { report: WrappedReport }) {
  const t = useT();
  const locale = useLocale();
  if (report.providers.length === 0) return null;

  return (
    <div className="flex flex-col gap-3 rounded-xl border bg-card p-5">
      <h3 className="text-sm font-semibold tracking-tight">
        {t("wrapped.toolkit.providersHeading")}
      </h3>
      <div className="flex h-2.5 w-full overflow-hidden rounded-full bg-muted">
        {report.providers.map((p) => (
          <div
            key={p.provider}
            className={PROVIDER_COLORS[p.provider]}
            style={{ width: `${Math.max(1, p.share)}%` }}
            title={`${t(`wrapped.toolkit.providers.${p.provider}`)}: ${formatNumber(p.tokens, true, locale)} (${formatPercent(p.share, locale)})`}
          />
        ))}
      </div>
      <dl className="flex flex-wrap gap-x-6 gap-y-2">
        {report.providers.map((p) => (
          <div key={p.provider} className="flex items-center gap-2">
            <span className={cn("size-2 rounded-full", PROVIDER_COLORS[p.provider])} aria-hidden="true" />
            <dt className="text-xs font-medium text-foreground">
              {t(`wrapped.toolkit.providers.${p.provider}`)}
            </dt>
            <dd className="tabular text-xs text-muted-foreground">
              {formatNumber(p.tokens, true, locale)}{" "}
              <span>({formatPercent(p.share, locale)})</span>
            </dd>
          </div>
        ))}
      </dl>
    </div>
  );
}

interface TimelineEvent {
  id: string;
  date: string;
  dateLabel: string;
  title: string;
  meta: string;
  tone: "primary" | "gold" | "emerald" | "violet";
}

export interface WrappedViewProps {
  report: WrappedReport;
}

export function WrappedView({ report }: WrappedViewProps) {
  const t = useT();
  const locale = useLocale();
  const [copied, setCopied] = useState(false);
  const [storyOpen, setStoryOpen] = useState(false);
  const [cardTheme, setCardTheme] = useState<"navy" | "paper">("navy");

  const defaultMonth = report.peakMonth ?? 12;
  const [selectedMonth, setSelectedMonth] = useState<number>(defaultMonth);

  const monthLabelsShort = useMemo(
    () =>
      MONTH_REFS.map((d) =>
        new Intl.DateTimeFormat(locale, { month: "short", timeZone: "UTC" }).format(d),
      ),
    [locale],
  );
  const monthLabelsLong = useMemo(
    () =>
      MONTH_REFS.map((d) =>
        new Intl.DateTimeFormat(locale, { month: "long", timeZone: "UTC" }).format(d),
      ),
    [locale],
  );
  const weekdayNames = useMemo(
    () =>
      WEEKDAY_REFS.map((d) =>
        new Intl.DateTimeFormat(locale, { weekday: "long", timeZone: "UTC" }).format(d),
      ),
    [locale],
  );
  const weekdayShort = useMemo(
    () =>
      WEEKDAY_REFS.map((d) =>
        new Intl.DateTimeFormat(locale, { weekday: "short", timeZone: "UTC" }).format(d),
      ),
    [locale],
  );

  const displayName = report.user.displayName?.trim() || report.user.username;
  const avatar = report.user.avatarUrl || `https://github.com/${report.user.username}.png`;
  const personaTitle = t(`wrapped.personas.${report.persona.id}.title`);
  const personaSummary = t(`wrapped.personas.${report.persona.id}.summary`);
  const ogSrc = wrappedOgImageUrl(report, locale, personaTitle, cardTheme);
  const hasActivity = report.totals.activeDays > 0 && report.totals.totalTokens > 0;

  const updatedDateLabel = formatUtcCalendarDate(report.refresh.asOfDate, locale, {
    month: "short",
    day: "numeric",
  });

  const shareUrl = `https://tokens.ci${localizeHref(`/u/${report.user.username}/wrapped/${report.year}`, locale)}`;

  const copyLink = async () => {
    const url = `${window.location.origin}${localizeHref(`/u/${report.user.username}/wrapped/${report.year}`, locale)}`;
    try {
      await navigator.clipboard.writeText(url);
      setCopied(true);
      toast.success(t("wrapped.actions.linkCopied"));
      window.setTimeout(() => setCopied(false), 1800);
    } catch {
      toast.error(t("wrapped.actions.linkFailed"));
    }
  };

  const shareToX = () => {
    const text = report.standing
      ? t("wrapped.actions.tweetTextRanked", {
          tokens: formatNumber(report.totals.totalTokens, true, locale),
          cost: formatCurrency(report.totals.totalCost, true, locale),
          days: formatNumber(report.totals.activeDays, false, locale),
          percent: report.standing.topPercent,
          persona: personaTitle,
        })
      : t("wrapped.actions.tweetText", {
          tokens: formatNumber(report.totals.totalTokens, true, locale),
          cost: formatCurrency(report.totals.totalCost, true, locale),
          days: formatNumber(report.totals.activeDays, false, locale),
          persona: personaTitle,
        });
    const intent = new URL("https://x.com/intent/tweet");
    intent.searchParams.set("text", text);
    intent.searchParams.set("url", shareUrl);
    window.open(intent.toString(), "_blank", "noopener,noreferrer");
  };

  const maxMonthTokens = useMemo(
    () => report.months.reduce((max, m) => Math.max(max, m.tokens), 0),
    [report.months],
  );
  const maxWeekdayShare = useMemo(
    () => report.weekdays.reduce((max, w) => Math.max(max, w.share), 0),
    [report.weekdays],
  );
  const activeMonth = report.months[selectedMonth - 1] ?? report.months[0];
  const currentUtcMonth = Number(report.refresh.asOfDate.slice(5, 7));

  const topClients = report.clients.slice(0, 8);
  const topModels = report.models.slice(0, 8);
  const steadyQuarterModel =
    !report.modelShift && report.quarters.some((q) => q.topModel)
      ? report.quarters.find((q) => q.topModel)?.topModel?.model ?? null
      : null;

  const formattedNovels =
    report.scale.equivalentNovels >= 10
      ? formatNumber(Math.round(report.scale.equivalentNovels), true, locale)
      : new Intl.NumberFormat(locale, { maximumFractionDigits: 1 }).format(
          report.scale.equivalentNovels,
        );
  const formattedBooks =
    report.scale.equivalentBooksRead >= 10
      ? formatNumber(Math.round(report.scale.equivalentBooksRead), true, locale)
      : new Intl.NumberFormat(locale, { maximumFractionDigits: 1 }).format(
          report.scale.equivalentBooksRead,
        );
  const formattedReuse = new Intl.NumberFormat(locale, { maximumFractionDigits: 1 }).format(
    report.cache.reuseMultiplier,
  );

  const timelineEvents = useMemo<TimelineEvent[]>(() => {
    const events: TimelineEvent[] = [];

    if (report.firstDay) {
      const firstMeta =
        report.firstDay.topModel && report.firstDay.topClient
          ? t("wrapped.milestones.firstDayMeta", {
              model: report.firstDay.topModel,
              client: displayClientName(report.firstDay.topClient),
            })
          : report.firstDay.topModel
            ? t("wrapped.milestones.firstDayMetaModelOnly", { model: report.firstDay.topModel })
            : t("wrapped.milestones.firstDayMetaPlain");
      events.push({
        id: "first-day",
        date: report.firstDay.date,
        dateLabel: formatUtcCalendarDate(report.firstDay.date, locale),
        title: t("wrapped.milestones.firstDayTitle"),
        meta: firstMeta,
        tone: "primary",
      });
    }

    for (const ms of report.milestones) {
      events.push({
        id: `ms-${ms.threshold}`,
        date: ms.date,
        dateLabel: formatUtcCalendarDate(ms.date, locale),
        title: t("wrapped.milestones.tokenMilestoneTitle", {
          threshold: formatNumber(ms.threshold, true, locale),
        }),
        meta: t("wrapped.milestones.tokenMilestoneMeta", {
          cumulative: formatNumber(ms.cumulativeTokens, true, locale),
        }),
        tone: "gold",
      });
    }

    if (report.busiestWeek) {
      events.push({
        id: "busiest-week",
        date: report.busiestWeek.startDate,
        dateLabel: `${formatUtcCalendarDate(report.busiestWeek.startDate, locale)} – ${formatUtcCalendarDate(report.busiestWeek.endDate, locale)}`,
        title: t("wrapped.milestones.busiestWeekTitle"),
        meta: t("wrapped.milestones.busiestWeekMeta", {
          tokens: formatNumber(report.busiestWeek.tokens, true, locale),
          cost: formatCurrency(report.busiestWeek.cost, true, locale),
          days: report.busiestWeek.activeDays,
        }),
        tone: "emerald",
      });
    }

    if (report.longestActiveDay) {
      events.push({
        id: "longest-active-day",
        date: report.longestActiveDay.date,
        dateLabel: formatUtcCalendarDate(report.longestActiveDay.date, locale),
        title: t("wrapped.milestones.longestDayTitle"),
        meta: t("wrapped.milestones.longestDayMeta", {
          duration: formatDuration(report.longestActiveDay.activeTimeMs),
        }),
        tone: "violet",
      });
    }

    return events.sort((a, b) => a.date.localeCompare(b.date));
  }, [report.busiestWeek, report.firstDay, report.longestActiveDay, report.milestones, locale, t]);

  const hasEcosystem =
    report.ecosystem.machineCount > 0 ||
    report.ecosystem.cloudSessionCount > 0 ||
    report.ecosystem.mcpServers.length > 0;

  const weekdayPct = Math.max(0, Math.min(100, Math.round(100 - report.weekendShare)));
  const weekendPct = 100 - weekdayPct;

  return (
    <main id="main-content" className={cn(CONTAINER, "pb-24 pt-8 sm:pt-12")}>
      {/* Top breadcrumb bar */}
      <div className="mb-5 flex flex-wrap items-center justify-between gap-3">
        <Link
          href={localizeHref(`/u/${report.user.username}`, locale)}
          className="inline-flex items-center gap-1.5 text-sm text-muted-foreground transition-colors hover:text-foreground"
        >
          <ArrowLeftIcon className="size-4" aria-hidden="true" />
          <span>{t("wrapped.actions.viewProfile")}</span>
        </Link>
        <Link
          href={localizeHref("/leaderboard", locale)}
          className="text-xs font-medium text-muted-foreground transition-colors hover:text-foreground"
        >
          {t("wrapped.actions.backToLeaderboard")}
        </Link>
      </div>

      {/* ====================================================================
          ACT I: ALMANAC NAVY COVER PLATE
         ==================================================================== */}
      <section className="relative overflow-hidden rounded-2xl border border-[#24395D] bg-[#0D1729] text-slate-50 shadow-[0_24px_60px_-28px_rgba(13,23,41,0.7)] ring-1 ring-inset ring-white/[0.08]">
        <div
          aria-hidden="true"
          className="pointer-events-none absolute inset-0"
          style={{
            backgroundImage:
              "radial-gradient(640px circle at 92% -5%, rgba(47, 111, 219, 0.36), transparent 60%), radial-gradient(460px circle at 6% 105%, rgba(244, 183, 64, 0.16), transparent 60%)",
          }}
        />
        <div
          aria-hidden="true"
          className="pointer-events-none absolute inset-x-0 top-0 h-px bg-gradient-to-r from-transparent via-[#60A5FA]/60 to-[#F4B740]/60"
        />

        <span
          aria-hidden="true"
          className="pointer-events-none absolute -right-3 -top-6 hidden select-none font-mono text-[156px] font-semibold leading-none tracking-[-0.06em] text-white/[0.045] md:block"
        >
          {report.year}
        </span>

        <div className="relative z-10 flex flex-col gap-7 p-6 sm:p-8 lg:p-10">
          {/* Edition header & live daily-refresh pill */}
          <div className="flex flex-wrap items-center justify-between gap-3">
            <div className="inline-flex items-center gap-2.5 text-sm font-medium text-slate-100">
              <TokensCoverMark />
              <span>{t("wrapped.edition.heading")}</span>
            </div>

            <div
              className={cn(
                "inline-flex items-center gap-2 rounded-full border px-3 py-1 font-mono text-[11px] leading-tight",
                report.refresh.isLive
                  ? "border-[#F4B740]/35 bg-[#F4B740]/10 text-[#F7CA65]"
                  : "border-white/15 bg-white/[0.06] text-slate-300",
              )}
            >
              {report.refresh.isLive && (
                <span aria-hidden="true" className="size-1.5 rounded-full bg-[#F4B740]" />
              )}
              <span>
                {report.refresh.isLive
                  ? t("wrapped.edition.liveStatus", { date: updatedDateLabel })
                  : t("wrapped.edition.finalStatus")}
              </span>
            </div>
          </div>

          {/* Identity + Persona */}
          <div className="flex flex-col gap-5 sm:flex-row sm:items-start sm:justify-between">
            <div className="flex min-w-0 items-start gap-4">
              <Avatar className="size-16 shrink-0 border-2 border-[#2A426B] sm:size-[72px]">
                <AvatarImage src={avatar} alt="" />
                <AvatarFallback className="bg-[#162744] text-base text-slate-200">
                  {report.user.username.slice(0, 2).toUpperCase()}
                </AvatarFallback>
              </Avatar>

              <div className="flex min-w-0 flex-col gap-1.5">
                <div className="flex flex-wrap items-center gap-2">
                  <h1 className="truncate text-2xl font-semibold tracking-tight text-white sm:text-3xl">
                    {displayName}
                  </h1>
                  {report.user.verified && <VerifiedBadge size={16} />}
                </div>
                <span className="font-mono text-sm text-slate-400">
                  @{report.user.username}
                </span>

                {hasActivity && (
                  <div className="mt-2 flex flex-col gap-1.5">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="inline-flex items-center gap-1.5 rounded-full border border-[#60A5FA]/35 bg-[#60A5FA]/15 px-3 py-0.5 text-xs font-medium text-[#BFDBFE]">
                        <SparklesIcon className="size-3.5 text-[#F4B740]" aria-hidden="true" />
                        {personaTitle}
                      </span>
                      {report.persona.secondaryIds.length > 0 && (
                        <span className="text-xs text-slate-400">
                          {t("wrapped.personas.alsoTraits")}:{" "}
                          {report.persona.secondaryIds
                            .map((id) => t(`wrapped.personas.${id}.title`))
                            .join(" · ")}
                        </span>
                      )}
                    </div>
                    <p className="max-w-[58ch] text-sm leading-relaxed text-slate-300">
                      {personaSummary}
                    </p>
                  </div>
                )}
              </div>
            </div>
          </div>

          {/* Empty 2026 State vs Hero Figures */}
          {!hasActivity ? (
            <div className="rounded-xl border border-white/10 bg-white/[0.04] p-6">
              <h2 className="text-lg font-semibold text-white">{t("wrapped.empty.title")}</h2>
              <p className="mt-2 max-w-[60ch] text-sm leading-relaxed text-slate-300">
                {richText(t("wrapped.empty.description"), {
                  command: (
                    <code className="rounded bg-white/10 px-1.5 py-0.5 font-mono text-xs text-white">
                      tokens submit
                    </code>
                  ),
                })}
              </p>
              <div className="mt-5 flex flex-wrap gap-2.5">
                <Link
                  href={localizeHref(`/u/${report.user.username}`, locale)}
                  className="inline-flex h-9 items-center rounded-lg bg-white px-3.5 text-sm font-medium text-[#0D1729] transition-colors hover:bg-slate-100"
                >
                  {t("wrapped.empty.ctaProfile")}
                </Link>
                <Link
                  href={localizeHref("/docs", locale)}
                  className="inline-flex h-9 items-center rounded-lg border border-white/15 bg-white/[0.06] px-3.5 text-sm font-medium text-white transition-colors hover:bg-white/10"
                >
                  {t("wrapped.empty.ctaDocs")}
                </Link>
              </div>
            </div>
          ) : (
            <>
              {/* Hero KPI Grid */}
              <div
                className={cn(
                  "grid grid-cols-2 gap-3 sm:gap-4",
                  report.standing ? "lg:grid-cols-4" : "lg:grid-cols-3",
                )}
              >
                <div className="flex flex-col gap-1.5 rounded-xl border border-white/[0.09] bg-[#13223D]/80 p-4 sm:p-5">
                  <span className="text-xs font-medium text-slate-400">
                    {t("wrapped.hero.tokens")}
                  </span>
                  <span
                    className="tabular text-2xl font-semibold tracking-tight text-[#7BB2FF] sm:text-3xl"
                    title={report.totals.totalTokens.toLocaleString(locale)}
                  >
                    {formatNumber(report.totals.totalTokens, true, locale)}
                  </span>
                  <span className="text-xs text-slate-400">
                    {t("wrapped.hero.messagesHint", {
                      count: report.totals.totalMessages,
                    })}
                  </span>
                </div>

                <div className="flex flex-col gap-1.5 rounded-xl border border-white/[0.09] bg-[#13223D]/80 p-4 sm:p-5">
                  <span className="text-xs font-medium text-slate-400">
                    {t("wrapped.hero.cost")}
                  </span>
                  <span
                    className="tabular text-2xl font-semibold tracking-tight text-white sm:text-3xl"
                    title={formatCurrency(report.totals.totalCost, false, locale)}
                  >
                    {formatCurrency(report.totals.totalCost, true, locale)}
                  </span>
                  <span className="text-xs text-slate-400">
                    {t("wrapped.hero.clientsAndModels", {
                      clients: report.totals.distinctClients,
                      models: report.totals.distinctModels,
                    })}
                  </span>
                </div>

                <div className="flex flex-col gap-1.5 rounded-xl border border-white/[0.09] bg-[#13223D]/80 p-4 sm:p-5">
                  <span className="text-xs font-medium text-slate-400">
                    {t("wrapped.hero.activeDays")}
                  </span>
                  <span className="tabular text-2xl font-semibold tracking-tight text-white sm:text-3xl">
                    {formatNumber(report.totals.activeDays, false, locale)}
                  </span>
                  <span className="tabular text-xs text-slate-400">
                    {t("wrapped.hero.activeDaysOf", {
                      days: formatNumber(report.totals.activeDays, false, locale),
                      elapsed: formatNumber(report.refresh.daysElapsedInYear, false, locale),
                    })}
                  </span>
                </div>

                {report.standing && (
                  <div className="flex flex-col gap-1.5 rounded-xl border border-[#F4B740]/25 bg-[#F4B740]/[0.07] p-4 sm:p-5">
                    <span className="text-xs font-medium text-[#F7CA65]/90">
                      {t("wrapped.hero.standing")}
                    </span>
                    <span className="tabular text-2xl font-semibold tracking-tight text-[#F4B740] sm:text-3xl">
                      {t("wrapped.hero.topPercent", {
                        percent: report.standing.topPercent,
                      })}
                    </span>
                    <span className="tabular text-xs text-slate-300">
                      {t("wrapped.hero.rankOf", {
                        rank: formatNumber(report.standing.rank, false, locale),
                        total: formatNumber(report.standing.totalUsers, false, locale),
                      })}
                    </span>
                  </div>
                )}
              </div>

              {/* Micro-metrics ribbon */}
              <div className="flex flex-wrap items-center gap-x-5 gap-y-2 text-xs text-slate-300">
                <span className="tabular inline-flex items-center gap-1.5 font-mono">
                  <GaugeIcon className="size-3.5 text-[#7BB2FF]" aria-hidden="true" />
                  {t("wrapped.hero.avgPerDay", {
                    tokens: formatNumber(report.averages.tokensPerActiveDay, true, locale),
                  })}
                </span>
                {report.cache.reuseMultiplier > 0 && (
                  <span className="tabular inline-flex items-center gap-1.5 font-mono">
                    <LayersIcon className="size-3.5 text-emerald-400" aria-hidden="true" />
                    {t("wrapped.hero.cacheReuse", { multiplier: formattedReuse })}
                  </span>
                )}
                {report.totals.activeTimeMs > 0 && (
                  <span className="tabular inline-flex items-center gap-1.5 font-mono">
                    <ClockIcon className="size-3.5 text-[#F4B740]" aria-hidden="true" />
                    {t("wrapped.hero.activeHours", {
                      hours: formatDuration(report.totals.activeTimeMs),
                    })}
                  </span>
                )}
              </div>

              {/* Cover Action Bar */}
              <div className="flex flex-wrap items-center gap-2.5 border-t border-white/10 pt-5">
                <button
                  type="button"
                  onClick={() => setStoryOpen(true)}
                  className="inline-flex h-9 items-center gap-2 rounded-lg bg-[#2F6FDB] px-4 text-sm font-medium text-white shadow-sm transition-colors hover:bg-[#3B7CEB] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[#60A5FA]"
                >
                  <PlayIcon className="size-3.5 fill-current" aria-hidden="true" />
                  <span>{t("wrapped.actions.playStory")}</span>
                </button>
                <button
                  type="button"
                  onClick={shareToX}
                  className="inline-flex h-9 items-center gap-2 rounded-lg bg-white px-3.5 text-sm font-medium text-[#0D1729] transition-colors hover:bg-slate-100 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[#60A5FA]"
                >
                  <XIcon className="size-3.5" />
                  <span>{t("wrapped.actions.shareX")}</span>
                </button>
                <button
                  type="button"
                  onClick={copyLink}
                  className="inline-flex h-9 items-center gap-2 rounded-lg border border-white/15 bg-white/[0.06] px-3.5 text-sm font-medium text-white transition-colors hover:bg-white/10 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[#60A5FA]"
                >
                  {copied ? (
                    <CheckIcon className="size-3.5 text-emerald-400" aria-hidden="true" />
                  ) : (
                    <CopyIcon className="size-3.5" aria-hidden="true" />
                  )}
                  <span>
                    {copied ? t("wrapped.actions.copied") : t("wrapped.actions.copyLink")}
                  </span>
                </button>
                <a
                  href={ogSrc}
                  download={`tokens-wrapped-2026-${report.user.username}-${cardTheme}.png`}
                  className="inline-flex h-9 items-center gap-2 rounded-lg border border-white/15 bg-white/[0.06] px-3.5 text-sm font-medium text-white transition-colors hover:bg-white/10 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[#60A5FA]"
                >
                  <DownloadIcon className="size-3.5" aria-hidden="true" />
                  <span>{t("wrapped.actions.downloadCard")}</span>
                </a>
              </div>
            </>
          )}
        </div>
      </section>

      {hasActivity && (
        <div className="mt-10 flex flex-col gap-10">
          {/* ==================================================================
              ACT II: IN PERSPECTIVE (SCALE EQUIVALENCES & DAILY EFFICIENCY)
             ================================================================== */}
          <section className="flex flex-col gap-4">
            <div>
              <h2 className="text-base font-semibold tracking-tight">
                {t("wrapped.scale.heading")}
              </h2>
              <p className="mt-0.5 text-xs text-muted-foreground">
                {t("wrapped.scale.subtitle")}
              </p>
            </div>

            <div className="grid grid-cols-1 gap-3.5 sm:grid-cols-2 lg:grid-cols-4">
              {/* Output words & novels */}
              <div className="flex flex-col gap-1.5 rounded-xl border bg-card p-5">
                <span className="inline-flex items-center gap-1.5 text-xs font-medium text-muted-foreground">
                  <FeatherIcon className="size-3.5 text-primary" aria-hidden="true" />
                  {t("wrapped.scale.outputWordsLabel")}
                </span>
                <span className="tabular text-2xl font-semibold tracking-tight text-foreground">
                  {t("wrapped.scale.outputWordsValue", {
                    words: formatNumber(report.scale.estimatedOutputWords, true, locale),
                  })}
                </span>
                <span className="text-xs text-muted-foreground">
                  {t("wrapped.scale.novelsMeta", { count: formattedNovels })}
                </span>
              </div>

              {/* Context processed / books read */}
              <div className="flex flex-col gap-1.5 rounded-xl border bg-card p-5">
                <span className="inline-flex items-center gap-1.5 text-xs font-medium text-muted-foreground">
                  <BookOpenIcon className="size-3.5 text-[var(--token-output)]" aria-hidden="true" />
                  {t("wrapped.scale.contextReadLabel")}
                </span>
                <span className="tabular text-2xl font-semibold tracking-tight text-foreground">
                  {t("wrapped.scale.booksReadValue", { count: formattedBooks })}
                </span>
                <span className="text-xs text-muted-foreground">
                  {t("wrapped.scale.booksReadMeta")}
                </span>
              </div>

              {/* Daily pace */}
              <div className="flex flex-col gap-1.5 rounded-xl border bg-card p-5">
                <span className="inline-flex items-center gap-1.5 text-xs font-medium text-muted-foreground">
                  <GaugeIcon className="size-3.5 text-[var(--token-cache-write)]" aria-hidden="true" />
                  {t("wrapped.scale.dailyPaceLabel")}
                </span>
                <span className="tabular text-2xl font-semibold tracking-tight text-foreground">
                  {formatNumber(report.averages.tokensPerActiveDay, true, locale)}
                </span>
                <span className="tabular text-xs text-muted-foreground">
                  {report.averages.tokensPerMessage > 0
                    ? t("wrapped.scale.dailyPaceMeta", {
                        cost: formatCurrency(report.averages.costPerActiveDay, true, locale),
                        perMsg: formatNumber(report.averages.tokensPerMessage, true, locale),
                      })
                    : t("wrapped.scale.dailyPaceCostOnly", {
                        cost: formatCurrency(report.averages.costPerActiveDay, true, locale),
                      })}
                </span>
              </div>

              {/* Tracked active time OR Context reuse multiplier */}
              {report.totals.trackedActiveTimeDays > 0 && report.totals.activeTimeMs > 0 ? (
                <div className="flex flex-col gap-1.5 rounded-xl border bg-card p-5">
                  <span className="inline-flex items-center gap-1.5 text-xs font-medium text-muted-foreground">
                    <ClockIcon className="size-3.5 text-primary" aria-hidden="true" />
                    {t("wrapped.scale.activeTimeLabel")}
                  </span>
                  <span className="tabular text-2xl font-semibold tracking-tight text-foreground">
                    {formatDuration(report.totals.activeTimeMs)}
                  </span>
                  <span className="tabular text-xs text-muted-foreground">
                    {t("wrapped.scale.activeTimeMeta", {
                      avg: formatDuration(report.averages.activeTimePerTrackedDayMs),
                      days: formatNumber(report.totals.trackedActiveTimeDays, false, locale),
                    })}
                  </span>
                </div>
              ) : (
                <div className="flex flex-col gap-1.5 rounded-xl border bg-card p-5">
                  <span className="inline-flex items-center gap-1.5 text-xs font-medium text-muted-foreground">
                    <LayersIcon className="size-3.5 text-primary" aria-hidden="true" />
                    {t("wrapped.scale.cacheMultiplierLabel")}
                  </span>
                  <span className="tabular text-2xl font-semibold tracking-tight text-foreground">
                    {t("wrapped.scale.cacheMultiplierValue", { multiplier: formattedReuse })}
                  </span>
                  <span className="text-xs text-muted-foreground">
                    {t("wrapped.scale.cacheMultiplierMeta")}
                  </span>
                </div>
              )}
            </div>
          </section>

          {/* ==================================================================
              ACT III: FULL 2026 CALENDAR HEATMAP
             ================================================================== */}
          <WrappedCalendarHeatmap report={report} />

          {/* ==================================================================
              ACT IV: MONTHLY RHYTHM, PEAK MOMENTS, WEEKLY CADENCE & TOP 5 DAYS
             ================================================================== */}
          <section className="flex flex-col gap-6">
            <div className="grid grid-cols-1 gap-6 lg:grid-cols-12">
              {/* Monthly 12-bar chart (7 cols) */}
              <div className="flex flex-col justify-between gap-5 rounded-xl border bg-card p-5 sm:p-6 lg:col-span-7">
                <div className="flex flex-wrap items-start justify-between gap-2">
                  <div>
                    <h2 className="text-base font-semibold tracking-tight">
                      {t("wrapped.rhythm.heading")}
                    </h2>
                    <p className="mt-0.5 text-xs text-muted-foreground">
                      {t("wrapped.rhythm.subtitle")}
                    </p>
                  </div>
                  {report.peakMonth && (
                    <span className="rounded-md border bg-muted/60 px-2.5 py-1 font-mono text-xs text-foreground">
                      {t("wrapped.rhythm.peakLabel", {
                        month: monthLabelsShort[report.peakMonth - 1],
                      })}
                    </span>
                  )}
                </div>

                {/* 12 Interactive Month Bars */}
                <div
                  className="grid h-48 grid-cols-12 items-end gap-1.5 pt-4 sm:gap-2.5"
                  role="tablist"
                  aria-label={t("wrapped.rhythm.heading")}
                >
                  {report.months.map((m) => {
                    const ratio = maxMonthTokens > 0 ? m.tokens / maxMonthTokens : 0;
                    const heightPct = m.tokens > 0 ? Math.max(8, Math.round(ratio * 100)) : 4;
                    const isSelected = selectedMonth === m.month;
                    const isPeak = report.peakMonth === m.month;
                    const isCurrentLiveMonth =
                      report.refresh.isLive && m.month === currentUtcMonth;

                    return (
                      <button
                        key={m.month}
                        type="button"
                        role="tab"
                        aria-selected={isSelected}
                        onMouseEnter={() => setSelectedMonth(m.month)}
                        onFocus={() => setSelectedMonth(m.month)}
                        onClick={() => setSelectedMonth(m.month)}
                        className="group flex h-full flex-col items-center justify-end gap-2 focus-visible:outline-none"
                      >
                        <div className="flex w-full flex-1 items-end">
                          <div
                            className={cn(
                              "w-full rounded-t-md transition-all",
                              m.tokens <= 0
                                ? "bg-muted"
                                : isPeak
                                  ? "bg-primary"
                                  : isSelected
                                    ? "bg-primary/80"
                                    : "bg-primary/40 group-hover:bg-primary/65",
                              isSelected &&
                                "ring-2 ring-primary/40 ring-offset-2 ring-offset-card",
                            )}
                            style={{ height: `${heightPct}%` }}
                          />
                        </div>
                        <span
                          className={cn(
                            "font-mono text-[11px] leading-none",
                            isSelected
                              ? "font-semibold text-foreground"
                              : isCurrentLiveMonth
                                ? "text-primary"
                                : "text-muted-foreground",
                          )}
                        >
                          {monthLabelsShort[m.month - 1]}
                        </span>
                      </button>
                    );
                  })}
                </div>

                {/* Selected Month Readout */}
                <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg border bg-muted/40 px-3.5 py-2.5 text-xs">
                  <div className="flex flex-wrap items-center gap-2">
                    <span className="font-semibold text-foreground">
                      {monthLabelsLong[activeMonth.month - 1]}
                    </span>
                    {report.refresh.isLive && activeMonth.month === currentUtcMonth && (
                      <span className="rounded bg-primary/10 px-1.5 py-0.5 font-mono text-[10px] text-primary">
                        {t("wrapped.rhythm.inProgress")}
                      </span>
                    )}
                    <span className="tabular text-muted-foreground">
                      {activeMonth.tokens > 0
                        ? t("wrapped.rhythm.monthSummary", {
                            tokens: formatNumber(activeMonth.tokens, true, locale),
                            cost: formatCurrency(activeMonth.cost, true, locale),
                            days: activeMonth.activeDays,
                          })
                        : t("wrapped.rhythm.noActivity")}
                    </span>
                  </div>
                  {activeMonth.topModel && (
                    <span className="inline-flex items-center gap-1.5 font-mono text-[11px] text-muted-foreground">
                      <ModelIcon model={activeMonth.topModel} size={13} />
                      <span>{t("wrapped.rhythm.monthTopModel", { model: activeMonth.topModel })}</span>
                    </span>
                  )}
                </div>
              </div>

              {/* Peak Moments Stack (5 cols) */}
              <div className="grid grid-cols-1 gap-3.5 sm:grid-cols-2 lg:col-span-5 lg:grid-cols-1">
                {/* Busiest Day */}
                {report.busiestDay && (
                  <div className="flex flex-col gap-1.5 rounded-xl border bg-card p-4 sm:p-5">
                    <div className="flex items-center justify-between gap-2">
                      <span className="inline-flex items-center gap-1.5 text-xs font-medium text-muted-foreground">
                        <ZapIcon className="size-3.5 text-primary" aria-hidden="true" />
                        {t("wrapped.moments.busiestDay.label")}
                      </span>
                      <span className="font-mono text-xs text-muted-foreground">
                        {formatUtcCalendarDate(report.busiestDay.date, locale, {
                          month: "short",
                          day: "numeric",
                          year: "numeric",
                        })}
                      </span>
                    </div>
                    <span
                      className="tabular text-2xl font-semibold tracking-tight text-foreground"
                      title={report.busiestDay.tokens.toLocaleString(locale)}
                    >
                      {formatNumber(report.busiestDay.tokens, true, locale)}
                    </span>
                    <span className="truncate text-xs text-muted-foreground">
                      {report.busiestDay.topModel
                        ? t("wrapped.moments.busiestDay.meta", {
                            cost: formatCurrency(report.busiestDay.cost, true, locale),
                            model: report.busiestDay.topModel,
                          })
                        : t("wrapped.moments.busiestDay.metaCostOnly", {
                            cost: formatCurrency(report.busiestDay.cost, true, locale),
                          })}
                    </span>
                  </div>
                )}

                {/* Busiest Week */}
                {report.busiestWeek && (
                  <div className="flex flex-col gap-1.5 rounded-xl border bg-card p-4 sm:p-5">
                    <div className="flex items-center justify-between gap-2">
                      <span className="inline-flex items-center gap-1.5 text-xs font-medium text-muted-foreground">
                        <AwardIcon className="size-3.5 text-primary" aria-hidden="true" />
                        {t("wrapped.moments.busiestWeek.label")}
                      </span>
                      <span className="font-mono text-xs text-muted-foreground">
                        {formatUtcCalendarDate(report.busiestWeek.startDate, locale)} –{" "}
                        {formatUtcCalendarDate(report.busiestWeek.endDate, locale)}
                      </span>
                    </div>
                    <span className="tabular text-2xl font-semibold tracking-tight text-foreground">
                      {formatNumber(report.busiestWeek.tokens, true, locale)}
                    </span>
                    <span className="tabular text-xs text-muted-foreground">
                      {t("wrapped.moments.busiestWeek.meta", {
                        cost: formatCurrency(report.busiestWeek.cost, true, locale),
                        days: report.busiestWeek.activeDays,
                      })}
                    </span>
                  </div>
                )}

                {/* Longest Streak */}
                {report.longestStreak && (
                  <div className="flex flex-col gap-1.5 rounded-xl border bg-card p-4 sm:p-5">
                    <div className="flex items-center justify-between gap-2">
                      <span className="inline-flex items-center gap-1.5 text-xs font-medium text-muted-foreground">
                        <FlameIcon
                          className="size-3.5 text-[var(--token-cache-write)]"
                          aria-hidden="true"
                        />
                        {t("wrapped.moments.longestStreak.label")}
                      </span>
                      {report.busiestWeekday !== null && (
                        <span className="inline-flex items-center gap-1 text-xs text-muted-foreground">
                          <CalendarDaysIcon className="size-3" aria-hidden="true" />
                          {weekdayNames[report.busiestWeekday]}
                        </span>
                      )}
                    </div>
                    <span className="tabular text-2xl font-semibold tracking-tight text-foreground">
                      {t("wrapped.moments.longestStreak.value", {
                        days: report.longestStreak.days,
                      })}
                    </span>
                    <span className="font-mono text-xs text-muted-foreground">
                      {t("wrapped.moments.longestStreak.range", {
                        start: formatUtcCalendarDate(report.longestStreak.startDate, locale),
                        end: formatUtcCalendarDate(report.longestStreak.endDate, locale),
                      })}
                      {report.streaksOverWeek > 0 &&
                        ` · ${t("wrapped.moments.longestStreak.multiWeekNote", { count: report.streaksOverWeek })}`}
                    </span>
                  </div>
                )}

                {/* Cache Master */}
                <div className="flex flex-col gap-1.5 rounded-xl border bg-card p-4 sm:p-5">
                  <div className="flex items-center justify-between gap-2">
                    <span className="inline-flex items-center gap-1.5 text-xs font-medium text-muted-foreground">
                      <TrendingUpIcon
                        className="size-3.5 text-[var(--token-output)]"
                        aria-hidden="true"
                      />
                      {t("wrapped.moments.cacheMaster.label")}
                    </span>
                    <div className="flex items-center gap-1.5">
                      {report.cache.reuseMultiplier > 0 && (
                        <span className="tabular rounded bg-muted px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground">
                          {t("wrapped.moments.cacheMaster.reuseBadge", {
                            multiplier: formattedReuse,
                          })}
                        </span>
                      )}
                      <span className="tabular font-mono text-xs font-medium text-[var(--token-output)]">
                        {formatPercent(report.cache.cacheHitRate, locale)}
                      </span>
                    </div>
                  </div>
                  <span className="tabular text-2xl font-semibold tracking-tight text-foreground">
                    {t("wrapped.moments.cacheMaster.savedValue", {
                      savings: formatCurrency(report.cache.estimatedSavingsUsd, true, locale),
                    })}
                  </span>
                  <span className="text-xs text-muted-foreground">
                    {t("wrapped.moments.cacheMaster.meta", {
                      tokens: formatNumber(report.cache.cacheReadTokens, true, locale),
                      rate: formatPercent(report.cache.cacheHitRate, locale),
                    })}
                  </span>
                  <span className="text-[11px] text-muted-foreground/80">
                    {t("wrapped.moments.cacheMaster.footnote")}
                  </span>
                </div>
              </div>
            </div>

            {/* Weekly Rhythm (5 cols) + Top 5 Record Days (7 cols) */}
            <div className="grid grid-cols-1 gap-6 lg:grid-cols-12">
              {/* 7-Day Weekly Rhythm */}
              <div className="flex flex-col justify-between gap-5 rounded-xl border bg-card p-5 sm:p-6 lg:col-span-5">
                <div>
                  <h3 className="text-sm font-semibold tracking-tight">
                    {t("wrapped.weekly.rhythmHeading")}
                  </h3>
                  <p className="mt-0.5 text-xs text-muted-foreground">
                    {t("wrapped.weekly.rhythmSubtitle")}
                  </p>
                </div>

                <div className="grid h-36 grid-cols-7 items-end gap-2 pt-2">
                  {MON_TO_SUN_ORDER.map((wd) => {
                    const bucket = report.weekdays[wd];
                    const ratio = maxWeekdayShare > 0 ? bucket.share / maxWeekdayShare : 0;
                    const heightPct = bucket.tokens > 0 ? Math.max(10, Math.round(ratio * 100)) : 4;
                    const isTop = wd === report.busiestWeekday;
                    const isWeekend = wd === 0 || wd === 6;
                    return (
                      <div
                        key={wd}
                        className="flex h-full flex-col items-center justify-end gap-1.5"
                        title={`${weekdayNames[wd]}: ${formatNumber(bucket.tokens, true, locale)} (${formatPercent(bucket.share, locale)})`}
                      >
                        <span className="tabular font-mono text-[10px] text-muted-foreground">
                          {Math.round(bucket.share)}%
                        </span>
                        <div className="flex w-full flex-1 items-end">
                          <div
                            className={cn(
                              "w-full rounded-t-md",
                              bucket.tokens <= 0
                                ? "bg-muted"
                                : isTop
                                  ? "bg-primary"
                                  : isWeekend
                                    ? "bg-[var(--token-cache-write)]/70"
                                    : "bg-primary/45",
                            )}
                            style={{ height: `${heightPct}%` }}
                          />
                        </div>
                        <span
                          className={cn(
                            "font-mono text-[11px]",
                            isTop ? "font-semibold text-foreground" : "text-muted-foreground",
                          )}
                        >
                          {weekdayShort[wd]}
                        </span>
                      </div>
                    );
                  })}
                </div>

                {/* Weekday vs Weekend Split */}
                <div className="flex flex-col gap-2 border-t pt-3.5">
                  <div className="flex h-2 w-full overflow-hidden rounded-full bg-muted">
                    <div className="bg-primary" style={{ width: `${weekdayPct}%` }} />
                    <div
                      className="bg-[var(--token-cache-write)]"
                      style={{ width: `${weekendPct}%` }}
                    />
                  </div>
                  <div className="flex items-center justify-between text-xs">
                    <span className="inline-flex items-center gap-1.5 text-muted-foreground">
                      <span className="size-2 rounded-full bg-primary" aria-hidden="true" />
                      {t("wrapped.weekly.weekdayLabel")}{" "}
                      <strong className="tabular font-medium text-foreground">{weekdayPct}%</strong>
                    </span>
                    <span className="inline-flex items-center gap-1.5 text-muted-foreground">
                      <span
                        className="size-2 rounded-full bg-[var(--token-cache-write)]"
                        aria-hidden="true"
                      />
                      {t("wrapped.weekly.weekendLabel")}{" "}
                      <strong className="tabular font-medium text-foreground">{weekendPct}%</strong>
                    </span>
                  </div>
                </div>
              </div>

              {/* Top 5 Record Days Hall of Fame */}
              {report.topDays.length > 0 && (
                <div className="flex flex-col gap-4 rounded-xl border bg-card p-5 sm:p-6 lg:col-span-7">
                  <div>
                    <h3 className="text-sm font-semibold tracking-tight">
                      {t("wrapped.weekly.topDaysHeading")}
                    </h3>
                    <p className="mt-0.5 text-xs text-muted-foreground">
                      {t("wrapped.weekly.topDaysSubtitle")}
                    </p>
                  </div>

                  <div className="overflow-x-auto">
                    <table className="w-full text-left text-xs">
                      <thead>
                        <tr className="border-b text-[11px] text-muted-foreground">
                          <th className="pb-2 pr-3 font-medium">#</th>
                          <th className="pb-2 pr-3 font-medium">{t("wrapped.weekly.colDate")}</th>
                          <th className="pb-2 pr-3 text-right font-medium">
                            {t("wrapped.weekly.colTokens")}
                          </th>
                          <th className="pb-2 pr-3 text-right font-medium">
                            {t("wrapped.weekly.colCost")}
                          </th>
                          <th className="hidden pb-2 font-medium sm:table-cell">
                            {t("wrapped.weekly.colModel")}
                          </th>
                        </tr>
                      </thead>
                      <tbody className="divide-y">
                        {report.topDays.map((day, idx) => (
                          <tr key={day.date}>
                            <td className="py-2.5 pr-3 font-mono text-muted-foreground">
                              <span
                                className={cn(
                                  "inline-flex size-5 items-center justify-center rounded-full text-[11px] font-semibold",
                                  idx === 0
                                    ? "bg-[#F4B740]/20 text-[#B87A08] dark:text-[#F4B740]"
                                    : "bg-muted text-muted-foreground",
                                )}
                              >
                                {idx + 1}
                              </span>
                            </td>
                            <td className="whitespace-nowrap py-2.5 pr-3 font-mono font-medium text-foreground">
                              {formatUtcCalendarDate(day.date, locale, {
                                month: "short",
                                day: "numeric",
                                year: "numeric",
                              })}
                            </td>
                            <td className="tabular whitespace-nowrap py-2.5 pr-3 text-right font-mono font-semibold text-foreground">
                              {formatNumber(day.tokens, true, locale)}
                            </td>
                            <td className="tabular whitespace-nowrap py-2.5 pr-3 text-right font-mono text-muted-foreground">
                              {formatCurrency(day.cost, true, locale)}
                            </td>
                            <td className="hidden max-w-[180px] py-2.5 sm:table-cell">
                              {day.topModel ? (
                                <span className="inline-flex max-w-full items-center gap-1.5 font-mono text-[11px] text-muted-foreground">
                                  <ModelIcon model={day.topModel} size={13} />
                                  <span className="truncate">{day.topModel}</span>
                                </span>
                              ) : (
                                <span className="text-muted-foreground">—</span>
                              )}
                            </td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                </div>
              )}
            </div>
          </section>

          {/* ==================================================================
              ACT V: 2026 MILESTONES TIMELINE
             ================================================================== */}
          {timelineEvents.length > 0 && (
            <section className="flex flex-col gap-4 rounded-xl border bg-card p-5 sm:p-6">
              <div className="flex items-start justify-between gap-2">
                <div>
                  <h2 className="inline-flex items-center gap-2 text-base font-semibold tracking-tight">
                    <MilestoneIcon className="size-4 text-primary" aria-hidden="true" />
                    {t("wrapped.milestones.heading")}
                  </h2>
                  <p className="mt-0.5 text-xs text-muted-foreground">
                    {t("wrapped.milestones.subtitle")}
                  </p>
                </div>
              </div>

              <ol className="relative ml-2.5 flex flex-col gap-5 border-l border-border pl-6">
                {timelineEvents.map((ev) => (
                  <li key={ev.id} className="relative flex flex-col gap-1">
                    <span
                      aria-hidden="true"
                      className={cn(
                        "absolute -left-[31px] top-1 size-3 rounded-full ring-4 ring-card",
                        ev.tone === "gold"
                          ? "bg-[#F4B740]"
                          : ev.tone === "emerald"
                            ? "bg-[var(--token-output)]"
                            : ev.tone === "violet"
                              ? "bg-violet-500"
                              : "bg-primary",
                      )}
                    />
                    <div className="flex flex-wrap items-baseline gap-x-2.5 gap-y-0.5">
                      <span className="font-mono text-xs font-medium text-primary">
                        {ev.dateLabel}
                      </span>
                      <span className="text-sm font-semibold text-foreground">{ev.title}</span>
                    </div>
                    <p className="text-xs text-muted-foreground">{ev.meta}</p>
                  </li>
                ))}
              </ol>
            </section>
          )}

          {/* ==================================================================
              ACT VI: Q1 -> Q4 EVOLUTION
             ================================================================== */}
          <section className="flex flex-col gap-4">
            <div className="flex flex-col gap-1">
              <h2 className="text-base font-semibold tracking-tight">
                {t("wrapped.evolution.heading")}
              </h2>
              <p className="text-sm text-muted-foreground">
                {report.modelShift
                  ? t("wrapped.evolution.shiftCallout", {
                      fromModel: report.modelShift.fromModel,
                      fromQ: report.modelShift.fromQuarter,
                      toModel: report.modelShift.toModel,
                      toQ: report.modelShift.toQuarter,
                    })
                  : steadyQuarterModel
                    ? t("wrapped.evolution.steadyCallout", { model: steadyQuarterModel })
                    : t("wrapped.evolution.subtitle")}
              </p>
            </div>

            <div className="grid grid-cols-1 gap-3.5 sm:grid-cols-2 lg:grid-cols-4">
              {report.quarters.map((q) => {
                const active = q.tokens > 0;
                return (
                  <div
                    key={q.quarter}
                    className={cn(
                      "flex flex-col justify-between gap-4 rounded-xl border p-4",
                      active ? "bg-card" : "border-dashed bg-muted/20",
                    )}
                  >
                    <div className="flex items-baseline justify-between gap-2">
                      <span className="font-mono text-sm font-semibold text-primary">
                        {t("wrapped.evolution.quarterLabel", { quarter: q.quarter })}
                      </span>
                      {active ? (
                        <span className="tabular text-xs text-muted-foreground">
                          {t("wrapped.evolution.daysAndTokens", {
                            tokens: formatNumber(q.tokens, true, locale),
                            days: q.activeDays,
                          })}
                        </span>
                      ) : (
                        <span className="text-xs text-muted-foreground">
                          {t("wrapped.evolution.inactiveQuarter")}
                        </span>
                      )}
                    </div>

                    {active ? (
                      <div className="flex flex-col gap-3">
                        {q.topModel && (
                          <div className="flex flex-col gap-1">
                            <span className="text-[11px] text-muted-foreground">
                              {t("wrapped.evolution.topModel")}
                            </span>
                            <div className="flex items-center justify-between gap-2">
                              <span className="flex min-w-0 items-center gap-1.5 text-sm font-medium">
                                <ModelIcon model={q.topModel.model} size={14} />
                                <span className="truncate font-mono text-xs">
                                  {q.topModel.model}
                                </span>
                              </span>
                              <span className="tabular shrink-0 text-xs text-muted-foreground">
                                {formatPercent(q.topModel.share, locale)}
                              </span>
                            </div>
                          </div>
                        )}

                        {q.topClient && (
                          <div className="flex flex-col gap-1 border-t pt-2.5">
                            <span className="text-[11px] text-muted-foreground">
                              {t("wrapped.evolution.topClient")}
                            </span>
                            <div className="flex items-center justify-between gap-2">
                              <span className="flex min-w-0 items-center gap-1.5 text-xs font-medium">
                                <SourceLogo
                                  sourceId={q.topClient.client}
                                  height={14}
                                  decorative
                                />
                                <span className="truncate">
                                  {displayClientName(q.topClient.client)}
                                </span>
                              </span>
                              <span className="tabular shrink-0 text-xs text-muted-foreground">
                                {formatPercent(q.topClient.share, locale)}
                              </span>
                            </div>
                          </div>
                        )}
                      </div>
                    ) : (
                      <div className="h-14" aria-hidden="true" />
                    )}
                  </div>
                );
              })}
            </div>
          </section>

          {/* ==================================================================
              ACT VII: 2026 TOOLKIT & ECOSYSTEM
             ================================================================== */}
          <section className="flex flex-col gap-4">
            <h2 className="text-base font-semibold tracking-tight">
              {t("wrapped.toolkit.heading")}
            </h2>

            <WrappedProviderBreakdown report={report} />

            <div className="grid grid-cols-1 gap-6 lg:grid-cols-2">
              {/* Favorite Clients */}
              <div className="flex flex-col gap-4 rounded-xl border bg-card p-5">
                <h3 className="text-sm font-semibold tracking-tight">
                  {t("wrapped.toolkit.clientsHeading")}
                </h3>
                <ul className="flex flex-col gap-3.5">
                  {topClients.map((entry, idx) => (
                    <li key={entry.client} className="flex flex-col gap-1.5">
                      <div className="flex items-center justify-between gap-3 text-sm">
                        <span className="flex min-w-0 items-center gap-2">
                          <span className="tabular w-4 text-xs text-muted-foreground">
                            {idx + 1}
                          </span>
                          <SourceLogo sourceId={entry.client} height={16} decorative />
                          <span className="truncate font-medium">
                            {displayClientName(entry.client)}
                          </span>
                          <span className="hidden text-xs text-muted-foreground sm:inline">
                            {t("wrapped.toolkit.daysHint", { count: entry.activeDays })}
                          </span>
                        </span>
                        <span className="tabular shrink-0 text-xs">
                          <span className="font-medium text-foreground">
                            {formatNumber(entry.tokens, true, locale)}
                          </span>{" "}
                          <span className="text-muted-foreground">
                            ({formatPercent(entry.share, locale)})
                          </span>
                        </span>
                      </div>
                      <div className="h-1.5 w-full overflow-hidden rounded-full bg-muted">
                        <div
                          className={cn(
                            "h-full rounded-full",
                            idx === 0 ? "bg-primary" : "bg-primary/50",
                          )}
                          style={{ width: `${Math.max(2, entry.share)}%` }}
                        />
                      </div>
                    </li>
                  ))}
                </ul>
              </div>

              {/* Most-Used Models */}
              <div className="flex flex-col gap-4 rounded-xl border bg-card p-5">
                <h3 className="text-sm font-semibold tracking-tight">
                  {t("wrapped.toolkit.modelsHeading")}
                </h3>
                <ul className="flex flex-col gap-3.5">
                  {topModels.map((entry, idx) => (
                    <li key={entry.model} className="flex flex-col gap-1.5">
                      <div className="flex items-center justify-between gap-3 text-sm">
                        <span className="flex min-w-0 items-center gap-2">
                          <span className="tabular w-4 text-xs text-muted-foreground">
                            {idx + 1}
                          </span>
                          <ModelIcon model={entry.model} size={15} />
                          <span className="truncate font-mono text-xs font-medium sm:text-sm">
                            {entry.model}
                          </span>
                        </span>
                        <span className="tabular shrink-0 text-xs">
                          <span className="font-medium text-foreground">
                            {formatNumber(entry.tokens, true, locale)}
                          </span>{" "}
                          <span className="text-muted-foreground">
                            · {formatCurrency(entry.cost, true, locale)}
                          </span>
                        </span>
                      </div>
                      <div className="h-1.5 w-full overflow-hidden rounded-full bg-muted">
                        <div
                          className={cn(
                            "h-full rounded-full",
                            idx === 0 ? "bg-[var(--token-output)]" : "bg-[var(--token-output)]/50",
                          )}
                          style={{ width: `${Math.max(2, entry.share)}%` }}
                        />
                      </div>
                    </li>
                  ))}
                </ul>
              </div>
            </div>

            <WrappedTokenComposition report={report} />

            {/* Devices & MCP Ecosystem */}
            {hasEcosystem && (
              <div className="flex flex-col gap-4 rounded-xl border bg-card p-5">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <h3 className="text-sm font-semibold tracking-tight">
                    {t("wrapped.toolkit.ecosystemHeading")}
                  </h3>
                  <span className="text-[11px] text-muted-foreground">
                    {t("wrapped.toolkit.privacyNote")}
                  </span>
                </div>

                <div className="flex flex-wrap items-center gap-3">
                  {report.ecosystem.machineCount > 0 && (
                    <span className="inline-flex items-center gap-2 rounded-lg border bg-muted/40 px-3 py-1.5 text-xs font-medium text-foreground">
                      <LaptopIcon className="size-3.5 text-primary" aria-hidden="true" />
                      {t("wrapped.toolkit.machines", { count: report.ecosystem.machineCount })}
                    </span>
                  )}
                  {report.ecosystem.cloudSessionCount > 0 && (
                    <span className="inline-flex items-center gap-2 rounded-lg border bg-muted/40 px-3 py-1.5 text-xs font-medium text-foreground">
                      <CloudIcon className="size-3.5 text-[var(--token-output)]" aria-hidden="true" />
                      {t("wrapped.toolkit.cloudSessions", {
                        count: report.ecosystem.cloudSessionCount,
                      })}
                    </span>
                  )}
                </div>

                {report.ecosystem.mcpServers.length > 0 && (
                  <div className="flex flex-col gap-2 border-t pt-3.5">
                    <span className="inline-flex items-center gap-1.5 text-xs font-medium text-muted-foreground">
                      <PlugIcon className="size-3.5" aria-hidden="true" />
                      {t("wrapped.toolkit.mcpHeading", {
                        count: report.ecosystem.mcpServers.length,
                      })}
                    </span>
                    <div className="flex flex-wrap gap-1.5">
                      {report.ecosystem.mcpServers.map((server) => (
                        <span
                          key={server}
                          className="rounded-md border bg-muted/40 px-2.5 py-1 font-mono text-xs text-foreground"
                        >
                          {server}
                        </span>
                      ))}
                    </div>
                  </div>
                )}
              </div>
            )}
          </section>

          {/* ==================================================================
              ACT VIII: SHAREABLE 1200x630 CARD SPECIMEN (DUAL THEME)
             ================================================================== */}
          <section className="flex flex-col gap-4 rounded-xl border bg-card p-5 sm:p-6">
            <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
              <div>
                <h2 className="text-base font-semibold tracking-tight">
                  {t("wrapped.shareCard.heading")}
                </h2>
                <p className="mt-0.5 text-xs text-muted-foreground">
                  {t("wrapped.shareCard.subtitle")}
                </p>
              </div>
              <div className="flex flex-wrap items-center gap-2">
                {/* Navy / Paper theme switcher */}
                <div
                  role="tablist"
                  aria-label={t("wrapped.shareCard.heading")}
                  className="inline-flex rounded-lg border bg-muted/50 p-0.5 text-xs"
                >
                  <button
                    type="button"
                    role="tab"
                    aria-selected={cardTheme === "navy"}
                    onClick={() => setCardTheme("navy")}
                    className={cn(
                      "rounded-md px-2.5 py-1 font-medium transition-colors",
                      cardTheme === "navy"
                        ? "bg-[#0D1729] text-white shadow-xs"
                        : "text-muted-foreground hover:text-foreground",
                    )}
                  >
                    {t("wrapped.shareCard.themeNavy")}
                  </button>
                  <button
                    type="button"
                    role="tab"
                    aria-selected={cardTheme === "paper"}
                    onClick={() => setCardTheme("paper")}
                    className={cn(
                      "rounded-md px-2.5 py-1 font-medium transition-colors",
                      cardTheme === "paper"
                        ? "bg-white text-slate-900 shadow-xs"
                        : "text-muted-foreground hover:text-foreground",
                    )}
                  >
                    {t("wrapped.shareCard.themePaper")}
                  </button>
                </div>

                <Button size="sm" onClick={shareToX}>
                  <XIcon className="size-3.5" data-icon="inline-start" />
                  {t("wrapped.actions.shareX")}
                </Button>
                <Button variant="outline" size="sm" onClick={copyLink}>
                  {copied ? (
                    <CheckIcon data-icon="inline-start" />
                  ) : (
                    <CopyIcon data-icon="inline-start" />
                  )}
                  {copied ? t("wrapped.actions.copied") : t("wrapped.actions.copyLink")}
                </Button>
                <Button
                  variant="outline"
                  size="sm"
                  render={
                    <a
                      href={ogSrc}
                      download={`tokens-wrapped-2026-${report.user.username}-${cardTheme}.png`}
                    />
                  }
                >
                  <DownloadIcon data-icon="inline-start" />
                  {t("wrapped.actions.downloadCard")}
                </Button>
              </div>
            </div>

            <div
              className={cn(
                "overflow-hidden rounded-xl border",
                cardTheme === "navy"
                  ? "border-[#24395D] bg-[#0D1729]"
                  : "border-[#E3DFD6] bg-[#F7F5F0]",
              )}
            >
              {/* eslint-disable-next-line @next/next/no-img-element */}
              <img
                src={ogSrc}
                width={1200}
                height={630}
                alt={t("wrapped.shareCard.alt", { name: displayName })}
                loading="lazy"
                className="aspect-[1200/630] w-full object-cover"
              />
            </div>
          </section>
        </div>
      )}

      {/* Interactive 7-Chapter Story Mode Modal */}
      {hasActivity && storyOpen && (
        <WrappedStoryModal
          open={storyOpen}
          onClose={() => setStoryOpen(false)}
          report={report}
          personaTitle={personaTitle}
          personaSummary={personaSummary}
          ogSrc={ogSrc}
          copied={copied}
          onCopyLink={copyLink}
          onShareX={shareToX}
        />
      )}
    </main>
  );
}
