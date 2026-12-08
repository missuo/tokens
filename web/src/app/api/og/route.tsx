import { ImageResponse } from "next/og";
import { getEmbedClientLogo } from "@/lib/embed/clientLogoSvg";
import { formatCurrency, formatNumber } from "@/lib/format";
import { DEFAULT_LOCALE, isLocale, type Locale } from "@/lib/i18n/config";
import { resolveMessages } from "@/lib/i18n/messages";
import { createTranslator, type Translator } from "@/lib/i18n/translate";
import { OG_FONT_SOURCES } from "@/lib/og/fonts.generated";
import { decodeOgActivity, OG_ACTIVITY_WEEKS } from "@/lib/og/ogImage";
import { decodeWrappedMonths } from "@/lib/wrapped/compute";

/**
 * Open Graph card renderer.
 *
 * One endpoint drives every share preview. With no `handle` it draws the site
 * card (optionally titled, for pages like Docs); with one it draws that
 * person's card from the figures in the query string. Rendering here rather
 * than shipping a static image means a shared profile link shows that person's
 * actual standing, which is the whole reason anyone shares one.
 *
 * Sizing is set for how these are actually seen — a ~600px wide thumbnail in a
 * timeline, not a 1200px canvas at full size. Everything is roughly twice the
 * size it would be on a web page, because half of it is what reaches the eye.
 */

const BG = "#FBFBFA";
const CARD = "#FFFFFF";
const BORDER = "#E8E7E3";
const INK = "#1C1D21";
const MUTED = "#6E727B";
const SUBTLE = "#9A9DA4";
const BRAND = "#2F6FDB";
const HEAT = ["#EEF0F3", "#D3E2FB", "#9FC0F5", "#5E95EA", "#2F6FDB"];

const SANS = "Geist";
const MONO = "JetBrains Mono";
/**
 * Latin first, CJK second: Satori walks the family list per glyph, so Latin
 * copy keeps Geist's letterforms and only the characters Geist has no glyph
 * for reach the CJK face. Both faces are in `OG_FONT_SOURCES`, and both are
 * inlined — the route never fetches a font at request time.
 */
const CJK = "Noto Sans JP";

const SITE_CLIENTS = [
  "claude",
  "codex",
  "cursor",
  "gemini",
  "opencode",
  "copilot",
  "amp",
  "qwen",
  "grok",
  "kiro",
  "cline",
  "goose",
];

/** Satori fetches `<img src>` itself, from the server, so `avatar` is an
 *  unauthenticated SSRF vector — `next.config.ts` `remotePatterns` governs
 *  next/image and never sees this request. Every avatar we render comes from
 *  the GitHub profile we stored at sign-in (`users.avatar_url`), so an exact
 *  host match over https covers the real traffic and rejects everything else.
 *  Kept as a URL check rather than a DB read so the rendered card stays a pure
 *  function of the query string, which is what the immutable cache below
 *  depends on. */
const AVATAR_HOST = "avatars.githubusercontent.com";

function safeAvatarUrl(value: string | null): string | null {
  if (!value) return null;
  try {
    const url = new URL(value);
    if (url.protocol !== "https:" || url.hostname !== AVATAR_HOST) return null;
    // GitHub serves the full upload otherwise; 240px covers the 2x circle.
    url.searchParams.set("s", "240");
    return url.toString();
  } catch {
    return null;
  }
}

function base64ToArrayBuffer(base64: string): ArrayBuffer {
  const binary = atob(base64);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
  return bytes.buffer;
}

let fonts:
  | Array<{ name: string; weight: 500 | 600; style: "normal"; data: ArrayBuffer }>
  | undefined;

function loadFonts() {
  fonts ??= OG_FONT_SOURCES.map((font) => ({
    name: font.name,
    weight: font.weight,
    style: "normal" as const,
    data: base64ToArrayBuffer(font.data),
  }));
  return fonts;
}

