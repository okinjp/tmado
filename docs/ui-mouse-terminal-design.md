# UIマウス対応・Preview/Edit表示・ヘルプ端末情報 設計

## 目的

- 画面・ポップアップ全体でマウス操作の抜け漏れを解消し、クリックが背後の画面へ
  突き抜ける問題を防ぐ。
- Previewペインが「閲覧（Preview）」か「編集（Edit）」かを明示する。
- ヘルプ画面に起動時に収集した簡易な端末情報を表示し、画像表示方式
  （Kitty / Sixel / iTerm2 / Halfblocks）の表示をPreviewタイトルから移動する。
- 個別修正に終わらず、マウス対応漏れを再発させない共通構造・テストを設計する。

## 1. 現状のマウス対応点検

| 画面 / ポップアップ | 現状 | 問題点 |
|---|---|---|
| Explorer 一覧 | 左クリック選択、ダブルクリックでディレクトリ移動、右クリックでアクションメニュー、ホイール移動 | 動作するがレイアウト/選択計算が `App::handle_mouse_event` に直書き。クリック位置計算がExplorer専用 |
| Previewペイン | クリックでフォーカス、ホイールでテキストスクロール/画像パン | 閲覧/編集モードの表示なし。端末表示中のホイールが下の選択処理へ流れる可能性 |
| Search / Tasks画面 | `App::handle_mouse_event` へ委譲 | レイアウトは左リスト+右詳細だが、ハンドラはExplorerのentriesを対象にするためクリック行がずれる。検索結果/Taskの選択・Enter相当・詳細スクロールがマウス非対応 |
| Duplicates画面 | 同上 | Groups / Paths のクリック選択、マーク切替、Previewフォーカス、スクロールがマウス非対応（背後でExplorerの行を選択してしまう） |
| ActionMenu | 左クリックで項目実行、外側クリックで閉じる | 外側クリック時に `Message::None` を返すため背後のExplorer等へクリックが突き抜ける。件数が表示高さを超えた場合のホイールスクロールなし |
| ActionForm | 入力欄クリック、Run/Cancelクリック | 外側クリックで `Message::None` を返しクリックが突き抜ける。ホイール/フォーカス移動の補助なし |
| InputBox（Search/Path） | マウス処理なし | 入力欄領域を保持せず、クリックやホイールが背後の画面へ流れる |
| Guide / Helpオーバーレイ | マウス処理なし、特定キー以外は `Message::None` | 背後の画面が操作される。閉じる/スクロール操作がマウスでできない |
| 終了確認ポップアップ | キーボード（y/n/Esc）のみ | Yes/Noボタンの描画領域がなくクリック不可。マウスイベントは `waiting_to_quit` で読み捨てられ無反応 |
| StatusBar | 描画のみ | クリック操作は対象外（今回も対象外） |
| Terminal表示 | キー入力のみ対象 | マウスホイール等が背後の選択処理へ流れ得る。子プロセスへのマウス転送は今回対象外だが、少なくとも突き抜けは防ぐ |

### 根本原因

1. **描画とイベントで座標情報を共有していない**
   - Popupごとに `last_area` を持つもの、持たないもの（InputBox/Guide/Quit確認）が混在。
   - Explorer専用の `select_at` が、Search/Tasks/Duplicatesのリストにも使われている。
2. **モーダルが未処理イベントを `Message::None` で返し、背後の処理へフォールスルーする**
   - モーダルは開いている間、マウス/キーの所有権を排他的に持つべき。
3. **コンポーネントごとにマウス実装の有無がばらばら**
   - 新しいポップアップを追加しても、マウス対応を忘れても検出されない。

## 2. 共通マウスルーティング設計

### 2.1 排他的な入力レイヤー

入力レイヤーを明示的に定義し、常に最上位の1レイヤーだけが入力を受け取る。

```rust
enum InputLayer {
    QuitConfirm,
    GuideOverlay,
    ActionMenu,
    ActionForm,
    InputBox,
    Terminal,
    View(ViewMode),
}
```

優先順位は現在の処理順と同一。最上位のレイヤーが存在する場合:

- そのレイヤーが処理した/しないに関係なく、**下位レイヤーへイベントを渡さない**。
- マウスイベントは `handle_mouse()` へ渡し、未ヒット時はレイヤー側で
  「消費して何もしない」か「キャンセル/閉じる」を明示的に決める。
- これにより、ActionMenu外クリック→背後のExplorerクリックのような
  クリック突き抜けを構造的に防ぐ。

キーボードについても、モーダルが開いている間は未処理キーを背後の画面へ
渡さない（現状の `Message::None` フォールスルーを廃止またはレイヤー内で消費）。

### 2.2 単一のレイアウト/ヒット領域

描画時に確定した矩形を `UiLayout`（または `HitMap`）として保存し、
描画とマウスヒットテストの両方で同じ矩形を使う。

```rust
struct UiLayout {
    main: Rect,
    list: Rect,          // Explorer / Search / Tasks / Duplicates Groups
    detail: Rect,        // Preview / Search詳細 / Tasks詳細
    paths: Option<Rect>, // Duplicates Paths
    preview: Option<Rect>,
    status: Rect,

    action_menu: Option<PopupLayout>,
    action_form: Option<ActionFormLayout>,
    input_box: Option<Rect>,
    guide: Option<PopupLayout>,
    quit_confirm: Option<QuitConfirmLayout>,
}
```

- 各コンポーネントの `draw` で確定した矩形を `UiLayout` に登録する。
- 行選択は共通ヘルパーを使う:

```rust
fn list_row_at(
    area: Rect,
    state: &ListState,
    row_count: usize,
    has_header: bool,
    y: u16,
) -> Option<usize>;
```

- 枠線・ヘッダー・スクロールオフセットを一箇所で扱い、`select_at` のような
  Explorer専用計算を廃止する。
- `rect_contains(rect, mouse.column, mouse.row)` 等の小さなヘルパーを共通化。

### 2.3 コンポーネント契約

- `Component` にマウス処理を明示する（または既存 `handle_event` 内で
  `Event::Mouse` を必ず処理する）。
- モーダルコンポーネントは:
  - 表示中は全マウスイベントを `Consume` する。
  - クリック対象（項目、ボタン、入力欄）の矩形を `draw` 時に保存する。
  - 外側クリックの挙動を下表の通り統一する。
- 新規ポップアップ追加時のチェックリスト:
  1. `draw` で矩形を保存しているか
  2. 左クリック/右クリック/ホイールの挙動を定義したか
  3. モーダル表示中のイベントを排他的に消費しているか
  4. マウス操作の単体テストを追加したか

## 3. 画面・ポップアップ別のマウス仕様

### 3.1 モーダル/ポップアップ

| レイヤー | 左クリック | 右クリック/外側 | ホイール |
|---|---|---|---|
| 終了確認 | Yes/Noボタンで実行/キャンセル | 外側クリックでキャンセル | 無視（消費） |
| Guide / Help | 内部はなし。閉じるボタンがあれば閉じる | 外側クリックで閉じる | 内容が画面を超える場合スクロール |
| ActionMenu | 項目クリックで選択・実行 | 外側クリックで閉じる（消費） | 項目リストをスクロール |
| ActionForm | 入力欄へフォーカス、Run/Cancel実行 | 外側クリックは無視して消費（誤操作防止）。Esc/Cancelで閉じる | 入力を破棄しないよう無視（消費） |
| InputBox | 入力欄内クリックは消費 | 外側クリックでキャンセル（Esc相当） | 無視（消費） |

補足:
- ActionMenu外クリックは「閉じるだけ」で、同じクリックを背後のExplorerに渡さない。
- Guide/InputBoxの外側クリックは閉じる/キャンセルとし、必ず `Message::Consume`。
- ActionFormは入力内容を守るため外側クリックで閉じない。

### 3.2 ビュー画面

- **Explorer**: 現状維持（左クリック選択、ダブルクリックでディレクトリ移動、
  右クリックでアクションメニュー、ホイールで移動）。共通 `list_row_at` へ移行。
