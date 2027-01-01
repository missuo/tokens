/**
 * Submission Validation (Level 1)
 * - Mathematical consistency (no negatives, totals match)
 * - Server-side sanity caps for self-reported usage
 * - No future dates
 * - Required fields present
 */

import { createHash } from "node:crypto";
import { z } from "zod";
import { SUPPORTED_CLIENT_TYPES } from "../types";
import { isReservedCloudDeviceKey, parseCloudDeviceKey } from "../devices/cloud";
import {
  INFERENCE_SPEEDS,
  MAX_SPEED_USAGE_ENTRIES,
  SPEED_SOURCES,
  mergeSpeedUsage,
} from "../speedUsage";

// ============================================================================
// SCHEMAS
// ============================================================================

const COST_RELATIVE_TOLERANCE = 0.01;
const COST_ABSOLUTE_TOLERANCE = 0.1;
// Sub-cent epsilon for "is there real cost left after subtracting the
// Cursor-legacy carve-out?" comparisons. Strict `> 0` would falsely reject
// an all-legacy submission when floating-point summation leaves a tiny
// residue (e.g. 0.1 + 0.2 === 0.30000000000000004, IEEE 0.3 ≈
// 0.299999999999999988, diff ≈ 5.5e-17). 1e-6 is well below any real LLM
// charge, so legitimate non-legacy cost will still trip the check.
const LEGACY_COST_FLOAT_EPSILON = 1e-6;
const TOKEN_RELATIVE_TOLERANCE = 0.01;
const TOKEN_ABSOLUTE_TOLERANCE = 100;
// Codex revision 3: the CLI stopped counting reasoning tokens twice (they are
// already inside output_tokens). The higher revision lets that lower,
// corrected total replace days stored at revision 2, which the same-revision
// regression guard would otherwise keep.
// Codex revision 4: a `codex exec --json` capture no longer counts on top of
// the run's own rollout, nor once per copy of the capture.
const MAX_SUPPORTED_CODEX_PROVENANCE_SCHEMA_VERSION = 4;
// Devin CLI revision 2: one API response that Devin stored in several
// `message_nodes` rows of sessions.db is counted once (deduped by
// request_id instead of row id). The higher revision lets that lower,
// corrected total replace days stored at revision 1, which the same-revision
// regression guard would otherwise keep (missuo/tokens#109).
const MAX_SUPPORTED_DEVIN_CLI_PROVENANCE_SCHEMA_VERSION = 2;
// Hermes revision 2: a session's lifetime usage is spread across the days of
// its assistant messages instead of all landing on the day it started. The
// higher revision lets the start day's now-lower total replace the one stored
// at revision 1, which the same-revision regression guard would otherwise keep
// beside the usage that moved to later days (missuo/tokens#129).
const MAX_SUPPORTED_HERMES_PROVENANCE_SCHEMA_VERSION = 2;
// Amp revision 2: message usage is dated by its own timestamp instead of the
// thread's creation. The higher revision lets the creation day's now-lower
// total replace the one stored at revision 1, which the same-revision
// regression guard would otherwise keep beside the usage that moved to later
// days (missuo/tokens#64).
const MAX_SUPPORTED_AMP_PROVENANCE_SCHEMA_VERSION = 2;
// Antigravity revision 2: the conversation-database protobuf model enum is no
// longer counted as input tokens, cache writes are extracted, and thinking /
// response output are mapped to the correct buckets. The higher revision lets
// corrected lower input totals replace rows stored at revision 1.
const MAX_SUPPORTED_ANTIGRAVITY_PROVENANCE_SCHEMA_VERSION = 2;
// CLI forks copy response IDs across databases. Accept lower deduplicated totals (#202).
const MAX_SUPPORTED_ANTIGRAVITY_CLI_PROVENANCE_SCHEMA_VERSION = 3;
// OpenCode revision 2: `claude-agent` rows whose underlying Claude Code
// transcript exists locally yield to `claude` instead of being double-counted
// under both clients (missuo/tokens#152). OpenCode retains its SQLite history,
// so raising the revision lets corrected lower totals replace revision-1 rows.
const MAX_SUPPORTED_OPENCODE_PROVENANCE_SCHEMA_VERSION = 2;
const MAX_SUPPORTED_DEFAULT_PROVENANCE_SCHEMA_VERSION = 1;
const MAX_SUPPORTED_PROVENANCE_SCHEMA_VERSION_BY_CLIENT: Readonly<Record<string, number>> = {
  codex: MAX_SUPPORTED_CODEX_PROVENANCE_SCHEMA_VERSION,
  "devin-cli": MAX_SUPPORTED_DEVIN_CLI_PROVENANCE_SCHEMA_VERSION,
  hermes: MAX_SUPPORTED_HERMES_PROVENANCE_SCHEMA_VERSION,
  amp: MAX_SUPPORTED_AMP_PROVENANCE_SCHEMA_VERSION,
  antigravity: MAX_SUPPORTED_ANTIGRAVITY_PROVENANCE_SCHEMA_VERSION,
  "antigravity-cli": MAX_SUPPORTED_ANTIGRAVITY_CLI_PROVENANCE_SCHEMA_VERSION,
  opencode: MAX_SUPPORTED_OPENCODE_PROVENANCE_SCHEMA_VERSION,
};
const MAX_SUPPORTED_ANY_PROVENANCE_SCHEMA_VERSION = Math.max(
  MAX_SUPPORTED_DEFAULT_PROVENANCE_SCHEMA_VERSION,
  ...Object.values(MAX_SUPPORTED_PROVENANCE_SCHEMA_VERSION_BY_CLIENT)
);