/** Client logos are inlined SVG markup; Satori takes them as data URIs. */
function clientLogoDataUri(client: string): string | null {
  const logo = getEmbedClientLogo(client);
  if (!logo) return null;
  const rootAttrs = logo.mono ? logo.rootAttrs.replaceAll("currentColor", INK) : logo.rootAttrs;
  // Some colour icons leave a path unfilled and rely on the page's text colour.
  const fill = /\bfill=/.test(rootAttrs) ? "" : ` fill="${INK}"`;
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="${logo.viewBox}"${rootAttrs ? ` ${rootAttrs}` : ""}${fill}>${logo.body.replaceAll("currentColor", INK)}</svg>`;
  return `data:image/svg+xml;base64,${btoa(unescape(encodeURIComponent(svg)))}`;
}

/** The Tokens mark as it appears in the nav: white strokes on a blue tile. */
function Mark({ size }: { size: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 64 64" fill="none">
      <rect width="64" height="64" rx="14" fill={BRAND} />
      <g stroke="#FFFFFF" strokeWidth={5} strokeLinecap="round">
        <path d="M14 15h36" />
        <path d="M32 15v34" />
        <path d="M22 27h20" opacity="0.75" />
        <path d="M24.5 37h15" opacity="0.5" />
        <path d="M27 47h10" opacity="0.3" />
      </g>
    </svg>
  );
}

function Wordmark({ size = 44 }: { size?: number }) {
  return (
    <div style={{ display: "flex", alignItems: "center", gap: size * 0.32 }}>
      <Mark size={size} />
      <span style={{ fontSize: size * 0.72, fontWeight: 600, letterSpacing: -0.8, color: INK }}>
        Tokens
      </span>
    </div>
  );
}

/** Column-major contribution grid, oldest day top-left. */
function Heatmap({ levels, weeks, cell, gap }: { levels: number[]; weeks: number; cell: number; gap: number }) {
  const columns = [];
  for (let w = 0; w < weeks; w++) {
    const days = [];
    for (let d = 0; d < 7; d++) {
      const level = levels[w * 7 + d] ?? 0;
      days.push(
        <div
          key={d}
          style={{
            width: cell,
            height: cell,
            borderRadius: Math.max(2, cell * 0.24),
            background: HEAT[level],
            display: "flex",
          }}
        />,
      );
    }
    columns.push(
      <div key={w} style={{ display: "flex", flexDirection: "column", gap }}>
        {days}
      </div>,
    );
  }
  return <div style={{ display: "flex", gap }}>{columns}</div>;
}

/** A fixed, made-up pattern for the site card: sparse on the left, busier
 *  toward the present, so the panel reads as "usage growing" without implying
 *  any real figures. */
function decorativeLevels(weeks: number): number[] {
  const levels: number[] = [];
  for (let i = 0; i < weeks * 7; i++) {
    const progress = Math.floor(i / 7) / (weeks - 1);
    const noise = (Math.sin(i * 12.9898 + 78.233) * 43758.5453) % 1;
    const r = Math.abs(noise);
    const weekend = i % 7 === 0 || i % 7 === 6;
    const v = r * (0.35 + progress * 0.9) - (weekend ? 0.25 : 0);
    levels.push(v < 0.22 ? 0 : v < 0.45 ? 1 : v < 0.65 ? 2 : v < 0.85 ? 3 : 4);
  }
  return levels;
}

function Background() {
  return (
    <div
      style={{
        position: "absolute",
        top: -420,
        left: 560,
        width: 1000,
        height: 1000,
        display: "flex",
        borderRadius: 999,
        background: "radial-gradient(circle, rgba(47,111,219,0.13) 0%, rgba(47,111,219,0) 62%)",
      }}
    />
  );
}

function LogoTile({ client, size }: { client: string; size: number }) {
  const src = clientLogoDataUri(client);
  if (!src) return null;
  return (
    <div
      style={{
        width: size,
        height: size,
        display: "flex",
        alignItems: "center",
        justifyContent: "center",
        background: CARD,
        border: `1.5px solid ${BORDER}`,
        borderRadius: size * 0.28,
      }}
    >
      {/* eslint-disable-next-line @next/next/no-img-element */}
      <img src={src} alt="" width={size * 0.56} height={size * 0.56} />
    </div>
  );
}

function SiteCard({
  title,
  subtitle,
  t,
}: {
  title: string | null;
  subtitle: string | null;
  t: Translator;
}) {
  const headline = title ?? t("og.site.headline");
  // The accent line is the second half of a sentence the dictionary writes as
  // two pieces — "The leaderboard for" / "AI coding usage." in English, one
  // whole headline in zh and ja, where the split would read wrong.
  const accent = title ? null : t("og.site.accent") || null;
  const sub = subtitle ?? t("og.site.subtitle");
  const headlineSize = headline.length > 22 ? 60 : 68;

  return (
    <div style={{ display: "flex", flexDirection: "column", justifyContent: "space-between", width: "100%", height: "100%", padding: "60px 64px" }}>
      <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between" }}>
        <Wordmark />
        <span style={{ fontFamily: MONO, fontSize: 24, color: MUTED }}>tokens.ci</span>
      </div>

      <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 32 }}>
        <div style={{ display: "flex", flexDirection: "column", gap: 22, width: 640 }}>
          <div style={{ display: "flex", flexDirection: "column" }}>
            <span style={{ fontSize: headlineSize, fontWeight: 600, letterSpacing: -2.6, lineHeight: 1.04, color: INK }}>
              {headline}
            </span>
            {accent && (
              <span style={{ fontSize: headlineSize, fontWeight: 600, letterSpacing: -2.6, lineHeight: 1.04, color: BRAND }}>
                {accent}
              </span>
            )}
          </div>
          <span style={{ fontSize: 27, fontWeight: 500, lineHeight: 1.38, color: MUTED }}>{sub}</span>
        </div>

        <div
          style={{
            display: "flex",
            flexDirection: "column",
            gap: 18,
            padding: 24,
            background: CARD,
            border: `1.5px solid ${BORDER}`,
            borderRadius: 24,
            boxShadow: "0 20px 50px -24px rgba(28,29,33,0.22)",
          }}
        >
          <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
            <span style={{ fontSize: 20, fontWeight: 600, color: INK }}>{t("og.card.activity")}</span>
            <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
              <span style={{ fontSize: 16, color: SUBTLE, marginRight: 4 }}>{t("og.card.less")}</span>
              {HEAT.map((c) => (
                <div key={c} style={{ width: 14, height: 14, borderRadius: 4, background: c, display: "flex" }} />
              ))}
              <span style={{ fontSize: 16, color: SUBTLE, marginLeft: 4 }}>{t("og.card.more")}</span>
            </div>
          </div>
          <Heatmap levels={decorativeLevels(12)} weeks={12} cell={22} gap={6} />
        </div>
      </div>

      <div style={{ display: "flex", gap: 12 }}>
        {SITE_CLIENTS.map((client) => (
          <LogoTile key={client} client={client} size={56} />
        ))}
      </div>
    </div>
  );
}

function StatTile({ label, value }: { label: string; value: string }) {
  return (
    <div
      style={{
        flex: 1,
        display: "flex",
        flexDirection: "column",
        gap: 6,
        padding: "20px 26px",
        background: CARD,
        border: `1.5px solid ${BORDER}`,
        borderRadius: 20,
      }}
    >
      <span style={{ fontSize: 19, fontWeight: 500, letterSpacing: 2.4, color: SUBTLE }}>{label}</span>
      <span style={{ fontFamily: MONO, fontSize: 50, fontWeight: 600, letterSpacing: -1.5, color: INK }}>{value}</span>
    </div>
  );
}

function ProfileCard({
  name,
  handle,
  avatar,
  stats,
  activity,
  activeDays,
  clients,
  t,
}: {
  name: string;
  handle: string;
  avatar: string | null;
  stats: Array<{ label: string; value: string }>;
  activity: number[] | null;
  activeDays: number | null;
  clients: string[];
  t: Translator;
}) {
  const nameSize = name.length > 22 ? 48 : name.length > 15 ? 56 : 64;
  const showHandle = name.toLowerCase() !== handle.toLowerCase();

  return (
    <div style={{ display: "flex", flexDirection: "column", justifyContent: "space-between", width: "100%", height: "100%", padding: "56px 64px" }}>
      <div style={{ display: "flex", alignItems: "flex-start", justifyContent: "space-between" }}>
        <div style={{ display: "flex", alignItems: "center", gap: 28 }}>
          {avatar ? (
            // eslint-disable-next-line @next/next/no-img-element
            <img
              src={avatar}
              alt=""
              width={112}
              height={112}
              style={{ borderRadius: 999, border: `4px solid ${CARD}`, boxShadow: `0 0 0 1.5px ${BORDER}` }}
            />
          ) : (
            <div
              style={{
                width: 112,
                height: 112,
                borderRadius: 999,
                background: "#E9F0FC",
                color: BRAND,
                display: "flex",
                alignItems: "center",
                justifyContent: "center",
                fontSize: 52,
                fontWeight: 600,
              }}
            >
              {handle.slice(0, 1).toUpperCase()}
            </div>
          )}
          <div style={{ display: "flex", flexDirection: "column", gap: 4, maxWidth: 640 }}>
            <span style={{ fontSize: nameSize, fontWeight: 600, letterSpacing: -2, lineHeight: 1.08, color: INK }}>
              {showHandle ? name : `@${handle}`}
            </span>
            {showHandle && <span style={{ fontSize: 30, fontWeight: 500, color: MUTED }}>@{handle}</span>}
          </div>
        </div>
        <div style={{ display: "flex", flexDirection: "column", alignItems: "flex-end", gap: 14 }}>
          <Wordmark size={40} />
          {clients.length > 0 && (
            <div style={{ display: "flex", gap: 8 }}>
              {clients.map((client) => (
                <LogoTile key={client} client={client} size={42} />
              ))}
            </div>
          )}
        </div>
      </div>

      {stats.length > 0 && (
        <div style={{ display: "flex", gap: 16 }}>
          {stats.map((stat) => (
            <StatTile key={stat.label} label={stat.label} value={stat.value} />
          ))}
        </div>
      )}

      {activity ? (
        <div style={{ display: "flex", flexDirection: "column", gap: 12 }}>
          <div style={{ display: "flex", justifyContent: "space-between" }}>
            <span style={{ fontSize: 20, fontWeight: 500, color: MUTED }}>{t("og.card.pastYear")}</span>
            <span style={{ fontFamily: MONO, fontSize: 20, color: SUBTLE }}>tokens.ci/u/{handle}</span>
          </div>
          <Heatmap levels={activity} weeks={OG_ACTIVITY_WEEKS} cell={14.7} gap={6} />
        </div>
      ) : (
        <div style={{ display: "flex", justifyContent: "space-between" }}>
          <span style={{ fontSize: 22, fontWeight: 500, color: MUTED }}>
            {activeDays
              ? t("og.card.activeDays", { count: activeDays })
              : t("og.card.fallback")}
          </span>
          <span style={{ fontFamily: MONO, fontSize: 22, color: SUBTLE }}>tokens.ci/u/{handle}</span>
        </div>
      )}
    </div>
  );
}

interface WrappedPalette {
  bg: string;
  card: string;
  border: string;
  ink: string;
  muted: string;
  cobalt: string;
  gold: string;
  goldBg: string;
  goldBorder: string;
  personaText: string;
  personaBg: string;
  personaBorder: string;
  barEmpty: string;
  watermark: string;
  bloomA: string;
  bloomB: string;
}

const WRAPPED_NAVY_PALETTE: WrappedPalette = {
  bg: "#0D1729",
  card: "#13223D",
  border: "#243A5E",
  ink: "#F8FAFC",
  muted: "#94A3B8",
  cobalt: "#60A5FA",
  gold: "#F4B740",
  goldBg: "rgba(244, 183, 64, 0.12)",
  goldBorder: "rgba(244, 183, 64, 0.35)",
  personaText: "#BFDBFE",
  personaBg: "rgba(96, 165, 250, 0.14)",
  personaBorder: "rgba(96, 165, 250, 0.35)",
  barEmpty: "rgba(148, 163, 184, 0.18)",
  watermark: "rgba(248, 250, 252, 0.16)",
  bloomA: "radial-gradient(circle, rgba(47,111,219,0.34) 0%, rgba(47,111,219,0) 64%)",
  bloomB: "radial-gradient(circle, rgba(244,183,64,0.16) 0%, rgba(244,183,64,0) 65%)",
};

const WRAPPED_PAPER_PALETTE: WrappedPalette = {
  bg: "#FBFBFA",
  card: "#FFFFFF",
  border: "#E5E4DF",
  ink: "#181B22",
  muted: "#646974",
  cobalt: "#2F6FDB",
  gold: "#B47409",
  goldBg: "rgba(180, 116, 9, 0.08)",
  goldBorder: "rgba(180, 116, 9, 0.28)",
  personaText: "#1E4FA8",
  personaBg: "rgba(47, 111, 219, 0.09)",
  personaBorder: "rgba(47, 111, 219, 0.26)",
  barEmpty: "#ECEEEB",
  watermark: "rgba(24, 27, 34, 0.10)",
  bloomA: "radial-gradient(circle, rgba(47,111,219,0.14) 0%, rgba(47,111,219,0) 62%)",
  bloomB: "radial-gradient(circle, rgba(212,155,42,0.12) 0%, rgba(212,155,42,0) 62%)",
};

function WrappedLogoTile({
  client,
  size = 40,
  palette,
}: {
  client: string;
  size?: number;
  palette: WrappedPalette;
}) {
  const logo = getEmbedClientLogo(client);
  if (!logo) return null;
  const fill = /\bfill=/.test(logo.rootAttrs) ? "" : ` fill="${palette.ink}"`;
  const rootAttrs = logo.mono
    ? logo.rootAttrs.replaceAll("currentColor", palette.ink)
    : logo.rootAttrs;
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="${logo.viewBox}"${rootAttrs ? ` ${rootAttrs}` : ""}${fill}>${logo.body.replaceAll("currentColor", palette.ink)}</svg>`;
  const uri = `data:image/svg+xml;base64,${btoa(unescape(encodeURIComponent(svg)))}`;
  const pad = Math.round(size * 0.22);
  return (
    <div
      style={{
        width: size,
        height: size,
        borderRadius: 10,
        background: palette.card,
        border: `1px solid ${palette.border}`,
        display: "flex",
        alignItems: "center",
        justifyContent: "center",
      }}
    >
      {/* eslint-disable-next-line @next/next/no-img-element */}
      <img src={uri} width={size - pad * 2} height={size - pad * 2} alt="" />
    </div>
  );
}