- **Search / Tasks**:
  - 左リスト: クリックで行選択＋`update_preview`
  - ダブルクリック（またはクリック後のEnter相当）: Searchは結果位置へジャンプ、
    Tasksはタスクを開く/ジャンプ
  - 右詳細: クリックでPreviewフォーカス、テキストはホイールスクロール
  - ホイール: ポインタ位置に応じて左リストまたは右詳細をスクロール
- **Duplicates**:
  - Groupsクリックでグループ選択、Paths先頭を選択しPreview更新
  - Pathsクリックでパス選択＋Preview更新、マーク列/行クリックでマーク切替
  - PreviewクリックでPreviewフォーカス
  - ホイールはポインタ位置のGroups/Paths/Previewをスクロール
- **Preview**:
  - クリックでPreviewフォーカス
  - 画像: ホイールでパン、テキスト: ホイールでスクロール
  - Edit（Terminal）表示中: マウスイベントは下のExplorer等へ渡さず消費。
    子プロセスへのマウス転送（SGRマウス）は将来課題。
- **Terminal**: ホイール等で背後の選択が動かないよう、Terminalレイヤーで消費。

## 4. Preview / Edit モード表示

### 4.1 状態モデル

Previewペインのモードは、表示内容から一意に導出する。

```rust
enum PreviewPaneMode {
    Preview, // 通常のファイル/画像/テキスト閲覧
    Edit,    // active_terminal が表示されている（エディタ/シェル/アクション端末）
}
```

- `active_terminal.is_some()` のとき `Edit`、それ以外は `Preview`。
- デタッチや子プロセス終了で `active_terminal` がクリアされたら自動的に `Preview` に戻る。
- 追加のトグル状態は持たない（状態の二重管理を避ける）。

### 4.2 表示

- ペインタイトルをモードに応じて切り替える:
  - 閲覧: ` Preview`（画像は ` Preview 100%` のようにズーム率を表示）
  - 編集: ` Edit`（必要ならファイル名や `Terminal` を併記）
- タイトル文言を主たる表示とし、枠色は補助:
  - Previewフォーカス: 現行のテーマ色
  - Editフォーカス: 別色（例: 緑/シアン）でモードを補強
- ステータスバーのヒント（`Ctrl+] Detach / Esc Esc Detach`）はEdit時に継続表示。
- `preview_title()` を `preview_pane_title()` 相当へ統合し、
  PreviewComponent / Search詳細 / Duplicates Previewで同じ表示を使う。

### 4.3 画像プロトコル表示の移動

- 現在: ` Preview [Kitty] 100%`
- 変更後: ` Preview 100%`（または ` Edit`）
- 画像表示方式（`Halfblocks` / `Sixel` / `Kitty` / `iTerm2`）は
  ヘルプ画面の端末情報へ移動する。
- `preview_protocol` は画像エンコードやテスト用の内部情報として保持してもよいが、
  ペインタイトルには出さない。

## 5. ヘルプ画面の端末情報

### 5.1 収集タイミングとデータ

端末情報は起動時に1回だけ収集したスナップショットを `App` に保持する。
ヘルプを開くたびに端末クエリ（エスケープシーケンス）を送らない。

```rust
struct TerminalInfo {
    term: Option<String>,
    term_program: Option<String>,
    multiplexer: Option<String>, // "tmux" / "screen" / None
    version: Option<String>,     // XTVERSION等が取得できた場合
    protocol: &'static str,      // Halfblocks / Sixel / Kitty / iTerm2
    protocol_source: ProtocolSource, // Config / AutoQuery / EnvHint / MultiplexerFallback / SshFallback
    font_size: (u16, u16),       // Pickerのセルサイズ
    backend: &'static str,       // Local / OneDrive / rclone
}
```

- `protocol_source` は `App::new` の分岐（設定強制、自動クエリ、環境変数ヒント、
  tmux/screenフォールバック、SSH XTVERSIONフォールバック）で記録する。
- 端末サイズ（cols x rows）はヘルプ描画時の `Frame::area()` から取得する。
- 端末クエリ結果のバージョンは、起動時に取得済みの場合のみ表示する。
  追加のクエリはヘルプ表示時に送らない。

### 5.2 ヘルプ表示例

