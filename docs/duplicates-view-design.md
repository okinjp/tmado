# 重複排除ビュー UI・SmartMark 設計

状態: 実装済み。対象は Duplicates ビュー、Guide、SmartMark タスク、関連する共通ヘルパー。結果モデル・フィルタ・安全削除・並列ハッシュ・UI 拡張の詳細は `docs/duplicates-extension-design.md` を参照。

## 目的

- 重複排除ビューの操作を Guide で分かりやすく説明する。
- マウス操作、共通パスの省略表示、長いパスのスクロール表示を追加する。
- SmartMark をグループ単位・全グループ単位で使えるようにし、判定基準に最長/最短パスを追加する。
- dedup の直感に合う安全なマーク更新と完了通知を提供する。

## Guide

セクション順は `Files` / `Preview/Edit` / `Duplicates` / `Information` で固定し、Information を常に最後にする。

- 数字キー: `1 Files` / `2 Preview/Edit` / `3 Duplicates` / `4 Information`
- 狭い画面のラベル: `[1 F]` / `[2 P/E]` / `[3 D]` / `[4 i]`
- Duplicates 画面から Guide を開いた場合は、Preview フォーカス中でも `3 Duplicates` を既定選択にする。
- `Files` セクションでは Duplicates の詳細を繰り返さず、`[3 Duplicates]` への案内だけを表示する。
- `Duplicates` セクションには以下を記載する:
  - Groups / Paths の移動、フォーカス切替、マーク、位置ジャンプ、一括操作
  - `N` / `O`（最新/最古を残す）、`L` / `S`（最長/最短パスを残す）
  - Groups フォーカスは全グループ、Paths フォーカスは選択グループ対象
  - SmartMark は対象グループのマークを置き換え、`x` で削除確認するまで削除しない
  - マウス操作（クリック、チェックボックス、ダブルクリック、ホイール）

## 共通パスプレフィックスとスクロール表示

- Paths ペインでは、選択グループの全パスに共通する祖先ディレクトリを `Common: <path>` として先頭 1 行に表示する。
- 各パス行は共通プレフィックスを除いた相対パスを表示する。
- 共通プレフィックスがルート `/` のみ、空、または単一 `.` の場合は表示しない。
- 共通プレフィックスヘッダと Paths の選択中行に、既存の `MarqueeState` によるスクロール表示を適用する。
- 非選択行は末尾省略。`marquee_enabled = false` ではヘッダは中央省略、行は末尾省略にする。
- マーキー状態は `App` の `duplicate_prefix_marquee` / `duplicate_path_marquee` が保持し、tick 対象に含める。

## マウス操作

| 位置 | 動作 |
|---|---|
| Groups 行 | 選択、Paths 先頭へ移動、Preview 更新、フォーカスを Groups へ |
| Paths の `[ ]` 列 | 行選択、フォーカスを Paths へ、`App::toggle_mark` で 1 パスをトグル |
| Paths 行（マーク列以外） | 行選択、フォーカスを Paths へ、選択パスが変わった場合のみ Preview 更新 |
| Paths 行ダブルクリック | そのファイル位置へジャンプ。マーク列ではジャンプしない |
| 共通プレフィックスヘッダ | 選択・フォーカスを変更せず消費 |
| Preview 領域 | Preview フォーカス、既存のダブルクリック Edit 処理へ委譲 |
| Groups / Paths ホイール | ホバー中の一覧を 1 行スクロール。フォーカスは変更せず、`reverse_scroll` に従う |
| ヘッダ上のホイール | Paths 一覧のスクロールとして扱う |
| Preview ホイール | 既存どおりスクロール / パン |
| 右クリック | 消費して無視 |

ダブルクリック判定は Search / Tasks と共通の `DoubleClickTracker` を使う。

## SmartMark

### 判定基準

| キー | 残すファイル |
|---|---|
| `N` | `modified` が最新 |
| `O` | `modified` が最古 |
| `L` | フルパスの表示幅が最長 |
| `S` | フルパスの表示幅が最短 |

- パス幅は `unicode-width` で計算し、同幅はパス文字列の辞書順で決める。
- `N` / `O` は全候補に `modified` がある場合のみ時刻を比較し、`None` が混在するグループはパス順（短いパス優先）にフォールバックする。
- 同一時刻の場合も短いパス、辞書順のパスで決定的に 1 件を残す。
- 1 件以下のグループは対象外。

### スコープ

- Groups フォーカス: 全グループが対象。グループごとに 1 件を残す。
- Paths フォーカス: 選択中グループのみ対象。グループ内で 1 件を残す。
- Preview フォーカス時は SmartMark キーの対象外。
- `A` / `I` は従来どおり選択グループのみ。

### マーク更新とタスク

- `TaskKind::SmartMark { groups: Vec<Vec<FileRef>>, criterion }` とし、グループごとにキーパーを選ぶ。
- `TaskData::SmartMark { marks: Vec<FileRef>, target_paths: Vec<FileRef> }` を返し、成功時は `target_paths` のマークをすべて外してから `marks` を設定する。
  - 失敗・キャンセル時はマークを変更しない。
  - グループ単位実行では他グループのマークを維持する。
- 同じパスを含む実行中 SmartMark タスクがある場合は起動を拒否する。
- `Newest` / `Oldest` のみメタデータを取得し、`Longest` / `Shortest` はバックエンド I/O なしで判定する。
- 完了通知:
  - `DuplicateSearch`: `Found N duplicate groups`
  - `SmartMark`: `Smart mark: Marked N file(s)`
  - `DeleteFiles`: 既存の `Deleted N file(s)` を維持
- SmartMark はマークのみを行い、`x` の削除確認後に `TaskKind::DeleteFiles { targets: Vec<DeleteTarget>, verify_hash }` で削除する。`x` は全グループのマークを対象とし、削除前にスキャン時点のメタデータを再検証し、既定で BLAKE3 も再計算する。
- フィルタ・ソート・グループ要約・全マーク解除の詳細は `docs/duplicates-extension-design.md` を参照する。

## 共通化したコード

- `DoubleClickTracker`: Search / Tasks / Duplicates のダブルクリック判定。
- `render_scrolling_text`: Explorer / Duplicates の選択行・ヘッダのマーキー表示。
- `common_parent_prefix`: 重複パスの共通祖先計算。
- `select_smart_mark_marks`: SmartMark のキーパー選択・タイブレーク。
- `App::move_duplicate_group_selection` / `move_duplicate_path_selection`: フォーカスを奪わないホイール移動。

## テスト

- Guide のセクション順・既定選択・狭い画面ラベル・本文表示。
- 共通プレフィックス計算、ヘッダ表示、相対パス表示、マーキー状態。
- Duplicates のクリック、チェックボックス、ダブルクリックジャンプ、ヘッダクリック、ホイールのフォーカス非変更。
- SmartMark の基準別キーパー選択、全グループ/選択グループのスコープ、同着・`modified=None` のフォールバック、単一グループ除外。
- SmartMark 成功時の対象スコープのマーク置換、失敗・キャンセル時の非変更、重複起動拒否。
- `DuplicateSearch` / `SmartMark` 完了通知、`DeleteFiles` 既存通知の維持。
- フィルタ・ソート・安全削除・Search 結果スクロール等は `docs/duplicates-extension-design.md` のテスト一覧を参照。
