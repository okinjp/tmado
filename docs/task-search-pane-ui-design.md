# Task / Search 左右ペイン UI 調整設計

## 目的

- Task History / Search Results 画面の左右ペイン操作を、Explorer の
  **Files（左一覧）と Preview（右ペイン）の関係**に揃える。
- 特に Search Results は、一覧選択 → Preview 更新 → Preview 操作/編集まで
  Files + Preview と同じ操作感にする。
- Task 画面は単なるテキスト詳細ではなく、実行中タスクの状態変化に追従し、
  タスク固有の操作（開く/キャンセル/再アタッチ）と矛盾しない専用ペインにする。
- 既存のマウス排他レイヤー・狭い画面クランプ・Preview/Edit モードの仕様は
  維持し、Task/Search 固有の抜けを共通構造で塞ぐ。

## 1. 現状調査（不足部）

### 1.1 共通のフォーカス / ペイン操作

| 現状 | 問題 |
|---|---|
| `App::toggle_focus` は Explorer / Duplicates のみ対応 | Search / Tasks で `Tab` を押してもフォーカスが変わらない。左右を行き来できない |
| Search / Tasks の左ペインは `Focus::Explorer`、右ペインは `Focus::Preview` を流用 | 一見動くが、`Focus::Preview` が「ファイル Preview」と「Task Details」で意味混在 |
| `mod.rs` は `(Search\|Tasks, Focus::Preview)` を `PreviewComponent` へ委譲 | Tasks の Details でも `e` / `n` / `p` / `s` / zoom など Preview 用キーが有効になり得る |
| `PreviewComponent` の `n/p`・スライドショーは常に Explorer の `entries`/`table_state` を操作 | Search Preview や Tasks Details から押すと、非表示の Explorer 選択やスライドショー状態を書き換える |
| Search 左一覧の `Esc` は Explorer へ戻るが、右 Preview の `Esc` はフォーカスを左へ戻すだけ | Search から出るのに 2 回押す必要があり、右ペインの Esc と左ペインの Esc の役割が非対称 |
| Search/Tasks のマウスホイールは一覧上でフォーカスを左へ移すが、右詳細上ではフォーカスを変えない | ポインタ操作とフォーカス移動の規則が一定でない |
| Search/Tasks の StatusBar ヒントが `Focus` だけで決まる | Tasks Details に `[e] Edit` が出る、Search Preview に `[Tab]` が出ない等、実操作と不一致 |

### 1.2 Search Results

| 現状 | 問題 |
|---|---|
| 左一覧キーは `Up/Down` のみ | Files の `Shift+Up/Down`（10 行）、`PageUp/PageDown`（25 行）に相当する移動がない |
| キー移動時に選択が変わらなくても `update_preview()` | 端で押し続けると Preview の再読込・スクロール位置リセットが起きる（ホイールは修正済み） |
| 左一覧に `e` がない | Files 一覧の `e`（選択項目を Edit）と操作感が揃わない。右 Preview の `e` はある |
| Search 右ペインは `SearchComponent` 内の独自描画 | Explorer Preview と描画経路が別。ローディングプレースホルダが出ない、Edit（Terminal）表示にならない、等の差分がある |
| Search から `e` / Preview ダブルクリックで編集開始すると `focus=Terminal` になるが、画面は `SearchComponent` のまま | 端末内容が描画されず、`Terminal active for: ...` のテキスト表示に留まる |
| Search Preview の `n/p` / スライドショー | Explorer の `entries` を移動してしまい、Search Results の前後画像移動にならない |
| 左一覧の Enter / 右 / ダブルクリックは「ファイル位置へジャンプ」 | この挙動自体は維持する。Files の「開く/ディレクトリ移動」とは意味が異なるため、ヒント・Guideで明示する |
| 右クリックメニューなし（消費して無視） | 今回は左右ペイン操作の統一を優先し、Search 専用コンテキストメニューは将来拡張とする（§10） |
| 検索結果 0 件時の右ペイン/案内が空 | 次操作（`s` で再検索、`Esc` で戻る）の案内がない |
| 検索結果へ入る処理が `jump_to_last_result` / `open_task_at` / マウスで分散 | フォーカス・選択クランプ・クリック履歴リセット・Preview 更新の初期化漏れが起きやすい |

### 1.3 Task History

