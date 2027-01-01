<div align="center">
  <img src="web/public/brand/tokens-mark-rounded.png" width="76" alt="" />
  <h1>Tokens</h1>
  <p><strong>The leaderboard for AI coding usage.</strong></p>
  <p>
    <a href="https://tokens.ci/leaderboard">Leaderboard</a> ·
    <a href="https://tokens.ci/docs">Docs</a> ·
    <a href="https://tokens.ci/shame">Hall of Shame</a>
  </p>
</div>

---

You already burn tokens all day. **[tokens.ci](https://tokens.ci)** turns that into
a public standing: how much you ran through today, how it splits across clients
and models, and where you rank against everyone else doing the same thing.

```sh
bunx tokens-cli@latest login
```

## iOS app

<a href="https://apps.apple.com/app/id6793029466">
  <img src="https://img.shields.io/badge/App%20Store-Download-000000?style=for-the-badge&logo=apple&logoColor=white" alt="Download on the App Store" height="34" />
</a>

Your rank and usage on your phone, without opening a browser — share cards
rendered on device, plus Home screen and Lock screen widgets for the day's
tokens, your running total and your rank.

There is no sign-in. You enter a GitHub username and the app reads that public
profile, so enter your own or the widgets will show someone else's usage.

## Languages

The site is available in English, Simplified Chinese and Japanese. English is
the default and carries no prefix, so every existing link keeps working; the
other languages live under `/zh-CN/…` and `/ja/…`, and the switcher in the
header moves you to the same page in the other language rather than to the
home page.

The prefix is not cosmetic. HTML is cached at Cloudflare's edge by URL, so a
scheme where one URL renders different bytes based on a cookie would let
whichever request arrived first decide the language for everyone behind it.
With a prefix in the URL, `/zh-CN/leaderboard` and `/leaderboard` are simply two
documents.

To add a language:

1. Add the locale to `LOCALES` and `LOCALE_LABELS` in
   `web/src/lib/i18n/config.ts`.
2. Copy `web/src/lib/i18n/messages/*/en.ts` to the new locale directory under
   `web/src/lib/i18n/messages/<namespace>/` and translate the values. Keys you
   leave out fall back to English at runtime, so a partial catalogue is usable.
3. Add the two prefixed entries (`/<locale>` and `/<locale>/:path*`) to the
   matcher in `web/src/middleware.ts`.

Messages are ICU: `{name}` for values, `{count, plural, one {…} other {…}}` for
counts, and `richText()` from `web/src/lib/i18n/rich.tsx` when a sentence has to
contain a link. Numbers and relative times go through `Intl` — see
`web/src/lib/format.ts`.

The CLI is English unless you ask otherwise: `--lang`, then `TOKENS_LANG`, then
`language` in `settings.json`. The system locale (`LANG`, `LC_ALL`) is never
consulted, and `--json` output is always English. `tokens --lang ja status`
renders one run in Japanese without changing anything stored.

Share cards follow the same rule: `/api/og?locale=ja` draws the Japanese card
and the URL is the cache key, so each language is its own immutable entry. An
absent or unknown `locale` renders English, which is what every card minted
before this existed already asks for.

## Why this repository is public

So you can check what we send.

The CLI reads the session files your AI clients already write to disk, totals
them locally, and uploads **only the totals** — token counts, model names,
client names, timestamps. Prompts, completions, file contents and paths never
leave your machine.

You do not have to take that on faith. The whole pipeline is here:

- `cli/tokens-core/src/sessions/` — one parser per client, showing exactly which
  fields are read out of each session file
- `cli/tokens-core/src/aggregator.rs` — how those reads become daily totals
- `cli/tokens-cli/src/main.rs` — the submit path; `build_submit_payload` is the
  one function that assembles the payload, for both a real submit and a dry run

`tokens submit --dry-run` summarizes what would be uploaded without uploading
it; `tokens submit --dry-run --json` prints the exact JSON payload.

**MCP server names are opt-in.** By default no MCP information is sent. Run
`tokens mcp-names enable` (or pass `--include-mcp` to one submit) to include the
*names* — never commands, URLs, credentials or env values — of the MCP servers
configured for the clients that submission covers (Claude Code
`~/.claude/.mcp.json`, Cursor `~/.cursor/mcp.json`, Kiro
`~/.kiro/settings/mcp.json`, OpenCode skills). They are shown publicly on your
profile. `tokens mcp-names disable` turns it off, and the next submit clears the
stored list; `tokens mcp-names status` shows the setting and the files read.

If your gateway adds routing prefixes to model IDs, list those prefixes in
`~/.config/tokens/settings.json` (or `$TOKENS_CONFIG_DIR/settings.json`):

```json
{
  "modelIdPrefixesToStrip": ["gateway-a/", "gateway-b/"]
}
```

This list is empty by default. Matching is case-insensitive; the longest matching
prefix is removed once before the existing model normalization. Empty prefixes
are ignored, and removal cannot produce an empty ID. Unlisted namespaces remain
distinct. The rule affects local grouping and uploaded model IDs, unlike the
presentation-only `modelAliases` setting. Pricing, token counts, costs, and raw
session files and caches are unchanged. Subsequent submissions apply the rule to
historical usage too. Use the same rules on devices that submit the same usage;
changing the rules changes uploaded model identity.

We are not asking anyone to run their own copy. This repo exists to be read.

## Supported clients

Tokens automatically detects these clients once they have written sessions.

|  |  |  |  |
|---|---|---|---|
| <img src=".github/assets/client-amp.png" width="16" height="16" alt="" /> Amp | <img src=".github/assets/client-antigravity.png" width="16" height="16" alt="" /> Antigravity | <img src=".github/assets/client-antigravity.png" width="16" height="16" alt="" /> Antigravity CLI | <img src=".github/assets/client-claude.jpg" width="16" height="16" alt="" /> Claude Code |
| <img src=".github/assets/client-cline.png" width="16" height="16" alt="" /> Cline | <img src=".github/assets/client-codebuddy.png" width="16" height="16" alt="" /> CodeBuddy | <img src=".github/assets/client-codebuff.png" width="16" height="16" alt="" /> Codebuff | <img src=".github/assets/client-openai.jpg" width="16" height="16" alt="" /> Codex CLI |
| <img src=".github/assets/client-commandcode.png" width="16" height="16" alt="" /> Command Code | <img src=".github/assets/client-copilot.jpg" width="16" height="16" alt="" /> Copilot | <img src=".github/assets/client-crush.png" width="16" height="16" alt="" /> Crush | <img src=".github/assets/client-cursor.jpg" width="16" height="16" alt="" /> Cursor |
| <img src=".github/assets/client-devin.jpg" width="16" height="16" alt="" /> Devin CLI | <img src=".github/assets/client-devin.jpg" width="16" height="16" alt="" /> Devin Desktop | <img src=".github/assets/client-droid.png" width="16" height="16" alt="" /> Droid | <img src=".github/assets/client-fx.png" width="16" height="16" alt="" /> Fx |
| <img src=".github/assets/client-gemini.png" width="16" height="16" alt="" /> Gemini CLI | <img src=".github/assets/client-goose.png" width="16" height="16" alt="" /> Goose | <img src=".github/assets/client-grok.png" width="16" height="16" alt="" /> Grok Build | <img src=".github/assets/client-hermes.png" width="16" height="16" alt="" /> Hermes Agent |
| <img src=".github/assets/client-jcode.png" width="16" height="16" alt="" /> Jcode | <img src=".github/assets/client-junie.png" width="16" height="16" alt="" /> Junie | <img src=".github/assets/client-kilocode.png" width="16" height="16" alt="" /> Kilo | <img src=".github/assets/client-generic.svg" width="16" height="16" alt="" /> Kilo CLI |
| <img src=".github/assets/client-kimi.png" width="16" height="16" alt="" /> Kimi | <img src=".github/assets/client-kiro.jpg" width="16" height="16" alt="" /> Kiro | <img src=".github/assets/client-micode.jpg" width="16" height="16" alt="" /> MiMo Code | <img src=".github/assets/client-mux.png" width="16" height="16" alt="" /> Mux |
| <img src=".github/assets/client-openclaw.jpg" width="16" height="16" alt="" /> OpenClaw | <img src=".github/assets/client-opencode.png" width="16" height="16" alt="" /> OpenCode | <img src=".github/assets/client-opencodereview.png" width="16" height="16" alt="" /> OpenCodeReview | <img src=".github/assets/client-orca.png" width="16" height="16" alt="" /> Orca |
| <img src=".github/assets/client-pi.png" width="16" height="16" alt="" /> Pi | <img src=".github/assets/client-qwen.png" width="16" height="16" alt="" /> Qwen | <img src=".github/assets/client-generic.svg" width="16" height="16" alt="" /> Reasonix | <img src=".github/assets/client-roocode.png" width="16" height="16" alt="" /> Roo Code |
| <img src=".github/assets/client-paseo.svg" width="16" height="16" alt="" /> Paseo | <img src=".github/assets/client-generic.svg" width="16" height="16" alt="" /> Qoder | <img src=".github/assets/client-trae.png" width="16" height="16" alt="" /> Trae | <img src=".github/assets/client-kwwk.png" width="16" height="16" alt="" /> kwwk |
| <img src=".github/assets/client-warp.png" width="16" height="16" alt="" /> Warp | <img src=".github/assets/client-workbuddy.png" width="16" height="16" alt="" /> WorkBuddy | <img src=".github/assets/client-zcode.png" width="16" height="16" alt="" /> ZCode | <img src=".github/assets/client-zed.webp" width="16" height="16" alt="" /> Zed Agent |
| <img src=".github/assets/client-trae.png" width="16" height="16" alt="" /> TRAE CLI | <img src=".github/assets/client-cindy.png" width="16" height="16" alt="" /> Cindy | <img src=".github/assets/client-generic.svg" width="16" height="16" alt="" /> Gajae Code | <img src=".github/assets/client-mizar.svg" width="16" height="16" alt="" /> Mizar |
| <img src=".github/assets/client-freehand.svg" width="16" height="16" alt="" /> Freehand | <img src=".github/assets/client-generic.svg" width="16" height="16" alt="" /> Mistral Vibe | <img src=".github/assets/client-raven.png" width="16" height="16" alt="" /> Raven | <img src=".github/assets/client-raycast-agents.png" width="16" height="16" alt="" /> Raycast Agents |
| <img src=".github/assets/client-generic.svg" width="16" height="16" alt="" /> Alma | <img src=".github/assets/client-zhanlu.svg" width="16" height="16" alt="" /> Zhanlu (湛卢) | <img src=".github/assets/client-ada.svg" width="16" height="16" alt="" /> Ada | |

<details>
<summary>Where each one stores its data</summary>

| Client | Data location |
|---|---|
| [Claude Code](https://docs.anthropic.com/en/docs/claude-code) | `~/.claude/projects/`, `~/.claude/transcripts/` |
| [Codex CLI](https://github.com/openai/codex) | `~/.codex/sessions/` |
| [OpenCode](https://github.com/sst/opencode) | `~/.local/share/opencode/opencode.db` (1.2+) or `~/.local/share/opencode/storage/message/` |
| [Cursor CLI and IDE](https://cursor.com/) | Account usage cached at `~/.config/tokens/cursor-cache/usage*.json` (legacy CSV also supported) |
| [Copilot CLI](https://docs.github.com/en/copilot) | `~/.copilot/otel/*.jsonl` |
| [Gemini CLI](https://github.com/google-gemini/gemini-cli) | `~/.gemini/tmp/*/chats/*.json` |
| [Kimi CLI](https://github.com/MoonshotAI/kimi-cli) | `~/.kimi/sessions/` |
| [Qoder / Qoder CN](https://qoder.com/) | `~/.qoder/projects/` and `~/.qoder-cn/projects/` (override with `QODER_CONFIG_DIR` / `QODERCN_CONFIG_DIR`), `~/.qoder{,-cn}/logs/sessions/**/segments/`, plus the IDE's `SharedClientCache/cache/db/local.db` |
| [Qwen CLI](https://github.com/QwenLM/qwen-cli) | `~/.qwen/projects/` |
| Reasonix | `~/.reasonix/stats/*.jsonl` (override via `REASONIX_STATE_HOME` or `REASONIX_HOME`) |
| [Amp](https://ampcode.com/) | `tokens amp sync` → `~/.config/tokens/amp-cache/threads/` (current Amp keeps threads on ampcode.com); older releases' `~/.local/share/amp/threads/` |
| [Droid](https://factory.ai/) | `~/.factory/sessions/` |
| [Cline](https://github.com/cline/cline) | VS Code globalStorage tasks, or `~/.cline/data/sessions/` for the Cline CLI / desktop |
| [Roo Code](https://github.com/RooCodeInc/Roo-Code) | VS Code globalStorage tasks |
| [Kilo](https://github.com/Kilo-Org/kilocode) | VS Code globalStorage tasks |
| [Kilo CLI](https://github.com/nicepkg/kilo) | `~/.local/share/kilo/kilo.db` |
| [Crush](https://crush.ai/) | `$XDG_DATA_HOME/crush/projects.json` |
| [Goose](https://github.com/aaif-goose/goose) | `~/.local/share/goose/sessions/sessions.db` |
| [Mux](https://github.com/coder/mux) | `~/.mux/sessions/` |
| [Pi](https://github.com/badlogic/pi-mono) | `~/.pi/agent/sessions/`, `~/.omp/agent/sessions/` |
| [kwwk](https://github.com/yellowplushq/kwwk) | `~/.kwwk/sessions/`. Programs embedding kwwk that keep a `.kwwk-sessions/` directory per task: add the parent of those task directories to `scanner.extraScanPaths.kwwk` (or `TOKENS_EXTRA_DIRS=kwwk:<dir>`); only session directories are read, not the code next to them |
| [Zed Agent](https://zed.dev/docs/ai/agent-panel) | `~/.local/share/zed/threads/threads.db` |
| Kiro | `~/.kiro/sessions/cli/`, `~/.local/share/kiro-cli/data.sqlite3` |
| [Warp](https://www.warp.dev/) / Oz | `tokens warp sync` → `~/.config/tokens/warp-cache/usage.json` |
| [Trae](https://www.trae.ai/) | `tokens trae sync` → `~/.config/tokens/trae-cache/sessions/` (international account usage API). The Trae / Trae CN desktop apps keep chat in an encrypted `ModularData/ai-agent/database.db` and write no readable token counts |
| [TRAE CLI](https://docs.trae.cn/cli_get-started-with-trae-cli) | 2.0: `~/.trae/cli/sessions/` and `~/.trae/cli/archived_sessions/` (override with `TRAE_HOME` / `TRAECLI_HOME`); legacy v1 (CoCo): `~/Library/Caches/coco/sessions/`, `~/.cache/coco/sessions/`, `%LOCALAPPDATA%\coco\sessions\` (`traces.jsonl`) |
| [Antigravity](https://antigravity.google/) | `~/.gemini/antigravity/conversations/*.db`, `~/.gemini/antigravity-insiders/conversations/*.db` (current builds); older builds via `tokens antigravity sync` → `~/.config/tokens/antigravity-cache/sessions/` |
| ARTEX | Read-only PostgreSQL usage ledger, using the absolute `config.json` path in `TOKENS_ARTEX_CONFIG` and the bundled `pgsql/bin/psql` or a `psql` on `PATH`. Use `tokens submit -c artex --dry-run` to preview the recorded history. |
| [Raycast Agents](https://www.raycast.com/agents) | macOS: reads only `ai_token_usage` in `~/Library/Application Support/com.raycast.agents/agents.db`. Embedded provider sessions are not additional Codex or Claude usage. Preview with `tokens submit -c raycast-agents --dry-run`. |
| [New API](https://github.com/QuantumNous/new-api) | Read-only PostgreSQL `public.logs` consume rows (`type = 2`), restricted to the required positive integer `user_id` in the config (the New API account ID, not the database login). Set `TOKENS_NEW_API_CONFIG` to an absolute JSON file with `user_id`, `database.host`, `database.port`, `database.user`, and `database.dbname` (`password` and `sslmode` optional). Missing or invalid `user_id` fails closed; there is no all-users mode. `psql` comes from `pgsql/bin` next to that file, or from `PATH`. Gateway traffic can duplicate a client Tokens already counts. Preview with `tokens submit -c new-api --dry-run`, and pass `-c new-api` when you want that ledger submitted. Reads stream in 100-row cursor batches with a 1 MiB row limit, a 256 MiB total-output limit, a 1,000,000-row limit, and a 20-second deadline; any error discards the entire scan. |
| [OpenClaw](https://openclaw.ai/) | `~/.openclaw/agents/` |
| [Codebuff](https://codebuff.com/) | `~/.config/manicode/` |
| [Hermes](https://github.com/NousResearch/hermes-agent) | `$HERMES_HOME/state.db` |
| [Synthetic](https://synthetic.new/) | Re-attributed via `hf:` model prefix or `synthetic` provider |
| [Fx](https://github.com/vercel-labs/fx) | `~/.fx/sessions/<sessionId>/usage-v2.json` (per-session aggregates) |
| [Mizar](https://github.com/Mieluoxxx/Mizar) | `~/.mizar/sessions/<encoded-cwd>/<timestamp>_<sessionId>.jsonl` (override with `MIZAR_SESSIONS_DIR` or `MIZAR_HOME`) |
| [Freehand](https://github.com/microsoft/FreeHand) | `~/.freehand/sessions/<sessionId>/` with per-call usage in `~/.freehand/trace/<sessionId>/` (override with `FREEHAND_HOME`) |
| Grok Build | `~/.grok/sessions/*/*/updates.jsonl`, `~/.grok/agent-host/sessions/*/usage.json`, and `~/.grok/logs/unified.jsonl` (override with `GROK_HOME`) |
| [Mistral Vibe](https://github.com/mistralai/mistral-vibe) (`--client vibe`) | `~/.vibe/logs/session/unified/<sessionId>/` (override with `VIBE_HOME`). Both `vibe` and `vibe-acp` write usage to `journal/*.jsonl`. Dates come from the matching generation manifest or, if unavailable, session metadata. |
| [Raven](https://github.com/EverMind-AI/Raven) | `$RAVEN_HOME/telemetry/usage-*.jsonl` (defaults to `~/.raven/telemetry/usage-*.jsonl`) |
| [Ada](https://github.com/miantiao-me/ada) | `$ADA_DB`, or `$XDG_DATA_HOME/ada/ada.db` (default `~/.local/share/ada/ada.db`). Counts saved replies, titles, context compactions, reviews and session-bound plugin calls, including sub-agents. Calls with the same message ID count once across forks and clones. |
| [Alma](https://alma.now/) | `~/Library/Application Support/alma/chat_threads.db` (macOS), `%APPDATA%\alma\chat_threads.db` (Windows), `$XDG_CONFIG_HOME/alma/chat_threads.db` (Linux desktop), or `$ALMA_DATA_DIR/chat_threads.db` / `$XDG_DATA_HOME/alma/chat_threads.db` (`alma-server`). Reads both `usage_records` and `aux_usage_records`. |
| Zhanlu (湛卢) | `$XDG_DATA_HOME/zhanlu/zhanlu.db` (or `zhanlu-<channel>.db` for non-release channels; defaults to `~/.local/share/zhanlu/`). Zhanlu is an OpenCode fork and uses OpenCode's SQLite schema (v1 `message` + v2 `session_message`). Extra databases outside the data dir can be pinned with `scanner.zhanluDbPaths`. |

</details>

`--client claude` means Claude Code. Chats in the Claude web, desktop and mobile
apps, Projects included, are not counted: the apps keep no local per-message
token counts, and tokens does not read your claude.ai account. Claude Code on
the web is covered separately, see [Cloud agent sessions](#cloud-agent-sessions).

### Ada session cleanup

Local reports count only calls with a message ID in the selected Ada database.
After `ada clean --days 30 --delete`, a call still counts if a fork or clone retains it.
Normal submissions preserve previously uploaded totals when local usage drops.

To update a profile after cleanup, preview a replacement on the original device.
Choose a date range that includes the removed days and at least one remaining
Ada call. For example, to reconcile November 2026, run
`tokens submit --client ada --replace --since 2026-11-01 --until 2026-11-30 --dry-run`.
Remove `--dry-run` to replace Ada totals and clear missing Ada days in that range.

### Codex through Magpie

For `group/…` and `auto/…` routes, Tokens checks the local Magpie ledger at
`~/.config/magpie/usage.jsonl` (or `$XDG_CONFIG_HOME/magpie/usage.jsonl`).
No running gateway is required. A unique matching response ID and a matching
route identify the upstream response model, falling back to the selected
member if the response names no model. Codex remains the only token source.
The profile shows the original route under the model. Response IDs stay local.

Older logs without matching IDs keep the routing label. Tokens does not infer
a model price from that label. Estimates use API rates, not subscription bills;
a reported nonstandard tier without a matching rate stays unpriced. To preview
historical corrections, run `tokens submit --client codex --dry-run` on the
original device, then submit without `--dry-run`.

### Paseo

[Paseo](https://github.com/getpaseo/paseo) runs agents through their native
providers. Usage is reported under the underlying supported client (for example,
Claude Code or Codex CLI), including sessions launched from Paseo.

For Claude and Codex profiles with separate data directories, Tokens also reads
`agents.providers` in `~/.paseo/config.json` (or `$PASEO_HOME/config.json`). It
finds absolute `env.CLAUDE_CONFIG_DIR` and `env.CODEX_HOME` paths on built-in
providers and profiles that `extends` them, including inherited base settings.
Claude projects, subagents and transcripts, plus active and archived Codex
sessions, use the existing parsers and file deduplication. Paseo's agent records
and timelines are not counted again.

Run Tokens on the daemon host, where the session files live. Relative provider
paths and paths set only in the daemon's launch environment cannot be discovered
from this config; use absolute provider paths or Tokens' existing
`scanner.extraScanPaths` setting for those installations.

### Cindy

[Cindy](https://github.com/makecindy/cindy) runs native Claude Code, Codex, and pi agents, so usage is reported under Claude Code, Codex CLI, and Pi rather than a separate client. Default accounts write to `~/.claude` and `~/.codex`, which Tokens already reads.

Tokens also discovers extra Claude accounts in `~/.claude-cindy-<account-id>/`, Codex sessions in `~/.codex-cindy-<account-id>/` and `codex-home` (plus legacy `codex-accounts`), pi sessions in `pi-agent-home/sessions`, and pi subagent sessions in `pi-agent-home/runtime/pi-subagent-runs/<session-id>/<run-id>/sessions`. Those app-data paths live under `Cindy` or `CindyGlobal` in `%APPDATA%` (Windows), `~/Library/Application Support` (macOS), or `~/.config` (Linux).

Run Tokens on the computer where Cindy runs. A Cindy agent can run it too: `CLAUDE_CONFIG_DIR` or `CODEX_HOME` naming one of these folders does not replace `~/.claude` or `~/.codex`. Agents on remote SSH hosts and third-party plugin engines are not covered.

### Qoder

Qoder ships two separate editions — international (`~/.qoder`, `QODER_CONFIG_DIR`)
and China (`~/.qoder-cn`, `QODERCN_CONFIG_DIR`) — and both are reported under one
`qoder` client. Tokens reads three local sources:

- CLI/desktop **transcripts** under `<config>/projects/**/*.jsonl`, including
  `subagents/agent-*.jsonl`;
- structured **segment logs** under `<config>/logs/sessions/**/segments/*.jsonl`,
  which are the only record of `qodercli --print --no-session-persistence` calls;
- the desktop **IDE database** `<app data>/Qoder[CN]/SharedClientCache/cache/db/local.db`
  (`chat_message.token_info`), opened read-only.

One model request is counted once: transcript fragments sharing `message.id`
collapse, and the three sources cross-deduplicate on Qoder's `request_id`, so a
request that appears in both a transcript and a segment log, or in a forked
session's replayed history, is not counted twice. `turn.finished` roll-ups are
ignored. Token buckets are only ever taken from numbers Qoder recorded; cache
reads are subtracted from the reported prompt so the cached subset is not added
twice. See [docs/qoder.md](docs/qoder.md) for the field mapping and limits.

Qoder's managed (plan-billed) models are charged in **credits**, and the CLI
zeroes every token field for them unless token exposure is enabled. Those rows
are not estimated from reply length, credits, or context occupancy — they are
simply absent from the token totals, which is why a Qoder user on managed models
can legitimately show little or no token usage. To record real counters for
**future** CLI requests, export the flag in the environment Qoder inherits:

```sh
export QODER_EXPOSE_TOKEN_USAGE=1     # international
export QODERCN_EXPOSE_TOKEN_USAGE=1   # Qoder CN
```

This does not backfill history, and Qoder versions differ in whether they honour
it (the IDE ignores it entirely; its SQLite store always has real tokens).
BYOK/custom-model requests carry real counters regardless.

### Lody

[Lody](https://github.com/LodyAI/Lody) launches agents with isolated
per-profile homes instead of the default client directories. Tokens
auto-discovers sessions under `~/.lody` and `~/.lody-oss` (and
`$LODY_DATA_DIR` when set): Magpie gateway profiles for Codex (live and
archived), Pi, Kimi and Grok, managed Codex profiles, and managed Claude and
Grok account profiles. DeepSeek Harness sessions remain in the normal
`~/.dsh/sessions` root and are scanned there.

Clients that expose usage only through an account API need a sync step first —
`tokens cursor sync`, `tokens antigravity sync`, `tokens trae sync`,
`tokens warp sync`, `tokens amp sync` — after which they submit like everything
else. Antigravity needs it only on older builds: current Antigravity and
Antigravity - Insiders conversation databases are read directly
(`tokens antigravity status` shows which ones were found).

Tokens detects Cursor Agent CLI sign-ins without requiring the desktop IDE.
It reads the CLI's `cursor-access-token` / `cursor-user` Keychain item on macOS,
or its `auth.json` file (`~/.cursor/auth.json` on macOS,
`${XDG_CONFIG_HOME:-~/.config}/cursor/auth.json` on Linux,
`%APPDATA%/Cursor/auth.json` on Windows). `CURSOR_CONFIG_DIR/auth.json` is also
checked; `CURSOR_AUTH_FILE` selects an explicit auth file.
Automatic detection preserves the existing desktop login preference and falls
back to the CLI. To select the CLI explicitly, including when the two clients
use different accounts, run:

```sh
tokens cursor login --source cli
tokens cursor sync
tokens submit -c cursor --dry-run
```

The local login is read only by `tokens cursor login` and `tokens cursor sync`;
`tokens submit` syncs Cursor only for accounts stored by `tokens cursor login`
and never reads the CLI or desktop login itself. The source selection is saved
for later `tokens cursor sync` runs. `--source cli`
never reads the desktop IDE login or falls back to a pasted browser cookie.
Use `--source desktop` or `--source auto` to change the preference.
API-key-only CLI sessions cannot authenticate the usage dashboard; use
`agent login` / `cursor-agent login` with an account session.

Usage remains an account-level total under `cursor`, including CLI and IDE usage
for that account; this integration does not claim to split the two. It uses the
same account cache so enabling CLI authentication does not double-count usage.
For accounts on unified billing, the first sync walks back through the billing
history and later syncs fetch incrementally. Older events already in the JSON
cache are kept. Once an account has synced from billing it stays on billing:
a failed billing request skips that sync instead of falling back to the legacy
usage endpoint, and legacy events from the period billing covers are dropped so
no usage is counted twice.

Amp keeps threads on ampcode.com, including threads that ran in the cloud, and
no longer writes them to disk. `tokens amp sync` uses the `amp` CLI you are
signed in to — tokens never reads Amp's credentials — to list your threads
(`amp threads list` and `amp threads search author:me`) and export each new or
changed one (`amp threads export`). Only the thread id, its creation time and
each message's role, id and usage are written to
`~/.config/tokens/amp-cache/threads/`; prompts, replies and titles are dropped
first. After the first sync, `tokens submit` (and so `tokens serve`) syncs
again before every scan. A thread that is also in
`~/.local/share/amp/threads/` is read from the sync cache only, so it is not
counted twice. `tokens amp status` shows the CLI found and the cache.

To include subagents, thread titles and compaction, sync also checks today and
yesterday against `amp usage --details` in the scanner's timezone. Run
`tokens amp sync --days 30` to backfill the last 30 days (1–365, including
today). Each day costs one usage query. Amp allows 60 per hour across usage
commands. If interrupted, rerun the same command without `--force` to reuse
completed days. Only day boundaries, fetch time and model token counts go to
`~/.config/tokens/amp-cache/daily/`.

Tokens keeps thread detail and adds missing tokens to an `amp-daily-YYYY-MM-DD`
session at local midnight. This is a daily adjustment, not a request timestamp.
If a model's input and cache buckets disagree, its daily row replaces that
model's thread detail for the day. If the account report is behind an export
or a model name cannot be matched, the scan keeps just the thread data for
that day. Without a daily report, older cloud threads can still be missing:
`amp threads search` finds only the 100 most recently active threads that
`amp threads list` may have missed.

Pricing comes from a combination of
[LiteLLM](https://github.com/BerriAI/litellm),
[OpenRouter](https://openrouter.ai) and
[models.dev](https://github.com/anomalyco/models.dev),
with the best matching rate used per model. Built-in overrides handle tiered
rates and cache discounts where the upstream feeds do not.

## What makes it different

**One number, across everything.** Most usage tools are scoped to a single
client. This one merges every client you run into one total, deduplicated per
client-day, so switching from Claude Code to Codex mid-afternoon does not split
your day into two half-stories.

**Built to be gamed against.** A public leaderboard attracts inflated numbers.
Submissions are checked for cross-device duplicates and monotonic regressions,
accounts caught faking totals are banned, and the bans are public in the
[Hall of Shame](https://tokens.ci/shame). Ranking is worth nothing if nobody
polices it.

**A profile worth linking.** Your page carries a verified badge if your GitHub
account has at least two social links, your split by client and model, your
contribution graph, and embeddable SVG cards for a README — ten templates, both
themes, rendered server-side.

**Small on your machine.** The CLI is one job: scan, total, submit. It runs as a
background service and otherwise stays out of the way.

## Differences from Tokscale

This project is a fork of [Tokscale](https://github.com/junhoyeo/tokscale). The
data-collection core is shared and we keep pulling upstream's parser, pricing
and correctness fixes. Everything above that has diverged:

| | Tokscale | Tokens |
|---|---|---|
| CLI surface | Full TUI dashboard plus report commands (`models`, `monthly`, `hourly`, `graph`, `wrapped`, `pricing`, …) | Submit only — `login`, `submit`, `serve`, `status`. The TUI and every report command are removed, ~11k lines and 15 dependencies with them |
| Reporting | In the terminal | On the web, where it can be linked and compared |
| Anti-cheat | — | Cross-device duplicate guard, resubmit monotonicity checks, account bans, public Hall of Shame |
| Identity | Username | Verified badge from GitHub social links, refreshed daily |
| Groups | Team/group leaderboards | Removed — one global ranking |
| Frontend | Upstream's components | Rebuilt on shadcn/ui with its own brand marks and per-page Open Graph cards |

**Upstream sync policy:** data capabilities and correctness fixes come in; UI
implementations do not. The site keeps its own component set so the design stays
consistent across updates.

## Install

**macOS**

```sh
brew install owo-network/brew/tokens
tokens login
brew services start tokens        # keeps submitting in the background
```

**Linux**

```sh
curl -fsSL https://tokens.ci/install.sh | sh
tokens login
```

The installer sets up a systemd user service, so submission keeps running after
you close the terminal.

**Windows, or a one-off anywhere** (Bun or Node 18+)

```sh
bunx tokens-cli@latest login      # or: npx tokens-cli@latest login
bunx tokens-cli@latest submit
```

To keep submitting in the background on Windows, install it globally and let
Task Scheduler run it. The scheduled task runs without a console window:

```sh
npm i -g tokens-cli               # or: bun add -g tokens-cli
tokens login
tokens autosubmit enable --interval 30m
```

`tokens autosubmit status` shows whether the job is running, and marks it
overdue once its last successful run is more than two intervals old.

The task runs `tokensw.exe`, a windowless launcher installed next to
`tokens.exe`. A task registered by an older version that still runs
`tokens.exe` is switched over automatically on its next run. A run raises itself
to normal priority, because Task Scheduler's default can stretch a scan from
seconds to many minutes on a busy PC.

### Updating the CLI

**Automatic updates are off by default.** To opt in, run `tokens autoupdate enable`
in an interactive terminal, read the warning, and type exactly `YES`. Press
Enter to cancel. Piped input and command-line flags cannot confirm consent.
Check with `tokens autoupdate status` or stop future updates with
`tokens autoupdate disable`. Disabling does not roll back an installed update.

Tokens is an open-source project. We review each contributor's code as
carefully as we can to keep malicious code out of releases. **Review and
integrity checks cannot guarantee that an update is safe.** A compromised
release or dependency could run with your permissions, read or upload private
files, coding sessions and credentials, or modify or delete your data. If you
prefer to review each release yourself, leave this off and update manually.

Once enabled, successful `tokens submit` runs (including `serve` and
`autosubmit`) check [GitHub Releases](https://github.com/missuo/tokens/releases)
at most once every 24 hours. Dry runs do not check. New stable releases install
without another prompt. **New code can run immediately**: Tokens runs the
installed CLI with `--version` to verify the upgrade. Standalone Linux and
macOS binaries use GitHub's SHA-256 digest. Homebrew and supported global npm
installations use their package manager. No separate background job is added.

On macOS and Linux, a running `tokens serve` reloads in place after its
submission finishes, or before its next submission if another command updated
the CLI while it slept. This works under Homebrew, systemd and manual launches.
It preserves the process ID and arguments, never starts stopped services and
does not require `sudo` or `brew services restart`. Windows scheduled tasks
use the new CLI on their next run.

#### Manual updates

- **macOS (Homebrew):**

  ```sh
  brew upgrade owo-network/brew/tokens
  brew services restart tokens      # if the background service is running
  ```

- **Linux (`install.sh`):** re-run the installer as the same user who installed it (`~/.local/bin` for non-root, `/usr/local/bin` for root), then restart the systemd user service so the running daemon picks up the new binary:

  ```sh
  curl -fsSL https://tokens.ci/install.sh | sh
  systemctl --user restart tokens
  ```

  If you edited `~/.config/systemd/user/tokens.service`, pass `TOKENS_NO_SERVICE=1` (`curl -fsSL https://tokens.ci/install.sh | TOKENS_NO_SERVICE=1 sh`) so the installer leaves your unit file intact. Set `TOKENS_VERSION=vX.Y.Z` to install a specific release.

- **Windows (global install):**

  ```sh
  npm i -g tokens-cli@latest        # or: bun add -g tokens-cli@latest
  ```

  One-off `bunx tokens-cli@latest` / `npx tokens-cli@latest` invocations always use the latest release.

Check the installed version afterwards with `tokens --version`.

### Private mode

```sh
tokens login --private
```

Keeps your usage off the leaderboard and makes your profile, devices, badges
and embeds answer as if the account did not exist. The command prints a read
token (`tkr_…`) once; send it as `Authorization: Bearer tkr_…` or append
`?token=tkr_…` to a badge or embed URL to read your own data. Running it on a
machine that is already logged in switches that account. Turn private mode off,
and create or revoke read tokens, in [Settings](https://tokens.ci/settings).

On every public profile, device names are shown masked (`jo****ro`).

### Importing older usage

Preview an import locally before uploading. Remove `--dry-run` to replace the
entire archive for that format on your profile. The archive follows your profile
visibility and never changes scanned totals, the public usage API or rankings.

```sh
tokens import claude-stats-cache --upload --dry-run
tokens import history.json --format clawdboard --upload --dry-run
tokens import daily.json --format ccusage --upload --dry-run
```

For clawdboard and ccusage, export only days before the first surviving local
usage. If no sessions survive, specify `--scanned-from YYYY-MM-DD` with the
first date covered by normal scans. Prefer `ccusage daily --by-agent --json`
to identify clients. Without `--upload` or `--scanned-from`, these two formats
still convert to local graph JSON.

Claude recovery checks `stats-cache.json` against surviving transcripts by
day and model. If they disagree, it stops. Daily counts combine input and output;
verified cache totals cover the whole historical window, never individual days.
Keep your Claude Code transcripts longer with `cleanupPeriodDays` in Claude
Code settings. A cache cannot recover missing conversations.

### Cloud agent sessions

Claude Code on the web runs in a cloud VM that `tokens serve` never sees.
`tokens cloud submit`, run from the session's own end-of-turn hook, reports that
usage with the same totals-only payload. Each session is its own device, keyed
by a hash of the session id (never the id itself) and labelled by the server, so
a resumed session is merged rather than counted twice, and a cloud device may
only report its own agent's client. Codex cloud is not supported: its agent does
not run in the container. Setup, the full rules and what was tested are in
[docs/cloud-sessions.md](docs/cloud-sessions.md).

## Who pays for this

<div align="center">
  <a href="https://neon.com">
    <img src="web/public/icons/neon.svg" width="64" height="64" alt="Neon" />
  </a>
  <p><strong><a href="https://neon.com">Neon</a></strong> sponsor the Postgres behind <a href="https://tokens.ci">tokens.ci</a>.</p>
</div>

Tokens is free to use and free to self-host, and the leaderboard reads each page
from Postgres rather than from a cache of a cache. That is what keeps the numbers
honest, and it is also the expensive way to do it. Neon cover that cost, so the
board does not have to go behind a paywall or get thinner to fit a budget.

## License

MIT — see [LICENSE](./LICENSE).

Built on [Tokscale](https://github.com/junhoyeo/tokscale) by
[Junho Yeo](https://github.com/junhoyeo); credit for the original design and
implementation goes to the upstream author and contributors.
