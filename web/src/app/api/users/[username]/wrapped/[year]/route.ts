import { NextResponse } from "next/server";
import { getWrappedResponse, parseWrappedYear } from "@/lib/wrapped/getWrappedData";

export async function GET(
  request: Request,
  { params }: { params: Promise<{ username: string; year: string }> },
) {
  const { username, year: rawYear } = await params;
  const year = parseWrappedYear(rawYear);
  if (year === null) {
    return NextResponse.json({ error: "Unsupported wrapped year" }, { status: 404 });
  }

  return getWrappedResponse(request, username, year);
}
