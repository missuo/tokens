import Link from "next/link";
import { Suspense } from "react";
import { Button } from "@/components/ui/button";
import {
  Empty,
  EmptyContent,
  EmptyDescription,
  EmptyHeader,
  EmptyTitle,
} from "@/components/ui/empty";
import { CONTAINER } from "@/components/layout/Container";
import { cn } from "@/lib/utils";
import { localizeHref } from "@/lib/i18n/config";
import { getTranslator } from "@/lib/i18n/server";
import PrivateWrappedOwnerView from "./PrivateWrappedOwnerView";

export default async function WrappedNotFound() {
  const { locale, t } = await getTranslator();

  const fallback = (
    <main id="main-content" className={cn(CONTAINER, "py-24")}>
      <Empty className="mx-auto max-w-md border-0">
        <EmptyHeader>
          <EmptyTitle>{t("errors.profileNotFoundTitle")}</EmptyTitle>
          <EmptyDescription>{t("errors.profileNotFoundDescription")}</EmptyDescription>
        </EmptyHeader>
        <EmptyContent>
          <Button render={<Link href={localizeHref("/leaderboard", locale)} />}>
            {t("errors.backToLeaderboard")}
          </Button>
        </EmptyContent>
      </Empty>
    </main>
  );

  return (
    <Suspense fallback={fallback}>
      <PrivateWrappedOwnerView fallback={fallback} />
    </Suspense>
  );
}
