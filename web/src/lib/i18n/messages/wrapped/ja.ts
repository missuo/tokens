import type { DeepPartial } from "../index";
import type en from "./en";

const messages: DeepPartial<typeof en> = {
  meta: {
    title: "{name} の 2026 年間まとめ | Tokens",
    description:
      "{name} は 2026 年に {days} 日間アクティブで、{tokens} トークン（約 {cost}）を使用しました。",
    descriptionEmpty: "Tokens における {name} の 2026 AI コーディング年間まとめ。",
    shareTitle: "{name} の 2026 Tokens Wrapped",
  },

  banner: {
    edition: "2026 年間まとめ",
    liveBadge: "12月31日まで毎日自動更新",
    finalBadge: "2026 最終確定版",
    title: "あなたの 2026 年を Tokens で振り返る",
    description:
      "年間トークン数、主力モデルの四半期シフト、最長ストリーク、キャッシュ節約額、AI コーダータイプを 12 月 31 日まで毎日自動更新でお届けします。",
    descriptionFinal:
      "2026 年の総トークン数、主力クライアント・モデルの推移、ピーク記録、キャッシュ節約額、AI コーダータイプを振り返りましょう。",
    ctaSignedIn: "自分の 2026 レポートを見る",
    ctaSignedOut: "サインインして見る",
    profileTitle: "{name} の 2026 年間まとめ",
    profileDescription: "年間合計、月別推移、Q1→Q4 のモデル変化、シェア用カードをチェック。",
    profileCta: "2026 まとめを開く",
  },

  edition: {
    heading: "2026 年間まとめ",
    liveStatus: "ライブ版 · {date} 更新 · 12月31日まで毎日自動更新",
    finalStatus: "2026 最終確定版 · 2026年1月1日 – 12月31日",
  },

  hero: {
    tokens: "年間トークン",
    cost: "推定コスト",
    activeDays: "アクティブ日数",
    activeDaysOf: "{days} / {elapsed} 日",
    standing: "2026 グローバル順位",
    topPercent: "上位 {percent}%",
    rankOf: "{total} 人中 #{rank}",
    messagesHint: "{count, plural, other {# 件のメッセージ}}",
    clientsAndModels: "{clients} クライアント · {models} モデル",
    avgPerDay: "日平均 {tokens}",
    cacheReuse: "{multiplier}× キャッシュ再利用",
    activeHours: "稼働時間 {hours}",
  },

  actions: {
    playStory: "2026 ストーリーを再生",
    shareX: "X でシェア",
    copyLink: "リンクをコピー",
    copied: "コピーしました",
    downloadCard: "PNG を保存",
    viewProfile: "プロフィールへ",
    backToLeaderboard: "リーダーボード",
    linkCopied: "2026 年間まとめのリンクをコピーしました",
    linkFailed: "リンクのコピーに失敗しました",
    tweetText:
      "2026 年の Tokens 年間まとめ：{days} 日間アクティブ、{tokens} トークン（{cost}）— タイプ「{persona}」。",
    tweetTextRanked:
      "2026 年の Tokens 年間まとめ：{days} 日間アクティブ、{tokens} トークン（{cost}）上位 {percent}% · タイプ「{persona}」。",
  },

  rhythm: {
    heading: "月別のリズム",
    subtitle: "2026 年の月別トークン推移。各月にホバー・タップすると主力モデルを確認できます。",
    peakLabel: "ピーク月：{month}",
    inProgress: "集計中",
    monthSummary: "{tokens} トークン · {cost} · {days} 日アクティブ",
    monthTopModel: "主力モデル：{model}",
    noActivity: "記録なし",
  },

  moments: {
    heading: "ハイライト",
    busiestDay: {
      label: "最も忙しかった日",
      meta: "{cost} · {model}",
      metaCostOnly: "{cost}",
    },
    longestStreak: {
      label: "最長連続記録",
      value: "{days} 日連続",
      range: "{start} – {end}",
      multiWeekNote: "7 日以上のストリークを {count} 回達成",
    },
    busiestWeek: {
      label: "最も忙しかった週",
      meta: "{cost} · {days} 日アクティブ",
    },
    cacheMaster: {
      label: "キャッシュマスター",
      savedValue: "約 {savings} 節約",
      meta: "キャッシュ読込 {tokens} · ヒット率 {rate}",
      reuseBadge: "{multiplier}× 再利用",
      footnote: "モデル系統ごとのキャッシュ読込単価と通常入力単価の差から控えめに試算しています。",
    },
    cadence: {
      label: "曜日の傾向",
      value: "{weekday}",
      meta: "週末の割合 {weekend}%",
    },
  },

  evolution: {
    heading: "Q1 → Q4 の変遷",
    subtitle: "2026 年の 4 つの四半期で主力モデルとクライアントがどう移り変わったか。",
    shiftCallout: "主力モデルは Q{fromQ} の {fromModel} から Q{toQ} の {toModel} へ移行しました。",
    steadyCallout: "アクティブな全四半期で {model} がトップを維持しました。",
    quarterLabel: "Q{quarter}",
    topModel: "主力モデル",
    topClient: "主力クライアント",
    daysAndTokens: "{tokens} · {days} 日",
    inactiveQuarter: "記録なし",
  },

  toolkit: {
    heading: "2026 ツールキット",
    providersHeading: "AI プロバイダー別",
    clientsHeading: "よく使ったクライアント",
    modelsHeading: "よく使ったモデル",
    compositionHeading: "トークン内訳",
    ecosystemHeading: "デバイス・MCP エコシステム",
    machines: "ローカル端末 {count} 台",
    cloudSessions: "クラウド環境 {count} 件",
    mcpHeading: "連携 MCP サーバー（{count}）",
    privacyNote: "ホスト名は非公開で、集計数のみ表示されます。",
    daysHint: "{count} 日",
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
      other: "その他",
    },
  },

  scale: {
    heading: "スケールで見る 2026",
    subtitle: "2026 年のトークン量・コンテキスト規模・日次ペースを実感できる単位に換算しました。",
    outputWordsLabel: "推定生成ワード数",
    outputWordsValue: "{words} 語",
    novelsMeta: "≈ 長編小説 {count} 冊分を生成",
    contextReadLabel: "処理コンテキスト規模",
    booksReadValue: "{count} 冊分",
    booksReadMeta: "入力・キャッシュ合計（10 万語/冊換算）",
    dailyPaceLabel: "1 アクティブ日あたり",
    dailyPaceMeta: "日平均 {cost} · 1 通あたり {perMsg}",
    dailyPaceCostOnly: "アクティブ日平均 {cost}",
    activeTimeLabel: "記録されたコーディング時間",
    activeTimeMeta: "1 日平均 {avg}（{days} 日分記録）",
    cacheMultiplierLabel: "キャッシュ再利用倍率",
    cacheMultiplierValue: "{multiplier}×",
    cacheMultiplierMeta: "新規入力 1 に対してキャッシュから再利用された倍率",
  },

  heatmap: {
    heading: "2026 年 365 日の軌跡",
    subtitle: "各マスが 2026 年の 1 日（UTC）を表します。ホバー・クリックで詳細を確認できます。",
    consistency: "稼働率 {percent}%（{elapsed} 日中 {days} 日）",
    less: "少",
    more: "多",
    dayReadout: "{tokens} トークン · {cost}",
    dayMessages: "{count} 件のメッセージ",
    dayEmpty: "この日の記録はありません",
  },

  weekly: {
    rhythmHeading: "曜日別のリズム",
    rhythmSubtitle: "2026 年の曜日ごとのトークン使用割合。",
    weekdayLabel: "平日",
    weekendLabel: "週末",
    topDaysHeading: "年間トップ 5 レコード日",
    topDaysSubtitle: "2026 年で単日トークン消費量が最も多かった 5 日間。",
    colDate: "日付",
    colTokens: "トークン",
    colCost: "コスト",
    colModel: "主力モデル",
  },

  milestones: {
    heading: "2026 マイルストーン",
    subtitle: "あなたの 2026 年を象徴する節目の記録。",
    firstDayTitle: "2026 年最初のセッション",
    firstDayMeta: "{client} × {model} で 2026 年をスタート",
    firstDayMetaModelOnly: "{model} で 2026 年をスタート",
    firstDayMetaPlain: "今年最初の利用ログを記録",
    tokenMilestoneTitle: "{threshold} トークンを突破",
    tokenMilestoneMeta: "この日の累計で {cumulative} に到達",
    busiestWeekTitle: "年間ピークウィーク",
    busiestWeekMeta: "{days} 日間の稼働で {tokens} トークン（{cost}）",
    longestDayTitle: "最長コーディング記録",
    longestDayMeta: "1 日で {duration} のアクティブ稼働を記録",
  },

  shareCard: {
    heading: "シェア用カード",
    subtitle: "X・Discord・Slack に最適化した 1200×630 カード。テーマ切替や PNG 保存に対応しています。",
    alt: "{name} の 2026 Tokens 年間まとめカード",
    themeNavy: "アルマナックネイビー",
    themePaper: "エディトリアルペーパー",
  },

  story: {
    label: "2026 ストーリー",
    slideOf: "{current} / {total}",
    prev: "前へ",
    next: "次へ",
    close: "閉じる",
    replay: "もう一度見る",
    keyboardHint: "← → キーまたは左右タップで移動 · Esc で閉じる",
    slides: {
      volumeEyebrow: "Chapter 01 · スケール",
      volumeHeadline: "2026 年、あなたは {tokens} トークンを動かしました。",
      volumeSub:
        "推定コスト {cost}、{messages} 件のメッセージ——生成量は長編小説 約 {novels} 冊分に相当します。",
      standingEyebrow: "Chapter 02 · ランキング",
      standingHeadline: "世界のトップ {percent}% にランクイン。",
      standingSub:
        "公開ビルダー {total} 人中 #{rank} 位、年間 {days} 日アクティブに開発しました。",
      consistencyEyebrow: "Chapter 02 · 継続力",
      consistencyHeadline: "2026 年、{days} 日間 AI とともに開発しました。",
      consistencySub:
        "稼働率 {percent}%、アクティブ日あたり平均 {avg} トークンを消費しました。",
      peakEyebrow: "Chapter 03 · ピーク記録",
      peakHeadline: "{month} が今年最大のピーク月でした。",
      peakSub: "単日最高記録は {dayDate} の {dayTokens} トークンです。",
      rhythmEyebrow: "Chapter 04 · リズム",
      rhythmHeadline: "最長 {days} 日連続ストリークを達成。",
      rhythmSub: "最もアクティブな曜日は{weekday}で、週末比率は {weekend}% でした。",
      cacheEyebrow: "Chapter 05 · キャッシュ効率",
      cacheHeadline: "プロンプトキャッシュで約 {savings} を節約。",
      cacheSub: "ヒット率 {rate}、キャッシュ読込 {tokens}（再利用倍率 {multiplier}×）。",
      evolutionEyebrow: "Chapter 06 · ツールと進化",
      evolutionHeadlineShift: "主力モデルは {fromModel} から {toModel} へ進化。",
      evolutionHeadlineSteady: "1 年を通して {model} が不動のエースでした。",
      evolutionSub:
        "最多クライアント：{client} · {clients} クライアント・{models} モデルを活用。",
      personaEyebrow: "Chapter 07 · あなたのタイプ",
    },
  },

  empty: {
    title: "2026 年の利用記録がまだありません",
    description:
      "ターミナルで {command} を実行してローカルの AI コーディング履歴を送信してください。12 月 31 日まで毎日自動で更新されます。",
    ctaProfile: "プロフィールに戻る",
    ctaDocs: "CLI セットアップ手順",
  },

  personas: {
    alsoTraits: "その他の特徴",
    multiAgentOrchestrator: {
      title: "マルチエージェント指揮官",
      summary: "1 つのツールに縛られず、複数の AI コーディングクライアントを自在に使い分けました。",
    },
    cacheArchitect: {
      title: "キャッシュアーキテクト",
      summary: "高いキャッシュヒット率とコンテキスト再利用で、年間を通じて効率よく開発しました。",
    },
    marathonBuilder: {
      title: "マラソンビルダー",
      summary: "数週間にわたる連続ストリークと継続力で、1 年を通じて着実に積み上げました。",
    },
    heavyweightShipper: {
      title: "ヘビーウェイト開発者",
      summary: "圧倒的なトークン消費量で 2026 年リーダーボード上位にランクインしました。",
    },
    modelExplorer: {
      title: "モデル探求者",
      summary: "新モデルをいち早く試し、最前線の進化に合わせて主力を次々とアップデートしました。",
    },
    deepReasoner: {
      title: "ディープリーズナー",
      summary: "難題に向けて推論トークンを惜しみなく投入し、深く考え抜くスタイルでした。",
    },
    weekendWarrior: {
      title: "週末ビルダー",
      summary: "2026 年の AI コーディングの 3 分の 1 以上を週末に生み出しました。",
    },
    focusedCraftsman: {
      title: "集中クラフトマン",
      summary: "信頼できる少数のツールに絞り、落ち着いたペースで成果を積み重ねました。",
    },
  },
};

export default messages;