| 現状 | 問題 |
|---|---|
| 一覧選択が行インデックスのみ | 新規タスク追加や履歴上限による古いタスク削除で、選択中タスクが別タスクへずれる |
| Details は `update_preview()` 時にだけ `preview_content` を作成 | 実行中タスクの進捗・状態・終了結果が Details に反映されない |
| `update_preview()` が Details 更新のたびに `preview_scroll = 0` にする | 状態更新のたびに読んでいる位置が先頭へ戻る |
| Details 内容が最小限 | Task ID / 種別 / 経過時間・所要時間 / キュー位置 / 進捗バー・割合 / 全エラー / 結果概要の件数上限などが不足 |
| 一覧行は `[cur/total]` のみ | 進捗割合・バーがなく、状態の視覚的区別もない。長い説明の扱いも曖昧 |
| Tasks の `t` / コンテキストメニュー / 結果ジャンプで `view_mode` を直接変更 | フォーカス・選択・Preview 状態の初期化が分散している |
| Tasks の `R` / `refresh_current_view()` が現在ディレクトリを再取得 | タスク画面なのにタスク詳細ではなく背後の Explorer 一覧を更新してしまう |
| 0 件時の表示が空 | 「タスクはまだない」ことと開始方法が分からない |
| Details に `preview_content` / `preview_scroll` を流用 | ファイル Preview の状態（画像・ハイライト・ロード中）と概念が混ざる |

## 2. 基本方針

### 2.1 Files / Preview の関係を正本とする

Explorer で成立している関係を、Search/Tasks にも適用する。

- 左一覧は「選択」、右ペインは「選択項目の表示」。
- 一覧選択が変わったときだけ右ペインを更新する。
- アクティブペインは枠色で示し、キー操作はアクティブペインだけが受ける。
- `Tab` で左右を往復できる。右ペインの `Esc` は左一覧へ戻り、
  左一覧の `Esc` はビューを出る（Explorer へ戻る）。
- マウスはポインタ直下のペインを操作する。
  - 左クリックはそのペインへフォーカスし、一覧行なら選択する。
  - ホイールはホバー中のペインをスクロールする（フォーカスは奪わない）。
  - 右ペインの左クリックは Preview/Details フォーカス。
  - Preview のダブルクリック Edit は既存仕様（Preview モード限定、画像不可、
    Files からは実質トリプルクリック）をそのまま適用する。
- `R` / 代替キーはビューに応じた再取得を行う（§8）。
- `h` / `?` は Guide を開く。Guide の初期セクションは実ペインに応じて決める。

### 2.2 Focus の意味を統一する

既存の `Focus` enum は広く使われているため、破壊的 rename はせず、
Search/Tasks では以下の意味に統一する。

- `Focus::Explorer` = 左の一覧ペイン（Files / Search Results / Task History）。
- `Focus::Preview` = 右ペイン（Preview / Task Details）。
- `Focus::Terminal` = Edit 中の端末（Search から編集開始した場合も含む）。

追加のヘルパーで意図を明示する。

```rust
impl App {
    pub fn is_list_pane_focused(&self) -> bool;
    pub fn is_detail_pane_focused(&self) -> bool;
    pub fn focus_list_pane(&mut self);
    pub fn focus_detail_pane(&mut self);
}
```

`toggle_focus()` は `(view_mode, focus)` で以下を返す。

| view_mode | 現在 | 次 |
|---|---|---|
| Explorer | Explorer | Preview（既存 Terminal 判定維持） |
| Explorer | Preview / Terminal | Explorer |
| Search | Explorer（一覧） | Preview |
| Search | Preview | Explorer（一覧） |
| Search | Terminal（Edit） | 変更しない（端末へ転送） |
| Tasks | Explorer（一覧） | Preview（Details） |
| Tasks | Preview（Details） | Explorer（一覧） |
| Duplicates | 既存維持 | 既存維持 |

### 2.3 画面遷移ヘルパーを一本化する

Search/Tasks への遷移で状態初期化が漏れないよう、App に明示的な入口を置く。

- `enter_search_view(results: Vec<PathBuf>)`
  - `view_mode = Search`, `focus = Explorer`
  - `search_results = results`, `list_state` を先頭へ、範囲外ならクランプ
  - `preview_last_click` / `last_click` をクリア
  - `update_preview()` で選択先頭を読み込む
