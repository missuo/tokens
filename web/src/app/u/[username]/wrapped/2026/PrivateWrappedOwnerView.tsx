"use client";

import { useEffect, useState, type ReactNode } from "react";
import Link from "next/link";
import { usePathname } from "next/navigation";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { CONTAINER } from "@/components/layout/Container";
import { useLocale, useT } from "@/components/layout/LocaleProvider";
import { WrappedView } from "@/components/wrapped/WrappedView";
import { localizeHref, stripLocale } from "@/lib/i18n/config";
import { richText } from "@/lib/i18n/rich";
import { WRAPPED_YEAR } from "@/lib/wrapped/compute";
import type { WrappedReport } from "@/lib/wrapped/types";
import { cn } from "@/lib/utils";

type OwnerState =
  | { kind: "not-owner" }
  | { kind: "owner"; report: WrappedReport };

function usernameFromWrappedPath(pathname: string | null): string | null {
  const match = pathname?.match(/^\/u\/([^/]+)\/wrapped\/2026\/?$/);
  if (!match) return null;
  try {
    return decodeURIComponent(match[1]);
  } catch {
    return null;
  }
}

/**
 * Mirrors `PrivateProfileOwnerView`: private accounts render 404 in the shared
 * edge-cached HTML so they stay indistinguishable from nonexistent users, while
 * the signed-in owner hydrates their own 2026 Wrapped on the client.
 */
export default function PrivateWrappedOwnerView({
  fallback,
}: {
  fallback: ReactNode;
}) {
  const t = useT();
  const locale = useLocale();
  const pathname = usePathname();
  const username = usernameFromWrappedPath(stripLocale(pathname || "/").path);
  const [state, setState] = useState<OwnerState>({ kind: "not-owner" });

  useEffect(() => {
    if (!username) return;
    let cancelled = false;

    async function load(target: string) {
      try {
        const sessionRes = await fetch("/api/auth/session");
        if (!sessionRes.ok) return;
        const session = (await sessionRes.json()) as {
          user?: { username?: string } | null;
        };
        const sessionUsername = session.user?.username;
        if (
          !sessionUsername ||
          sessionUsername.toLowerCase() !== target.toLowerCase()
        ) {
          return;
        }

        const res = await fetch(
          `/api/users/${encodeURIComponent(sessionUsername)}/wrapped/${WRAPPED_YEAR}`,
          { cache: "no-store" },
        );
        if (!res.ok) return;
        const data = (await res.json()) as WrappedReport & { banned?: boolean };
        if (data.banned) return;

        if (!cancelled) setState({ kind: "owner", report: data });
      } catch {
        // Keep fallback on error.
      }
    }

    void load(username);
    return () => {
      cancelled = true;
    };
  }, [username]);

  if (state.kind !== "owner") {
    return <>{fallback}</>;
  }

  return (
    <>
      <div className={cn(CONTAINER, "pt-6")}>
        <Alert>
          <AlertTitle>{t("profile.privacy.title")}</AlertTitle>
          <AlertDescription>
            {richText(t("profile.privacy.description"), {
              notFound: <>&ldquo;{t("errors.profileNotFoundTitle")}&rdquo;</>,
              settings: (
                <Link
                  href={localizeHref("/settings", locale)}
                  className="underline underline-offset-2"
                >
                  {t("profile.privacy.settings")}
                </Link>
              ),
            })}
          </AlertDescription>
        </Alert>
      </div>
      <WrappedView report={state.report} />
    </>
  );
}
