import type {
  WrappedBusiestDay,
  WrappedCacheStats,
  WrappedClientStat,
  WrappedModelStat,
  WrappedMonthBucket,
  WrappedPersona,
  WrappedPersonaId,
  WrappedQuarterEvolution,
  WrappedRefreshState,
  WrappedReport,
  WrappedStreak,
} from "./types";

export const WRAPPED_YEAR = 2026;

const LEGACY_CLIENT_ALIASES: Record<string, string> = { kilocode: "kilo" };

function normalizeClientId(id: string): string {
  return LEGACY_CLIENT_ALIASES[id] ?? id;
}

export interface RawWrappedDailyRow {
  date: string;
  tokens: number | string | null;
  cost: number | string | null;
  inputTokens: number | string | null;
  outputTokens: number | string | null;
  activeTimeMs?: number | string | null;
  sourceBreakdown?: Record<
    string,
    {
      tokens?: number;
      cost?: number;
      input?: number;
      output?: number;
      cacheRead?: number;
      cacheWrite?: number;
      reasoning?: number;
      messages?: number;
      models?: Record<
        string,
        {
          tokens?: number;
          cost?: number;
          input?: number;
          output?: number;
          cacheRead?: number;
          cacheWrite?: number;
          reasoning?: number;
          messages?: number;
        }
      >;
    }
  > | null;
}

export interface ComputeWrappedInput {
  year: number;
  now?: Date;
  user: WrappedReport["user"];
  standing: { rank: number; totalUsers: number } | null;
  rows: readonly RawWrappedDailyRow[];
}

function isLeapYear(year: number): boolean {
  return (year % 4 === 0 && year % 100 !== 0) || year % 400 === 0;
}

function toUtcDateString(date: Date): string {
  return date.toISOString().slice(0, 10);
}

function daysBetweenUtc(startDate: string, endDate: string): number {
  const start = Date.parse(`${startDate}T00:00:00Z`);
  const end = Date.parse(`${endDate}T00:00:00Z`);
  return Math.round((end - start) / 86_400_000);
}

/**
 * Determine whether `year` is still live (on or before Dec 31 UTC) and when
 * the next daily automatic refresh occurs.
 *
 * Before Dec 31 closes, the wrapped report refreshes once every UTC day so new
 * December coding sessions roll in without hammering Postgres on every view.
 * Once the calendar crosses into Jan 1 of the following year, the report locks
 * to the finalized edition (`cacheBucket: "final"`).
 */
export function getWrappedRefreshState(
  year: number = WRAPPED_YEAR,
  now: Date = new Date(),
): WrappedRefreshState {
  const totalDaysInYear = isLeapYear(year) ? 366 : 365;
  const yearStart = `${year}-01-01`;
  const yearEnd = `${year}-12-31`;
  const todayUtc = toUtcDateString(now);

  const isLive = todayUtc <= yearEnd;
  const asOfDate = isLive ? (todayUtc < yearStart ? yearStart : todayUtc) : yearEnd;
  const cacheBucket = isLive ? todayUtc : "final";

  const nextMidnightMs = Date.UTC(
    now.getUTCFullYear(),
    now.getUTCMonth(),
    now.getUTCDate() + 1,
    0,
    0,
    0,
    0,
  );
  const rawSeconds = Math.floor((nextMidnightMs - now.getTime()) / 1000);
  const secondsUntilNextRefresh = isLive
    ? Math.max(60, Math.min(86_400, rawSeconds))
    : 86_400;

  const daysElapsedInYear = isLive
    ? Math.max(1, Math.min(totalDaysInYear, daysBetweenUtc(yearStart, asOfDate) + 1))
    : totalDaysInYear;

  return {
    year,
    asOfDate,
    isLive,
    cacheBucket,
    nextRefreshAt: isLive ? new Date(nextMidnightMs).toISOString() : null,
    secondsUntilNextRefresh,
    daysElapsedInYear,
    totalDaysInYear,
  };
}

/**
 * Conservative estimate of USD saved per 1M cache-read tokens for a model.
 *
 * Prompt caching typically discounts cached input reads by 90% on Anthropic /
 * DeepSeek, 75% on Gemini, and 50–75% on OpenAI / Codex models. When a model
 * does not match a known family, we fall back to a modest blended savings rate
 * ($1.00 / 1M cache-read tokens) rather than overstating savings.
 */