/** Highest parser revision the server accepts for `client`. */
export function maxSupportedParserRevision(client: string): number {
  return Object.hasOwn(MAX_SUPPORTED_PROVENANCE_SCHEMA_VERSION_BY_CLIENT, client)
    ? MAX_SUPPORTED_PROVENANCE_SCHEMA_VERSION_BY_CLIENT[client]
    : MAX_SUPPORTED_DEFAULT_PROVENANCE_SCHEMA_VERSION;
}

const NonNegativeIntegerSchema = z.number().finite().int().min(0).max(Number.MAX_SAFE_INTEGER);
const NonNegativeNumberSchema = z.number().finite().min(0);

const TokenBreakdownSchema = z.object({
  input: NonNegativeIntegerSchema,
  output: NonNegativeIntegerSchema,
  cacheRead: NonNegativeIntegerSchema,
  cacheWrite: NonNegativeIntegerSchema,
  reasoning: NonNegativeIntegerSchema,
});

const ClientContributionProvenanceSchema = z.object({
  schemaVersion: NonNegativeIntegerSchema.min(1).max(
    MAX_SUPPORTED_ANY_PROVENANCE_SCHEMA_VERSION
  ),
  messageCount: NonNegativeIntegerSchema,
  modelCount: NonNegativeIntegerSchema,
  // Per-client origin tag; the submit route stamps "backfill" on every client
  // of a backfill-origin submission before persisting into
  // daily_breakdown.source_breakdown. Optional so existing CLIs (which never
  // send it) are unaffected.
  origin: z.enum(["cli", "backfill"]).optional(),
});

// Known-speed usage only; the uncovered remainder of a contribution is Unknown.
const SpeedUsageSchema = z.object({
  speed: z.enum(INFERENCE_SPEEDS),
  source: z.enum(SPEED_SOURCES),
  tokens: NonNegativeIntegerSchema,
  messages: NonNegativeIntegerSchema,
});

const CcMirrorSourceSchema = z.string().regex(
  /^cc-mirror\/[a-z0-9][a-z0-9._-]{0,95}$/,
  "Invalid cc-mirror variant client id"
);
const SourceSchema = z.union([z.enum(SUPPORTED_CLIENT_TYPES), CcMirrorSourceSchema]);

const ClientContributionSchema = z.object({
  client: SourceSchema,
  modelId: z.string().min(1),
  providerId: z.string().optional(),
  tokens: TokenBreakdownSchema,
  cost: NonNegativeNumberSchema,
  messages: NonNegativeIntegerSchema,
  provenance: ClientContributionProvenanceSchema.optional(),
  speedUsage: z.array(SpeedUsageSchema).max(MAX_SPEED_USAGE_ENTRIES).optional(),
  // Match the CLI's Magpie identifier alphabet, not arbitrary gateway metadata.
  routes: z.array(z.string().max(128).regex(/^(group|auto)\/(?!.*:\/\/)[A-Za-z0-9._/:+-]+$/))
    .max(64).transform((routes) => [...new Set(routes)].sort()).optional(),
}).superRefine((contribution, ctx) => {
  const maxRevision = maxSupportedParserRevision(contribution.client);

  if ((contribution.provenance?.schemaVersion ?? 1) > maxRevision) {
    ctx.addIssue({
      code: z.ZodIssueCode.custom,
      path: ["provenance", "schemaVersion"],
      message: `${contribution.client} provenance schemaVersion must be at most ${maxRevision}`,
    });
  }

  if (contribution.speedUsage) {
    const seenPairs = new Set<string>();
    let speedTokens = 0;
    let speedMessages = 0;
    contribution.speedUsage.forEach((entry, entryIndex) => {
      const pair = `${entry.speed}/${entry.source}`;
      if (seenPairs.has(pair)) {
        ctx.addIssue({
          code: z.ZodIssueCode.custom,
          path: ["speedUsage", entryIndex],
          message: `duplicate speedUsage entry ${pair}`,
        });
      }
      seenPairs.add(pair);
      speedTokens += entry.tokens;
      speedMessages += entry.messages;
    });

    const contributionTokens = tokenTotal(contribution.tokens);
    if (speedTokens > contributionTokens) {
      ctx.addIssue({
        code: z.ZodIssueCode.custom,
        path: ["speedUsage"],
        message: `speedUsage tokens (${speedTokens}) exceed contribution tokens (${contributionTokens})`,
      });
    }
    if (speedMessages > contribution.messages) {
      ctx.addIssue({
        code: z.ZodIssueCode.custom,
        path: ["speedUsage"],
        message: `speedUsage messages (${speedMessages}) exceed contribution messages (${contribution.messages})`,
      });
    }
  }
});