- `enter_tasks_view()`
  - `view_mode = Tasks`, `focus = Explorer`
  - 既存の `selected_task_id` が残っていればそれを維持、なければ先頭
  - Preview キャンセル・画像/ハイライト/ローディング/`active_terminal` 表示をクリア
    （実行中端末セッション自体は残す）
  - Task Details スクロールを初期化
- `open_search_result_location(path)`（Enter / 右 / ダブルクリック）
  - 親ディレクトリへ移動し Explorer へ。対象パスを選択、`focus = Explorer`
- `open_task_at()` の各遷移も上記ヘルパーまたは同等の初期化を通す。

## 3. 共通の右ペイン描画

### 3.1 ファイル Preview ペインの共通描画

Explorer の Preview、Search の右 Preview、Duplicates の Preview は
同じ描画関数を使う。

```rust
// 例: App または components::preview の共通ヘルパー
pub fn render_preview_pane(
    &mut self,
    f: &mut Frame,
    area: Rect,
    focused: bool,
);
```

共通化する内容:

- タイトル `Preview: <filename>` / `Edit: <filename>` / 画像ズーム率
  （`preview_title_for_width` 利用、画像プロトコル名は出さない）。
- 枠色（フォーカス時のテーマ色）。
- Priority 1: `active_terminal` があれば Terminal（Edit）描画。
- Priority 2: 画像または `preview_loading` のローディングプレースホルダ。
- Priority 3: シンタックスハイライト済みテキスト / 通常テキスト / バイナリ。

これにより Search Preview でも次が Explorer と同じになる。

- 読み込み中のスピナー/パス表示。
- Edit（Terminal）の実内容描画。
- 画像の拡大縮小・背景・パン。
- タイトル省略・フォーカス枠。

`ui_layout` は Search でも `detail` と `preview` を同じ右ペイン矩形として登録し、
クリック/ホイール判定を共通化する。Tasks は `detail` のみ（`preview` は None）。

### 3.2 Preview 操作のビュー対応

`PreviewComponent` のキー処理はファイル Preview 用のまま使うが、
「現在のビューの一覧」を対象にするよう修正する。

```rust
enum ActiveList {
    Explorer,   // entries + table_state
    Search,     // search_results + list_state
    Duplicates, // 選択グループの paths + path_list_state（必要なら）
}
```

- `n/p`（次/前の画像）とスライドショーは `ActiveList` の画像候補を移動する。
  - Search では `search_results` 内の画像だけを循環し、`list_state` を更新して
    `update_preview()`。
  - Tasks には `ActiveList` が存在しないため、Preview 系キー自体を Tasks Details に
    渡さない（§5）。
- image 表示中の `e` / Preview ダブルクリック Edit は既存どおり Info 通知で抑止。
- Search から編集を開始した場合:
  - `focus = Terminal`、共通 Preview 描画で Terminal を表示。
  - デタッチ（`Ctrl+]` / `Esc Esc`）後は `focus = Explorer`（Search 一覧）へ戻り、
    選択中 Search 結果の Preview を再読み込みする。
  - 画面は Search のまま。Terminal セッションは Tasks から再アタッチ可能。

### 3.3 Tasks Details は Preview と分離する

Tasks の右ペインは「ファイル Preview」ではないため、`PreviewComponent` を
使い回さず、Task 専用の描画・キー処理にする（§5）。
これにより `e` / `n` / `p` / `s` / zoom 等の誤爆を構造的に防ぐ。

## 4. Search Results 仕様

### 4.1 レイアウト

- 既存どおり左右 40% / 60%。左一覧タイトル ` Search Results `、
  右は共通 Preview ペイン。
- フォーカス枠は左 = `Focus::Explorer`、右 = `Focus::Preview`。
- 左一覧は選択行ハイライト。0 件時は一覧に案内メッセージを表示し、
  右ペインは空（または「No matches」案内）。

### 4.2 左一覧（Search Results）

キー:

| キー | 動作 |
|---|---|
| `Up` / `Down` | 1 行移動。選択が変わった時だけ `update_preview()` |
| `Shift+Up` / `Shift+Down` | 10 行移動（Files と同じ） |
| `PageUp` / `PageDown` | 25 行移動（Files と同じ） |
| `Enter` / `Right` | 選択結果のファイル位置へジャンプ（Explorer で対象選択） |
| `e` | 選択結果を Edit（`open_in_editor_for_path`）。画像表示中/画像ファイルは既存ガード |
| `Tab` | Preview へフォーカス |
| `Esc` | 通知があれば全体処理で消去 → 無ければ Explorer へ戻る |
| `h` / `?` | Guide |

