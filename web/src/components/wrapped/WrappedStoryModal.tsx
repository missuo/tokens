"use client";

import { useCallback, useEffect, useMemo, useState } from "react";
import {
  CheckIcon,
  ChevronLeftIcon,
  ChevronRightIcon,
  CopyIcon,
  DownloadIcon,
  FlameIcon,
  RotateCcwIcon,
  SparklesIcon,
  TrendingUpIcon,
  TrophyIcon,
  XIcon as CloseIcon,
  ZapIcon,
} from "lucide-react";
import { Avatar, AvatarFallback, AvatarImage } from "@/components/ui/avatar";
import { SourceLogo } from "@/components/SourceLogo";
import { ModelIcon } from "@/components/profile/ModelIcon";
import { useLocale, useT } from "@/components/layout/LocaleProvider";
import { SOURCE_DISPLAY_NAMES } from "@/lib/constants";
import type { ClientType } from "@/lib/types";
import { formatDate } from "@/lib/i18n/format";
import { formatCurrency, formatDuration, formatNumber, formatPercent } from "@/lib/format";
import type { WrappedReport } from "@/lib/wrapped/types";
import { cn } from "@/lib/utils";

const TOTAL_SLIDES = 7;
const MONTH_REFS = Array.from({ length: 12 }, (_, m) => new Date(Date.UTC(2026, m, 15)));
const WEEKDAY_REFS = [7, 8, 9, 10, 11, 12, 13].map((d) => new Date(Date.UTC(2024, 0, d)));
const MON_TO_SUN_ORDER = [1, 2, 3, 4, 5, 6, 0] as const;

function displayClientName(client: string): string {
  const key = client.toLowerCase() as ClientType;
  return Object.prototype.hasOwnProperty.call(SOURCE_DISPLAY_NAMES, key)
    ? SOURCE_DISPLAY_NAMES[key]
    : client;
}

function XBrandIcon({ className }: { className?: string }) {
  return (
    <svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true" className={className}>
      <path d="M18.244 2.25h3.308l-7.227 8.26 8.502 11.24H16.17l-5.214-6.817L4.99 21.75H1.68l7.73-8.835L1.254 2.25H8.08l4.713 6.231zm-1.161 17.52h1.833L7.084 4.126H5.117z" />
    </svg>
  );
}

const SLIDE_GLOWS: readonly string[] = [
  "radial-gradient(720px circle at 85% 10%, rgba(47, 111, 219, 0.36), transparent 62%), radial-gradient(520px circle at 10% 95%, rgba(96, 165, 250, 0.16), transparent 60%)",
  "radial-gradient(700px circle at 80% 15%, rgba(244, 183, 64, 0.28), transparent 60%), radial-gradient(520px circle at 15% 90%, rgba(47, 111, 219, 0.24), transparent 60%)",
  "radial-gradient(700px circle at 20% 15%, rgba(56, 189, 248, 0.28), transparent 60%), radial-gradient(520px circle at 85% 90%, rgba(47, 111, 219, 0.24), transparent 60%)",
  "radial-gradient(700px circle at 85% 20%, rgba(245, 158, 11, 0.26), transparent 60%), radial-gradient(520px circle at 15% 90%, rgba(47, 111, 219, 0.2), transparent 60%)",
  "radial-gradient(700px circle at 25% 15%, rgba(16, 185, 129, 0.28), transparent 60%), radial-gradient(520px circle at 85% 90%, rgba(47, 111, 219, 0.22), transparent 60%)",
  "radial-gradient(700px circle at 80% 15%, rgba(139, 92, 246, 0.28), transparent 60%), radial-gradient(520px circle at 15% 90%, rgba(47, 111, 219, 0.24), transparent 60%)",
  "radial-gradient(760px circle at 50% 0%, rgba(47, 111, 219, 0.4), transparent 60%), radial-gradient(540px circle at 50% 100%, rgba(244, 183, 64, 0.22), transparent 62%)",
];

