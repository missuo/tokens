import { redirect } from "next/navigation";
import { getSession } from "@/lib/auth/session";
import { localizeHref } from "@/lib/i18n/config";
import { getTranslator } from "@/lib/i18n/server";
import { WRAPPED_YEAR } from "@/lib/wrapped/compute";

export default async function WrappedRedirectPage() {
  const [{ locale }, session] = await Promise.all([getTranslator(), getSession()]);

  if (session) {
    redirect(localizeHref(`/u/${session.username}/wrapped/${WRAPPED_YEAR}`, locale));
  }

  const returnTo = localizeHref(`/wrapped/${WRAPPED_YEAR}`, locale);
  redirect(`/api/auth/github?returnTo=${encodeURIComponent(returnTo)}`);
}