- `reverse_scroll` は既存の `move_selection` 経由で適用。
- 端で移動量が 0 のときは Preview を再読込しない。
- ダブルクリックは Enter と同じ「位置へジャンプ」。
- 一覧に `[x]` 等のマーク表示は今回追加しない（`Space` マーク/コンテキストメニューは §10）。

マウス:

| 操作 | 動作 |
|---|---|
| 左クリック行 | 左ペインへフォーカス、行選択、Preview 更新 |
| 左ダブルクリック | 位置へジャンプ |
| ホイール | 1 ノッチ = 1 行、`reverse_scroll` 対応。ホバー中の一覧をスクロールし、フォーカスは変更しない |
| 右ペイン左クリック | Preview へフォーカス（Preview ダブルクリック Edit は既存仕様） |
| 右ペイン ホイール | Preview をスクロール/パン |
| 右クリック（一覧/右ペイン） | 消費して何もしない（将来コンテキストメニュー） |

### 4.3 右 Preview

Explorer Preview と完全に同じ挙動:

- タイトル ` Preview: <filename>` / 画像はズーム率付き。
- テキスト: `Up/Down` スクロール、ホイール 3 行、`e` Edit、`Tab`/`Esc` で一覧へ。
- 画像: `Up/Down/Left/Right` パン、`+/-/z/x` ズーム、`m` スケール、`b` 背景、
  `n/p` は **Search Results 内の前後画像**、`s` スライドショーも Search Results 内で動作。
- `Tab` で左一覧へ。`Esc` で左一覧へ（ビューは出ない）。
- ダブルクリック Edit は Preview フォーカス時のみ有効。左一覧からは
  1 クリック目で Preview フォーカス、追加 2 クリックで Edit（既存の
  実質トリプルクリック仕様を維持）。画像表示中は Info 通知で抑止。
- 読み込み中はローディングプレースホルダ、失敗時はエラーテキスト。

### 4.4 進入・復帰

- `r`（最後の検索結果ジャンプ） / Task の Keyword Search を開く / `enter_search_view`
  のいずれも、`focus = Explorer`、先頭選択、Preview 更新で統一。
- Search Preview から Edit に入りデタッチした場合は Search に留まり、
  左一覧フォーカス + 選択結果 Preview 再表示。
- Search 一覧で `Esc` すると Explorer へ戻る（既存維持）。

### 4.5 Refresh

- `R` / 代替キー: Search の選択結果パスをキャッシュ無効化し、
  現在ディレクトリ一覧と選択 Preview を再取得する（検索自体は再実行しない）。
- 結果一覧の内容はタスク完了時のスナップショットのまま。
- 検索をやり直す場合は Explorer の `s` を使う（Guide/ヒントで明示）。

## 5. Tasks 仕様

### 5.1 コンポーネント構成

`SearchComponent` から Tasks 描画・操作を分離し、Task 専用コンポーネントにする。

- `TaskComponent`（新規、または同等の明確な責務分離）
  - 左: Task History 一覧
  - 右: Task Details
- `mod.rs` のキー/マウスディスパッチ:

```rust
match (app.view_mode, app.focus) {
    (ViewMode::Search, Focus::Preview) => preview.handle_event(...),
    (ViewMode::Search | ViewMode::Duplicates, ...) => ...,
    (ViewMode::Tasks, Focus::Preview) => task_details.handle_event(...),
    (ViewMode::Tasks, _) => task_list.handle_event(...),
    ...
}
```

`Focus` は既存どおり左 = `Explorer`、右 = `Preview` を使うが、
`TaskComponent` 内では「一覧」「Details」として扱う。

### 5.2 Task 一覧

- 並びは既存どおり新しいタスクが先頭（`tasks().iter().rev()`）。
- 行表示を改善する:
  - Task ID / 時刻 / 状態 / 説明 / 進捗。
  - 例: `#12 14:05 RUNNING Search 'foo' in /path [████░░░░] 52% (26/50)`
  - 状態ごとの色: Running Cyan、Queued Yellow、Finished Green、Failed Red、
    Cancelled DarkGray。選択行ハイライトは既存維持。
  - 幅が足りない場合は説明を末尾省略し、一覧が崩れないようにする。
