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
  },

  actions: {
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
    },
    cacheMaster: {
      label: "キャッシュマスター",
      savedValue: "約 {savings} 節約",
      meta: "キャッシュ読込 {tokens} · ヒット率 {rate}",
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
    clientsHeading: "よく使ったクライアント",
    modelsHeading: "よく使ったモデル",
    compositionHeading: "トークン内訳",
    daysHint: "{count} 日",
  },

  shareCard: {
    heading: "シェア用カード",
    subtitle: "X・Discord・Slack に最適化した 1200×630 カード。PNG 保存やリンク共有に対応しています。",
    alt: "{name} の 2026 Tokens 年間まとめカード",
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