const DailyContributionSchema = z.object({
  date: z.string().regex(/^\d{4}-\d{2}-\d{2}$/),
  timestampMs: z.number().int().min(1e12).max(Number.MAX_SAFE_INTEGER).optional(),
  activeTimeMs: z.number().int().min(0).optional(),
  totals: z.object({
    tokens: NonNegativeIntegerSchema,
    cost: NonNegativeNumberSchema,
    messages: NonNegativeIntegerSchema,
  }),
  intensity: NonNegativeIntegerSchema.max(4),
  tokenBreakdown: TokenBreakdownSchema,
  clients: z.array(ClientContributionSchema),
});

const YearSummarySchema = z.object({
  year: z.string().regex(/^\d{4}$/),
  totalTokens: NonNegativeIntegerSchema,
  totalCost: NonNegativeNumberSchema,
  range: z.object({
    start: z.string().regex(/^\d{4}-\d{2}-\d{2}$/),
    end: z.string().regex(/^\d{4}-\d{2}-\d{2}$/),
  }),
});

const DataSummarySchema = z.object({
  totalTokens: NonNegativeIntegerSchema,
  totalCost: NonNegativeNumberSchema,
  totalDays: NonNegativeIntegerSchema,
  activeDays: NonNegativeIntegerSchema,
  averagePerDay: NonNegativeNumberSchema,
  maxCostInSingleDay: NonNegativeNumberSchema,
  clients: z.array(SourceSchema),
  models: z.array(z.string()),
});

const ExportMetaSchema = z.object({
  generatedAt: z.string(),
  version: z.string(),
  dateRange: z.object({
    start: z.string().regex(/^\d{4}-\d{2}-\d{2}$/),
    end: z.string().regex(/^\d{4}-\d{2}-\d{2}$/),
  }),
});

const SubmitDeviceSchema = z.object({
  id: z.string().trim().min(1).max(96).regex(/^[A-Za-z0-9._:-]+$/),
  name: z.string().trim().min(1).max(120).optional(),
});

const ClientManifestCoverageSchema = z.object({
  mode: z.literal("full"),
  start: z.string().regex(/^\d{4}-\d{2}-\d{2}$/),
  end: z.string().regex(/^\d{4}-\d{2}-\d{2}$/),
  missingData: z.literal("tombstone"),
}).superRefine((coverage, ctx) => {
  if (coverage.start > coverage.end) {
    ctx.addIssue({
      code: z.ZodIssueCode.custom,
      path: ["end"],
      message: "coverage end must be on or after start",
    });
  }
});

const ClientManifestEntrySchema = z.object({
  client: SourceSchema,
  parserRevision: NonNegativeIntegerSchema.min(1).max(
    MAX_SUPPORTED_ANY_PROVENANCE_SCHEMA_VERSION
  ),
  coverage: ClientManifestCoverageSchema.optional(),
}).superRefine((entry, ctx) => {
  const maxRevision = maxSupportedParserRevision(entry.client);

  if (entry.parserRevision > maxRevision) {
    ctx.addIssue({
      code: z.ZodIssueCode.custom,
      path: ["parserRevision"],
      message: `${entry.client} parserRevision must be at most ${maxRevision}`,
    });
  }
});

const ClientManifestSchema = z.object({
  schemaVersion: z.literal(1),
  clients: z.array(ClientManifestEntrySchema).min(1),
});

const LEGACY_CLIENT_ALIASES: Record<string, string> = {
  kilocode: "kilo",
};

function normalizeLegacyClientId(id: unknown): unknown {
  if (typeof id === "string" && id in LEGACY_CLIENT_ALIASES) {
    return LEGACY_CLIENT_ALIASES[id];
  }
  return id;
}

/**
 * Normalize legacy payloads:
 * - "sources"/"source" → "clients"/"client" key renames
 * - "kilocode" → "kilo" client ID alias
 * This ensures older CLI versions can still submit data.
 */
