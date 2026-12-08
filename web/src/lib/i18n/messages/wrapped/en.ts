/**
 * Copy for the 2026 Year in Review ("Tokens Wrapped") banner, report,
 * personas, empty state, and sharing controls.
 */
const messages = {
  meta: {
    title: "{name} — 2026 Year in Review | Tokens",
    description:
      "{name} used {tokens} tokens ({cost}) across {days} active days in 2026 on Tokens.",
    descriptionEmpty: "{name}'s 2026 AI coding Year in Review on Tokens.",
    shareTitle: "{name}'s 2026 Tokens Wrapped",
  },

  banner: {
    edition: "2026 Year in Review",
    liveBadge: "Refreshes daily until Dec 31",
    finalBadge: "Final 2026 Edition",
    title: "Your 2026 in Tokens",
    description:
      "Total tokens, top models, quarterly shifts, streaks, cache savings, and your AI coder persona — refreshed once a day through December 31.",
    descriptionFinal:
      "Total tokens, top models, quarterly shifts, streaks, cache savings, and your AI coder persona for 2026.",
    ctaSignedIn: "Open your 2026 report",
    ctaSignedOut: "Sign in to view yours",
    profileTitle: "{name}'s 2026 Year in Review",
    profileDescription:
      "Explore annual totals, monthly rhythm, model evolution, and shareable 2026 summary card.",
    profileCta: "View 2026 Wrapped",
  },

  edition: {
    heading: "2026 Year in Review",
    liveStatus: "Live edition · Updated {date} · Refreshes daily until Dec 31",
    finalStatus: "Final 2026 Edition · Jan 1 – Dec 31, 2026",
  },

  hero: {
    tokens: "Total tokens",
    cost: "Estimated spend",
    activeDays: "Active days",
    activeDaysOf: "{days} of {elapsed} days",
    standing: "2026 standing",
    topPercent: "Top {percent}%",
    rankOf: "#{rank} of {total}",
    messagesHint: "{count, plural, one {# message} other {# messages}}",
    clientsAndModels: "{clients} clients · {models} models",
    avgPerDay: "{tokens} / active day",
    cacheReuse: "{multiplier}× cache reuse",
    activeHours: "{hours} active coding",
  },

  actions: {
    playStory: "Play 2026 Story",
    shareX: "Share on X",
    copyLink: "Copy link",
    copied: "Copied",
    downloadCard: "Download PNG",
    viewProfile: "Full profile",
    backToLeaderboard: "Leaderboard",
    linkCopied: "2026 Wrapped link copied",
    linkFailed: "Could not copy link",
    tweetText:
      "My 2026 in Tokens: {tokens} tokens ({cost}) across {days} active days — {persona}.",
    tweetTextRanked:
      "My 2026 in Tokens: {tokens} tokens ({cost}) across {days} active days (Top {percent}% · {persona}).",
  },

  rhythm: {
    heading: "Monthly rhythm",
    subtitle: "Token volume across 2026. Hover or tap a month to inspect its top model.",
    peakLabel: "Peak month: {month}",
    inProgress: "In progress",
    monthSummary: "{tokens} tokens · {cost} · {days, plural, one {# active day} other {# active days}}",
    monthTopModel: "Top model: {model}",
    noActivity: "No recorded activity",
  },

  moments: {
    heading: "Peak moments",
    busiestDay: {
      label: "Busiest day",
      meta: "{cost} · {model}",
      metaCostOnly: "{cost}",
    },
    longestStreak: {
      label: "Longest streak",
      value: "{days, plural, one {# day} other {# days}}",
      range: "{start} – {end}",
      multiWeekNote: "{count, plural, one {# streak of 7+ days} other {# streaks of 7+ days}}",
    },
    busiestWeek: {
      label: "Busiest week",
      meta: "{cost} · {days, plural, one {# active day} other {# active days}}",
    },
    cacheMaster: {
      label: "Cache master",
      savedValue: "~{savings} saved",
      meta: "{tokens} cache-read · {rate} hit rate",
      reuseBadge: "{multiplier}× reuse",
      footnote: "Estimated from cached vs. uncached input rates per model family.",
    },
    cadence: {
      label: "Weekly cadence",
      value: "{weekday}",
      meta: "{weekend}% of volume on weekends",
    },
  },

  evolution: {
    heading: "Q1 to Q4 evolution",
    subtitle: "How your lead model and coding client shifted across the four quarters of 2026.",
    shiftCallout: "Lead model shifted from {fromModel} in Q{fromQ} to {toModel} in Q{toQ}.",
    steadyCallout: "{model} held the #1 spot across every active quarter.",
    quarterLabel: "Q{quarter}",
    topModel: "Top model",
    topClient: "Top client",
    daysAndTokens: "{tokens} · {days, plural, one {# day} other {# days}}",
    inactiveQuarter: "No activity recorded",
  },

  toolkit: {
    heading: "2026 toolkit",
    providersHeading: "AI providers",
    clientsHeading: "Favorite clients",
    modelsHeading: "Most-used models",
    compositionHeading: "Token composition",
    ecosystemHeading: "Devices & MCP ecosystem",
    machines: "{count, plural, one {# local machine} other {# local machines}}",
    cloudSessions: "{count, plural, one {# cloud workspace} other {# cloud workspaces}}",
    mcpHeading: "Connected MCP servers ({count})",
    privacyNote: "Hostnames stay private — only aggregate counts are shown.",
    daysHint: "{count, plural, one {# day} other {# days}}",
    providers: {
      anthropic: "Anthropic",
      openai: "OpenAI",
      google: "Google",
      deepseek: "DeepSeek",
      xai: "xAI",
      moonshot: "Moonshot",
      zhipu: "Zhipu",
      minimax: "MiniMax",
      qwen: "Qwen",
      mistral: "Mistral",
      other: "Other",
    },
  },

  scale: {
    heading: "In perspective",
    subtitle: "Putting your 2026 token volume, context depth, and daily pace into tangible numbers.",
    outputWordsLabel: "Estimated output",
    outputWordsValue: "{words} words",
    novelsMeta: "≈ {count} full-length novels generated",
    contextReadLabel: "Context processed",
    booksReadValue: "{count} books",
    booksReadMeta: "100K-word volumes across prompts & cache",
    dailyPaceLabel: "Daily average",
    dailyPaceMeta: "{cost} / day · {perMsg} / msg",
    dailyPaceCostOnly: "{cost} per active day",
    activeTimeLabel: "Tracked coding time",
    activeTimeMeta: "{avg} / tracked day ({days} days)",
    cacheMultiplierLabel: "Context reuse",
    cacheMultiplierValue: "{multiplier}×",
    cacheMultiplierMeta: "Cached prompt tokens per fresh input token",
  },

  heatmap: {
    heading: "2026 in 365 days",
    subtitle: "Every square is one UTC day in 2026. Click or hover any day to inspect its numbers.",
    consistency: "{percent}% active ({days} of {elapsed} days)",
    less: "Less",
    more: "More",
    dayReadout: "{tokens} tokens · {cost}",
    dayMessages: "{count, plural, one {# message} other {# messages}}",
    dayEmpty: "No activity recorded on this day",
  },

  weekly: {
    rhythmHeading: "Weekly rhythm",
    rhythmSubtitle: "Share of your 2026 token volume by day of week.",
    weekdayLabel: "Weekdays",
    weekendLabel: "Weekends",
    topDaysHeading: "Top 5 record days",
    topDaysSubtitle: "Your single highest-volume days of 2026.",
    colDate: "Date",
    colTokens: "Tokens",
    colCost: "Spend",
    colModel: "Lead model",
  },

  milestones: {
    heading: "2026 milestones",
    subtitle: "Key dates that defined your 2026 AI coding journey.",
    firstDayTitle: "First session of 2026",
    firstDayMeta: "Started with {model} in {client}",
    firstDayMetaModelOnly: "Started with {model}",
    firstDayMetaPlain: "Your first recorded activity of the year",
    tokenMilestoneTitle: "Crossed {threshold} tokens",
    tokenMilestoneMeta: "Reached {cumulative} cumulative tokens",
    busiestWeekTitle: "Peak week of the year",
    busiestWeekMeta: "{tokens} tokens ({cost}) across {days} active days",
    longestDayTitle: "Longest coding marathon",
    longestDayMeta: "{duration} of tracked active coding time",
  },

  shareCard: {
    heading: "Shareable card",
    subtitle: "1200×630 summary card optimized for X, Discord, and Slack.",
    alt: "{name}'s 2026 Tokens Wrapped share card",
    themeNavy: "Almanac Navy",
    themePaper: "Editorial Paper",
  },

  story: {
    label: "2026 Story",
    slideOf: "{current} / {total}",
    prev: "Previous",
    next: "Next",
    close: "Close story",
    replay: "Replay",
    keyboardHint: "Use ← → or tap sides to navigate · Esc to close",
    slides: {
      volumeEyebrow: "Chapter 01 · The Scale",
      volumeHeadline: "In 2026, you moved {tokens} tokens.",
      volumeSub:
        "Estimated spend {cost} across {messages} messages — roughly {novels} full-length novels of output.",
      standingEyebrow: "Chapter 02 · Global Standing",
      standingHeadline: "You landed in the Top {percent}% worldwide.",
      standingSub:
        "Ranked #{rank} out of {total} public builders across {days} active days in 2026.",
      consistencyEyebrow: "Chapter 02 · Consistency",
      consistencyHeadline: "You showed up {days} days in 2026.",
      consistencySub:
        "{percent}% of the year active, averaging {avg} tokens every active day.",
      peakEyebrow: "Chapter 03 · Peak Velocity",
      peakHeadline: "{month} was your biggest month.",
      peakSub: "Your single busiest day hit {dayTokens} tokens on {dayDate}.",
      rhythmEyebrow: "Chapter 04 · Your Rhythm",
      rhythmHeadline: "{days} days in a row — your longest streak.",
      rhythmSub:
        "You shipped hardest on {weekday}s, with {weekend}% of your volume on weekends.",
      cacheEyebrow: "Chapter 05 · Prompt Cache",
      cacheHeadline: "Prompt caching saved you ~{savings}.",
      cacheSub:
        "{rate} cache hit rate across {tokens} cached tokens ({multiplier}× context reuse).",
      evolutionEyebrow: "Chapter 06 · Stack & Evolution",
      evolutionHeadlineShift: "You evolved from {fromModel} to {toModel}.",
      evolutionHeadlineSteady: "{model} was your trusted #1 all year.",
      evolutionSub:
        "Top client: {client} · {clients} clients and {models} models explored.",
      personaEyebrow: "Chapter 07 · Your 2026 Persona",
    },
  },

  empty: {
    title: "No 2026 activity recorded yet",
    description:
      "Run {command} to upload your local AI coding sessions. Your 2026 Year in Review refreshes automatically every day through December 31.",
    ctaProfile: "Back to profile",
    ctaDocs: "CLI setup guide",
  },

  personas: {
    alsoTraits: "Also",
    multiAgentOrchestrator: {
      title: "Multi-Agent Orchestrator",
      summary: "You split your year across multiple AI coding environments instead of locking into one tool.",
    },
    cacheArchitect: {
      title: "Cache Architect",
      summary: "Long-lived contexts and high prompt-cache hit rates kept your token bill lean all year.",
    },
    marathonBuilder: {
      title: "Marathon Builder",
      summary: "Relentless consistency — you kept shipping day after day across multi-week streaks.",
    },
    heavyweightShipper: {
      title: "Heavyweight Shipper",
      summary: "You pushed massive token throughput and landed near the very top of the 2026 leaderboard.",
    },
    modelExplorer: {
      title: "Model Explorer",
      summary: "You moved fast across new releases, testing models and switching leaders as the frontier shifted.",
    },
    deepReasoner: {
      title: "Deep Reasoner",
      summary: "A standout share of your year went into extended reasoning chains on hard problems.",
    },
    weekendWarrior: {
      title: "Weekend Warrior",
      summary: "Over a third of your 2026 AI coding happened on Saturdays and Sundays.",
    },
    focusedCraftsman: {
      title: "Focused Craftsman",
      summary: "You stayed loyal to a tight, dependable stack and shipped with steady rhythm.",
    },
  },
};

export default messages;