既存の画面別キーガイドの末尾に `[ Terminal ]` セクションを追加する。

```text
 [ Terminal ]
 TERM            : xterm-256color
 Program         : WezTerm (or -)
 Multiplexer     : tmux (or -)
 Size            : 120 x 40
 Cell            : 10 x 20 px
 Image protocol  : Kitty (config)
 Backend         : Local
```

- プロトコルの表示例: `Kitty (config)` / `iTerm2 (env)` / `Halfblocks (auto)` など。
- 画面が小さい場合はGuideをスクロール可能にし、マウスホイール/PageUp/PageDownで
  端末情報まで閲覧できるようにする。
- 情報は簡潔に保ち、環境変数やパスの秘匿情報（トークン等）は出さない。

## 6. テスト・再発防止計画

### 6.1 単体・UIテスト

- `UiLayout` / `list_row_at` / `rect_contains` の境界テスト
  （枠線、ヘッダー、スクロールオフセット、空リスト、末尾行）
- ポップアップごとのマウステスト:
  - 終了確認: Yes/Noクリック、外側クリックでキャンセル
  - Guide: 外側クリックで閉じる、ホイールスクロール
  - ActionMenu: 項目クリック実行、外側クリックで閉じて**背後選択が変わらない**
  - ActionForm: 入力欄/Run/Cancelクリック、外側クリックで背後の画面が動かない
  - InputBox: 外側クリックでキャンセル、背後の画面が動かない
- ビューごとのマウステスト:
  - Search/Tasksの行クリック・ダブルクリック・詳細スクロール
  - DuplicatesのGroups/Paths選択・マーク切替・Previewフォーカス
  - Previewの画像ホイールパン/テキストスクロール
- Preview/Editタイトル:
  - 初期状態は `Preview`、編集開始で `Edit`、デタッチ/終了で `Preview`
  - タイトルに画像プロトコル名が含まれないこと
- TerminalInfo:
  - 起動時にプロトコル/ソース/フォントサイズが記録される
  - ヘルプ描画に `[ Terminal ]` とプロトコル名が表示される
  - ヘルプを開いても新規の端末クエリが発生しない（取得関数を呼ばない構造）

### 6.2 再発防止

- **排他レイヤーをテストで保証**: モーダル表示中に背景の選択状態・
  フォーカス・ファイル変更が発生しないことをクリックテストで検証する。
- **クリック対象の網羅テスト**: 各ポップアップの描画結果からボタン/項目矩形の中央を
  クリックし、期待アクションを検証する。新しいポップアップは同じテンプレートを追加。
- **共有レイアウトを強制**: コンポーネントは自前の座標計算でイベント処理せず、
  `UiLayout` に保存した矩形のみを使う規約にする。
- `feature/e2e-tests` 側へ PTY + SGRマウスシーケンスで、主要ポップアップと
  Search/Duplicatesのクリック操作テストを追加する（既存E2Eブランチは別管理）。

## 7. 実装フェーズ

1. `UiLayout` / 共通ヒットテスト / 排他的入力レイヤーの導入
2. 全ポップアップ（終了確認、Guide、ActionMenu、ActionForm、InputBox）のマウス対応と
   クリック突き抜け修正
3. Search / Tasks / Duplicates の画面別マウス対応
4. Preview / Edit モード表示、画像プロトコルをタイトルから削除
5. `TerminalInfo` 収集とヘルプ画面の端末情報表示（スクロール対応）
6. 単体/UIテスト・E2E追加、README/GEMINI/ガイド更新、手動確認

## 8. 未決事項

- ActionFormの外側クリックは「無視して消費」を推奨。InputBox/Guideは「閉じる」を推奨。
  この差を利用者に分かりやすく案内するか。
- Editモードのタイトルを単に `Edit` とするか、`Edit: filename` のように対象を併記するか。
- Terminal表示中のマウス入力を子プロセスへSGR転送するか（今回は突き抜け防止のみ）。
- Guideを1ページのまま端末情報を追記するか、ヘルプ内でセクション切替/スクロールにするか
  （端末サイズが小さい場合に備えスクロール対応を推奨）。
