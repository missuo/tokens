export const VALID_PERIODS = [
  "all",
  "month",
  "last-month",
  "year",
  "last-year",
  "week",
  "today",
  "yesterday",
  "custom",
] as const;
export type Period = (typeof VALID_PERIODS)[number];
export type SortBy = "tokens" | "cost";

export interface LeaderboardUser {
  rank: number;
  userId: string;
  username: string;
  displayName: string | null;
  avatarUrl: string | null;
  totalTokens: number;
  totalCost: number;
  /** True when the user has enough linked social accounts on GitHub. */
  verified: boolean;
}

export interface LeaderboardData {
  users: LeaderboardUser[];
  pagination: {
    page: number;
    limit: number;
    totalUsers: number;
    totalPages: number;
    hasNext: boolean;
    hasPrev: boolean;
  };
  stats: {
    totalTokens: number;
    totalCost: number;
    uniqueUsers: number;
  };
  period: Period;
  sortBy: SortBy;
}