export function estimateModelCacheSavingsPerMillion(model: string): number {
  const m = model.toLowerCase();

  // Anthropic Claude family (90% cache-read discount)
  if (m.includes("opus")) return 13.5; // $15/M uncached → $1.50/M cached
  if (m.includes("sonnet")) return 2.7; // $3/M uncached → $0.30/M cached
  if (m.includes("haiku")) return 0.72; // $0.80/M uncached → $0.08/M cached

  // OpenAI GPT / o-series / Codex (50%–75% cache-read discount)
  if (m.includes("gpt-5") || m.includes("codex")) return 1.125;
  if (m.includes("gpt-4.1") || m.includes("gpt-4o")) return 1.25;
  if (m.includes("o3") || m.includes("o1") || m.includes("o4")) return 1.0;

  // Google Gemini (75% cache-read discount)
  if (m.includes("gemini") && m.includes("pro")) return 0.94;
  if (m.includes("gemini") && m.includes("flash")) return 0.11;

  // DeepSeek / Qwen / Kimi / GLM / MiniMax (typically lower base price)
  if (m.includes("deepseek") || m.includes("qwen") || m.includes("kimi") || m.includes("glm") || m.includes("minimax")) {
    return 0.25;
  }

  return 1.0;
}

interface DayAccumulator {
  date: string;
  tokens: number;
  cost: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheWriteTokens: number;
  reasoningTokens: number;
  messages: number;
  activeTimeMs: number;
  clients: Map<string, number>;
  models: Map<string, number>;
}

function toFiniteNumber(value: number | string | null | undefined): number {
  const n = Number(value ?? 0);
  return Number.isFinite(n) && n > 0 ? n : 0;
}

function weekdayUtc(date: string): number {
  const [y, m, d] = date.split("-").map(Number);
  return new Date(Date.UTC(y, m - 1, d)).getUTCDay();
}

function computeLongestStreak(sortedActiveDates: readonly string[]): WrappedStreak | null {
  if (sortedActiveDates.length === 0) return null;

  let bestDays = 1;
  let bestStart = sortedActiveDates[0];
  let bestEnd = sortedActiveDates[0];

  let curDays = 1;
  let curStart = sortedActiveDates[0];

  for (let i = 1; i < sortedActiveDates.length; i++) {
    const gap = daysBetweenUtc(sortedActiveDates[i - 1], sortedActiveDates[i]);
    if (gap === 1) {
      curDays += 1;
    } else {
      curDays = 1;
      curStart = sortedActiveDates[i];
    }

    if (curDays >= bestDays) {
      bestDays = curDays;
      bestStart = curStart;
      bestEnd = sortedActiveDates[i];
    }
  }

  return { days: bestDays, startDate: bestStart, endDate: bestEnd };
}

function classifyPersona(params: {
  totalTokens: number;
  activeDays: number;
  longestStreakDays: number;
  distinctClients: number;
  topClientShare: number;
  distinctModels: number;
  quarterModelSwitches: number;
  cacheHitRate: number;
  cacheReadTokens: number;
  reasoningTokens: number;
  nonCacheTokens: number;
  weekendShare: number;
  topPercent: number | null;
}): WrappedPersona {
  const matches: WrappedPersonaId[] = [];

  if (params.distinctClients >= 4 && params.topClientShare < 70) {
    matches.push("multiAgentOrchestrator");
  }
  if (params.cacheHitRate >= 85 && params.cacheReadTokens >= 10_000_000) {
    matches.push("cacheArchitect");
  }
  if (params.longestStreakDays >= 21 || params.activeDays >= 120) {
    matches.push("marathonBuilder");
  }
  if (
    params.totalTokens >= 500_000_000 ||
    (params.topPercent !== null && params.topPercent <= 5)
  ) {
    matches.push("heavyweightShipper");
  }
  if (params.distinctModels >= 8 || params.quarterModelSwitches >= 2) {
    matches.push("modelExplorer");
  }
  if (
    params.reasoningTokens >= 1_000_000 &&
    params.nonCacheTokens > 0 &&
    (params.reasoningTokens / params.nonCacheTokens) * 100 >= 5
  ) {
    matches.push("deepReasoner");
  }
  if (params.weekendShare >= 35 && params.activeDays >= 10) {
    matches.push("weekendWarrior");
  }

  if (matches.length === 0) {
    return { id: "focusedCraftsman", secondaryIds: [] };
  }

  return {
    id: matches[0],
    secondaryIds: matches.slice(1, 3),
  };
}