function normalizeLegacySources(data: unknown): unknown {
  if (!data || typeof data !== "object") return data;
  const d = { ...(data as Record<string, unknown>) };

  if (d.summary && typeof d.summary === "object") {
    const summary = { ...(d.summary as Record<string, unknown>) };
    if ("sources" in summary && !("clients" in summary)) {
      summary.clients = summary.sources;
      delete summary.sources;
    }
    if (Array.isArray(summary.clients)) {
      summary.clients = summary.clients.map(normalizeLegacyClientId);
    }
    d.summary = summary;
  }

  if (Array.isArray(d.contributions)) {
    d.contributions = (d.contributions as Record<string, unknown>[]).map((c) => {
      if (!c || typeof c !== "object") return c;
      const contrib = { ...c };
      if ("sources" in contrib && !("clients" in contrib)) {
        const items = Array.isArray(contrib.sources) ? contrib.sources : [];
        contrib.clients = (items as Record<string, unknown>[]).map((s) => {
          if (s && typeof s === "object" && "source" in s && !("client" in s)) {
            const { source, ...rest } = s;
            return { client: normalizeLegacyClientId(source), ...rest };
          }
          return s;
        });
        delete contrib.sources;
      }
      if (Array.isArray(contrib.clients)) {
        contrib.clients = (contrib.clients as Record<string, unknown>[]).map((cl) => {
          if (cl && typeof cl === "object" && "client" in cl) {
            return { ...cl, client: normalizeLegacyClientId(cl.client) };
          }
          return cl;
        });
      }
      return contrib;
    });
  }

  if (d.clientManifest && typeof d.clientManifest === "object") {
    const clientManifest = { ...(d.clientManifest as Record<string, unknown>) };
    if (Array.isArray(clientManifest.clients)) {
      clientManifest.clients = (clientManifest.clients as Record<string, unknown>[]).map(
        (entry) => {
          if (entry && typeof entry === "object" && "client" in entry) {
            return { ...entry, client: normalizeLegacyClientId(entry.client) };
          }
          return entry;
        }
      );
    }
    d.clientManifest = clientManifest;
  }

  return d;
}

const TimeMetricsSchema = z.object({
  totalActiveTimeMs: z.number().int().min(0),
  longestContinuousMs: z.number().int().min(0),
  maxConcurrentSessions: z.number().int().min(0),
  sessionCount: z.number().int().min(0),
});

/**
 * Submission-level provenance: distinguishes usage the CLI computed from raw
 * local session files ("cli") from usage recovered out of a third-party
 * aggregate export via `tokens import` ("backfill"). Backfilled aggregates
 * are not independently verifiable the way locally-scanned sessions are.
 *
 * NOTE (https://github.com/junhoyeo/tokscale/issues/888): Phase 1 persistence
 * has landed. The submit route now (a) sets the sticky `submissions.has_backfill`
 * flag when origin === "backfill" (never reset by later live submits), and
 * (b) stamps `origin: "backfill"` into each client's provenance inside
 * `daily_breakdown.source_breakdown`. The flag is surfaced as an
 * "includes imported history" badge on profiles. Segregating backfilled data
 * in RANKING (e.g. excluding it from competitive totals, or a separate
 * "imported" view) is still TODO in the leaderboard queries, so a "backfill"
 * submission must not yet be treated as ranked-equivalent to live CLI usage.
 *
 * Optional, so existing CLIs (which omit it) are unaffected, and excluded from
 * `generateSubmissionHash` below since it is derived metadata.
 */
const SubmissionProvenanceSchema = z.object({
  origin: z.enum(["cli", "backfill"]),
  // Free-form importer id (e.g. "clawdboard"); bounded so it stays a label.
  importer: z.string().trim().min(1).max(64).optional(),
});

/**
 * Rules for a device in the reserved `cloud_` namespace (lib/devices/cloud.ts).
 *
 * A cloud device is one agent session's container, so it may only report the
 * agent that ran there: a Claude Code cloud session reports `claude`, a Codex
 * cloud session `codex`. Anything else in that container was put there, and
 * letting it through would let a container replay a laptop's history for any
 * client under a fresh device. Imported history and authoritative replacement
 * are machine-level operations and are refused here for the same reason.
 */
function validateCloudDeviceSubmission(
  submission: {
    device?: { id: string };
    contributions: Array<{ clients: Array<{ client: string }> }>;
    clientManifest?: { clients: Array<{ client: string; coverage?: unknown }> };
    provenance?: { origin: string };
  },
  ctx: z.RefinementCtx
): void {
  const deviceId = submission.device?.id;
  if (!deviceId || !isReservedCloudDeviceKey(deviceId)) return;

  const cloud = parseCloudDeviceKey(deviceId);
  if (!cloud) {
    ctx.addIssue({
      code: z.ZodIssueCode.custom,
      path: ["device", "id"],
      message: "cloud_ device ids must be cloud_<provider>_<32 hex> for a supported provider",
    });
    return;
  }

  const foreignClients = new Set<string>();
  for (const day of submission.contributions) {
    for (const client of day.clients) {
      if (client.client !== cloud.client) foreignClients.add(client.client);
    }
  }
  for (const entry of submission.clientManifest?.clients ?? []) {
    if (entry.client !== cloud.client) foreignClients.add(entry.client);
    if (entry.coverage) {
      ctx.addIssue({
        code: z.ZodIssueCode.custom,
        path: ["clientManifest"],
        message: "cloud session devices cannot declare replacement coverage",
      });
    }
  }
  if (foreignClients.size > 0) {
    ctx.addIssue({
      code: z.ZodIssueCode.custom,
      path: ["contributions"],
      message: `${cloud.label} devices may only report ${cloud.client} usage (got ${Array.from(foreignClients).sort().join(", ")})`,
    });
  }

  if (submission.provenance?.origin === "backfill") {
    ctx.addIssue({
      code: z.ZodIssueCode.custom,
      path: ["provenance", "origin"],
      message: "cloud session devices cannot submit imported history",
    });
  }
}

