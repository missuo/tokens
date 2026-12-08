export type WrappedPersonaId =
  | "multiAgentOrchestrator"
  | "cacheArchitect"
  | "marathonBuilder"
  | "heavyweightShipper"
  | "modelExplorer"
  | "deepReasoner"
  | "weekendWarrior"
  | "focusedCraftsman";

export type WrappedProviderId =
  | "anthropic"
  | "openai"
  | "google"
  | "deepseek"
  | "xai"
  | "moonshot"
  | "zhipu"
  | "minimax"
  | "qwen"
  | "mistral"
  | "other";

export interface WrappedRefreshState {
  year: number;
  /** UTC calendar date (YYYY-MM-DD) this snapshot covers up to. */
  asOfDate: string;
  /** True while the calendar year is still underway (on or before Dec 31). */
  isLive: boolean;
  /** Cache key discriminator: YYYY-MM-DD while live, "final" once closed. */
  cacheBucket: string;
  /** ISO timestamp of the next daily UTC refresh, or null once finalized. */
  nextRefreshAt: string | null;
  /** Seconds remaining until the next UTC midnight refresh (clamped 60..86400). */
  secondsUntilNextRefresh: number;
  /** Calendar days elapsed in `year` as of `asOfDate` (1..365/366). */
  daysElapsedInYear: number;
  /** Total calendar days in `year` (365 or 366). */
  totalDaysInYear: number;
}

export interface WrappedMonthBucket {
  /** 1..12 */
  month: number;
  tokens: number;
  cost: number;
  activeDays: number;
  messages: number;
  topModel: string | null;
  topClient: string | null;
}

export interface WrappedWeekdayBucket {
  /** 0 = Sunday .. 6 = Saturday */
  weekday: number;
  tokens: number;
  cost: number;
  activeDays: number;
  share: number;
}

export interface WrappedCalendarDay {
  date: string;
  tokens: number;
  cost: number;
  messages: number;
  topModel: string | null;
  /** Quartile-based intensity level (1..4) for active days. */
  level: 1 | 2 | 3 | 4;
}

export interface WrappedQuarterEvolution {
  /** 1..4 */
  quarter: 1 | 2 | 3 | 4;
  tokens: number;
  cost: number;
  activeDays: number;
  topModel: {
    model: string;
    tokens: number;
    share: number;
  } | null;
  topClient: {
    client: string;
    tokens: number;
    share: number;
  } | null;
  distinctModels: number;
  distinctClients: number;
}

export interface WrappedClientStat {
  client: string;
  tokens: number;
  cost: number;
  messages: number;
  activeDays: number;
  share: number;
}

export interface WrappedModelStat {
  model: string;
  tokens: number;
  cost: number;
  cacheRead: number;
  messages: number;
  share: number;
}

export interface WrappedProviderStat {
  provider: WrappedProviderId;
  tokens: number;
  cost: number;
  share: number;
}

export interface WrappedBusiestDay {
  date: string;
  tokens: number;
  cost: number;
  messages: number;
  topModel: string | null;
  topClient: string | null;
}

export interface WrappedBusiestWeek {
  /** Monday of that ISO week (clamped to year start). */
  startDate: string;
  /** Sunday of that ISO week (clamped to year end). */
  endDate: string;
  tokens: number;
  cost: number;
  activeDays: number;
}

export interface WrappedTokenMilestone {
  /** Exact threshold crossed (e.g. 10_000_000, 100_000_000, 1_000_000_000). */
  threshold: number;
  date: string;
  cumulativeTokens: number;
}

export interface WrappedStreak {
  days: number;
  startDate: string;
  endDate: string;
}

export interface WrappedCacheStats {
  cacheReadTokens: number;
  cacheWriteTokens: number;
  /** Share of prompt tokens served from cache (0..100). */
  cacheHitRate: number;
  /** Conservative estimate of USD saved via prompt caching. */
  estimatedSavingsUsd: number;
  /** Ratio of cache-read tokens to uncached input tokens. */
  reuseMultiplier: number;
}

export interface WrappedAverages {
  tokensPerActiveDay: number;
  costPerActiveDay: number;
  tokensPerMessage: number;
  activeTimePerTrackedDayMs: number;
}

export interface WrappedScaleMetrics {
  /** Estimated output words (~0.75 words per output+reasoning token). */
  estimatedOutputWords: number;
  /** Equivalent 80,000-word novels generated. */
  equivalentNovels: number;
  /** Equivalent 100,000-word books processed across input + cache context. */
  equivalentBooksRead: number;
}

export interface WrappedEcosystem {
  machineCount: number;
  cloudSessionCount: number;
  mcpServers: string[];
}

export interface WrappedPersona {
  id: WrappedPersonaId;
  /** Additional traits the user also qualified for (up to 2). */
  secondaryIds: WrappedPersonaId[];
}

export interface WrappedReport {
  year: number;
  refresh: WrappedRefreshState;
  user: {
    id: string;
    username: string;
    displayName: string | null;
    avatarUrl: string | null;
    createdAt: string;
    verified: boolean;
    isPrivate: boolean;
  };
  /** Global 2026 standing across public accounts; null for private/unranked users. */
  standing: {
    rank: number;
    totalUsers: number;
    /** Top X% (1..100, e.g. 4 means Top 4%). */
    topPercent: number;
  } | null;
  totals: {
    totalTokens: number;
    totalCost: number;
    inputTokens: number;
    outputTokens: number;
    cacheReadTokens: number;
    cacheWriteTokens: number;
    reasoningTokens: number;
    totalMessages: number;
    activeDays: number;
    activeTimeMs: number;
    trackedActiveTimeDays: number;
    distinctClients: number;
    distinctModels: number;
  };
  firstActiveDate: string | null;
  lastActiveDate: string | null;
  firstDay: {
    date: string;
    topModel: string | null;
    topClient: string | null;
  } | null;
  months: WrappedMonthBucket[];
  peakMonth: number | null;
  weekdays: WrappedWeekdayBucket[];
  dailyCalendar: WrappedCalendarDay[];
  quarters: WrappedQuarterEvolution[];
  modelShift: {
    fromQuarter: 1 | 2 | 3 | 4;
    fromModel: string;
    toQuarter: 1 | 2 | 3 | 4;
    toModel: string;
  } | null;
  busiestDay: WrappedBusiestDay | null;
  topDays: WrappedBusiestDay[];
  busiestWeek: WrappedBusiestWeek | null;
  longestActiveDay: {
    date: string;
    activeTimeMs: number;
  } | null;
  milestones: WrappedTokenMilestone[];
  longestStreak: WrappedStreak | null;
  streaksOverWeek: number;
  cache: WrappedCacheStats;
  averages: WrappedAverages;
  scale: WrappedScaleMetrics;
  ecosystem: WrappedEcosystem;
  /** 0 = Sunday .. 6 = Saturday */
  busiestWeekday: number | null;
  weekendShare: number;
  clients: WrappedClientStat[];
  models: WrappedModelStat[];
  providers: WrappedProviderStat[];
  persona: WrappedPersona;
}

export interface WrappedBannedData {
  banned: true;
  bannedAt: string;
  banReason: string | null;
  user: {
    username: string;
    displayName: string | null;
    avatarUrl: string | null;
    createdAt: string;
  };
}