function WrappedCard({
  name,
  handle,
  avatar,
  persona,
  stats,
  months,
  clients,
  locale,
  palette,
  t,
}: {
  name: string;
  handle: string;
  avatar: string | null;
  persona: string | null;
  stats: Array<{ label: string; value: string; accent?: "gold" | "cobalt" }>;
  months: number[] | null;
  clients: string[];
  locale: Locale;
  palette: WrappedPalette;
  t: Translator;
}) {
  const isCjk = locale !== DEFAULT_LOCALE;
  const monoFont = isCjk ? `${MONO}, ${CJK}` : MONO;
  const monthLetters = ["J", "F", "M", "A", "M", "J", "J", "A", "S", "O", "N", "D"];
  const bars = months ?? [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
  const peak = Math.max(...bars, 1);
  const peakIdx = bars.indexOf(peak);

  return (
    <div
      style={{
        width: "100%",
        height: "100%",
        padding: "48px 56px 44px",
        display: "flex",
        flexDirection: "column",
        justifyContent: "space-between",
        position: "relative",
      }}
    >
      {/* Top bar: brand mark + 2026 badge */}
      <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between" }}>
        <div style={{ display: "flex", alignItems: "center", gap: 14 }}>
          <Mark size={40} />
          <span style={{ fontSize: 28, fontWeight: 600, letterSpacing: -0.7, color: palette.ink }}>
            Tokens
          </span>
        </div>

        <div
          style={{
            display: "flex",
            alignItems: "center",
            gap: 10,
            padding: "8px 18px",
            borderRadius: 999,
            background: palette.goldBg,
            border: `1px solid ${palette.goldBorder}`,
          }}
        >
          <div
            style={{
              width: 8,
              height: 8,
              borderRadius: 999,
              background: palette.gold,
              display: "flex",
            }}
          />
          <span
            style={{
              fontFamily: isCjk ? `${SANS}, ${CJK}` : MONO,
              fontSize: 16,
              fontWeight: 600,
              letterSpacing: isCjk ? 0.5 : 1.4,
              color: palette.gold,
            }}
          >
            {t("og.wrapped.badge")}
          </span>
        </div>
      </div>

      {/* Identity + persona + top clients */}
      <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 24 }}>
        <div style={{ display: "flex", alignItems: "center", gap: 24, minWidth: 0, flex: 1 }}>
          {avatar && (
            // eslint-disable-next-line @next/next/no-img-element
            <img
              src={avatar}
              width={86}
              height={86}
              alt=""
              style={{
                borderRadius: 999,
                border: `2px solid ${palette.border}`,
              }}
            />
          )}
          <div style={{ display: "flex", flexDirection: "column", gap: 8, minWidth: 0 }}>
            <div style={{ display: "flex", alignItems: "center", gap: 16 }}>
              <span
                style={{
                  fontSize: 44,
                  fontWeight: 600,
                  letterSpacing: -1.4,
                  lineHeight: 1.05,
                  color: palette.ink,
                }}
              >
                {name}
              </span>
              {persona && (
                <span
                  style={{
                    fontSize: 18,
                    fontWeight: 500,
                    color: palette.personaText,
                    background: palette.personaBg,
                    border: `1px solid ${palette.personaBorder}`,
                    padding: "6px 14px",
                    borderRadius: 999,
                  }}
                >
                  {persona}
                </span>
              )}
            </div>
            <span style={{ fontFamily: MONO, fontSize: 21, color: palette.muted }}>
              @{handle}
            </span>
          </div>
        </div>

        {clients.length > 0 && (
          <div style={{ display: "flex", gap: 8 }}>
            {clients.map((client) => (
              <WrappedLogoTile key={client} client={client} size={44} palette={palette} />
            ))}
          </div>
        )}
      </div>

      {/* 4 Hero Stat Tiles */}
      <div style={{ display: "flex", gap: 16 }}>
        {stats.map((stat) => (
          <div
            key={stat.label}
            style={{
              flex: 1,
              background: palette.card,
              border: `1px solid ${palette.border}`,
              borderRadius: 16,
              padding: "20px 24px",
              display: "flex",
              flexDirection: "column",
              gap: 10,
            }}
          >
            <span
              style={{
                fontSize: 15,
                fontWeight: 600,
                letterSpacing: 1.2,
                color: palette.muted,
              }}
            >
              {stat.label}
            </span>
            <span
              style={{
                fontFamily: monoFont,
                fontSize: 38,
                fontWeight: 600,
                letterSpacing: isCjk ? -0.4 : -1.2,
                color:
                  stat.accent === "gold"
                    ? palette.gold
                    : stat.accent === "cobalt"
                      ? palette.cobalt
                      : palette.ink,
              }}
            >
              {stat.value}
            </span>
          </div>
        ))}
      </div>

      {/* Bottom 12-month telemetry strip + canonical URL */}
      <div
        style={{
          display: "flex",
          alignItems: "flex-end",
          justifyContent: "space-between",
          gap: 32,
          paddingTop: 4,
        }}
      >
        <div style={{ display: "flex", flexDirection: "column", gap: 10 }}>
          <span style={{ fontSize: 17, fontWeight: 500, color: palette.muted }}>
            {t("og.wrapped.monthly")}
          </span>
          <div style={{ display: "flex", alignItems: "flex-end", gap: 10, height: 66 }}>
            {bars.map((val, idx) => {
              const h = val <= 0 ? 5 : Math.max(10, Math.round((val / 9) * 52));
              const isPeak = val > 0 && idx === peakIdx;
              return (
                <div
                  key={idx}
                  style={{
                    display: "flex",
                    flexDirection: "column",
                    alignItems: "center",
                    gap: 6,
                  }}
                >
                  <div
                    style={{
                      width: 24,
                      height: h,
                      borderRadius: 4,
                      background:
                        val <= 0
                          ? palette.barEmpty
                          : isPeak
                            ? palette.gold
                            : palette.cobalt,
                      display: "flex",
                    }}
                  />
                  <span
                    style={{
                      fontFamily: MONO,
                      fontSize: 12,
                      color: isPeak ? palette.gold : palette.muted,
                    }}
                  >
                    {monthLetters[idx]}
                  </span>
                </div>
              );
            })}
          </div>
        </div>

        <div style={{ display: "flex", flexDirection: "column", alignItems: "flex-end", gap: 6 }}>
          <span
            style={{
              fontFamily: MONO,
              fontSize: 42,
              fontWeight: 600,
              letterSpacing: -1.5,
              color: palette.watermark,
              lineHeight: 0.9,
            }}
          >
            2026
          </span>
          <span style={{ fontFamily: MONO, fontSize: 18, color: palette.muted }}>
            tokens.ci/u/{handle}/wrapped/2026
          </span>
        </div>
      </div>
    </div>
  );
}

