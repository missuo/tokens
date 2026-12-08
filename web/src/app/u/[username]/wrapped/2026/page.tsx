import type { Metadata } from "next";
import { notFound, permanentRedirect } from "next/navigation";
import BannedProfileView, { type BannedProfileData } from "@/app/u/[username]/BannedProfileView";
import { WrappedView } from "@/components/wrapped/WrappedView";
import { formatCurrency, formatNumber } from "@/lib/format";
import { localizeHref } from "@/lib/i18n/config";
import { getTranslator } from "@/lib/i18n/server";
import { wrappedOgImageUrl } from "@/lib/og/ogImage";
import { WRAPPED_YEAR } from "@/lib/wrapped/compute";
import { loadPublicWrappedForPage } from "@/lib/wrapped/getWrappedData";
import type { WrappedBannedData, WrappedReport } from "@/lib/wrapped/types";

export const revalidate = 3600;

function isBannedWrapped(
  data: WrappedReport | WrappedBannedData,
): data is WrappedBannedData {
  return "banned" in data && data.banned === true;
}

async function getWrappedData(
  username: string,
): Promise<WrappedReport | WrappedBannedData | null> {
  const result = await loadPublicWrappedForPage(username, WRAPPED_YEAR);

  if (result.kind === "redirect" && result.location) {
    const match = /\/api\/users\/([^/]+)\/wrapped\//.exec(
      new URL(result.location).pathname,
    );
    const canonicalUsername = match ? decodeURIComponent(match[1]) : "";
    if (canonicalUsername && canonicalUsername !== username) {
      return getWrappedData(canonicalUsername);
    }
  }

  // Throw on upstream 5xx so edge caches never pin a transient DB outage as a 404.
  if (result.kind === "error" && result.status >= 500) {
    throw new Error(
      `Wrapped lookup for ${username} (${WRAPPED_YEAR}) failed upstream with ${result.status}`,
    );
  }

  if (result.kind !== "data") {
    return null;
  }

  return result.data;
}

export async function generateMetadata({
  params,
}: {
  params: Promise<{ username: string }>;
}): Promise<Metadata> {
  const { username } = await params;
  const { locale, t } = await getTranslator();

  const data = await getWrappedData(username).catch(() => null);
  const report = data && !isBannedWrapped(data) ? data : null;
  const handle = data?.user?.username || username;
  const name = data?.user?.displayName?.trim() || `@${handle}`;

  const title = t("wrapped.meta.title", { name });
  const shareTitle = t("wrapped.meta.shareTitle", { name });
  const description =
    report && report.totals.activeDays > 0
      ? t("wrapped.meta.description", {
          name,
          tokens: formatNumber(report.totals.totalTokens, true, locale),
          cost: formatCurrency(report.totals.totalCost, true, locale),
          days: formatNumber(report.totals.activeDays, false, locale),
        })
      : t("wrapped.meta.descriptionEmpty", { name });

  const personaTitle = report
    ? t(`wrapped.personas.${report.persona.id}.title`)
    : "";
  const image = report ? wrappedOgImageUrl(report, locale, personaTitle) : undefined;
  const canonicalPath = `/u/${handle}/wrapped/${WRAPPED_YEAR}`;

  return {
    title,
    description,
    alternates: {
      canonical: localizeHref(canonicalPath, locale),
      languages: {
        en: canonicalPath,
        "zh-CN": `/zh-CN${canonicalPath}`,
        ja: `/ja${canonicalPath}`,
        "x-default": canonicalPath,
      },
    },
    openGraph: {
      title: shareTitle,
      description,
      type: "profile",
      url: `https://tokens.ci${localizeHref(canonicalPath, locale)}`,
      siteName: "Tokens",
      ...(image ? { images: [{ url: image, width: 1200, height: 630, alt: shareTitle }] } : {}),
    },
    twitter: {
      card: "summary_large_image",
      title: shareTitle,
      description,
      ...(image ? { images: [image] } : {}),
    },
  };
}

export default async function UserWrapped2026Page({
  params,
}: {
  params: Promise<{ username: string }>;
}) {
  const { username } = await params;
  const { locale } = await getTranslator();
  const data = await getWrappedData(username);

  if (!data) {
    notFound();
  }

  if (data.user?.username && data.user.username !== username) {
    permanentRedirect(
      localizeHref(`/u/${data.user.username}/wrapped/${WRAPPED_YEAR}`, locale),
    );
  }

  if (isBannedWrapped(data)) {
    return <BannedProfileView data={data as BannedProfileData} />;
  }

  return <WrappedView report={data} />;
}
