import type {
  WrappedAverages,
  WrappedBusiestDay,
  WrappedBusiestWeek,
  WrappedCacheStats,
  WrappedCalendarDay,
  WrappedClientStat,
  WrappedEcosystem,
  WrappedModelStat,
  WrappedMonthBucket,
  WrappedPersona,
  WrappedPersonaId,
  WrappedProviderId,
  WrappedProviderStat,
  WrappedQuarterEvolution,
  WrappedRefreshState,
  WrappedReport,
  WrappedScaleMetrics,
  WrappedStreak,
  WrappedTokenMilestone,
  WrappedWeekdayBucket,
} from "./types";

export const WRAPPED_YEAR = 2026;

const LEGACY_CLIENT_ALIASES: Record<string, string> = { kilocode: "kilo" };

const TOKEN_MILESTONE_THRESHOLDS = [
  10_000_000,
  100_000_000,
  500_000_000,
  1_000_000_000,
  5_000_000_000,
  10_000_000_000,
  50_000_000_000,
  100_000_000_000,
] as const;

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
  ecosystem?: WrappedEcosystem;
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

function addDaysUtc(isoDate: string, delta: number): string {
  const [y, m, d] = isoDate.split("-").map(Number);
  return toUtcDateString(new Date(Date.UTC(y, m - 1, d + delta)));
}

/**
 * Determine whether `year` is still live (on or before Dec 31 UTC) and when
 * the next daily automatic refresh occurs.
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
 * Infer a top-level AI model provider family from a canonical model name for
 * the 2026 Provider Breakdown visualization.
 */
export function inferWrappedProvider(model: string): WrappedProviderId {
  const m = model.toLowerCase();
  if (m.includes("claude") || m.includes("anthropic") || /^(opus|sonnet|haiku)\b/.test(m)) {
    return "anthropic";
  }
  if (
    m.includes("gpt") ||
    m.includes("codex") ||
    m.includes("openai") ||
    /(^|[/:_-])o[134]($|[/:._-])/.test(m)
  ) {
    return "openai";
  }
  if (m.includes("gemini") || m.includes("gemma") || m.includes("google")) {
    return "google";
  }
  if (m.includes("deepseek")) {
    return "deepseek";
  }
  if (m.includes("grok") || m.includes("xai") || m.includes("x-ai")) {
    return "xai";
  }
  if (m.includes("kimi") || m.includes("moonshot")) {
    return "moonshot";
  }
  if (m.includes("glm") || m.includes("zhipu") || m.includes("zai")) {
    return "zhipu";
  }
  if (m.includes("minimax") || m.includes("abab")) {
    return "minimax";
  }
  if (m.includes("qwen") || m.includes("qwq")) {
    return "qwen";
  }
  if (m.includes("mistral") || m.includes("codestral") || m.includes("devstral") || m.includes("mixtral")) {
    return "mistral";
  }
  return "other";
}

/**
 * Conservative estimate of USD saved per 1M cache-read tokens for a model.
 */