const SubmissionDataSchema = z.preprocess(
  normalizeLegacySources,
  z.object({
    meta: ExportMetaSchema,
    device: SubmitDeviceSchema.optional(),
    summary: DataSummarySchema,
    years: z.array(YearSummarySchema),
    contributions: z.array(DailyContributionSchema),
    timeMetrics: TimeMetricsSchema.optional(),
    clientManifest: ClientManifestSchema.optional(),
    provenance: SubmissionProvenanceSchema.optional(),
    // Set only by CLIs that ask before sharing MCP server names (#121). The
    // names themselves are read leniently by `optedInMcpServers`.
    mcpServersOptIn: z.boolean().optional(),
  }).superRefine((submission, ctx) => {
    validateCloudDeviceSubmission(submission, ctx);

    const clientRevisions = new Map<string, number>();

    submission.contributions.forEach((day, dayIndex) => {
      day.clients.forEach((client, clientIndex) => {
        const revision = client.provenance?.schemaVersion ?? 1;
        const existingRevision = clientRevisions.get(client.client);

        if (existingRevision == null) {
          clientRevisions.set(client.client, revision);
        } else if (existingRevision !== revision) {
          ctx.addIssue({
            code: z.ZodIssueCode.custom,
            path: [
              "contributions",
              dayIndex,
              "clients",
              clientIndex,
              "provenance",
              "schemaVersion",
            ],
            message: `${client.client} provenance schemaVersion must be consistent across the submission`,
          });
        }
      });
    });

    const manifestClients = new Map<string, number>();
    if (submission.clientManifest) {
      if (!submission.device) {
        ctx.addIssue({
          code: z.ZodIssueCode.custom,
          path: ["clientManifest"],
          message: "clientManifest requires device metadata",
        });
      }

      submission.clientManifest.clients.forEach((entry, manifestIndex) => {
        if (manifestClients.has(entry.client)) {
          ctx.addIssue({
            code: z.ZodIssueCode.custom,
            path: ["clientManifest", "clients", manifestIndex, "client"],
            message: `clientManifest contains duplicate client ${entry.client}`,
          });
          return;
        }
        manifestClients.set(entry.client, entry.parserRevision);

        const clientContributions = submission.contributions.flatMap((day, dayIndex) =>
          day.clients
            .filter((client) => client.client === entry.client)
            .map((client) => ({ client, date: day.date, dayIndex }))
        );

        if (entry.coverage && clientContributions.length === 0) {
          ctx.addIssue({
            code: z.ZodIssueCode.custom,
            path: ["clientManifest", "clients", manifestIndex, "coverage"],
            message: `full coverage for ${entry.client} requires at least one submitted contribution`,
          });
        }

        for (const contribution of clientContributions) {
          const revision = contribution.client.provenance?.schemaVersion ?? 1;
          if (revision !== entry.parserRevision) {
            ctx.addIssue({
              code: z.ZodIssueCode.custom,
              path: ["clientManifest", "clients", manifestIndex, "parserRevision"],
              message: `${entry.client} manifest revision must match contribution revision ${revision}`,
            });
            break;
          }
          if (
            entry.coverage &&
            (contribution.date < entry.coverage.start || contribution.date > entry.coverage.end)
          ) {
            ctx.addIssue({
              code: z.ZodIssueCode.custom,
              path: ["clientManifest", "clients", manifestIndex, "coverage"],
              message: `${entry.client} contribution ${contribution.date} is outside declared coverage`,
            });
            break;
          }
        }
      });
    }

    for (const [client, revision] of clientRevisions) {
      if (revision > 1 && manifestClients.get(client) !== revision) {
        ctx.addIssue({
          code: z.ZodIssueCode.custom,
          path: ["clientManifest", "clients"],
          message: `${client} revision ${revision} requires a matching clientManifest entry`,
        });
      }
    }
  })
);

export type SubmissionData = z.infer<typeof SubmissionDataSchema>;

type TokenBreakdown = SubmissionData["contributions"][number]["tokenBreakdown"];

// ============================================================================
// VALIDATION FUNCTIONS
// ============================================================================

interface ValidationResult {
  valid: boolean;
  errors: string[];
  warnings: string[];
  data?: SubmissionData;
}

function tokenTotal(tokens: TokenBreakdown): number {
  return tokens.input + tokens.output + tokens.cacheRead + tokens.cacheWrite + tokens.reasoning;
}

function exceedsTolerance(
  actual: number,
  expected: number,
  relativeTolerance: number,
  absoluteTolerance: number
): boolean {
  return Math.abs(actual - expected) > Math.max(Math.abs(expected) * relativeTolerance, absoluteTolerance);
}

