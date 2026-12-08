import { describe, expect, test } from "bun:test";
import {
  computeWrappedReport,
  decodeWrappedMonths,
  encodeWrappedMonths,
  getWrappedRefreshState,
  type RawWrappedDailyRow,
} from "./compute";

const SAMPLE_USER = {
  id: "user-1",
  username: "octocat",
  displayName: "The Octocat",
  avatarUrl: "https://avatars.githubusercontent.com/u/1",
  createdAt: "2026-01-10T00:00:00.000Z",
  verified: true,
  isPrivate: false,
};

describe("getWrappedRefreshState", () => {
  test("marks 2026 as live before Dec 31 and keys cache bucket by UTC date", () => {
    const state = getWrappedRefreshState(2026, new Date("2026-12-08T06:00:00.000Z"));
    expect(state.isLive).toBe(true);
    expect(state.asOfDate).toBe("2026-12-08");
    expect(state.cacheBucket).toBe("2026-12-08");
    expect(state.nextRefreshAt).toBe("2026-12-09T00:00:00.000Z");
    expect(state.secondsUntilNextRefresh).toBe(18 * 3600);
    expect(state.daysElapsedInYear).toBe(342);
    expect(state.totalDaysInYear).toBe(365);
  });

  test("stays live on Dec 31 and rolls to final on Jan 1", () => {
    const dec31 = getWrappedRefreshState(2026, new Date("2026-12-31T23:59:30.000Z"));
    expect(dec31.isLive).toBe(true);
    expect(dec31.cacheBucket).toBe("2026-12-31");
    // Clamped to at least 60s near midnight
    expect(dec31.secondsUntilNextRefresh).toBe(60);
    expect(dec31.daysElapsedInYear).toBe(365);

    const jan1 = getWrappedRefreshState(2026, new Date("2027-01-01T00:00:01.000Z"));
    expect(jan1.isLive).toBe(false);
    expect(jan1.asOfDate).toBe("2026-12-31");
    expect(jan1.cacheBucket).toBe("final");
    expect(jan1.nextRefreshAt).toBeNull();
    expect(jan1.daysElapsedInYear).toBe(365);
  });
});

