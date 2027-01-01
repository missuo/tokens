import { expect, test } from "bun:test";
import { getPeriodDateRange } from "./getLeaderboard";

test("year includes the current UTC day, including leap day", () => {
  expect(getPeriodDateRange("year", new Date("2024-03-01T01:00:00+08:00"))).toEqual({
    start: "2024-01-01",
    end: "2024-02-29",
  });
});

test("year and last-year switch at midnight UTC", () => {
  const now = new Date("2025-01-01T00:00:00Z");
  expect(getPeriodDateRange("year", now)).toEqual({
    start: "2025-01-01",
    end: "2025-01-01",
  });
  expect(getPeriodDateRange("last-year", now)).toEqual({
    start: "2024-01-01",
    end: "2024-12-31",
  });
});