// Cursor legacy carve-out: Cursor's pre-2025-05 usage exports include rows
// whose model id is `premium-tool-call`. These rows are billed per tool
// invocation and carry no token attribution at all (input/output/cache
// columns are empty in the CSV). They legitimately have cost > 0 with every
// token field equal to 0, so the "Cost submitted without tokens" sanity
// check must skip them — otherwise any user with historical Cursor data
// (even a few cents' worth) is permanently locked out of submitting.
const CURSOR_LEGACY_TOKENLESS_MODELS: ReadonlySet<string> = new Set([
  "premium-tool-call",
]);

type ClientLike = {
  client: string;
  modelId: string;
  providerId?: string;
  tokens: TokenBreakdown;
  cost: number;
};

function isLegacyTokenlessCursorClient(client: ClientLike): boolean {
  return (
    client.client === "cursor" &&
    CURSOR_LEGACY_TOKENLESS_MODELS.has(client.modelId) &&
    tokenTotal(client.tokens) === 0
  );
}

function formatTokenBreakdown(tokens: TokenBreakdown): string {
  return (
    `input=${tokens.input}, output=${tokens.output}, ` +
    `cacheRead=${tokens.cacheRead}, cacheWrite=${tokens.cacheWrite}, ` +
    `reasoning=${tokens.reasoning}`
  );
}

function formatCost(cost: number): string {
  return `$${cost.toFixed(4)}`;
}

function describeTokenlessOffenders(clients: ClientLike[]): string {
  return clients
    .filter((c) => c.cost > 0 && tokenTotal(c.tokens) === 0)
    .map((c) => {
      const provider = c.providerId ? ` (provider=${c.providerId})` : "";
      return `${c.client}/${c.modelId}${provider} cost=${formatCost(c.cost)}`;
    })
    .join("; ");
}

/**
 * The MCP server names a submission may store, or `null` to store none.
 *
 * Names count only when the payload carries `mcpServersOptIn: true`, which the
 * CLI sends only after the user opted in (`tokens mcp-names enable` or
 * `--include-mcp`). CLIs from before that opt-in existed uploaded every
 * configured name by default and never send the signal, so their names are
 * dropped here — and since a local submit replaces the stored list, the next
 * submit from one of them clears whatever was stored. See #121.
 */
export function optedInMcpServers(rawData: unknown): string[] | null {
  if (rawData == null || typeof rawData !== "object") return null;
  const raw = rawData as Record<string, unknown>;
  if (raw.mcpServersOptIn !== true || !Array.isArray(raw.mcpServers)) {
    return null;
  }
  const names = raw.mcpServers.filter(
    (s): s is string => typeof s === "string" && s.length > 0,
  );
  return names.length > 0 ? names : null;
}

/**
 * Validate submission data (Level 1 validation)
 */