export function estimateModelCacheSavingsPerMillion(model: string): number {
  const m = model.toLowerCase();

  // Anthropic Claude family (90% cache-read discount)
  if (m.includes("opus")) return 13.5;
  if (m.includes("sonnet")) return 2.7;
  if (m.includes("haiku")) return 0.72;

  // OpenAI GPT / o-series / Codex (50%–75% cache-read discount)
  if (m.includes("gpt-5") || m.includes("gpt-6") || m.includes("codex")) return 1.125;
  if (m.includes("gpt-4.1") || m.includes("gpt-4o")) return 1.25;
  if (m.includes("o3") || m.includes("o1") || m.includes("o4")) return 1.0;

  // Google Gemini (75% cache-read discount)
  if (m.includes("gemini") && m.includes("pro")) return 0.94;
  if (m.includes("gemini") && m.includes("flash")) return 0.11;

  // DeepSeek / Qwen / Kimi / GLM / MiniMax
  if (
    m.includes("deepseek") ||
    m.includes("qwen") ||
    m.includes("kimi") ||
    m.includes("glm") ||
    m.includes("minimax")
  ) {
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

/** Return the Monday (YYYY-MM-DD) of the ISO week containing `date`. */
function isoWeekStartUtc(date: string): string {
  const wd = weekdayUtc(date);
  const offsetFromMonday = wd === 0 ? 6 : wd - 1;
  return addDaysUtc(date, -offsetFromMonday);
}

function topMapKey(map: Map<string, number>): string | null {
  let bestKey: string | null = null;
  let bestVal = 0;
  for (const [k, v] of map) {
    if (v > bestVal) {
      bestVal = v;
      bestKey = k;
    }
  }
  return bestKey;
}

function toBusiestDay(day: DayAccumulator): WrappedBusiestDay {
  return {
    date: day.date,
    tokens: day.tokens,
    cost: Math.round(day.cost * 10000) / 10000,
    messages: day.messages,
    topModel: topMapKey(day.models),
    topClient: topMapKey(day.clients),
  };
}

function computeStreaks(sortedActiveDates: readonly string[]): {
  longest: WrappedStreak | null;
  streaksOverWeek: number;
} {
  if (sortedActiveDates.length === 0) {
    return { longest: null, streaksOverWeek: 0 };
  }

  let bestDays = 1;
  let bestStart = sortedActiveDates[0];
  let bestEnd = sortedActiveDates[0];

  let curDays = 1;
  let curStart = sortedActiveDates[0];
  let streaksOverWeek = 0;

  for (let i = 1; i < sortedActiveDates.length; i++) {
    const gap = daysBetweenUtc(sortedActiveDates[i - 1], sortedActiveDates[i]);
    if (gap === 1) {
      curDays += 1;
    } else {
      if (curDays >= 7) streaksOverWeek += 1;
      curDays = 1;
      curStart = sortedActiveDates[i];
    }

    if (curDays >= bestDays) {
      bestDays = curDays;
      bestStart = curStart;
      bestEnd = sortedActiveDates[i];
    }
  }
  if (curDays >= 7) streaksOverWeek += 1;

  return {
    longest: { days: bestDays, startDate: bestStart, endDate: bestEnd },
    streaksOverWeek,
  };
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
 * scaled to the peak month for compact OG URLs.
 */
export function encodeWrappedMonths(
  months: readonly Pick<WrappedMonthBucket, "tokens">[],
): string {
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
  ecosystem = { machineCount: 0, cloudSessionCount: 0, mcpServers: [] },
  rows,
}: ComputeWrappedInput): WrappedReport {
  const refresh = getWrappedRefreshState(year, now);
  const yearStart = `${year}-01-01`;
  const yearEnd = `${year}-12-31`;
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
  const firstDayAcc = activeDaysList[0] ?? null;
  const firstDay = firstDayAcc
    ? {
        date: firstDayAcc.date,
        topModel: topMapKey(firstDayAcc.models),
        topClient: topMapKey(firstDayAcc.clients),
      }
    : null;

  // Monthly, weekday, weekly, milestone, and active-time accumulations
  const months: WrappedMonthBucket[] = Array.from({ length: 12 }, (_, idx) => ({
    month: idx + 1,
    tokens: 0,
    cost: 0,
    activeDays: 0,
    messages: 0,
    topModel: null,
    topClient: null,
  }));

  const weekdayBuckets = Array.from({ length: 7 }, (_, weekday) => ({
    weekday,
    tokens: 0,
    cost: 0,
    activeDays: 0,
  }));

  const weekAgg = new Map<
    string,
    { startDate: string; endDate: string; tokens: number; cost: number; activeDays: number }
  >();

  let trackedActiveTimeDays = 0;
  let longestActiveDay: { date: string; activeTimeMs: number } | null = null;

  // Token milestones crossed chronologically
  const milestones: WrappedTokenMilestone[] = [];
  let cumulativeTokens = 0;
  let nextMilestoneIdx = 0;

  for (const day of activeDaysList) {
    const monthIndex = Number(day.date.slice(5, 7)) - 1;
    if (monthIndex >= 0 && monthIndex < 12) {
      months[monthIndex].tokens += day.tokens;
      months[monthIndex].cost += day.cost;
      months[monthIndex].activeDays += 1;
      months[monthIndex].messages += day.messages;
    }

    const wd = weekdayUtc(day.date);
    weekdayBuckets[wd].tokens += day.tokens;
    weekdayBuckets[wd].cost += day.cost;
    weekdayBuckets[wd].activeDays += 1;

    const weekStartRaw = isoWeekStartUtc(day.date);
    const weekStart = weekStartRaw < yearStart ? yearStart : weekStartRaw;
    const weekEndRaw = addDaysUtc(weekStartRaw, 6);
    const weekEnd = weekEndRaw > yearEnd ? yearEnd : weekEndRaw;
    const weekEntry = weekAgg.get(weekStartRaw) ?? {
      startDate: weekStart,
      endDate: weekEnd,
      tokens: 0,
      cost: 0,
      activeDays: 0,
    };
    weekEntry.tokens += day.tokens;
    weekEntry.cost += day.cost;
    weekEntry.activeDays += 1;
    weekAgg.set(weekStartRaw, weekEntry);

    if (day.activeTimeMs > 0) {
      trackedActiveTimeDays += 1;
      if (!longestActiveDay || day.activeTimeMs > longestActiveDay.activeTimeMs) {
        longestActiveDay = { date: day.date, activeTimeMs: day.activeTimeMs };
      }
    }

    cumulativeTokens += day.tokens;
    while (
      nextMilestoneIdx < TOKEN_MILESTONE_THRESHOLDS.length &&
      cumulativeTokens >= TOKEN_MILESTONE_THRESHOLDS[nextMilestoneIdx]
    ) {
      milestones.push({
        threshold: TOKEN_MILESTONE_THRESHOLDS[nextMilestoneIdx],
        date: day.date,
        cumulativeTokens,
      });
      nextMilestoneIdx += 1;
    }
  }

  // Quartile levels for 2026 calendar heatmap
  const sortedDayTokens = activeDaysList.map((d) => d.tokens).sort((a, b) => a - b);
  const quartile = (p: number) =>
    sortedDayTokens[Math.min(sortedDayTokens.length - 1, Math.floor(p * sortedDayTokens.length))] ?? 0;
  const [q1, q2, q3] = [quartile(0.25), quartile(0.5), quartile(0.75)];
  const dailyCalendar: WrappedCalendarDay[] = activeDaysList.map((day) => {
    const level: 1 | 2 | 3 | 4 =
      day.tokens <= q1 ? 1 : day.tokens <= q2 ? 2 : day.tokens <= q3 ? 3 : 4;
    return {
      date: day.date,
      tokens: day.tokens,
      cost: Math.round(day.cost * 10000) / 10000,
      messages: day.messages,
      topModel: topMapKey(day.models),
      level,
    };
  });

  // Peak month + monthly top model/client
  let peakMonth: number | null = null;
  let peakMonthTokens = 0;
  for (let i = 0; i < 12; i++) {
    months[i].topModel = topMapKey(monthModelAgg[i]);
    months[i].topClient = topMapKey(monthClientAgg[i]);
    if (months[i].tokens > peakMonthTokens) {
      peakMonthTokens = months[i].tokens;
      peakMonth = i + 1;
    }
  }

  // Top 5 busiest days & #1 busiest day
  const topDays: WrappedBusiestDay[] = [...activeDaysList]
    .sort((a, b) => b.tokens - a.tokens || b.cost - a.cost)
    .slice(0, 5)
    .map(toBusiestDay);
  const busiestDay = topDays[0] ?? null;

  // Busiest week
  const busiestWeekRaw = Array.from(weekAgg.values()).sort(
    (a, b) => b.tokens - a.tokens || b.cost - a.cost,
  )[0];
  const busiestWeek: WrappedBusiestWeek | null = busiestWeekRaw
    ? {
        ...busiestWeekRaw,
        cost: Math.round(busiestWeekRaw.cost * 10000) / 10000,
      }
    : null;

  // Streaks
  const { longest: longestStreak, streaksOverWeek } = computeStreaks(sortedDates);

  // Weekday breakdown & weekend share
  const weekdays: WrappedWeekdayBucket[] = weekdayBuckets.map((b) => ({
    ...b,
    cost: Math.round(b.cost * 10000) / 10000,
    share: totalTokens > 0 ? (b.tokens / totalTokens) * 100 : 0,
  }));
  const weekendTokens = weekdayBuckets[0].tokens + weekdayBuckets[6].tokens;
  const weekendShare = totalTokens > 0 ? (weekendTokens / totalTokens) * 100 : 0;
  let busiestWeekday: number | null = null;
  if (totalTokens > 0) {
    let bestWd = 0;
    for (let i = 1; i < 7; i++) {
      if (weekdayBuckets[i].tokens > weekdayBuckets[bestWd].tokens) bestWd = i;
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

  // Provider breakdown inferred from models
  const providerAgg = new Map<WrappedProviderId, { tokens: number; cost: number }>();
  for (const m of models) {
    const provider = inferWrappedProvider(m.model);
    const entry = providerAgg.get(provider) ?? { tokens: 0, cost: 0 };
    entry.tokens += m.tokens;
    entry.cost += m.cost;
    providerAgg.set(provider, entry);
  }
  const providers: WrappedProviderStat[] = Array.from(providerAgg.entries())
    .filter(([, p]) => p.tokens > 0)
    .map(([provider, p]) => ({
      provider,
      tokens: p.tokens,
      cost: Math.round(p.cost * 10000) / 10000,
      share: totalModelTokens > 0 ? (p.tokens / totalModelTokens) * 100 : 0,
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
  const reuseMultiplier =
    inputTokens > 0 ? Math.round((cacheReadTokens / inputTokens) * 10) / 10 : 0;

  let estimatedSavingsUsd = 0;
  let accountedCacheRead = 0;
  for (const m of models) {
    if (m.cacheRead > 0) {
      estimatedSavingsUsd +=
        (m.cacheRead / 1_000_000) * estimateModelCacheSavingsPerMillion(m.model);
      accountedCacheRead += m.cacheRead;
    }
  }
  const residualCacheRead = Math.max(0, cacheReadTokens - accountedCacheRead);
  if (residualCacheRead > 0) {
    estimatedSavingsUsd += (residualCacheRead / 1_000_000) * 1.0;
  }

  const cache: WrappedCacheStats = {
    cacheReadTokens,
    cacheWriteTokens,
    cacheHitRate,
    estimatedSavingsUsd: Math.round(estimatedSavingsUsd * 100) / 100,
    reuseMultiplier,
  };

  // Averages & Scale equivalences
  const activeDaysCount = activeDaysList.length;
  const averages: WrappedAverages = {
    tokensPerActiveDay: activeDaysCount > 0 ? Math.round(totalTokens / activeDaysCount) : 0,
    costPerActiveDay:
      activeDaysCount > 0 ? Math.round((totalCost / activeDaysCount) * 100) / 100 : 0,
    tokensPerMessage: totalMessages > 0 ? Math.round(totalTokens / totalMessages) : 0,
    activeTimePerTrackedDayMs:
      trackedActiveTimeDays > 0 ? Math.round(activeTimeMs / trackedActiveTimeDays) : 0,
  };

  const generatedTokens = outputTokens + reasoningTokens;
  const estimatedOutputWords = Math.round(generatedTokens * 0.75);
  const equivalentNovels = Math.round((estimatedOutputWords / 80_000) * 10) / 10;
  const equivalentBooksRead =
    Math.round(((promptTotal * 0.75) / 100_000) * 10) / 10;

  const scale: WrappedScaleMetrics = {
    estimatedOutputWords,
    equivalentNovels,
    equivalentBooksRead,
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
    activeDays: activeDaysCount,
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
      activeDays: activeDaysCount,
      activeTimeMs,
      trackedActiveTimeDays,
      distinctClients: clients.length,
      distinctModels: models.length,
    },
    firstActiveDate,
    lastActiveDate,
    firstDay,
    months,
    peakMonth,
    weekdays,
    dailyCalendar,
    quarters,
    modelShift,
    busiestDay,
    topDays,
    busiestWeek,
    longestActiveDay,
    milestones,
    longestStreak,
    streaksOverWeek,
    cache,
    averages,
    scale,
    ecosystem,
    busiestWeekday,
    weekendShare,
    clients,
    models,
    providers,
    persona,
  };
}
