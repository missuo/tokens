import { redirect } from "next/navigation";
import { localizeHref } from "@/lib/i18n/config";
import { getTranslator } from "@/lib/i18n/server";
import { WRAPPED_YEAR } from "@/lib/wrapped/compute";

export default async function WrappedIndexPage() {
  const { locale } = await getTranslator();
  redirect(localizeHref(`/wrapped/${WRAPPED_YEAR}`, locale));
}
