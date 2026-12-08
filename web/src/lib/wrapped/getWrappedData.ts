import { NextResponse } from "next/server";
import { canonicalUrl } from "@/lib/canonicalUrl";
import { unstable_cache } from "next/cache";
import { and, desc, eq, gte, lte, sql } from "drizzle-orm";
import { db, dailyBreakdown, submissions, submittedDevices, users } from "@/lib/db";
import { parseCloudDeviceKey } from "@/lib/devices/cloud";
import {
  AmbiguousUsernameError,
  USERNAME_LOOKUP_LIMIT,
  getSingleUsernameMatch,
  normalizeUsernameCacheKey,
  usernameEqualsIgnoreCase,
} from "@/lib/db/usernameLookup";
import { PRIVATE_CACHE_CONTROL, getViewerAccess } from "@/lib/privacy";
import { SOCIAL_VERIFIED_THRESHOLD } from "@/lib/socialVerification";
import {
  WRAPPED_YEAR,
  computeWrappedReport,
  getWrappedRefreshState,
  type RawWrappedDailyRow,
} from "./compute";
import type { WrappedBannedData, WrappedReport } from "./types";

export const SUPPORTED_WRAPPED_YEARS = [WRAPPED_YEAR] as const;

export function parseWrappedYear(raw: string): number | null {
  if (!/^\d{4}$/.test(raw)) return null;
  const year = Number(raw);
  return (SUPPORTED_WRAPPED_YEARS as readonly number[]).includes(year) ? year : null;
}

interface YearRankingsSnapshot {
  totalUsers: number;
  /** Map serialized as array of [userId, rank] so unstable_cache serializes cleanly to JSON. */
  ranks: Array<[string, number]>;
}

/**
 * Compute all public users' 2026 rankings once per UTC day.
 *
 * Caching the year-wide ranking table by `(year, cacheBucket)` avoids running
 * a full `RANK() OVER (...)` window over `daily_breakdown` on every individual
 * wrapped page view while still refreshing automatically once per day before
 * Dec 31.
 */
async function getWrappedYearRankings(
  year: number,
  cacheBucket: string,
): Promise<Map<string, { rank: number; totalUsers: number }>> {
  const load = unstable_cache(
    async (): Promise<YearRankingsSnapshot> => {
      const start = `${year}-01-01`;
      const end = `${year}-12-31`;

      const result = await db.execute<{
        user_id: string;
        rank: number | string;
      }>(sql`
        WITH year_totals AS (
          SELECT
            s.user_id,
            SUM(d.tokens) AS year_tokens
          FROM daily_breakdown d
          JOIN submissions s ON s.id = d.submission_id
          JOIN users u ON u.id = s.user_id
            AND u.banned_at IS NULL
            AND NOT u.is_private
          WHERE d.date >= ${start} AND d.date <= ${end}
          GROUP BY s.user_id
          HAVING SUM(d.tokens) > 0
        )
        SELECT
          user_id,
          RANK() OVER (ORDER BY year_tokens DESC) AS rank
        FROM year_totals
      `);

      const rows = Array.from(result) as Array<{
        user_id: string;
        rank: number | string;
      }>;
      const ranks: Array<[string, number]> = rows.map((row) => [
        row.user_id,
        Number(row.rank),
      ]);
      return { totalUsers: ranks.length, ranks };
    },
    ["wrapped-year-rankings", String(year), cacheBucket],
    {
      revalidate: 86_400,
      tags: ["wrapped-rankings", `wrapped-rankings:${year}`],
    },
  );

  const snapshot = await load();
  const map = new Map<string, { rank: number; totalUsers: number }>();
  for (const [userId, rank] of snapshot.ranks) {
    map.set(userId, { rank, totalUsers: snapshot.totalUsers });
  }
  return map;
}

export function buildWrappedCacheControl(secondsUntilNextRefresh: number): string {
  const sMaxAge = Math.max(60, Math.min(86_400, Math.floor(secondsUntilNextRefresh)));
  return `public, max-age=0, s-maxage=${sMaxAge}, stale-while-revalidate=3600`;
}