- 空のときは「No tasks yet. Start a search with s, duplicate search with d,
  or open an editor/action.」等の案内を表示。

選択の安定化:

- `App::selected_task_id: Option<TaskId>` を導入し、行番号ではなく TaskId を保持。
- キー移動・マウスクリック・画面進入時に選択行と `selected_task_id` を同期。
- 新規タスク追加・履歴上限による削除・イベント処理後に `sync_task_selection()`:
  - 選択中 ID が残っていれば同じタスクを指す行へ移動。
  - 消えていれば同じ行番号を件数範囲へクランプ（0 件なら `None`）。
- 一覧の選択変更時は Task Details のスクロールを先頭へ戻す。

キー:

| キー | 動作 |
|---|---|
| `Up` / `Down` | 1 行移動 |
| `Shift+Up/Down` | 10 行移動 |
| `PageUp/PageDown` | 25 行移動 |
| `Enter` / `Right` / ダブルクリック | 選択タスクを開く（結果ジャンプ / ターミナル再アタッチ） |
| `x` / `c` | 選択タスクをキャンセル |
| `Ctrl+C` | 既存どおり選択タスクをキャンセル（Details フォーカスでも可） |
| `Tab` | Details へフォーカス |
| `Esc` | 通知消去 → Explorer へ戻る |
| `h` / `?` | Guide |

- `x/c` は一覧フォーカス時のみ有効。Details では `Ctrl+C` のみ選択タスクを対象にする。
- 実行中でないタスクへのキャンセルは既存の `cancel_task_by_id` の挙動に従う。

マウス:

- 左クリック行: 一覧フォーカス + 選択 + Details 更新。
- 左ダブルクリック: タスクを開く。
- ホイール: 1 ノッチ 1 行、`reverse_scroll` 対応。
- 右 Details クリック: Details フォーカス。
- 右 Details ホイール: Details スクロール。
- 右クリックは今回消費のみ（§10）。

### 5.3 Task Details

ファイル Preview の状態を流用せず、選択中タスクから直接描画する。

- 表示は毎フレーム（またはイベント更新時）に `TaskRecord` から生成するため、
  進捗・状態・終了時刻・結果が自動的に最新になる。
- スクロール位置は `task_details_scroll: u16`（App または TaskComponent）で管理。
  - 選択タスク変更時は 0 に戻す。
  - 実行中タスクの進捗更新では維持し、内容増加後に末尾を超えないようクランプ。
- タイトルは ` Task #<id> - <STATUS> `（選択なしは ` Task Details `）。
- フォーカス枠は他ペインと同じテーマ色。

内容:

```text
 Task #12
 Type        : Keyword Search
 Description : Search 'foo' in /path
 Status      : RUNNING
 Started     : 2026-12-23 14:05:00
 Elapsed     : 12s
 CWD         : /path

 Progress
   Searching: 52% [█████░░░] (26/50)
   <progress.message / phase>

 Queue
   Position #1 of 1 running scan (max 2)

 Result
   <result_message>
   <エラー>

 Results Summary
   <duplicates: 件数 + 上位グループ>
   <search: 件数 + 上位パス（例: 最大10件 + "... and N more")>
```

- 実行中は Elapsed を表示（ティックごとに更新）。
- 終了済みは Finished と経過秒数。
- キャンセル要求中は `Cancellation requested; waiting for worker to stop...`。
- キュー待ちは scan queue / terminal queue 内の位置と上限を表示。
- 長い説明・パスは折り返し、画像/PVC 等の Preview 状態は持たない。

キー（Details フォーカス）:

| キー | 動作 |
|---|---|
| `Up` / `Down` | 1 行スクロール（`reverse_scroll` 対応） |
| `PageUp` / `PageDown` | 表示高さ - 1 行スクロール |
| `Home` / `End` | 先頭 / 末尾へ |
| `Tab` | 一覧へフォーカス |
| `Esc` | 一覧へフォーカス（ビューは出ない） |
| `Ctrl+C` | 選択タスクをキャンセル |
| `h` / `?` | Guide |

`e` / `n` / `p` / `s` / zoom 等は扱わない（受け取っても何もしない）。
Preview 由来の状態を変更しないことをテストで保証する。

### 5.4 Tasks への進入・復帰

- Explorer の `t`、コンテキストメニューの Task History、`enter_tasks_view()` を共通化。
- 進入時は一覧フォーカス、選択は既存 ID または先頭。
- `Preview` のリソース（画像・ハイライト・ロード中・`active_terminal` 表示）は
  クリアするが、実行中 Terminal セッションやタスクは停止しない。