export function validateSubmission(data: unknown): ValidationResult {
  const errors: string[] = [];
  const warnings: string[] = [];

  // Step 1: Schema validation
  const parseResult = SubmissionDataSchema.safeParse(data);
  if (!parseResult.success) {
    return {
      valid: false,
      errors: parseResult.error.issues.map(
        (e: z.ZodIssue) => `${e.path.join(".")}: ${e.message}`
      ),
      warnings: [],
    };
  }

  const submission = parseResult.data;

  // Step 2: No future dates
  // The CLI dates each day in the account's pinned bucketing timezone — one
  // IANA zone detected once and persisted, so travel and a second machine do
  // not move the boundary (cli/tokens-core/src/bucket_tz.rs, issue #15). It is
  // not `chrono::Local`, which is what this comment used to claim. The server
  // has no idea which zone that is, so it validates against UTC and allows a
  // 2-day buffer for:
  //   1. Max timezone offset (UTC+14 = ~14 hours ahead)
  //   2. Date boundary edge cases from session aggregation
  //   3. Clock skew between client and server
  // Security note: allows submitting "tomorrow's" data, but trust model already
  // relies on self-reported data without cryptographic proof.
  // See: https://github.com/missuo/tokens/issues/318
  // See: https://github.com/missuo/tokens/issues/334
  const now = new Date();
  const maxDate = new Date(now.getTime() + 2 * 24 * 60 * 60 * 1000);
  const maxDateStr = maxDate.toISOString().split("T")[0];

  if (submission.meta.dateRange.end > maxDateStr) {
    errors.push(`Date range extends into the future: ${submission.meta.dateRange.end}`);
  }

  for (const day of submission.contributions) {
    if (day.date > maxDateStr) {
      errors.push(`Future date found in contributions: ${day.date}`);
    }
  }

  // Step 3: Mathematical consistency and sanity checks

  // 3a. Summary totals should match sum of contributions
  const calculatedTotalTokens = submission.contributions.reduce(
    (sum, day) => sum + day.totals.tokens,
    0
  );
  const calculatedTotalCost = submission.contributions.reduce(
    (sum, day) => sum + day.totals.cost,
    0
  );

  // Allow small tolerance for floating point and legacy rounding.
  const tokenDiff = Math.abs(calculatedTotalTokens - submission.summary.totalTokens);
  const costDiff = Math.abs(calculatedTotalCost - submission.summary.totalCost);

  if (tokenDiff > submission.summary.totalTokens * 0.01 && tokenDiff > 100) {
    errors.push(
      `Token total mismatch: summary=${submission.summary.totalTokens}, calculated=${calculatedTotalTokens}`
    );
  }

  if (costDiff > submission.summary.totalCost * 0.01 && costDiff > 0.1) {
    errors.push(
      `Cost total mismatch: summary=${submission.summary.totalCost.toFixed(2)}, calculated=${calculatedTotalCost.toFixed(2)}`
    );
  }

  if (submission.summary.totalCost > 0 && submission.summary.totalTokens === 0) {
    // Cursor legacy: subtract premium-tool-call cost before the tokenless-cost
    // detection so a legacy charge cannot trip the error.
    const allClients: ClientLike[] = submission.contributions.flatMap(
      (d) => d.clients
    );
    const legacyCost = allClients
      .filter(isLegacyTokenlessCursorClient)
      .reduce((sum, c) => sum + c.cost, 0);
    const checkableCost = Math.max(0, submission.summary.totalCost - legacyCost);

    if (checkableCost > LEGACY_COST_FLOAT_EPSILON) {
      const offenders = describeTokenlessOffenders(
        allClients.filter((c) => !isLegacyTokenlessCursorClient(c))
      );
      const detail =
        `cost=${formatCost(submission.summary.totalCost)}, total tokens=0` +
        (offenders ? `; offending clients: ${offenders}` : "");
      errors.push(`Submission summary: Cost submitted without tokens (${detail})`);
    }
  }

  // 3b. Active days should match
  const activeDays = submission.contributions.filter((d) => d.totals.tokens > 0).length;
  if (activeDays !== submission.summary.activeDays) {
    warnings.push(
      `Active days mismatch: summary=${submission.summary.activeDays}, calculated=${activeDays}`
    );
  }

  // 3c. Day token breakdown should sum to totals
  for (const day of submission.contributions) {
    {
      // Cursor legacy: subtract premium-tool-call cost before both sanity
      // caps so legacy charges that share a day with normal token-bearing
      // usage cannot inflate the cost-per-million ratio either.
      const legacyCost = day.clients
        .filter(isLegacyTokenlessCursorClient)
        .reduce((sum, c) => sum + c.cost, 0);
      const checkableCost = Math.max(0, day.totals.cost - legacyCost);

      if (day.totals.cost > 0 && day.totals.tokens === 0) {
        if (checkableCost > LEGACY_COST_FLOAT_EPSILON) {
          const offenders = describeTokenlessOffenders(
            day.clients.filter((c) => !isLegacyTokenlessCursorClient(c))
          );
          const detail =
            `cost=${formatCost(day.totals.cost)}, total tokens=0` +
            (offenders ? `; offending clients: ${offenders}` : "");
          errors.push(`Day ${day.date}: Cost submitted without tokens (${detail})`);
        }
      }
    }

    const dayBreakdownTokens = tokenTotal(day.tokenBreakdown);
    if (exceedsTolerance(dayBreakdownTokens, day.totals.tokens, TOKEN_RELATIVE_TOLERANCE, TOKEN_ABSOLUTE_TOLERANCE)) {
      errors.push(
        `Day ${day.date}: token breakdown (${dayBreakdownTokens}) does not match total (${day.totals.tokens})`
      );
    }

    // Check clients sum to day totals. The route persists client rows and then
    // recalculates totals from them, so mismatches must not remain warnings.
    if (day.clients.length > 0) {
      const clientsTokenSum = day.clients.reduce((sum, c) => {
        const t = c.tokens;
        return sum + tokenTotal(t);
      }, 0);
      const clientsCostSum = day.clients.reduce((sum, c) => sum + c.cost, 0);

      if (exceedsTolerance(clientsTokenSum, day.totals.tokens, TOKEN_RELATIVE_TOLERANCE, TOKEN_ABSOLUTE_TOLERANCE)) {
        errors.push(
          `Day ${day.date}: client tokens (${clientsTokenSum}) do not match total (${day.totals.tokens})`
        );
      }

      if (exceedsTolerance(clientsCostSum, day.totals.cost, COST_RELATIVE_TOLERANCE, COST_ABSOLUTE_TOLERANCE)) {
        errors.push(
          `Day ${day.date}: client cost (${clientsCostSum.toFixed(2)}) does not match total (${day.totals.cost.toFixed(2)})`
        );
      }
    }

    for (const client of day.clients) {
      const clientTokens = tokenTotal(client.tokens);

      if (client.cost > 0 && clientTokens === 0) {
        if (!isLegacyTokenlessCursorClient(client)) {
          const provider = client.providerId
            ? ` (provider=${client.providerId})`
            : "";
          errors.push(
            `Client ${client.client}/${client.modelId}${provider} on ${day.date}: ` +
              `Cost submitted without tokens ` +
              `(cost=${formatCost(client.cost)}, tokens={${formatTokenBreakdown(client.tokens)}})`
          );
        }
      }
    }
  }

  // 3d. Dates should be in order and within date range
  const sortedDates = [...submission.contributions].sort((a, b) =>
    a.date.localeCompare(b.date)
  );

  if (sortedDates.length > 0) {
    const firstDate = sortedDates[0].date;
    const lastDate = sortedDates[sortedDates.length - 1].date;

    if (firstDate < submission.meta.dateRange.start) {
      warnings.push(
        `Contribution date ${firstDate} is before dateRange.start ${submission.meta.dateRange.start}`
      );
    }

    if (lastDate > submission.meta.dateRange.end) {
      warnings.push(
        `Contribution date ${lastDate} is after dateRange.end ${submission.meta.dateRange.end}`
      );
    }
  }

  // 3e. No duplicate dates
  const dateSet = new Set<string>();
  for (const day of submission.contributions) {
    if (dateSet.has(day.date)) {
      errors.push(`Duplicate date found: ${day.date}`);
    }
    dateSet.add(day.date);
  }

  // 3f. Year summaries should be reasonable
  for (const year of submission.years) {
    const yearDays = submission.contributions.filter((d) =>
      d.date.startsWith(year.year)
    );
    const yearTokens = yearDays.reduce((sum, d) => sum + d.totals.tokens, 0);

    if (Math.abs(yearTokens - year.totalTokens) > year.totalTokens * 0.01 && yearTokens > 1000) {
      warnings.push(
        `Year ${year.year} token mismatch: summary=${year.totalTokens}, calculated=${yearTokens}`
      );
    }
  }

  return {
    valid: errors.length === 0,
    errors,
    warnings,
    data: errors.length === 0 ? submission : undefined,
  };
}