export async function GET(request: Request) {
  const { searchParams } = new URL(request.url);

  /**
   * The locale rides in the query string because there is no request context
   * to inherit one from: the card is fetched by X, Slack and Discord, none of
   * which forward the reader's cookie or `Accept-Language`. Being part of the
   * URL also makes each language its own entry in the year-long immutable
   * cache, so switching the site language cannot poison an existing card.
   *
   * An unknown or absent value falls back to English, which keeps every URL
   * minted before this change serving exactly the bytes it did before.
   */
  const requestedLocale = searchParams.get("locale");
  const locale: Locale = isLocale(requestedLocale) ? requestedLocale : DEFAULT_LOCALE;
  const t = createTranslator(locale, resolveMessages(locale));

  const mode = searchParams.get("mode");
  const title = searchParams.get("title")?.slice(0, 60) || null;
  const subtitle = searchParams.get("subtitle")?.slice(0, 120) || null;
  const handle = (searchParams.get("handle") || "").slice(0, 40);

  if (mode === "wrapped" && handle) {
    const tokens = searchParams.get("tokens");
    const cost = searchParams.get("cost");
    const days = searchParams.get("days");
    const topPct = searchParams.get("topPct");
    const streak = searchParams.get("streak");
    const persona = searchParams.get("persona")?.slice(0, 40) || null;
    const activeDays = days && /^\d+$/.test(days) ? Number(days) : 0;

    const stats: Array<{ label: string; value: string; accent?: "gold" | "cobalt" }> = [
      {
        label: t("og.labels.tokens"),
        value: tokens ? formatNumber(Number(tokens), true, locale) : "0",
        accent: "cobalt",
      },
      {
        label: t("og.labels.spent"),
        value: cost ? formatCurrency(Number(cost), true, locale) : "$0",
      },
      {
        label: t("og.labels.activeDays"),
        value: formatNumber(activeDays, false, locale),
      },
    ];

    if (topPct && /^\d+$/.test(topPct)) {
      stats.push({
        label: t("og.labels.topPercent"),
        value: t("og.wrapped.topPercent", { percent: Number(topPct) }),
        accent: "gold",
      });
    } else if (streak && /^\d+$/.test(streak) && Number(streak) > 0) {
      stats.push({
        label: t("og.labels.streak"),
        value: t("og.wrapped.streakDays", { days: Number(streak) }),
        accent: "gold",
      });
    }

    const clients = (searchParams.get("clients") || "")
      .split(",")
      .filter((client) => getEmbedClientLogo(client))
      .slice(0, 4);

    const palette =
      searchParams.get("theme") === "paper"
        ? WRAPPED_PAPER_PALETTE
        : WRAPPED_NAVY_PALETTE;

    return new ImageResponse(
      (
        <div
          style={{
            width: "100%",
            height: "100%",
            display: "flex",
            position: "relative",
            background: palette.bg,
            color: palette.ink,
            fontFamily: locale === DEFAULT_LOCALE ? SANS : `${SANS}, ${CJK}`,
          }}
        >
          <div
            style={{
              position: "absolute",
              top: -320,
              right: -180,
              width: 820,
              height: 820,
              borderRadius: 999,
              display: "flex",
              background: palette.bloomA,
            }}
          />
          <div
            style={{
              position: "absolute",
              bottom: -340,
              left: -140,
              width: 680,
              height: 680,
              borderRadius: 999,
              display: "flex",
              background: palette.bloomB,
            }}
          />
          <WrappedCard
            name={title ?? handle}
            handle={handle}
            avatar={safeAvatarUrl(searchParams.get("avatar"))}
            persona={persona}
            stats={stats}
            months={decodeWrappedMonths(searchParams.get("months"))}
            clients={clients}
            locale={locale}
            palette={palette}
            t={t}
          />
        </div>
      ),
      {
        width: 1200,
        height: 630,
        fonts: loadFonts(),
        headers: {
          "Cache-Control":
            "public, max-age=3600, s-maxage=31536000, stale-while-revalidate=604800, immutable",
          Vary: "Accept-Encoding",
        },
      },
    );
  }

  let card: React.ReactElement;
  if (handle) {
    const rank = searchParams.get("rank");
    const tokens = searchParams.get("tokens");
    const cost = searchParams.get("cost");
    const days = searchParams.get("days");
    const activeDays = days && /^\d+$/.test(days) ? Number(days) : null;

    const stats: Array<{ label: string; value: string }> = [];
    if (tokens) stats.push({ label: t("og.labels.tokens"), value: formatNumber(Number(tokens), true, locale) });
    if (cost) stats.push({ label: t("og.labels.spent"), value: formatCurrency(Number(cost), true, locale) });
    if (rank && /^\d+$/.test(rank))
      stats.push({ label: t("og.labels.rank"), value: t("og.card.rank", { rank: formatNumber(Number(rank), false, locale) }) });
    if (activeDays) stats.push({ label: t("og.labels.activeDays"), value: formatNumber(activeDays, false, locale) });

    const clients = (searchParams.get("clients") || "")
      .split(",")
      .filter((client) => getEmbedClientLogo(client))
      .slice(0, 4);

    card = (
      <ProfileCard
        name={title ?? handle}
        handle={handle}
        avatar={safeAvatarUrl(searchParams.get("avatar"))}
        stats={stats}
        t={t}
        activity={decodeOgActivity(searchParams.get("activity"))}
        activeDays={activeDays}
        clients={clients}
      />
    );
  } else {
    // The site card used to be requested as `?title=Tokens`; that title is the
    // wordmark, not a headline.
    const pageTitle = title && title !== "Tokens" ? title : null;
    card = (
      <SiteCard title={pageTitle} subtitle={pageTitle ? subtitle : null} t={t} />
    );
  }

  return new ImageResponse(
    (
      <div
        style={{
          width: "100%",
          height: "100%",
          display: "flex",
          position: "relative",
          background: BG,
          color: INK,
          fontFamily: locale === DEFAULT_LOCALE ? SANS : `${SANS}, ${CJK}`,
        }}
      >
        <Background />
        {card}
      </div>
    ),
    {
      width: 1200,
      height: 630,
      fonts: loadFonts(),
      headers: {
        // Rendering one of these costs ~700ms of CPU (Satori lays it out, resvg
        // rasterises it) and the result is a pure function of the query string:
        // a profile card carries its rank and totals as params, so the URL
        // changes whenever the image would. Nothing here needs revalidating on
        // a timer, and crawlers refetch the same URL on every share. Design
        // changes are rolled out by bumping `OG_VERSION`, which changes every URL.
        "Cache-Control":
          "public, max-age=3600, s-maxage=31536000, stale-while-revalidate=604800, immutable",
        // Next puts `Vary: rsc, next-router-...` on every response. Those are
        // request headers a crawler never sends, and varying on them stops the
        // edge caching this at all. An image has one representation.
        Vary: "Accept-Encoding",
      },
    },
  );
}
