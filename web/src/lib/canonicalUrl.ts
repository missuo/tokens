/**
 * Absolute URL for a redirect to `pathname`, keeping the request's query.
 *
 * Behind the self-hosted proxy, `request.url` carries the address the Next
 * server is bound to (e.g. `https://0.0.0.0:3000`), not the public host, so a
 * redirect built from it sends clients nowhere. Use the deployment's public
 * origin (`NEXT_PUBLIC_URL`, already required for OAuth) when it is a valid
 * http(s) URL, and fall back to the request's own origin otherwise.
 */
export function canonicalUrl(request: Request, pathname: string): URL {
  const requestUrl = new URL(request.url);
  let origin = requestUrl.origin;
  const publicUrl = process.env.NEXT_PUBLIC_URL;
  if (publicUrl) {
    try {
      const base = new URL(publicUrl);
      if (base.protocol === "http:" || base.protocol === "https:") {
        origin = base.origin;
      }
    } catch {
      // Malformed NEXT_PUBLIC_URL; keep the request's origin.
    }
  }
  const url = new URL(pathname, origin);
  url.search = requestUrl.search;
  return url;
}