/**
 * Generate a content hash for the submitted usage payload.
 *
 * generatedAt is intentionally excluded so an idempotent resubmit of the same
 * usage data keeps the same hash even when the export timestamp changes.
 */
export function generateSubmissionHash(data: SubmissionData): string {
  const content = JSON.stringify({
    meta: {
      dateRange: data.meta.dateRange,
    },
    // Which durable device bucket is being replaced. Legacy no-device payloads
    // omit this key entirely (JSON.stringify skips undefined), preserving prior
    // hash behavior for clients that don't send device metadata.
    deviceId: data.device?.id,
    summary: {
      totalTokens: data.summary.totalTokens,
      totalCost: data.summary.totalCost,
      totalDays: data.summary.totalDays,
      activeDays: data.summary.activeDays,
      averagePerDay: data.summary.averagePerDay,
      maxCostInSingleDay: data.summary.maxCostInSingleDay,
      clients: data.summary.clients.slice().sort(),
      models: data.summary.models.slice().sort(),
    },
    years: data.years
      .map((year) => ({
        year: year.year,
        totalTokens: year.totalTokens,
        totalCost: year.totalCost,
        range: year.range,
      }))
      .sort((a, b) => a.year.localeCompare(b.year)),
    contributions: data.contributions
      .map((day) => ({
        date: day.date,
        timestampMs: day.timestampMs ?? null,
        totals: day.totals,
        intensity: day.intensity,
        tokenBreakdown: day.tokenBreakdown,
        clients: day.clients
          .map((client) => ({
            client: client.client,
            modelId: client.modelId,
            providerId: client.providerId ?? null,
            tokens: client.tokens,
            cost: client.cost,
            messages: client.messages,
            // provenance intentionally excluded: it is derived metadata that can
            // be back-filled without changing usage data, so it must not affect
            // idempotency. Hash ordering starts with client/providerId/modelId.
            //
            // speedUsage participates only when nonempty, in canonical
            // (speed, source) order. When absent or empty the key is undefined
            // and JSON.stringify omits it, so legacy hashes are unchanged.
            speedUsage: mergeSpeedUsage(client.speedUsage),
            routes: client.routes?.length ? client.routes : undefined,
          }))
          .sort((a, b) =>
            `${a.client}\u0000${a.providerId ?? ""}\u0000${a.modelId}`.localeCompare(
              `${b.client}\u0000${b.providerId ?? ""}\u0000${b.modelId}`
            ) ||
            // Tie-break on optional metadata, retaining legacy stable-sort order.
            JSON.stringify(a.speedUsage ?? []).localeCompare(
              JSON.stringify(b.speedUsage ?? [])
            ) || JSON.stringify(a.routes ?? []).localeCompare(JSON.stringify(b.routes ?? []))
          ),
      }))
      .sort((a, b) => a.date.localeCompare(b.date)),
  });

  return createHash("sha256").update(content).digest("hex");
}
