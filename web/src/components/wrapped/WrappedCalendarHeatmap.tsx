"use client";

import { useMemo, useState } from "react";
import { useLocale, useT } from "@/components/layout/LocaleProvider";
import { ModelIcon } from "@/components/profile/ModelIcon";
import { formatDate } from "@/lib/i18n/format";
import { formatCurrency, formatNumber } from "@/lib/format";
import type { WrappedCalendarDay, WrappedReport } from "@/lib/wrapped/types";
import { cn } from "@/lib/utils";

interface CalendarCell {
  date: string | null;
  day: WrappedCalendarDay | null;
  isFuture: boolean;
}

const MONTH_REFS = Array.from({ length: 12 }, (_, m) => new Date(Date.UTC(2026, m, 15)));
const LEVEL_CLASSES: Record<0 | 1 | 2 | 3 | 4, string> = {
  0: "bg-muted/70",
  1: "bg-primary/25",
  2: "bg-primary/50",
  3: "bg-primary/75",
  4: "bg-primary",
};

export function WrappedCalendarHeatmap({ report }: { report: WrappedReport }) {
  const t = useT();
  const locale = useLocale();

  const initialDate = report.busiestDay?.date ?? report.lastActiveDate ?? `${report.year}-01-01`;
  const [selectedDate, setSelectedDate] = useState<string>(initialDate);

  const monthLabels = useMemo(
    () =>
      MONTH_REFS.map((d) =>
        new Intl.DateTimeFormat(locale, { month: "short", timeZone: "UTC" }).format(d),
      ),
    [locale],
  );

  const { weeks, monthStarts, dayByDate } = useMemo(() => {
    const map = new Map<string, WrappedCalendarDay>();
    for (const d of report.dailyCalendar) {
      map.set(d.date, d);
    }

    const startUtc = Date.UTC(report.year, 0, 1);
    const endUtc = Date.UTC(report.year, 11, 31);
    const firstDow = new Date(startUtc).getUTCDay(); // 0 = Sun .. 6 = Sat

    const cols: CalendarCell[][] = [];
    const monthColMap = new Map<number, number>();
    let currentWeek: CalendarCell[] = Array.from({ length: firstDow }, () => ({
      date: null,
      day: null,
      isFuture: false,
    }));

    for (let ts = startUtc; ts <= endUtc; ts += 86_400_000) {
      const dt = new Date(ts);
      const iso = dt.toISOString().slice(0, 10);
      const month = dt.getUTCMonth();
      if (!monthColMap.has(month)) {
        monthColMap.set(month, cols.length);
      }

      currentWeek.push({
        date: iso,
        day: map.get(iso) ?? null,
        isFuture: report.refresh.isLive && iso > report.refresh.asOfDate,
      });

      if (currentWeek.length === 7) {
        cols.push(currentWeek);
        currentWeek = [];
      }
    }

    if (currentWeek.length > 0) {
      while (currentWeek.length < 7) {
        currentWeek.push({ date: null, day: null, isFuture: false });
      }
      cols.push(currentWeek);
    }

    const starts: Array<{ month: number; col: number }> = [];
    for (let m = 0; m < 12; m++) {
      const col = monthColMap.get(m);
      if (col !== undefined) starts.push({ month: m, col });
    }

    return { weeks: cols, monthStarts: starts, dayByDate: map };
  }, [report.dailyCalendar, report.refresh.asOfDate, report.refresh.isLive, report.year]);

  const selectedDay = dayByDate.get(selectedDate) ?? null;
  const consistencyPct =
    report.refresh.daysElapsedInYear > 0
      ? Math.min(
          100,
          Math.round((report.totals.activeDays / report.refresh.daysElapsedInYear) * 100),
        )
      : 0;

  const formattedSelectedDate = formatDate(new Date(`${selectedDate}T12:00:00Z`), locale, {
    weekday: "short",
    month: "short",
    day: "numeric",
    year: "numeric",
    timeZone: "UTC",
  });

  return (
    <section className="flex flex-col gap-4 rounded-xl border bg-card p-5 sm:p-6">
      <div className="flex flex-wrap items-start justify-between gap-2">
        <div>
          <h2 className="text-base font-semibold tracking-tight">
            {t("wrapped.heatmap.heading")}
          </h2>
          <p className="mt-0.5 text-xs text-muted-foreground">
            {t("wrapped.heatmap.subtitle")}
          </p>
        </div>
        <span className="tabular rounded-md border bg-muted/60 px-2.5 py-1 font-mono text-xs text-foreground">
          {t("wrapped.heatmap.consistency", {
            percent: consistencyPct,
            days: formatNumber(report.totals.activeDays, false, locale),
            elapsed: formatNumber(report.refresh.daysElapsedInYear, false, locale),
          })}
        </span>
      </div>

      {/* Scrollable full-year grid */}
      <div className="-mx-1 overflow-x-auto px-1 pb-1">
        <div className="min-w-[700px]">
          {/* Month labels row */}
          <div
            className="mb-1.5 grid gap-[3px]"
            style={{ gridTemplateColumns: `repeat(${weeks.length}, minmax(0, 1fr))` }}
          >
            {weeks.map((_, colIdx) => {
              const found = monthStarts.find((m) => m.col === colIdx);
              return (
                <span
                  key={colIdx}
                  className="overflow-visible whitespace-nowrap font-mono text-[10px] leading-none text-muted-foreground"
                >
                  {found ? monthLabels[found.month] : ""}
                </span>
              );
            })}
          </div>

          {/* 53 week columns × 7 day rows */}
          <div
            className="grid gap-[3px]"
            style={{ gridTemplateColumns: `repeat(${weeks.length}, minmax(0, 1fr))` }}
          >
            {weeks.map((week, wIdx) => (
              <div key={wIdx} className="flex flex-col gap-[3px]">
                {week.map((cell, dIdx) => {
                  if (!cell.date) {
                    return <div key={dIdx} className="aspect-square w-full" aria-hidden="true" />;
                  }
                  const level = cell.day?.level ?? 0;
                  const isSelected = cell.date === selectedDate;
                  const isBusiest = cell.date === report.busiestDay?.date;
                  return (
                    <button
                      key={cell.date}
                      type="button"
                      onMouseEnter={() => setSelectedDate(cell.date!)}
                      onFocus={() => setSelectedDate(cell.date!)}
                      onClick={() => setSelectedDate(cell.date!)}
                      aria-label={cell.date}
                      className={cn(
                        "aspect-square w-full rounded-[3px] transition-transform focus-visible:outline-none",
                        cell.isFuture
                          ? "border border-dashed border-border/60 bg-transparent"
                          : LEVEL_CLASSES[level],
                        isBusiest && "ring-1 ring-[#F4B740]",
                        isSelected && "scale-125 ring-2 ring-foreground ring-offset-1 ring-offset-card",
                      )}
                    />
                  );
                })}
              </div>
            ))}
          </div>
        </div>
      </div>

      {/* Selected Day Inspector + Legend */}
      <div className="flex flex-wrap items-center justify-between gap-3 rounded-lg border bg-muted/40 px-3.5 py-2.5 text-xs">
        <div className="flex flex-wrap items-center gap-x-2.5 gap-y-1">
          <span className="font-mono font-semibold text-foreground">{formattedSelectedDate}</span>
          {selectedDay ? (
            <>
              <span className="tabular text-muted-foreground">
                {t("wrapped.heatmap.dayReadout", {
                  tokens: formatNumber(selectedDay.tokens, true, locale),
                  cost: formatCurrency(selectedDay.cost, true, locale),
                })}
              </span>
              {selectedDay.messages > 0 && (
                <span className="tabular text-muted-foreground">
                  · {t("wrapped.heatmap.dayMessages", { count: selectedDay.messages })}
                </span>
              )}
              {selectedDay.topModel && (
                <span className="inline-flex items-center gap-1 font-mono text-[11px] text-muted-foreground">
                  · <ModelIcon model={selectedDay.topModel} size={12} />
                  {selectedDay.topModel}
                </span>
              )}
            </>
          ) : (
            <span className="text-muted-foreground">{t("wrapped.heatmap.dayEmpty")}</span>
          )}
        </div>

        <div className="flex items-center gap-1.5 text-[11px] text-muted-foreground">
          <span>{t("wrapped.heatmap.less")}</span>
          {([0, 1, 2, 3, 4] as const).map((lvl) => (
            <span
              key={lvl}
              aria-hidden="true"
              className={cn("size-2.5 rounded-[2px]", LEVEL_CLASSES[lvl])}
            />
          ))}
          <span>{t("wrapped.heatmap.more")}</span>
        </div>
      </div>
    </section>
  );
}