- タスクを開く:
  - DuplicateSearch Finished → Duplicates 画面、先頭選択。
  - KeywordSearch Finished → Search 画面、`enter_search_view`、先頭結果 Preview。
  - Terminal/Action でセッション生存 → Explorer に戻って該当パスを再アタッチ、
    `focus = Terminal`（既存挙動）。
  - 実行中/該当端末なし/BulkAction → 既存の通知。
- 一覧の Task ID は開いた後も Tasks に戻った際に維持できる（`selected_task_id`）。

### 5.5 Refresh

- Tasks 画面の `R` / 代替キーは、背後のディレクトリではなく
  タスク一覧の同期・選択維持・Details 再描画（スクロールクランプ）を行う。
- ディレクトリ再取得は行わない。エラー通知も不要。
- StatusBar に Refresh ヒントを出すかは下記ヒント表に合わせる。

## 6. StatusBar / Guide

### 6.1 ヒント表

`StatusBar` は `(view_mode, focus, has_image_preview, slideshow)` で決定する。

| 画面 / フォーカス | ヒント（`[h] Guide` は共通で残す） |
|---|---|
| Explorer 一覧 | `[Arrows] Nav [Enter] Open [R/F5] Refresh [h] Guide`（既存） |
| Explorer Preview テキスト | `[Arrows] Scroll [e] Edit [R/F5] Refresh [h] Guide`（既存） |
| Explorer Preview 画像 | `[n/p] Next/Prev [s] Start/Stop SS [R/F5] Refresh [h] Guide`（既存） |
| Search 一覧 | `[Arrows] Nav [Enter] Jump [Tab] Preview [R/F5] Refresh [h] Guide` |
| Search Preview テキスト | `[Arrows] Scroll [e] Edit [Tab] List [R/F5] Refresh [h] Guide` |
| Search Preview 画像 | `[n/p] Next/Prev [s] Start/Stop SS [Tab] List [R/F5] Refresh [h] Guide` |
| Tasks 一覧 | `[Arrows] Nav [Enter] Open [x/c] Cancel [Tab] Details [R/F5] Refresh [h] Guide` |
| Tasks Details | `[Arrows] Scroll [Tab] List [R/F5] Refresh [h] Guide` |

- 代替キー設定（`F5`/`F6`/`none`）に追従。
- Terminal/Edit フォーカス時は従来どおり Refresh を出さず端末転送。
- Tasks Details に `[e] Edit` を出さない。

### 6.2 Guide

`Files` セクションの Search / Tasks 説明を更新する。

- Search: Up/Down、Shift+Up/Down、PageUp/PageDown、Enter/Right ジャンプ、
  `e` Edit、Tab Preview（左右往復）、Esc（Preview→一覧→Explorer）、
  R Refresh、マウスクリック/ダブルクリック/ホイール、右ペインの Preview 操作。
- Tasks: Up/Down、Shift+Up/Down、PageUp/PageDown、Enter 開く、x/c キャンセル、
  Tab Details、Esc の 2 段階、R Refresh、マウス操作、Details スクロール。

Guide の初期セクション:

- Search 一覧フォーカス → `Files`
- Search Preview フォーカス → `Preview/Edit`
- Tasks（一覧・Details とも）→ `Files`
- Explorer / Duplicates は既存維持。

`Preview/Edit` セクションの画像 `n/p/s` 説明は「現在の一覧（Explorer または
Search Results）の画像を移動」と分かる表現にする。

## 7. 実装上の整理

- `src/tui/components/search.rs`
  - Tasks を分離し、Search Results 一覧 + 共通 Preview 描画へ。
  - 左一覧のキー/マウスを Files 同等の移動・`e`・`Tab` に拡張。
  - 選択不変時に `update_preview()` しない。
  - 0 件表示。
- `src/tui/components/task.rs`（新規）
  - Task 一覧と Task Details の描画・イベント処理。
  - 状態色、進捗バー、空表示、Details スクロール。
- `src/tui/components/preview.rs`
  - Preview 描画を共通関数化して Search/Duplicates から利用。
  - ビュー対応の画像移動、Search からの Edit/デタッチ復帰。