/**
 * Encode 12 monthly token totals as a 12-character string of digits `0-9`
 * scaled to the peak month, so the OG image renderer can draw a crisp 12-bar
 * rhythm without passing 12 separate query parameters.
 */
export function encodeWrappedMonths(months: readonly Pick<WrappedMonthBucket, "tokens">[]): string {
  const peak = months.reduce((max, m) => Math.max(max, m.tokens), 0);
  if (peak <= 0) return "000000000000";
  return months
    .slice(0, 12)
    .map((m) => {
      if (m.tokens <= 0) return "0";
      return String(Math.max(1, Math.min(9, Math.round((m.tokens / peak) * 9))));
    })
    .join("")
    .padEnd(12, "0");
}

export function decodeWrappedMonths(value: string | null): number[] | null {
  if (!value || value.length !== 12 || !/^[0-9]{12}$/.test(value)) return null;
  return Array.from(value, Number);
}

export function computeWrappedReport({
  year,
  now = new Date(),
  user,
  standing,
  rows,
}: ComputeWrappedInput): WrappedReport {
  const refresh = getWrappedRefreshState(year, now);
  const yearPrefix = `${year}-`;

  const byDate = new Map<string, DayAccumulator>();
  const clientAgg = new Map<
    string,
    { tokens: number; cost: number; messages: number; days: Set<string> }
  >();
  const modelAgg = new Map<
    string,
    { tokens: number; cost: number; cacheRead: number; messages: number }
  >();
  const monthModelAgg = Array.from({ length: 12 }, () => new Map<string, number>());
  const monthClientAgg = Array.from({ length: 12 }, () => new Map<string, number>());
  const quarterAgg = Array.from({ length: 4 }, () => ({
    tokens: 0,
    cost: 0,
    days: new Set<string>(),
    models: new Map<string, number>(),
    clients: new Map<string, number>(),
  }));

  let totalTokens = 0;
  let totalCost = 0;
  let inputTokens = 0;
  let outputTokens = 0;
  let cacheReadTokens = 0;
  let cacheWriteTokens = 0;
  let reasoningTokens = 0;
  let totalMessages = 0;
  let activeTimeMs = 0;

  for (const row of rows) {
    const date = typeof row.date === "string" ? row.date.slice(0, 10) : "";
    if (!date.startsWith(yearPrefix) || date.length !== 10) continue;

    const rowTokens = toFiniteNumber(row.tokens);
    const rowCost = toFiniteNumber(row.cost);
    const rowInput = toFiniteNumber(row.inputTokens);
    const rowOutput = toFiniteNumber(row.outputTokens);
    const rowActiveMs = toFiniteNumber(row.activeTimeMs);

    let day = byDate.get(date);
    if (!day) {
      day = {
        date,
        tokens: 0,
        cost: 0,
        inputTokens: 0,
        outputTokens: 0,
        cacheReadTokens: 0,
        cacheWriteTokens: 0,
        reasoningTokens: 0,
        messages: 0,
        activeTimeMs: 0,
        clients: new Map(),
        models: new Map(),
      };
      byDate.set(date, day);
    }

    day.tokens += rowTokens;
    day.cost += rowCost;
    day.inputTokens += rowInput;
    day.outputTokens += rowOutput;
    day.activeTimeMs += rowActiveMs;

    totalTokens += rowTokens;
    totalCost += rowCost;
    inputTokens += rowInput;
    outputTokens += rowOutput;
    activeTimeMs += rowActiveMs;

    const monthIndex = Number(date.slice(5, 7)) - 1;
    const quarterIndex = Math.floor(monthIndex / 3);
    if (quarterIndex >= 0 && quarterIndex < 4) {
      quarterAgg[quarterIndex].tokens += rowTokens;
      quarterAgg[quarterIndex].cost += rowCost;
      if (rowTokens > 0) quarterAgg[quarterIndex].days.add(date);
    }

    const sb = row.sourceBreakdown;
    if (sb && typeof sb === "object") {
      for (const [rawClient, rawEntry] of Object.entries(sb)) {
        if (!rawEntry || typeof rawEntry !== "object") continue;
        const client = normalizeClientId(rawClient);
        const cTokens = toFiniteNumber(rawEntry.tokens);
        const cCost = toFiniteNumber(rawEntry.cost);
        const cCacheRead = toFiniteNumber(rawEntry.cacheRead);
        const cCacheWrite = toFiniteNumber(rawEntry.cacheWrite);
        const cReasoning = toFiniteNumber(rawEntry.reasoning);
        const cMessages = toFiniteNumber(rawEntry.messages);

        day.cacheReadTokens += cCacheRead;
        day.cacheWriteTokens += cCacheWrite;
        day.reasoningTokens += cReasoning;
        day.messages += cMessages;

        cacheReadTokens += cCacheRead;
        cacheWriteTokens += cCacheWrite;
        reasoningTokens += cReasoning;
        totalMessages += cMessages;

        if (cTokens > 0) {
          day.clients.set(client, (day.clients.get(client) ?? 0) + cTokens);
          if (monthIndex >= 0 && monthIndex < 12) {
            monthClientAgg[monthIndex].set(
              client,
              (monthClientAgg[monthIndex].get(client) ?? 0) + cTokens,
            );
          }
          if (quarterIndex >= 0 && quarterIndex < 4) {
            quarterAgg[quarterIndex].clients.set(
              client,
              (quarterAgg[quarterIndex].clients.get(client) ?? 0) + cTokens,
            );
          }
        }

        const existingClient = clientAgg.get(client) ?? {
          tokens: 0,
          cost: 0,
          messages: 0,
          days: new Set<string>(),
        };
        existingClient.tokens += cTokens;
        existingClient.cost += cCost;
        existingClient.messages += cMessages;
        if (cTokens > 0) existingClient.days.add(date);
        clientAgg.set(client, existingClient);

        if (rawEntry.models && typeof rawEntry.models === "object") {
          for (const [model, mEntry] of Object.entries(rawEntry.models)) {
            if (!mEntry || model === "<synthetic>") continue;
            const mTokens = toFiniteNumber(mEntry.tokens);
            const mCost = toFiniteNumber(mEntry.cost);
            const mCacheRead = toFiniteNumber(mEntry.cacheRead);
            const mMessages = toFiniteNumber(mEntry.messages);

            if (mTokens > 0) {
              day.models.set(model, (day.models.get(model) ?? 0) + mTokens);
              if (monthIndex >= 0 && monthIndex < 12) {
                monthModelAgg[monthIndex].set(
                  model,
                  (monthModelAgg[monthIndex].get(model) ?? 0) + mTokens,
                );
              }
              if (quarterIndex >= 0 && quarterIndex < 4) {
                quarterAgg[quarterIndex].models.set(
                  model,
                  (quarterAgg[quarterIndex].models.get(model) ?? 0) + mTokens,
                );
              }
            }

            const existingModel = modelAgg.get(model) ?? {
              tokens: 0,
              cost: 0,
              cacheRead: 0,
              messages: 0,
            };
            existingModel.tokens += mTokens;
            existingModel.cost += mCost;
            existingModel.cacheRead += mCacheRead;
            existingModel.messages += mMessages;
            modelAgg.set(model, existingModel);
          }
        }
      }
    }
  }

  // Active days sorted chronologically
  const activeDaysList = Array.from(byDate.values())
    .filter((d) => d.tokens > 0)
    .sort((a, b) => a.date.localeCompare(b.date));
  const sortedDates = activeDaysList.map((d) => d.date);

  const firstActiveDate = sortedDates[0] ?? null;
  const lastActiveDate = sortedDates[sortedDates.length - 1] ?? null;

  // Monthly buckets (1..12)
  const months: WrappedMonthBucket[] = Array.from({ length: 12 }, (_, idx) => ({
    month: idx + 1,
    tokens: 0,
    cost: 0,
    activeDays: 0,
    messages: 0,
    topModel: null,
    topClient: null,
  }));

  const weekdayTotals = [0, 0, 0, 0, 0, 0, 0];
  let busiestDayAcc: DayAccumulator | null = null;

  for (const day of activeDaysList) {
    const monthIndex = Number(day.date.slice(5, 7)) - 1;
    if (monthIndex >= 0 && monthIndex < 12) {
      months[monthIndex].tokens += day.tokens;
      months[monthIndex].cost += day.cost;
      months[monthIndex].activeDays += 1;
      months[monthIndex].messages += day.messages;
    }

    const wd = weekdayUtc(day.date);
    weekdayTotals[wd] += day.tokens;

    if (!busiestDayAcc || day.tokens > busiestDayAcc.tokens) {
      busiestDayAcc = day;
    }
  }

  let peakMonth: number | null = null;
  let peakMonthTokens = 0;
  for (let i = 0; i < 12; i++) {
    const topModelEntry = Array.from(monthModelAgg[i].entries()).sort(
      (a, b) => b[1] - a[1],
    )[0];
    const topClientEntry = Array.from(monthClientAgg[i].entries()).sort(
      (a, b) => b[1] - a[1],
    )[0];
    months[i].topModel = topModelEntry?.[0] ?? null;
    months[i].topClient = topClientEntry?.[0] ?? null;
    if (months[i].tokens > peakMonthTokens) {
      peakMonthTokens = months[i].tokens;
      peakMonth = i + 1;
    }
  }

  // Busiest day
  const busiestDay: WrappedBusiestDay | null = busiestDayAcc
    ? {
        date: busiestDayAcc.date,
        tokens: busiestDayAcc.tokens,
        cost: busiestDayAcc.cost,
        messages: busiestDayAcc.messages,
        topModel:
          Array.from(busiestDayAcc.models.entries()).sort((a, b) => b[1] - a[1])[0]?.[0] ??
          null,
        topClient:
          Array.from(busiestDayAcc.clients.entries()).sort((a, b) => b[1] - a[1])[0]?.[0] ??
          null,
      }
    : null;

  // Longest streak
  const longestStreak = computeLongestStreak(sortedDates);

  // Weekday & weekend share
  const weekendTokens = weekdayTotals[0] + weekdayTotals[6];
  const weekendShare = totalTokens > 0 ? (weekendTokens / totalTokens) * 100 : 0;
  let busiestWeekday: number | null = null;
  if (totalTokens > 0) {
    let bestWd = 0;
    for (let i = 1; i < 7; i++) {
      if (weekdayTotals[i] > weekdayTotals[bestWd]) bestWd = i;
    }
    busiestWeekday = bestWd;
  }

  // Clients & models sorted by tokens desc
  const totalClientTokens = Array.from(clientAgg.values()).reduce((s, c) => s + c.tokens, 0);
  const clients: WrappedClientStat[] = Array.from(clientAgg.entries())
    .filter(([, c]) => c.tokens > 0)
    .map(([client, c]) => ({
      client,
      tokens: c.tokens,
      cost: c.cost,
      messages: c.messages,
      activeDays: c.days.size,
      share: totalClientTokens > 0 ? (c.tokens / totalClientTokens) * 100 : 0,
    }))
    .sort((a, b) => b.tokens - a.tokens || b.cost - a.cost);

  const totalModelTokens = Array.from(modelAgg.values()).reduce((s, m) => s + m.tokens, 0);
  const models: WrappedModelStat[] = Array.from(modelAgg.entries())
    .filter(([, m]) => m.tokens > 0)
    .map(([model, m]) => ({
      model,
      tokens: m.tokens,
      cost: m.cost,
      cacheRead: m.cacheRead,
      messages: m.messages,
      share: totalModelTokens > 0 ? (m.tokens / totalModelTokens) * 100 : 0,
    }))
    .sort((a, b) => b.tokens - a.tokens || b.cost - a.cost);

  // Quarterly evolution (Q1..Q4)
  const quarters: WrappedQuarterEvolution[] = quarterAgg.map((q, idx) => {
    const qModelTotal = Array.from(q.models.values()).reduce((s, v) => s + v, 0);
    const qClientTotal = Array.from(q.clients.values()).reduce((s, v) => s + v, 0);
    const topM = Array.from(q.models.entries()).sort((a, b) => b[1] - a[1])[0];
    const topC = Array.from(q.clients.entries()).sort((a, b) => b[1] - a[1])[0];
    return {
      quarter: (idx + 1) as 1 | 2 | 3 | 4,
      tokens: q.tokens,
      cost: q.cost,
      activeDays: q.days.size,
      topModel: topM
        ? {
            model: topM[0],
            tokens: topM[1],
            share: qModelTotal > 0 ? (topM[1] / qModelTotal) * 100 : 0,
          }
        : null,
      topClient: topC
        ? {
            client: topC[0],
            tokens: topC[1],
            share: qClientTotal > 0 ? (topC[1] / qClientTotal) * 100 : 0,
          }
        : null,
      distinctModels: q.models.size,
      distinctClients: q.clients.size,
    };
  });

  // Model shift across active quarters
  const activeQuarterModels = quarters.filter((q) => q.topModel !== null);
  let quarterModelSwitches = 0;
  for (let i = 1; i < activeQuarterModels.length; i++) {
    if (
      activeQuarterModels[i].topModel?.model !==
      activeQuarterModels[i - 1].topModel?.model
    ) {
      quarterModelSwitches += 1;
    }
  }
  const firstQ = activeQuarterModels[0];
  const lastQ = activeQuarterModels[activeQuarterModels.length - 1];
  const modelShift =
    firstQ?.topModel &&
    lastQ?.topModel &&
    firstQ.quarter !== lastQ.quarter &&
    firstQ.topModel.model !== lastQ.topModel.model
      ? {
          fromQuarter: firstQ.quarter,
          fromModel: firstQ.topModel.model,
          toQuarter: lastQ.quarter,
          toModel: lastQ.topModel.model,
        }
      : null;

  // Cache stats & estimated savings
  const promptTotal = inputTokens + cacheReadTokens + cacheWriteTokens;
  const cacheHitRate = promptTotal > 0 ? (cacheReadTokens / promptTotal) * 100 : 0;

  let estimatedSavingsUsd = 0;
  let accountedCacheRead = 0;
  for (const m of models) {
    if (m.cacheRead > 0) {
      estimatedSavingsUsd += (m.cacheRead / 1_000_000) * estimateModelCacheSavingsPerMillion(m.model);
      accountedCacheRead += m.cacheRead;
    }
  }
  // Account for any cacheRead that wasn't broken down per model
  const residualCacheRead = Math.max(0, cacheReadTokens - accountedCacheRead);
  if (residualCacheRead > 0) {
    estimatedSavingsUsd += (residualCacheRead / 1_000_000) * 1.0;
  }

  const cache: WrappedCacheStats = {
    cacheReadTokens,
    cacheWriteTokens,
    cacheHitRate,
    estimatedSavingsUsd: Math.round(estimatedSavingsUsd * 100) / 100,
  };

  // Global 2026 standing
  const resolvedStanding =
    standing && standing.rank > 0 && standing.totalUsers > 0 && !user.isPrivate
      ? {
          rank: standing.rank,
          totalUsers: standing.totalUsers,
          topPercent: Math.max(
            1,
            Math.min(100, Math.ceil((standing.rank / standing.totalUsers) * 100)),
          ),
        }
      : null;

  const nonCacheTokens = inputTokens + outputTokens + reasoningTokens;
  const persona = classifyPersona({
    totalTokens,
    activeDays: activeDaysList.length,
    longestStreakDays: longestStreak?.days ?? 0,
    distinctClients: clients.length,
    topClientShare: clients[0]?.share ?? 0,
    distinctModels: models.length,
    quarterModelSwitches,
    cacheHitRate,
    cacheReadTokens,
    reasoningTokens,
    nonCacheTokens,
    weekendShare,
    topPercent: resolvedStanding?.topPercent ?? null,
  });

  return {
    year,
    refresh,
    user,
    standing: resolvedStanding,
    totals: {
      totalTokens,
      totalCost: Math.round(totalCost * 10000) / 10000,
      inputTokens,
      outputTokens,
      cacheReadTokens,
      cacheWriteTokens,
      reasoningTokens,
      totalMessages,
      activeDays: activeDaysList.length,
      activeTimeMs,
      distinctClients: clients.length,
      distinctModels: models.length,
    },
    firstActiveDate,
    lastActiveDate,
    months,
    peakMonth,
    quarters,
    modelShift,
    busiestDay,
    longestStreak,
    cache,
    busiestWeekday,
    weekendShare,
    clients,
    models,
    persona,
  };
}