export async function getWrappedResponse(
  request: Request,
  username: string,
  year: number,
): Promise<NextResponse> {
  try {
    const refresh = getWrappedRefreshState(year);

    const matchingUsers = await db
      .select({
        id: users.id,
        username: users.username,
        displayName: users.displayName,
        avatarUrl: users.avatarUrl,
        createdAt: users.createdAt,
        socialLinks: users.socialLinks,
        bannedAt: users.bannedAt,
        banReason: users.banReason,
        isPrivate: users.isPrivate,
      })
      .from(users)
      .where(usernameEqualsIgnoreCase(username))
      .limit(USERNAME_LOOKUP_LIMIT);

    const user = getSingleUsernameMatch(matchingUsers, username);
    if (!user) {
      return NextResponse.json({ error: "User not found" }, { status: 404 });
    }

    const access = user.bannedAt
      ? { allowed: true, isOwner: false }
      : await getViewerAccess(request, user);
    if (!access.allowed) {
      return NextResponse.json({ error: "User not found" }, { status: 404 });
    }

    if (username !== user.username) {
      const redirectUrl = canonicalUrl(request, `/api/users/${user.username}/wrapped/${year}`);
      return NextResponse.redirect(redirectUrl, 308);
    }

    if (user.bannedAt) {
      const bannedPayload: WrappedBannedData = {
        banned: true,
        bannedAt: user.bannedAt.toISOString(),
        banReason: user.banReason,
        user: {
          username: user.username,
          displayName: user.displayName,
          avatarUrl: user.avatarUrl,
          createdAt: user.createdAt.toISOString(),
        },
      };
      return NextResponse.json(bannedPayload);
    }

    const start = `${year}-01-01`;
    const end = `${year}-12-31`;

    const [dailyRows, rankings, deviceRows, submissionMeta] = await Promise.all([
      db
        .select({
          date: dailyBreakdown.date,
          tokens: dailyBreakdown.tokens,
          cost: dailyBreakdown.cost,
          inputTokens: dailyBreakdown.inputTokens,
          outputTokens: dailyBreakdown.outputTokens,
          activeTimeMs: dailyBreakdown.activeTimeMs,
          sourceBreakdown: dailyBreakdown.sourceBreakdown,
        })
        .from(dailyBreakdown)
        .innerJoin(submissions, eq(dailyBreakdown.submissionId, submissions.id))
        .where(
          and(
            eq(submissions.userId, user.id),
            gte(dailyBreakdown.date, start),
            lte(dailyBreakdown.date, end),
          ),
        )
        .orderBy(dailyBreakdown.date),

      user.isPrivate
        ? Promise.resolve(new Map<string, { rank: number; totalUsers: number }>())
        : getWrappedYearRankings(year, refresh.cacheBucket),

      db
        .select({ deviceKey: submittedDevices.deviceKey })
        .from(submittedDevices)
        .where(eq(submittedDevices.userId, user.id)),

      db
        .select({ mcpServers: submissions.mcpServers })
        .from(submissions)
        .where(eq(submissions.userId, user.id))
        .orderBy(desc(submissions.updatedAt))
        .limit(1),
    ]);

    let machineCount = 0;
    let cloudSessionCount = 0;
    for (const row of deviceRows) {
      if (parseCloudDeviceKey(row.deviceKey)) {
        cloudSessionCount += 1;
      } else {
        machineCount += 1;
      }
    }
    const mcpServers = Array.isArray(submissionMeta[0]?.mcpServers)
      ? submissionMeta[0].mcpServers.filter((name): name is string => typeof name === "string" && name.trim().length > 0)
      : [];

    const standing = rankings.get(user.id) ?? null;
    const report: WrappedReport = computeWrappedReport({
      year,
      user: {
        id: user.id,
        username: user.username,
        displayName: user.displayName,
        avatarUrl: user.avatarUrl,
        createdAt: user.createdAt.toISOString(),
        verified:
          Array.isArray(user.socialLinks) &&
          user.socialLinks.length >= SOCIAL_VERIFIED_THRESHOLD,
        isPrivate: user.isPrivate,
      },
      standing,
      ecosystem: {
        machineCount,
        cloudSessionCount,
        mcpServers,
      },
      rows: dailyRows as RawWrappedDailyRow[],
    });

    return NextResponse.json(report, {
      headers: {
        "Cache-Control": user.isPrivate
          ? PRIVATE_CACHE_CONTROL
          : buildWrappedCacheControl(refresh.secondsUntilNextRefresh),
      },
    });
  } catch (error) {
    if (error instanceof AmbiguousUsernameError) {
      return NextResponse.json({ error: "Username is ambiguous" }, { status: 409 });
    }
    console.error("Wrapped error:", error);
    return NextResponse.json({ error: "Failed to build wrapped report" }, { status: 500 });
  }
}

export type PublicWrappedPageResult =
  | { kind: "data"; data: WrappedReport | WrappedBannedData }
  | { kind: "redirect"; location: string }
  | { kind: "error"; status: number };

/**
 * Load a user's public Wrapped report for server-rendered pages.
 *
 * Keyed by `refresh.cacheBucket` (the UTC date while 2026 is still underway,
 * then `"final"` once Dec 31 passes) so every public report refreshes
 * automatically once per day before the end of the year without per-request
 * DB load. Throws on 5xx inside `unstable_cache` so transient outages are
 * never cached.
 */
export async function loadPublicWrappedForPage(
  username: string,
  year: number = WRAPPED_YEAR,
): Promise<PublicWrappedPageResult> {
  const refresh = getWrappedRefreshState(year);
  const usernameKey = normalizeUsernameCacheKey(username);

  const load = unstable_cache(
    async (): Promise<PublicWrappedPageResult> => {
      const response = await getWrappedResponse(
        new Request(
          `http://tokens.internal/api/users/${encodeURIComponent(username)}/wrapped/${year}`,
        ),
        username,
        year,
      );

      if (response.status === 308) {
        return {
          kind: "redirect",
          location: response.headers.get("location") ?? "",
        };
      }

      if (!response.ok && response.status >= 500) {
        throw new Error(
          `Wrapped lookup for ${username} (${year}) failed with ${response.status}`,
        );
      }

      if (!response.ok) {
        return { kind: "error", status: response.status };
      }

      return {
        kind: "data",
        data: (await response.json()) as WrappedReport | WrappedBannedData,
      };
    },
    ["public-wrapped-page", usernameKey, String(year), refresh.cacheBucket],
    {
      revalidate: 86_400,
      // Deliberately omit `user:<key>` (which `submit` busts on every CLI push)
      // so the 2026 report refreshes once per UTC day instead of on every sync.
      // Privacy toggles and account/data deletion still bust `wrapped:<key>`.
      tags: [`wrapped:${usernameKey}`],
    },
  );

  return load();
}
