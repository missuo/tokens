import type { DeepPartial } from "../index";
import type en from "./en";

const messages: DeepPartial<typeof en> = {
  meta: {
    title: "{name} 的 2026 年度总结 | Tokens",
    description: "{name} 在 2026 年共活跃 {days} 天，累计消耗 {tokens} Token（约 {cost}）。",
    descriptionEmpty: "{name} 在 Tokens 的 2026 AI 编程年度总结。",
    shareTitle: "{name} 的 2026 Tokens 年度总结",
  },

  banner: {
    edition: "2026 年度总结",
    liveBadge: "12 月 31 日前每日自动刷新",
    finalBadge: "2026 完整终版",
    title: "你的 2026 AI 编程年度总结",
    description:
      "年度 Token 总量、主力模型与季度演变、最长连续打卡、缓存省钱账单与专属编程画像——12 月 31 日前每天自动刷新一次。",
    descriptionFinal:
      "回顾你 2026 全年的 Token 消耗、主力工具与模型演变、峰值时刻、缓存节省与专属编程画像。",
    ctaSignedIn: "查看我的 2026 年度总结",
    ctaSignedOut: "登录查看我的年度总结",
    profileTitle: "{name} 的 2026 年度总结",
    profileDescription: "查看年度总量、月度节奏、Q1→Q4 模型演变与专属分享卡片。",
    profileCta: "打开年度总结",
  },

  edition: {
    heading: "2026 年度总结",
    liveStatus: "实时版 · 更新于 {date} · 12 月 31 日前每日自动刷新",
    finalStatus: "2026 完整终版 · 2026 年 1 月 1 日 – 12 月 31 日",
  },

  hero: {
    tokens: "年度总 Token",
    cost: "预估花费",
    activeDays: "活跃天数",
    activeDaysOf: "{days} / {elapsed} 天",
    standing: "2026 全球排名",
    topPercent: "前 {percent}%",
    rankOf: "第 {rank} / {total} 位",
    messagesHint: "{count, plural, other {# 条消息}}",
    clientsAndModels: "{clients} 个客户端 · {models} 个模型",
    avgPerDay: "日均 {tokens}",
    cacheReuse: "{multiplier}× 缓存复用",
    activeHours: "活跃编码 {hours}",
  },

  actions: {
    playStory: "播放 2026 年度故事",
    shareX: "分享到 X",
    copyLink: "复制链接",
    copied: "已复制",
    downloadCard: "下载 PNG 卡片",
    viewProfile: "完整主页",
    backToLeaderboard: "排行榜",
    linkCopied: "已复制 2026 年度总结链接",
    linkFailed: "复制链接失败",
    tweetText:
      "我的 2026 Tokens 年度总结：活跃 {days} 天，累计消耗 {tokens} Token（约 {cost}），年度画像「{persona}」。",
    tweetTextRanked:
      "我的 2026 Tokens 年度总结：活跃 {days} 天，累计消耗 {tokens} Token（约 {cost}），全球前 {percent}% · 年度画像「{persona}」。",
  },

  rhythm: {
    heading: "全年节奏",
    subtitle: "2026 年各月 Token 消耗趋势，悬停或点击月份可查看当月主力模型。",
    peakLabel: "年度峰值：{month}",
    inProgress: "进行中",
    monthSummary: "{tokens} Token · {cost} · 活跃 {days} 天",
    monthTopModel: "主力模型：{model}",
    noActivity: "暂无记录",
  },

  moments: {
    heading: "高光时刻",
    busiestDay: {
      label: "最忙的一天",
      meta: "{cost} · {model}",
      metaCostOnly: "{cost}",
    },
    longestStreak: {
      label: "最长连续打卡",
      value: "{days} 天",
      range: "{start} – {end}",
      multiWeekNote: "全年共达成 {count} 次 7 天以上连击",
    },
    busiestWeek: {
      label: "最忙的一周",
      meta: "{cost} · 活跃 {days} 天",
    },
    cacheMaster: {
      label: "缓存大师",
      savedValue: "约省 {savings}",
      meta: "{tokens} 缓存读取 · 命中率 {rate}",
      reuseBadge: "{multiplier}× 复用",
      footnote: "按各模型家族缓存读取与非缓存输入单价差值保守估算。",
    },
    cadence: {
      label: "每周习惯",
      value: "{weekday}",
      meta: "周末用量占比 {weekend}%",
    },
  },

  evolution: {
    heading: "Q1 → Q4 季度演变",
    subtitle: "回顾你在 2026 年四个季度里主力模型与客户端的迁移轨迹。",
    shiftCallout: "主力模型从 Q{fromQ} 的 {fromModel} 演进到了 Q{toQ} 的 {toModel}。",
    steadyCallout: "{model} 在你每个活跃季度都稳居第一。",
    quarterLabel: "Q{quarter}",
    topModel: "主力模型",
    topClient: "主力客户端",
    daysAndTokens: "{tokens} · {days} 天",
    inactiveQuarter: "本季度无记录",
  },

  toolkit: {
    heading: "2026 常用工具栈",
    providersHeading: "模型厂商分布",
    clientsHeading: "最爱客户端",
    modelsHeading: "最常用模型",
    compositionHeading: "Token 构成",
    ecosystemHeading: "设备与 MCP 生态",
    machines: "{count} 台本地设备",
    cloudSessions: "{count} 个云端工作区",
    mcpHeading: "已接入的 MCP 服务（{count}）",
    privacyNote: "设备主机名严格保密，仅展示聚合数量。",
    daysHint: "{count} 天",
    providers: {
      anthropic: "Anthropic",
      openai: "OpenAI",
      google: "Google",
      deepseek: "DeepSeek",
      xai: "xAI",
      moonshot: "Moonshot",
      zhipu: "智谱 GLM",
      minimax: "MiniMax",
      qwen: "通义千问",
      mistral: "Mistral",
      other: "其他",
    },
  },

  scale: {
    heading: "数据换算与效率",
    subtitle: "把你 2026 年的 Token 规模、上下文深度和日均节奏换算成更直观的尺度。",
    outputWordsLabel: "预估输出规模",
    outputWordsValue: "{words} 词",
    novelsMeta: "≈ 生成了 {count} 本 8 万字长篇小说",
    contextReadLabel: "累计处理上下文",
    booksReadValue: "{count} 本书",
    booksReadMeta: "按每本 10 万词换算的输入与缓存阅读量",
    dailyPaceLabel: "活跃日均消耗",
    dailyPaceMeta: "日均 {cost} · 每条消息 {perMsg}",
    dailyPaceCostOnly: "活跃日均花费 {cost}",
    activeTimeLabel: "记录的编码时长",
    activeTimeMeta: "日均 {avg}（共记录 {days} 天）",
    cacheMultiplierLabel: "上下文缓存复用",
    cacheMultiplierValue: "{multiplier}×",
    cacheMultiplierMeta: "每输入 1 份新内容平均复用的缓存倍率",
  },

  heatmap: {
    heading: "2026 全年热力日历",
    subtitle: "每个方格代表 2026 年的一天（UTC），悬停或点击任意日期查看当日详情。",
    consistency: "活跃率 {percent}%（{elapsed} 天中活跃 {days} 天）",
    less: "少",
    more: "多",
    dayReadout: "{tokens} Token · {cost}",
    dayMessages: "{count} 条消息",
    dayEmpty: "当日暂无用量记录",
  },

  weekly: {
    rhythmHeading: "星期分布",
    rhythmSubtitle: "2026 年各星期几的 Token 消耗占比。",
    weekdayLabel: "工作日",
    weekendLabel: "周末",
    topDaysHeading: "年度最忙 5 天榜单",
    topDaysSubtitle: "2026 年单日 Token 消耗最高的 5 天。",
    colDate: "日期",
    colTokens: "Token",
    colCost: "花费",
    colModel: "主力模型",
  },

  milestones: {
    heading: "2026 年度里程碑",
    subtitle: "串起你 2026 年 AI 编程旅程的关键节点。",
    firstDayTitle: "2026 年首次启程",
    firstDayMeta: "用 {client} + {model} 开启今年的第一段代码",
    firstDayMetaModelOnly: "用 {model} 开启了 2026 年",
    firstDayMetaPlain: "记录到今年的第一笔 AI 编程用量",
    tokenMilestoneTitle: "累计突破 {threshold} Token",
    tokenMilestoneMeta: "当日累计总量达到 {cumulative}",
    busiestWeekTitle: "全年最强冲刺周",
    busiestWeekMeta: "单周消耗 {tokens} Token（{cost}），活跃 {days} 天",
    longestDayTitle: "单日最长编码马拉松",
    longestDayMeta: "当日记录活跃编码时长 {duration}",
  },

  shareCard: {
    heading: "年度分享卡片",
    subtitle: "专为 X、Discord、Slack 优化的 1200×630 高清卡片，支持切换深浅配色与直接下载。",
    alt: "{name} 的 2026 Tokens 年度总结分享卡片",
    themeNavy: "深海蓝典藏",
    themePaper: "纸感白典藏",
  },

  story: {
    label: "2026 年度故事",
    slideOf: "{current} / {total}",
    prev: "上一页",
    next: "下一页",
    close: "关闭故事",
    replay: "重播",
    keyboardHint: "按 ← → 方向键或点击左右两侧翻页 · Esc 退出",
    slides: {
      volumeEyebrow: "第一章 · 年度规模",
      volumeHeadline: "2026 年，你一共驱动了 {tokens} Token。",
      volumeSub: "预估花费 {cost}，累计 {messages} 条消息——生成内容约等于 {novels} 本长篇小说。",
      standingEyebrow: "第二章 · 全球排位",
      standingHeadline: "你跻身 2026 全球开发者前 {percent}%。",
      standingSub: "在 {total} 位公开开发者中位列第 {rank} 名，全年共活跃 {days} 天。",
      consistencyEyebrow: "第二章 · 持续产出",
      consistencyHeadline: "2026 年，你有 {days} 天都在与 AI 并肩编码。",
      consistencySub: "全年活跃率达 {percent}%，每个活跃日平均消耗 {avg} Token。",
      peakEyebrow: "第三章 · 峰值时刻",
      peakHeadline: "{month} 是你火力全开的一个月。",
      peakSub: "年度单日最高纪录诞生在 {dayDate}，一口气消耗了 {dayTokens} Token。",
      rhythmEyebrow: "第四章 · 编码节奏",
      rhythmHeadline: "最长连续打卡 {days} 天。",
      rhythmSub: "你最常在{weekday}高频输出，周末用量占比 {weekend}%。",
      cacheEyebrow: "第五章 · 缓存红利",
      cacheHeadline: "Prompt Cache 帮你省下了约 {savings}。",
      cacheSub: "累计命中 {tokens} 缓存 Token，命中率 {rate}，上下文平均复用 {multiplier}×。",
      evolutionEyebrow: "第六章 · 模型演进",
      evolutionHeadlineShift: "你的主力模型从 {fromModel} 演进到了 {toModel}。",
      evolutionHeadlineSteady: "{model} 全年稳居你的第一主力。",
      evolutionSub: "最常用客户端：{client} · 全年共体验 {clients} 个客户端与 {models} 个模型。",
      personaEyebrow: "第七章 · 你的年度画像",
    },
  },

  empty: {
    title: "2026 年暂未记录到用量",
    description:
      "在终端运行 {command} 上传本地 AI 编程记录即可生成你的年度总结。12 月 31 日前页面每天会自动刷新一次。",
    ctaProfile: "返回个人主页",
    ctaDocs: "查看 CLI 安装指南",
  },

  personas: {
    alsoTraits: "同时具备",
    multiAgentOrchestrator: {
      title: "多 Agent 编排大师",
      summary: "你熟练切换多个 AI 编程客户端，根据任务场景灵活组合不同工具，而非局限于单一入口。",
    },
    cacheArchitect: {
      title: "缓存架构师",
      summary: "极高的 Prompt Cache 命中率配合长上下文复用，让你全年在高速迭代中大幅节省成本。",
    },
    marathonBuilder: {
      title: "马拉松建造者",
      summary: "惊人的持续输出能力——跨越多周的连续打卡见证了你整年的稳步推进。",
    },
    heavyweightShipper: {
      title: "重装交付者",
      summary: "全年 Token 吞吐量拉满，稳居 2026 全球开发者排行榜前列。",
    },
    modelExplorer: {
      title: "前沿模型探索者",
      summary: "每次新模型发布你都第一时间上手实测，全年主力模型随前沿演进不断切换。",
    },
    deepReasoner: {
      title: "深度推理者",
      summary: "你把大量配额投入到复杂问题的深度推理链中，专啃硬骨头。",
    },
    weekendWarrior: {
      title: "周末极客",
      summary: "你超过三分之一的 2026 AI 编程产出都诞生在周末时光。",
    },
    focusedCraftsman: {
      title: "专注工匠",
      summary: "精简而可靠的工具栈，稳定的编码节奏，把精力集中在真正重要的交付上。",
    },
  },
};

export default messages;
