import { afterEach, describe, expect, it } from "bun:test";
import { canonicalUrl } from "./canonicalUrl";

const original = process.env.NEXT_PUBLIC_URL;

afterEach(() => {
  if (original === undefined) delete process.env.NEXT_PUBLIC_URL;
  else process.env.NEXT_PUBLIC_URL = original;
});

describe("canonicalUrl", () => {
  it("uses the public origin instead of the bound server address", () => {
    process.env.NEXT_PUBLIC_URL = "https://tokens.ci";
    const url = canonicalUrl(
      new Request("https://0.0.0.0:3000/api/users/Missuo?period=7d"),
      "/api/users/missuo",
    );
    expect(url.toString()).toBe("https://tokens.ci/api/users/missuo?period=7d");
  });

  it("keeps the request origin when NEXT_PUBLIC_URL is unset", () => {
    delete process.env.NEXT_PUBLIC_URL;
    const url = canonicalUrl(new Request("http://localhost:3000/api/users/Alice"), "/api/users/alice");
    expect(url.toString()).toBe("http://localhost:3000/api/users/alice");
  });

  it("ignores a NEXT_PUBLIC_URL that is not http(s)", () => {
    process.env.NEXT_PUBLIC_URL = "mailto:someone@example.com";
    const url = canonicalUrl(new Request("http://localhost:3000/api/users/Alice"), "/api/users/alice");
    expect(url.origin).toBe("http://localhost:3000");
  });
});