describe("computeWrappedReport", () => {
  test("merges multi-device rows on the same date, computes streaks, quarterly shift, and cache savings", () => {
    const rows: RawWrappedDailyRow[] = [
      // Outside 2026 — must be ignored
      {
        date: "2025-12-31",
        tokens: 9_999_999,
        cost: 99,
        inputTokens: 1_000_000,
        outputTokens: 100_000,
      },
      // Q1: Two devices on 2026-01-15
      {
        date: "2026-01-15",
        tokens: 5_000_000,
        cost: 12.5,
        inputTokens: 400_000,
        outputTokens: 100_000,
        sourceBreakdown: {
          claude: {
            tokens: 5_000_000,
            cost: 12.5,
            input: 400_000,
            output: 100_000,
            cacheRead: 4_500_000,
            cacheWrite: 0,
            reasoning: 0,
            messages: 40,
            models: {
              "claude-sonnet-4-5": {
                tokens: 5_000_000,
                cost: 12.5,
                input: 400_000,
                output: 100_000,
                cacheRead: 4_500_000,
                cacheWrite: 0,
                reasoning: 0,
                messages: 40,
              },
            },
          },
        },
      },
      {
        date: "2026-01-15",
        tokens: 3_000_000,
        cost: 6.0,
        inputTokens: 200_000,
        outputTokens: 50_000,
        sourceBreakdown: {
          cursor: {
            tokens: 3_000_000,
            cost: 6.0,
            input: 200_000,
            output: 50_000,
            cacheRead: 2_750_000,
            cacheWrite: 0,
            reasoning: 0,
            messages: 20,
            models: {
              "claude-sonnet-4-5": {
                tokens: 3_000_000,
                cost: 6.0,
                input: 200_000,
                output: 50_000,
                cacheRead: 2_750_000,
                cacheWrite: 0,
                reasoning: 0,
                messages: 20,
              },
            },
          },
        },
      },
      // Consecutive 3-day streak in Q4 with a new top model
      {
        date: "2026-11-30",
        tokens: 10_000_000,
        cost: 20,
        inputTokens: 500_000,
        outputTokens: 100_000,
        sourceBreakdown: {
          codex: {
            tokens: 10_000_000,
            cost: 20,
            input: 500_000,
            output: 100_000,
            cacheRead: 9_400_000,
            cacheWrite: 0,
            reasoning: 0,
            messages: 50,
            models: {
              "gpt-5-codex": {
                tokens: 10_000_000,
                cost: 20,
                input: 500_000,
                output: 100_000,
                cacheRead: 9_400_000,
                cacheWrite: 0,
                reasoning: 0,
                messages: 50,
              },
            },
          },
        },
      },
      {
        date: "2026-12-01",
        tokens: 20_000_000,
        cost: 45,
        inputTokens: 1_000_000,
        outputTokens: 200_000,
        sourceBreakdown: {
          claude: {
            tokens: 20_000_000,
            cost: 45,
            input: 1_000_000,
            output: 200_000,
            cacheRead: 18_800_000,
            cacheWrite: 0,
            reasoning: 0,
            messages: 80,
            models: {
              "claude-opus-4-6": {
                tokens: 20_000_000,
                cost: 45,
                input: 1_000_000,
                output: 200_000,
                cacheRead: 18_800_000,
                cacheWrite: 0,
                reasoning: 0,
                messages: 80,
              },
            },
          },
        },
      },
      {
        date: "2026-12-02",
        tokens: 6_000_000,
        cost: 14,
        inputTokens: 300_000,
        outputTokens: 100_000,
        sourceBreakdown: {
          claude: {
            tokens: 6_000_000,
            cost: 14,
            input: 300_000,
            output: 100_000,
            cacheRead: 5_600_000,
            cacheWrite: 0,
            reasoning: 0,
            messages: 30,
            models: {
              "claude-opus-4-6": {
                tokens: 6_000_000,
                cost: 14,
                input: 300_000,
                output: 100_000,
                cacheRead: 5_600_000,
                cacheWrite: 0,
                reasoning: 0,
                messages: 30,
              },
            },
          },
        },
      },
    ];

    const report = computeWrappedReport({
      year: 2026,
      now: new Date("2026-12-08T00:00:00.000Z"),
      user: SAMPLE_USER,
      standing: { rank: 7, totalUsers: 250 },
      rows,
    });

    expect(report.totals.totalTokens).toBe(44_000_000);
    expect(report.totals.totalCost).toBeCloseTo(97.5, 4);
    expect(report.totals.activeDays).toBe(4);
    expect(report.standing).toEqual({ rank: 7, totalUsers: 250, topPercent: 3 });

    // Busiest day is Dec 1 (20M)
    expect(report.busiestDay?.date).toBe("2026-12-01");
    expect(report.busiestDay?.tokens).toBe(20_000_000);
    expect(report.busiestDay?.topModel).toBe("claude-opus-4-6");

    // Streak crosses month boundary Nov 30 -> Dec 2
    expect(report.longestStreak).toEqual({
      days: 3,
      startDate: "2026-11-30",
      endDate: "2026-12-02",
    });

    // Q1 -> Q4 model evolution detected
    expect(report.modelShift).toEqual({
      fromQuarter: 1,
      fromModel: "claude-sonnet-4-5",
      toQuarter: 4,
      toModel: "claude-opus-4-6",
    });

    // High cache read rate qualifies for Cache Architect
    expect(report.cache.cacheHitRate).toBeGreaterThan(90);
    expect(report.cache.estimatedSavingsUsd).toBeGreaterThan(300);
    expect(report.cache.reuseMultiplier).toBeGreaterThan(10);
    expect(report.persona.id).toBe("cacheArchitect");

    // Rich analytics: milestones, top days, busiest week, providers, calendar, averages, scale
    expect(report.firstDay).toEqual({
      date: "2026-01-15",
      topModel: "claude-sonnet-4-5",
      topClient: "claude",
    });
    expect(report.milestones).toEqual([
      { threshold: 10_000_000, date: "2026-11-30", cumulativeTokens: 18_000_000 },
    ]);
    expect(report.topDays.length).toBe(4);
    expect(report.topDays[0].date).toBe("2026-12-01");
    expect(report.busiestWeek?.startDate).toBe("2026-11-30");
    expect(report.busiestWeek?.endDate).toBe("2026-12-06");
    expect(report.busiestWeek?.tokens).toBe(36_000_000);
    expect(report.dailyCalendar.length).toBe(4);
    expect(report.providers[0].provider).toBe("anthropic");
    expect(report.providers[1].provider).toBe("openai");
    expect(report.averages.tokensPerActiveDay).toBe(11_000_000);
    expect(report.scale.estimatedOutputWords).toBeGreaterThan(0);
  });

  test("omits global standing for private accounts and handles empty 2026 activity", () => {
    const report = computeWrappedReport({
      year: 2026,
      now: new Date("2026-12-08T00:00:00.000Z"),
      user: { ...SAMPLE_USER, isPrivate: true },
      standing: { rank: 1, totalUsers: 100 },
      rows: [],
    });

    expect(report.standing).toBeNull();
    expect(report.totals.activeDays).toBe(0);
    expect(report.busiestDay).toBeNull();
    expect(report.longestStreak).toBeNull();
    expect(report.persona.id).toBe("focusedCraftsman");
  });

  test("encodes and decodes 12-month rhythm compactly for OG URLs", () => {
    const encoded = encodeWrappedMonths([
      { tokens: 0 },
      { tokens: 10 },
      { tokens: 50 },
      { tokens: 100 },
      { tokens: 0 },
      { tokens: 0 },
      { tokens: 0 },
      { tokens: 0 },
      { tokens: 0 },
      { tokens: 0 },
      { tokens: 25 },
      { tokens: 75 },
    ]);
    expect(encoded).toBe("015900000027");
    expect(decodeWrappedMonths(encoded)).toEqual([0, 1, 5, 9, 0, 0, 0, 0, 0, 0, 2, 7]);
    expect(decodeWrappedMonths("invalid")).toBeNull();
  });
});