export interface WrappedStoryModalProps {
  open: boolean;
  onClose: () => void;
  report: WrappedReport;
  personaTitle: string;
  personaSummary: string;
  ogSrc: string;
  copied: boolean;
  onCopyLink: () => void;
  onShareX: () => void;
}

export function WrappedStoryModal({
  open,
  onClose,
  report,
  personaTitle,
  personaSummary,
  ogSrc,
  copied,
  onCopyLink,
  onShareX,
}: WrappedStoryModalProps) {
  const t = useT();
  const locale = useLocale();
  const [slide, setSlide] = useState(0);

  const nextSlide = useCallback(() => {
    setSlide((s) => (s < TOTAL_SLIDES - 1 ? s + 1 : s));
  }, []);

  const prevSlide = useCallback(() => {
    setSlide((s) => (s > 0 ? s - 1 : s));
  }, []);

  useEffect(() => {
    if (!open) return;
    const prevOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        onClose();
      } else if (event.key === "ArrowRight" || event.key === " ") {
        event.preventDefault();
        nextSlide();
      } else if (event.key === "ArrowLeft") {
        event.preventDefault();
        prevSlide();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => {
      document.body.style.overflow = prevOverflow;
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [open, onClose, nextSlide, prevSlide]);

  const monthLabelsLong = useMemo(
    () =>
      MONTH_REFS.map((d) =>
        new Intl.DateTimeFormat(locale, { month: "long", timeZone: "UTC" }).format(d),
      ),
    [locale],
  );
  const monthLabelsShort = useMemo(
    () =>
      MONTH_REFS.map((d) =>
        new Intl.DateTimeFormat(locale, { month: "short", timeZone: "UTC" }).format(d),
      ),
    [locale],
  );
  const weekdayLong = useMemo(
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

  if (!open) return null;

  const displayName = report.user.displayName?.trim() || report.user.username;
  const avatar = report.user.avatarUrl || `https://github.com/${report.user.username}.png`;
  const consistencyPct =
    report.refresh.daysElapsedInYear > 0
      ? Math.min(100, Math.round((report.totals.activeDays / report.refresh.daysElapsedInYear) * 100))
      : 0;
  const maxMonthTokens = report.months.reduce((m, b) => Math.max(m, b.tokens), 0);
  const maxWeekdayShare = report.weekdays.reduce((m, b) => Math.max(m, b.share), 0);
  const peakMonthIdx = (report.peakMonth ?? 1) - 1;
  const topClient = report.clients[0] ?? null;
  const topModel = report.models[0] ?? null;
  const topProvider = report.providers[0] ?? null;

  const formatUtcDate = (iso: string) =>
    formatDate(new Date(`${iso}T12:00:00Z`), locale, {
      month: "short",
      day: "numeric",
      timeZone: "UTC",
    });

  const formattedNovels =
    report.scale.equivalentNovels >= 10
      ? formatNumber(Math.round(report.scale.equivalentNovels), true, locale)
      : new Intl.NumberFormat(locale, { maximumFractionDigits: 1 }).format(
          report.scale.equivalentNovels,
        );

  const formattedReuse = new Intl.NumberFormat(locale, { maximumFractionDigits: 1 }).format(
    report.cache.reuseMultiplier,
  );

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label={t("wrapped.story.label")}
      className="fixed inset-0 z-50 flex items-center justify-center bg-[#060C18]/92 p-3 backdrop-blur-md sm:p-6"
    >
      <div className="relative flex h-full max-h-[760px] w-full max-w-3xl flex-col overflow-hidden rounded-2xl border border-[#24395D] bg-[#0D1729] text-slate-50 shadow-[0_32px_90px_-20px_rgba(0,0,0,0.85)] ring-1 ring-inset ring-white/[0.08]">
        {/* Dynamic radial ambient backdrop */}
        <div
          aria-hidden="true"
          className="pointer-events-none absolute inset-0 transition-opacity duration-500"
          style={{ backgroundImage: SLIDE_GLOWS[slide] }}
        />

        {/* Top segmented progress bars & header */}
        <div className="relative z-20 flex flex-col gap-3 px-5 pt-4 sm:px-7 sm:pt-5">
          <div className="grid grid-cols-7 gap-1.5" role="tablist" aria-label={t("wrapped.story.label")}>
            {Array.from({ length: TOTAL_SLIDES }, (_, i) => (
              <button
                key={i}
                type="button"
                role="tab"
                aria-selected={slide === i}
                aria-label={t("wrapped.story.slideOf", { current: i + 1, total: TOTAL_SLIDES })}
                onClick={() => setSlide(i)}
                className="group py-1 focus-visible:outline-none"
              >
                <span
                  className={cn(
                    "block h-1 w-full rounded-full transition-colors",
                    i < slide
                      ? "bg-[#7BB2FF]"
                      : i === slide
                        ? "bg-white"
                        : "bg-white/20 group-hover:bg-white/35",
                  )}
                />
              </button>
            ))}
          </div>

          <div className="flex items-center justify-between gap-3">
            <div className="flex min-w-0 items-center gap-2.5">
              <Avatar className="size-8 border border-white/15">
                <AvatarImage src={avatar} alt="" />
                <AvatarFallback className="bg-[#162744] text-xs text-slate-200">
                  {report.user.username.slice(0, 2).toUpperCase()}
                </AvatarFallback>
              </Avatar>
              <div className="flex min-w-0 items-baseline gap-2">
                <span className="truncate text-sm font-medium text-white">{displayName}</span>
                <span className="hidden font-mono text-xs text-slate-400 sm:inline">
                  @{report.user.username}
                </span>
              </div>
            </div>

            <div className="flex items-center gap-2.5">
              <span className="tabular font-mono text-xs text-slate-400">
                {t("wrapped.story.slideOf", { current: slide + 1, total: TOTAL_SLIDES })}
              </span>
              <button
                type="button"
                onClick={onClose}
                aria-label={t("wrapped.story.close")}
                className="inline-flex size-8 items-center justify-center rounded-lg border border-white/15 bg-white/[0.06] text-slate-200 transition-colors hover:bg-white/15 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[#60A5FA]"
              >
                <CloseIcon className="size-4" aria-hidden="true" />
              </button>
            </div>
          </div>
        </div>

        {/* Main story stage */}
        <div className="relative z-10 flex flex-1 flex-col justify-center overflow-y-auto px-6 py-6 sm:px-10 sm:py-8">
          {/* Subtle click zones on left/right edges (except final CTA slide) */}
          {slide > 0 && (
            <button
              type="button"
              onClick={prevSlide}
              aria-label={t("wrapped.story.prev")}
              className="absolute inset-y-0 left-0 z-10 w-10 cursor-w-resize opacity-0 sm:w-14"
            />
          )}
          {slide < TOTAL_SLIDES - 1 && (
            <button
              type="button"
              onClick={nextSlide}
              aria-label={t("wrapped.story.next")}
              className="absolute inset-y-0 right-0 z-10 w-10 cursor-e-resize opacity-0 sm:w-14"
            />
          )}

          {/* SLIDE 0: VOLUME & SCALE */}
          {slide === 0 && (
            <div className="mx-auto flex w-full max-w-xl flex-col gap-5">
              <span className="font-mono text-xs uppercase tracking-[0.14em] text-[#7BB2FF]">
                {t("wrapped.story.slides.volumeEyebrow")}
              </span>
              <div className="tabular font-mono text-5xl font-semibold tracking-tight text-white sm:text-7xl">
                {formatNumber(report.totals.totalTokens, true, locale)}
              </div>
              <h2 className="text-xl font-semibold tracking-tight text-slate-100 sm:text-2xl">
                {t("wrapped.story.slides.volumeHeadline", {
                  tokens: formatNumber(report.totals.totalTokens, true, locale),
                })}
              </h2>
              <p className="text-sm leading-relaxed text-slate-300 sm:text-base">
                {t("wrapped.story.slides.volumeSub", {
                  cost: formatCurrency(report.totals.totalCost, true, locale),
                  messages: formatNumber(report.totals.totalMessages, false, locale),
                  novels: formattedNovels,
                })}
              </p>
              <div className="mt-2 grid grid-cols-2 gap-3 sm:grid-cols-3">
                <div className="rounded-xl border border-white/10 bg-white/[0.04] p-3.5">
                  <div className="text-[11px] text-slate-400">{t("wrapped.scale.outputWordsLabel")}</div>
                  <div className="tabular mt-1 font-mono text-lg font-semibold text-white">
                    {formatNumber(report.scale.estimatedOutputWords, true, locale)}
                  </div>
                </div>
                <div className="rounded-xl border border-white/10 bg-white/[0.04] p-3.5">
                  <div className="text-[11px] text-slate-400">{t("wrapped.scale.contextReadLabel")}</div>
                  <div className="tabular mt-1 font-mono text-lg font-semibold text-white">
                    {t("wrapped.scale.booksReadValue", {
                      count: formatNumber(Math.round(report.scale.equivalentBooksRead), true, locale),
                    })}
                  </div>
                </div>
                <div className="col-span-2 rounded-xl border border-white/10 bg-white/[0.04] p-3.5 sm:col-span-1">
                  <div className="text-[11px] text-slate-400">{t("wrapped.scale.dailyPaceLabel")}</div>
                  <div className="tabular mt-1 font-mono text-lg font-semibold text-[#7BB2FF]">
                    {formatNumber(report.averages.tokensPerActiveDay, true, locale)}
                  </div>
                </div>
              </div>
            </div>
          )}

          {/* SLIDE 1: GLOBAL STANDING OR CONSISTENCY */}
          {slide === 1 && (
            <div className="mx-auto flex w-full max-w-xl flex-col gap-5">
              {report.standing ? (
                <>
                  <span className="inline-flex items-center gap-2 font-mono text-xs uppercase tracking-[0.14em] text-[#F4B740]">
                    <TrophyIcon className="size-3.5" aria-hidden="true" />
                    {t("wrapped.story.slides.standingEyebrow")}
                  </span>
                  <div className="tabular font-mono text-5xl font-semibold tracking-tight text-[#F4B740] sm:text-7xl">
                    {t("wrapped.hero.topPercent", { percent: report.standing.topPercent })}
                  </div>
                  <h2 className="text-xl font-semibold tracking-tight text-white sm:text-2xl">
                    {t("wrapped.story.slides.standingHeadline", {
                      percent: report.standing.topPercent,
                    })}
                  </h2>
                  <p className="text-sm leading-relaxed text-slate-300 sm:text-base">
                    {t("wrapped.story.slides.standingSub", {
                      rank: formatNumber(report.standing.rank, false, locale),
                      total: formatNumber(report.standing.totalUsers, false, locale),
                      days: formatNumber(report.totals.activeDays, false, locale),
                    })}
                  </p>
                </>
              ) : (
                <>
                  <span className="font-mono text-xs uppercase tracking-[0.14em] text-[#F4B740]">
                    {t("wrapped.story.slides.consistencyEyebrow")}
                  </span>
                  <div className="tabular font-mono text-5xl font-semibold tracking-tight text-[#F4B740] sm:text-7xl">
                    {formatNumber(report.totals.activeDays, false, locale)}
                  </div>
                  <h2 className="text-xl font-semibold tracking-tight text-white sm:text-2xl">
                    {t("wrapped.story.slides.consistencyHeadline", {
                      days: formatNumber(report.totals.activeDays, false, locale),
                    })}
                  </h2>
                  <p className="text-sm leading-relaxed text-slate-300 sm:text-base">
                    {t("wrapped.story.slides.consistencySub", {
                      percent: consistencyPct,
                      avg: formatNumber(report.averages.tokensPerActiveDay, true, locale),
                    })}
                  </p>
                </>
              )}

              <div className="mt-2 grid grid-cols-2 gap-3">
                <div className="rounded-xl border border-white/10 bg-white/[0.04] p-4">
                  <div className="text-xs text-slate-400">{t("wrapped.hero.activeDays")}</div>
                  <div className="tabular mt-1 font-mono text-2xl font-semibold text-white">
                    {t("wrapped.hero.activeDaysOf", {
                      days: formatNumber(report.totals.activeDays, false, locale),
                      elapsed: formatNumber(report.refresh.daysElapsedInYear, false, locale),
                    })}
                  </div>
                </div>
                <div className="rounded-xl border border-white/10 bg-white/[0.04] p-4">
                  <div className="text-xs text-slate-400">{t("wrapped.hero.cost")}</div>
                  <div className="tabular mt-1 font-mono text-2xl font-semibold text-white">
                    {formatCurrency(report.totals.totalCost, true, locale)}
                  </div>
                </div>
              </div>
            </div>
          )}

          {/* SLIDE 2: PEAK MONTH & BUSIEST DAY */}
          {slide === 2 && (
            <div className="mx-auto flex w-full max-w-xl flex-col gap-5">
              <span className="inline-flex items-center gap-2 font-mono text-xs uppercase tracking-[0.14em] text-sky-400">
                <ZapIcon className="size-3.5" aria-hidden="true" />
                {t("wrapped.story.slides.peakEyebrow")}
              </span>
              <h2 className="text-2xl font-semibold tracking-tight text-white sm:text-4xl">
                {t("wrapped.story.slides.peakHeadline", {
                  month: monthLabelsLong[peakMonthIdx],
                })}
              </h2>
              {report.busiestDay && (
                <p className="text-sm leading-relaxed text-slate-300 sm:text-base">
                  {t("wrapped.story.slides.peakSub", {
                    dayTokens: formatNumber(report.busiestDay.tokens, true, locale),
                    dayDate: formatUtcDate(report.busiestDay.date),
                  })}
                </p>
              )}

              {/* Mini 12-month bar silhouette */}
              <div className="mt-1 grid h-28 grid-cols-12 items-end gap-1.5 rounded-xl border border-white/10 bg-white/[0.03] px-4 pb-3 pt-4">
                {report.months.map((m) => {
                  const pct = maxMonthTokens > 0 ? Math.max(8, Math.round((m.tokens / maxMonthTokens) * 100)) : 8;
                  const isPeak = m.month === report.peakMonth;
                  return (
                    <div key={m.month} className="flex h-full flex-col items-center justify-end gap-1.5">
                      <div className="flex w-full flex-1 items-end">
                        <div
                          className={cn(
                            "w-full rounded-t",
                            m.tokens <= 0
                              ? "bg-white/10"
                              : isPeak
                                ? "bg-[#F4B740]"
                                : "bg-[#60A5FA]/60",
                          )}
                          style={{ height: `${m.tokens > 0 ? pct : 6}%` }}
                        />
                      </div>
                      <span
                        className={cn(
                          "font-mono text-[10px]",
                          isPeak ? "font-semibold text-[#F4B740]" : "text-slate-400",
                        )}
                      >
                        {monthLabelsShort[m.month - 1]}
                      </span>
                    </div>
                  );
                })}
              </div>

              {report.busiestWeek && (
                <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-white/10 bg-white/[0.04] px-4 py-3 text-xs">
                  <span className="text-slate-300">
                    {t("wrapped.moments.busiestWeek.label")}:{" "}
                    <strong className="font-mono text-white">
                      {formatUtcDate(report.busiestWeek.startDate)} –{" "}
                      {formatUtcDate(report.busiestWeek.endDate)}
                    </strong>
                  </span>
                  <span className="tabular font-mono font-semibold text-sky-300">
                    {formatNumber(report.busiestWeek.tokens, true, locale)}
                  </span>
                </div>
              )}
            </div>
          )}

          {/* SLIDE 3: STREAK & WEEKLY RHYTHM */}
          {slide === 3 && (
            <div className="mx-auto flex w-full max-w-xl flex-col gap-5">
              <span className="inline-flex items-center gap-2 font-mono text-xs uppercase tracking-[0.14em] text-amber-400">
                <FlameIcon className="size-3.5" aria-hidden="true" />
                {t("wrapped.story.slides.rhythmEyebrow")}
              </span>
              <h2 className="text-2xl font-semibold tracking-tight text-white sm:text-4xl">
                {t("wrapped.story.slides.rhythmHeadline", {
                  days: report.longestStreak?.days ?? report.totals.activeDays,
                })}
              </h2>
              {report.busiestWeekday !== null && (
                <p className="text-sm leading-relaxed text-slate-300 sm:text-base">
                  {t("wrapped.story.slides.rhythmSub", {
                    weekday: weekdayLong[report.busiestWeekday],
                    weekend: Math.round(report.weekendShare),
                  })}
                </p>
              )}

              {/* 7-day Mon..Sun mini bars */}
              <div className="grid grid-cols-7 items-end gap-2 rounded-xl border border-white/10 bg-white/[0.03] px-4 py-4">
                {MON_TO_SUN_ORDER.map((wd) => {
                  const bucket = report.weekdays[wd];
                  const pct =
                    maxWeekdayShare > 0
                      ? Math.max(10, Math.round((bucket.share / maxWeekdayShare) * 100))
                      : 10;
                  const isTop = wd === report.busiestWeekday;
                  return (
                    <div key={wd} className="flex flex-col items-center gap-2">
                      <div className="flex h-20 w-full items-end">
                        <div
                          className={cn(
                            "w-full rounded-t",
                            isTop ? "bg-amber-400" : "bg-white/25",
                          )}
                          style={{ height: `${bucket.tokens > 0 ? pct : 6}%` }}
                        />
                      </div>
                      <span
                        className={cn(
                          "font-mono text-[11px]",
                          isTop ? "font-semibold text-amber-300" : "text-slate-400",
                        )}
                      >
                        {weekdayShort[wd]}
                      </span>
                    </div>
                  );
                })}
              </div>

              {report.totals.activeTimeMs > 0 && (
                <div className="flex items-center justify-between rounded-xl border border-white/10 bg-white/[0.04] px-4 py-3 text-xs">
                  <span className="text-slate-300">{t("wrapped.scale.activeTimeLabel")}</span>
                  <span className="tabular font-mono font-semibold text-amber-300">
                    {formatDuration(report.totals.activeTimeMs)}
                  </span>
                </div>
              )}
            </div>
          )}

          {/* SLIDE 4: PROMPT CACHE */}
          {slide === 4 && (
            <div className="mx-auto flex w-full max-w-xl flex-col gap-5">
              <span className="inline-flex items-center gap-2 font-mono text-xs uppercase tracking-[0.14em] text-emerald-400">
                <TrendingUpIcon className="size-3.5" aria-hidden="true" />
                {t("wrapped.story.slides.cacheEyebrow")}
              </span>
              <div className="tabular font-mono text-5xl font-semibold tracking-tight text-emerald-400 sm:text-7xl">
                ~{formatCurrency(report.cache.estimatedSavingsUsd, true, locale)}
              </div>
              <h2 className="text-xl font-semibold tracking-tight text-white sm:text-2xl">
                {t("wrapped.story.slides.cacheHeadline", {
                  savings: formatCurrency(report.cache.estimatedSavingsUsd, true, locale),
                })}
              </h2>
              <p className="text-sm leading-relaxed text-slate-300 sm:text-base">
                {t("wrapped.story.slides.cacheSub", {
                  rate: formatPercent(report.cache.cacheHitRate, locale),
                  tokens: formatNumber(report.cache.cacheReadTokens, true, locale),
                  multiplier: formattedReuse,
                })}
              </p>

              <div className="mt-1 grid grid-cols-2 gap-3">
                <div className="rounded-xl border border-emerald-400/20 bg-emerald-500/[0.07] p-4">
                  <div className="text-xs text-emerald-200/80">
                    {t("wrapped.moments.cacheMaster.label")}
                  </div>
                  <div className="tabular mt-1 font-mono text-2xl font-semibold text-emerald-300">
                    {formatPercent(report.cache.cacheHitRate, locale)}
                  </div>
                </div>
                <div className="rounded-xl border border-white/10 bg-white/[0.04] p-4">
                  <div className="text-xs text-slate-400">
                    {t("wrapped.scale.cacheMultiplierLabel")}
                  </div>
                  <div className="tabular mt-1 font-mono text-2xl font-semibold text-white">
                    {t("wrapped.scale.cacheMultiplierValue", { multiplier: formattedReuse })}
                  </div>
                </div>
              </div>
            </div>
          )}

          {/* SLIDE 5: MODEL EVOLUTION & TOP STACK */}
          {slide === 5 && (
            <div className="mx-auto flex w-full max-w-xl flex-col gap-5">
              <span className="font-mono text-xs uppercase tracking-[0.14em] text-violet-300">
                {t("wrapped.story.slides.evolutionEyebrow")}
              </span>
              <h2 className="text-2xl font-semibold tracking-tight text-white sm:text-3xl">
                {report.modelShift
                  ? t("wrapped.story.slides.evolutionHeadlineShift", {
                      fromModel: report.modelShift.fromModel,
                      toModel: report.modelShift.toModel,
                    })
                  : t("wrapped.story.slides.evolutionHeadlineSteady", {
                      model: topModel?.model ?? "AI",
                    })}
              </h2>
              {topClient && (
                <p className="text-sm leading-relaxed text-slate-300 sm:text-base">
                  {t("wrapped.story.slides.evolutionSub", {
                    client: displayClientName(topClient.client),
                    clients: report.totals.distinctClients,
                    models: report.totals.distinctModels,
                  })}
                </p>
              )}

              <div className="mt-1 grid grid-cols-1 gap-3 sm:grid-cols-2">
                {topClient && (
                  <div className="flex items-center gap-3 rounded-xl border border-white/10 bg-white/[0.04] p-4">
                    <SourceLogo sourceId={topClient.client} height={24} decorative />
                    <div className="min-w-0">
                      <div className="text-[11px] text-slate-400">
                        {t("wrapped.evolution.topClient")}
                      </div>
                      <div className="truncate text-sm font-semibold text-white">
                        {displayClientName(topClient.client)}
                      </div>
                      <div className="tabular font-mono text-xs text-slate-400">
                        {formatPercent(topClient.share, locale)}
                      </div>
                    </div>
                  </div>
                )}

                {topModel && (
                  <div className="flex items-center gap-3 rounded-xl border border-white/10 bg-white/[0.04] p-4">
                    <ModelIcon model={topModel.model} size={22} />
                    <div className="min-w-0">
                      <div className="text-[11px] text-slate-400">
                        {t("wrapped.evolution.topModel")}
                      </div>
                      <div className="truncate font-mono text-sm font-semibold text-white">
                        {topModel.model}
                      </div>
                      <div className="tabular font-mono text-xs text-slate-400">
                        {formatPercent(topModel.share, locale)}
                        {topProvider
                          ? ` · ${t(`wrapped.toolkit.providers.${topProvider.provider}`)}`
                          : ""}
                      </div>
                    </div>
                  </div>
                )}
              </div>
            </div>
          )}

          {/* SLIDE 6: PERSONA FINALE & SHARE */}
          {slide === 6 && (
            <div className="mx-auto flex w-full max-w-xl flex-col items-start gap-5">
              <span className="inline-flex items-center gap-2 font-mono text-xs uppercase tracking-[0.14em] text-[#F4B740]">
                <SparklesIcon className="size-3.5" aria-hidden="true" />
                {t("wrapped.story.slides.personaEyebrow")}
              </span>
              <h2 className="text-3xl font-semibold tracking-tight text-white sm:text-5xl">
                {personaTitle}
              </h2>
              <p className="max-w-[54ch] text-sm leading-relaxed text-slate-300 sm:text-base">
                {personaSummary}
              </p>

              {report.persona.secondaryIds.length > 0 && (
                <div className="flex flex-wrap items-center gap-2">
                  <span className="text-xs text-slate-400">{t("wrapped.personas.alsoTraits")}:</span>
                  {report.persona.secondaryIds.map((id) => (
                    <span
                      key={id}
                      className="rounded-full border border-[#60A5FA]/35 bg-[#60A5FA]/15 px-3 py-0.5 text-xs font-medium text-[#BFDBFE]"
                    >
                      {t(`wrapped.personas.${id}.title`)}
                    </span>
                  ))}
                </div>
              )}

              <div className="mt-2 flex flex-wrap items-center gap-2.5">
                <button
                  type="button"
                  onClick={onShareX}
                  className="inline-flex h-10 items-center gap-2 rounded-lg bg-white px-4 text-sm font-medium text-[#0D1729] transition-colors hover:bg-slate-100"
                >
                  <XBrandIcon className="size-3.5" />
                  <span>{t("wrapped.actions.shareX")}</span>
                </button>
                <button
                  type="button"
                  onClick={onCopyLink}
                  className="inline-flex h-10 items-center gap-2 rounded-lg border border-white/15 bg-white/[0.06] px-4 text-sm font-medium text-white transition-colors hover:bg-white/15"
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
                  download={`tokens-wrapped-2026-${report.user.username}.png`}
                  className="inline-flex h-10 items-center gap-2 rounded-lg border border-white/15 bg-white/[0.06] px-4 text-sm font-medium text-white transition-colors hover:bg-white/15"
                >
                  <DownloadIcon className="size-3.5" aria-hidden="true" />
                  <span>{t("wrapped.actions.downloadCard")}</span>
                </a>
              </div>
            </div>
          )}
        </div>

        {/* Bottom navigation bar */}
        <div className="relative z-20 flex items-center justify-between gap-3 border-t border-white/10 px-5 py-3.5 sm:px-7">
          <button
            type="button"
            onClick={prevSlide}
            disabled={slide === 0}
            className="inline-flex h-9 items-center gap-1.5 rounded-lg border border-white/15 bg-white/[0.05] px-3 text-xs font-medium text-white transition-colors hover:bg-white/10 disabled:cursor-not-allowed disabled:opacity-35"
          >
            <ChevronLeftIcon className="size-4" aria-hidden="true" />
            <span>{t("wrapped.story.prev")}</span>
          </button>

          <span className="hidden text-xs text-slate-400 sm:inline">
            {t("wrapped.story.keyboardHint")}
          </span>

          {slide < TOTAL_SLIDES - 1 ? (
            <button
              type="button"
              onClick={nextSlide}
              className="inline-flex h-9 items-center gap-1.5 rounded-lg bg-[#2F6FDB] px-3.5 text-xs font-medium text-white transition-colors hover:bg-[#3B7CEB]"
            >
              <span>{t("wrapped.story.next")}</span>
              <ChevronRightIcon className="size-4" aria-hidden="true" />
            </button>
          ) : (
            <button
              type="button"
              onClick={() => setSlide(0)}
              className="inline-flex h-9 items-center gap-1.5 rounded-lg border border-white/15 bg-white/[0.06] px-3.5 text-xs font-medium text-white transition-colors hover:bg-white/15"
            >
              <RotateCcwIcon className="size-3.5" aria-hidden="true" />
              <span>{t("wrapped.story.replay")}</span>
            </button>
          )}
        </div>
      </div>
    </div>
  );
}
