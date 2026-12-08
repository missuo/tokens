"use client";

import Link from "next/link";
import { ArrowUpRightIcon } from "lucide-react";
import { Avatar, AvatarFallback, AvatarImage } from "@/components/ui/avatar";
import { useLocale, useT } from "@/components/layout/LocaleProvider";
import { localizeHref } from "@/lib/i18n/config";
import { WRAPPED_YEAR, getWrappedRefreshState } from "@/lib/wrapped/compute";
import { cn } from "@/lib/utils";

/** Fixed decorative 12-month bar silhouette (Jan–Dec) representing a year of coding rhythm. */
const BANNER_BARS = [24, 34, 46, 40, 58, 52, 68, 62, 78, 72, 90, 82] as const;
const MONTH_TICKS = ["J", "F", "M", "A", "M", "J", "J", "A", "S", "O", "N", "D"] as const;

function TokensMiniMark() {
  return (
    <svg viewBox="0 0 64 64" width={18} height={18} aria-hidden="true" className="shrink-0">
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

/**
 * Bespoke 2026 annual telemetry graphic woven into the right side of the
 * leaderboard banner: faint coordinate grid, oversized translucent 2026
 * numeral, and 12 stepped bars with a cache-gold beacon on December.
 */
function TelemetryArtwork({ isLive }: { isLive: boolean }) {
  return (
    <div
      aria-hidden="true"
      className="relative hidden w-64 shrink-0 select-none flex-col justify-end overflow-hidden rounded-lg border border-white/[0.08] bg-[#0B1424]/70 px-4 pb-3 pt-4 md:flex lg:w-72"
    >
      {/* Subtle blueprint grid lines */}
      <div
        className="pointer-events-none absolute inset-0 opacity-30"
        style={{
          backgroundImage:
            "linear-gradient(to right, rgba(148,163,184,0.14) 1px, transparent 1px), linear-gradient(to bottom, rgba(148,163,184,0.14) 1px, transparent 1px)",
          backgroundSize: "24px 24px",
        }}
      />

      {/* Architectural 2026 watermark */}
      <span className="pointer-events-none relative z-10 self-end font-mono text-[42px] font-semibold leading-none tracking-[-0.06em] text-white/[0.13]">
        2026
      </span>

      {/* 12-month stepped bar silhouette */}
      <div className="relative z-10 mt-2 flex items-end justify-between gap-1.5">
        {BANNER_BARS.map((height, idx) => {
          const isDec = idx === 11;
          const isPeak = idx === 10;
          return (
            <div key={idx} className="flex flex-1 flex-col items-center gap-1.5">
              <div className="flex h-14 w-full items-end justify-center">
                <div
                  className={cn(
                    "relative w-full max-w-[11px] rounded-[2.5px] transition-transform duration-300 group-hover/banner:scale-y-[1.04] origin-bottom",
                    isDec && isLive
                      ? "bg-gradient-to-t from-[#D49B2A] to-[#F4B740]"
                      : isPeak
                        ? "bg-gradient-to-t from-[#2F6FDB] to-[#7BB2FF]"
                        : "bg-[#60A5FA]/45",
                  )}
                  style={{ height: `${height}%` }}
                >
                  {isDec && isLive && (
                    <span className="absolute -top-2 left-1/2 size-1.5 -translate-x-1/2 rounded-full bg-[#F4B740] shadow-[0_0_8px_#F4B740]" />
                  )}
                </div>
              </div>
              <span
                className={cn(
                  "font-mono text-[9px] leading-none",
                  isDec && isLive ? "text-[#F4B740]" : "text-slate-400/75",
                )}
              >
                {MONTH_TICKS[idx]}
              </span>
            </div>
          );
        })}
      </div>
    </div>
  );
}

export interface LeaderboardWrappedBannerProps {
  me: {
    username: string;
    displayName: string | null;
    avatarUrl: string | null;
  } | null;
  isLive?: boolean;
  className?: string;
}

/**
 * Signature seasonal card banner anchored near the top of the leaderboard.
 *
 * Uses Almanac Navy (#0D1729) with cobalt and cache-gold accents so it stands
 * out deliberately as an annual commemorative edition in both light and dark
 * themes without breaking Tokens' restrained typography.
 */
export function LeaderboardWrappedBanner({
  me,
  isLive: isLiveProp,
  className,
}: LeaderboardWrappedBannerProps) {
  const t = useT();
  const locale = useLocale();
  const isLive = isLiveProp ?? getWrappedRefreshState(WRAPPED_YEAR).isLive;
  const href = me
    ? localizeHref(`/u/${me.username}/wrapped/${WRAPPED_YEAR}`, locale)
    : localizeHref(`/wrapped/${WRAPPED_YEAR}`, locale);

  return (
    <section
      aria-label={t("wrapped.banner.edition")}
      className={cn(
        "group/banner relative overflow-hidden rounded-xl border border-[#24395D] bg-[#0D1729] text-slate-50 shadow-[0_14px_34px_-18px_rgba(13,23,41,0.55)] ring-1 ring-inset ring-white/[0.07]",
        className,
      )}
    >
      {/* Atmospheric cobalt + cache-gold lighting */}
      <div
        aria-hidden="true"
        className="pointer-events-none absolute inset-0"
        style={{
          backgroundImage:
            "radial-gradient(560px circle at 88% 0%, rgba(47, 111, 219, 0.32), transparent 62%), radial-gradient(400px circle at 12% 100%, rgba(244, 183, 64, 0.14), transparent 60%)",
        }}
      />
      {/* Top foil hairline */}
      <div
        aria-hidden="true"
        className="pointer-events-none absolute inset-x-0 top-0 h-px bg-gradient-to-r from-transparent via-[#60A5FA]/50 to-[#F4B740]/55"
      />

      <div className="relative z-10 flex flex-col gap-5 p-5 sm:p-6 md:flex-row md:items-center md:justify-between md:gap-8">
        <div className="flex min-w-0 flex-1 flex-col gap-3">
          {/* Edition row + live daily-refresh indicator */}
          <div className="flex flex-wrap items-center gap-x-3 gap-y-1.5">
            <span className="inline-flex items-center gap-2 text-xs font-medium text-slate-200">
              <TokensMiniMark />
              <span>{t("wrapped.banner.edition")}</span>
            </span>
            <span
              suppressHydrationWarning
              className={cn(
                "inline-flex items-center gap-1.5 rounded-full border px-2.5 py-0.5 font-mono text-[11px] leading-tight",
                isLive
                  ? "border-[#F4B740]/35 bg-[#F4B740]/10 text-[#F7CA65]"
                  : "border-white/15 bg-white/[0.06] text-slate-300",
              )}
            >
              {isLive && (
                <span
                  aria-hidden="true"
                  className="size-1.5 rounded-full bg-[#F4B740]"
                />
              )}
              {isLive ? t("wrapped.banner.liveBadge") : t("wrapped.banner.finalBadge")}
            </span>
          </div>

          <div className="flex flex-col gap-1.5">
            <h2 className="text-xl font-semibold tracking-tight text-white sm:text-[22px]">
              {t("wrapped.banner.title")}
            </h2>
            <p className="max-w-[60ch] text-sm leading-relaxed text-slate-300/90">
              {isLive
                ? t("wrapped.banner.description")
                : t("wrapped.banner.descriptionFinal")}
            </p>
          </div>

          <div className="pt-0.5">
            <Link
              href={href}
              prefetch={false}
              className="inline-flex h-9 items-center gap-2 rounded-lg bg-white px-3.5 text-sm font-medium text-[#0D1729] shadow-xs transition-colors hover:bg-slate-100 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[#60A5FA] focus-visible:ring-offset-2 focus-visible:ring-offset-[#0D1729]"
            >
              {me && (
                <Avatar className="size-5 shrink-0 border border-slate-200">
                  <AvatarImage
                    src={me.avatarUrl || `https://github.com/${me.username}.png`}
                    alt=""
                  />
                  <AvatarFallback className="text-[9px] text-slate-800">
                    {me.username.slice(0, 2).toUpperCase()}
                  </AvatarFallback>
                </Avatar>
              )}
              <span>
                {me ? t("wrapped.banner.ctaSignedIn") : t("wrapped.banner.ctaSignedOut")}
              </span>
              <ArrowUpRightIcon className="size-4 shrink-0 opacity-75" aria-hidden="true" />
            </Link>
          </div>
        </div>

        <TelemetryArtwork isLive={isLive} />
      </div>
    </section>
  );
}

export interface ProfileWrappedBannerProps {
  username: string;
  displayName: string | null;
  isLive?: boolean;
  className?: string;
}

/**
 * Compact commemorative strip mounted on `/u/[username]` so any visitor can
 * open that developer's 2026 Year in Review directly.
 */
export function ProfileWrappedBanner({
  username,
  displayName,
  isLive: isLiveProp,
  className,
}: ProfileWrappedBannerProps) {
  const t = useT();
  const locale = useLocale();
  const isLive = isLiveProp ?? getWrappedRefreshState(WRAPPED_YEAR).isLive;
  const name = displayName?.trim() || `@${username}`;

  return (
    <Link
      href={localizeHref(`/u/${username}/wrapped/${WRAPPED_YEAR}`, locale)}
      prefetch={false}
      className={cn(
        "group relative flex flex-col gap-3 overflow-hidden rounded-xl border border-[#24395D] bg-[#0D1729] px-4 py-3.5 text-slate-50 ring-1 ring-inset ring-white/[0.06] transition-colors hover:border-[#375990] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[#60A5FA] sm:flex-row sm:items-center sm:justify-between sm:px-5",
        className,
      )}
    >
      <div
        aria-hidden="true"
        className="pointer-events-none absolute inset-0"
        style={{
          backgroundImage:
            "radial-gradient(420px circle at 92% 50%, rgba(47, 111, 219, 0.28), transparent 65%), radial-gradient(280px circle at 8% 100%, rgba(244, 183, 64, 0.13), transparent 65%)",
        }}
      />

      <div className="relative z-10 flex min-w-0 items-center gap-3.5">
        <span className="flex h-9 w-12 shrink-0 items-center justify-center rounded-lg border border-[#F4B740]/35 bg-[#F4B740]/10 font-mono text-xs font-semibold tracking-tight text-[#F7CA65]">
          2026
        </span>
        <div className="flex min-w-0 flex-col gap-0.5">
          <div className="flex flex-wrap items-center gap-2">
            <span className="truncate text-sm font-semibold text-white">
              {t("wrapped.banner.profileTitle", { name })}
            </span>
            {isLive && (
              <span
                suppressHydrationWarning
                className="hidden items-center gap-1 rounded-full border border-[#F4B740]/30 bg-[#F4B740]/10 px-2 py-0.5 font-mono text-[10px] text-[#F7CA65] sm:inline-flex"
              >
                <span aria-hidden="true" className="size-1 rounded-full bg-[#F4B740]" />
                {t("wrapped.banner.liveBadge")}
              </span>
            )}
          </div>
          <span className="truncate text-xs text-slate-300/85">
            {t("wrapped.banner.profileDescription")}
          </span>
        </div>
      </div>

      <span className="relative z-10 inline-flex shrink-0 items-center gap-1.5 self-start rounded-lg bg-white px-3 py-1.5 text-xs font-medium text-[#0D1729] transition-colors group-hover:bg-slate-100 sm:self-center">
        {t("wrapped.banner.profileCta")}
        <ArrowUpRightIcon className="size-3.5 opacity-75" aria-hidden="true" />
      </span>
    </Link>
  );
}
