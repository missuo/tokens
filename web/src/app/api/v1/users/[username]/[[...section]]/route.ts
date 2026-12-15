import { and } from "drizzle-orm";
import { db, users } from "@/lib/db";
import { usernameEqualsIgnoreCase } from "@/lib/db/usernameLookup";
import { publicUserCondition } from "@/lib/privacy";
import { loadPublicProfileForPage } from "@/lib/publicProfileData";
import type { ProfileData } from "@/app/u/[username]/ProfilePageClient";

const headers = {
  "Access-Control-Allow-Origin": "*",
  "Cache-Control": "no-store",
};

export function OPTIONS() {
  return new Response(null, {
    status: 204,
    headers: { ...headers, "Access-Control-Allow-Methods": "GET, HEAD, OPTIONS" },
  });
}

// Best-effort per-instance limit. Bound both the lifetime and size of the map.
const counts = new Map<string, number>();
let minute = 0;
function limited(request: Request) {
  const now = Math.floor(Date.now() / 60000);
  if (now !== minute) {
    counts.clear();
    minute = now;
  }
  const ip = request.headers.get("cf-connecting-ip") ||
    request.headers.get("x-forwarded-for")?.split(",").at(-1)?.trim() || "local";
  const count = counts.get(ip) ?? 0;
  if (count >= 60 || (!count && counts.size >= 10000)) return true;
  counts.set(ip, count + 1);
  return false;
}

type Params = { username: string; section?: string[] };

export async function GET(request: Request, { params }: { params: Promise<Params> }) {
  if (limited(request)) {
    return Response.json({ error: "Too many requests" }, {
      status: 429, headers: { ...headers, "Retry-After": "60" },
    });
  }
  const { username, section = [] } = await params;
  const part = section.join("/");
  const missing = () => Response.json({ error: "Not found" }, { status: 404, headers });
  if (!["", "stats", "daily", "models"].includes(part) || !/^[a-z\d-]{1,39}$/i.test(username)) {
    return missing();
  }
  const period = new URL(request.url).searchParams.get("period") ?? "all";
  if (period !== "all" && period !== "week" && period !== "month") {
    return Response.json({ error: "Use period=all, week or month" }, { status: 400, headers });
  }

  try {
    // Check visibility live even on a cache hit. Never pass cookies, read
    // tokens or caller-supplied query parameters to the anonymous loader.
    const [account] = await db.select({ id: users.id, username: users.username })
      .from(users).where(and(usernameEqualsIgnoreCase(username), publicUserCondition())).limit(1);
    if (!account) return missing();
    const result = await loadPublicProfileForPage(account.username, period, "period");
    if (result.kind !== "data") return missing();
    const profile = result.data as ProfileData;
    if (profile.user.id !== account.id || !profile.stats) return missing();
    const { displayName, avatarUrl } = profile.user;
    const common = { username: account.username, period, dateRange: profile.dateRange, updatedAt: profile.updatedAt };
    const { totalTokens, totalCost, inputTokens, outputTokens, cacheReadTokens, cacheWriteTokens, reasoningTokens, activeDays } = profile.stats;
    const stats = { totalTokens, totalCost, inputTokens, outputTokens, cacheReadTokens, cacheWriteTokens, reasoningTokens, activeDays };
    if (part === "daily") {
      const daily = profile.contributions.map(({ date, totals, tokenBreakdown }) => ({
        date, tokens: totals.tokens, cost: totals.cost, tokenBreakdown,
      }));
      return Response.json({ ...common, daily }, { headers });
    }
    if (part === "models") {
      const models = profile.modelUsage?.map(({ model, tokens, cost }) => ({ model, tokens, cost })) ?? [];
      return Response.json({ ...common, models }, { headers });
    }
    return Response.json(part === "stats" ? { ...common, stats } : { ...common, displayName, avatarUrl, stats }, { headers });
  } catch (error) {
    console.error("Public usage lookup failed", error);
    return Response.json({ error: "Usage unavailable" }, { status: 503, headers });
  }
}