- `src/tui/app.rs`
  - `selected_task_id`、`task_details_scroll`、ペインヘルパー。
  - `enter_search_view` / `enter_tasks_view` / `open_search_result_location`。
  - `toggle_focus` の Search/Tasks 対応。
  - `ActiveList` 相当の画像移動ヘルパー。
  - `refresh_current_view` のビュー別分岐。
- `src/tui/mod.rs`
  - Search/Tasks のディスパッチ分離、Task Details へ Preview を渡さない。
  - タスクイベント/ティック後の選択同期・再描画。
- `src/tui/components/status_bar.rs`, `guide_overlay.rs`
  - ヒント表・Guide 文言・初期セクション。
- `src/tui/ui.rs`
  - 進捗バーヘルパー（`progress_bar`）追加。

## 8. Refresh のビュー別仕様

| view_mode | `R` / 代替キー |
|---|---|
| Explorer | 現在ディレクトリ再取得 + 選択復元 + Preview 更新（既存） |
| Search | 選択結果の Preview キャッシュ無効化 + 現在ディレクトリ一覧更新 + Preview 更新。検索結果集合は変更しない |
| Tasks | タスク選択同期 + Details 再描画（スクロールクランプのみ）。ディレクトリは触らない |
| Duplicates | 既存維持 |

モーダル表示中・Terminal/Edit フォーカス中は既存の優先順位を維持し、
ここでの Refresh を実行しない。

## 9. テスト計画

### 9.1 ペイン共通

- Search / Tasks で `Tab` が一覧↔Preview/Details を往復する。
- 右ペインで `Esc` → 一覧フォーカス、左一覧で `Esc` → Explorer。
- Search 一覧のキー移動（Up/Down、Shift±10、Page±25）で選択と Preview が追従し、
  端で `preview_request_id` が増えない。
- ホイールはホバー中のペインをスクロールし、フォーカスを奪わない。
- 左クリック選択・右クリック消費・ダブルクリック動作。

### 9.2 Search

- 左一覧 `e` で選択結果を編集開始（画像は Info 抑止）。
- Preview ダブルクリック Edit（左一覧から実質トリプル、Preview フォーカスから 2 回）。
- Search から編集開始したとき Terminal が右ペインに描画され、デタッチ後に
  Search 一覧へ戻り選択結果の Preview が再表示される。
- Search Preview の画像 `n/p` / スライドショーが `search_results` 内を移動し、
  Explorer の `entries` / `table_state` を変更しない。
- Search 右ペインのローディングプレースホルダ表示。
- `enter_search_view` / Task 結果ジャンプ / `r` の初期フォーカス・選択・Preview 更新。
- Search の `R` が検索結果を消さず選択 Preview を更新する。
- 0 件時の案内表示。

### 9.3 Tasks

- 新規タスク追加・履歴削除で選択中 Task ID が維持される。
- 進捗/完了/失敗/キャンセルイベント後に Details が更新され、
  スクロール位置が維持される。別タスク選択時は先頭へ戻る。
- Details に Task ID / Type / Status / 時間 / キュー位置 / 進捗バー /
  エラー / 結果概要が表示される。
- Details フォーカスで `e/n/p/s/+/-` を押しても Preview 状態、
  Explorer 選択、スライドショーが変化しない。
- Details の Up/Down/PageUp/PageDown/Home/End スクロール。
- `x/c`・`Ctrl+C` のキャンセル、Enter/ダブルクリックの各開き先
  （Duplicates / Search / Terminal 再アタッチ / エラー通知）。
- `t`・コンテキストメニュー・`enter_tasks_view` で一覧フォーカスと選択が正しい。
- 0 件時の案内表示。

### 9.4 StatusBar / Guide / その他

- ヒント表の各状態で期待文言が出る（Tasks Details に Edit が無い等）。
- Guide の Search/Tasks 説明と初期セクション（Tasks Details → Files）。
- 既存のマウス・狭い画面・Preview/Edit・Refresh テストが全て回帰しない。

## 10. 今回の対象外 / 将来拡張

- Search Results / Tasks の右クリックコンテキストメニュー
  （既存の `ContextMenuItem` モデルを対象パス/Task 対応へ拡張して追加可能）。
- Search Results での Mark/一括 Action/Delete。
- Search 条件の再編集・結果のリアルタイム更新。
- Duplicates の左右ペイン操作統一（Preview 共通描画の恩恵は受けるが、
  キー・フォーカス仕様の全面見直しは別設計）。
