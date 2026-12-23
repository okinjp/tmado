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
| 終了確認 | Yes/Noボタンで実行/キャンセル | 外側クリックは無視（消費、何もしない） | 無視（消費） |
| Guide / Help | セクションタブ/リンク等の表示要素のみ反応 | 外側クリックは無視（消費、何もしない） | 現在セクションをスクロール |
| ActionMenu | 項目クリックで選択・実行 | 外側クリックは無視（消費、閉じない） | 項目リストをスクロール |
| ActionForm | 入力欄へフォーカス、Run/Cancel実行 | 外側クリックは無視（消費、何もしない） | 入力を破棄しないよう無視（消費） |
| InputBox | 入力欄内クリックは消費 | 外側クリックは無視（消費、何もしない） | 無視（消費） |

補足:
- **すべてのポップアップ/モーダルで、外側クリックは「イベントを消費して何もしない」**。
  外側クリックによる暗黙の閉じる/キャンセルは行わず、背後の画面にも渡さない。
- 閉じる操作は明示的なもの（Esc、`q`/`h`、Cancelボタン、外側以外の専用操作）に限定する。
- Quit確認の外側クリックはキャンセルにしない（Yes/Noボタン or n/Escのみ）。
- Terminalペイン外のクリックも同様に消費し、背後のExplorer等を誤操作しない。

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
  - Edit（Terminal）表示中は、Terminalペイン内のマウス入力を子プロセスへ転送する。
    ペイン外クリックは消費して何もしない。
- **Terminal**:
  - 子プロセスがマウスレポートを有効にしている場合、Terminalペイン内の
    クリック/リリース/ドラッグ/ホイール/移動を子PTYへ転送する（詳細は後述）。
  - 子プロセスがマウスレポートを無効な場合は、マウスイベントを消費して何もしない。
  - どちらの場合も背後のExplorer等へは渡さない。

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

- ペインタイトルをモードに応じて切り替え、**Preview/Editのどちらでも対象ファイル名を表示する**:
  - 閲覧: ` Preview: <filename>`（画像は ` Preview: <filename> 100%` のようにズーム率も表示）
  - 編集: ` Edit: <filename>`
  - ファイル名はbasenameを基本とし、幅が足りない場合は中央/末尾省略。
    アクション用の合成パス（`__action_*`）などファイル名として不適切な場合は
    タスク説明や `Terminal` をフォールバック表示する。
- タイトル文言を主たる表示とし、枠色は補助:
  - Previewフォーカス: 現行のテーマ色
  - Editフォーカス: 別色（例: 緑/シアン）でモードを補強
- ステータスバーのヒント（`Ctrl+] Detach / Esc Esc Detach`）はEdit時に継続表示。
- `preview_title()` を `preview_pane_title()` 相当へ統合し、
  PreviewComponent / Search詳細 / Duplicates Previewで同じ表示を使う。

### 4.3 画像プロトコル表示の移動

- 現在: ` Preview [Kitty] 100%`
- 変更後: ` Preview: photo.jpg 100%`（または ` Edit: note.txt`）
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
    app_version: &'static str,   // env!("CARGO_PKG_VERSION")
    terminal_version: Option<String>, // XTVERSION等（取得済みの場合のみ）
}
```

- `protocol_source` は `App::new` の分岐（設定強制、自動クエリ、環境変数ヒント、
  tmux/screenフォールバック、SSH XTVERSIONフォールバック）で記録する。
- 端末サイズ（cols x rows）はヘルプ描画時の `Frame::area()` から取得する。
- 端末クエリ結果のバージョンは、起動時に取得済みの場合のみ表示する。
  追加のクエリはヘルプ表示時に送らない。

### 5.2 Guideのセクション切り替えと表示

ヘルプ(Guide)を単一の長文ではなく、切り替え可能なセクション構成にする。

- セクション案:
  1. `Keys`（現在のビュー/フォーカスに応じたキー操作ガイド）
  2. `Terminal / Version`（端末情報・画像プロトコル・バージョン情報）
- 切り替え操作:
  - キーボード: `Tab` / `Shift-Tab` または `Left` / `Right`、`1` / `2`
  - マウス: ヘッダーのセクションタブをクリック
  - `Esc` / `h` / `?` / `q` で閉じる（現在のセクションは保持してもよい）
- 各セクションは独立したスクロール位置を持ち、ホイール/PageUp/PageDown/Up/Downで
  スクロールできる。セクション切り替え時はスクロール位置をリセットする。
- タブの矩形を `draw` 時に保存し、外側クリックは消費して何もしない。

`Terminal / Version` の表示例:

```text
 [ Terminal / Version ]
 TERM            : xterm-256color
 Program         : WezTerm (or -)
 Multiplexer     : tmux (or -)
 Size            : 120 x 40
 Cell            : 10 x 20 px
 Image protocol  : Kitty (config)
 Backend         : Local
 dd4x            : 0.1.0
 Terminal version: WezTerm 20240203-... (or -)
```

- プロトコルの表示例: `Kitty (config)` / `iTerm2 (env)` / `Halfblocks (auto)` など。
- `dd4x` は `env!("CARGO_PKG_VERSION")` を表示する。
- `Terminal version` は起動時に取得できた場合のみ表示し、ヘルプを開いた際に
  追加の端末クエリは送らない。
- 情報は簡潔に保ち、環境変数やパスの秘匿情報（トークン等）は出さない。

## 6. Terminalペインのマウス転送設計

### 対象と有効条件

- Terminalフォーカス中（`Focus::Terminal` かつ `active_terminal` あり）のみ対象。
- 子プロセスがマウスレポートを有効にしていることを `vt100::Screen` の
  `mouse_protocol_mode()` で判定する。
  - `None`: 転送しない（マウスイベントは消費して何もしない）
  - `Press`: ボタン押下のみ
  - `PressRelease`: 押下・解放
  - `ButtonMotion`: 押下・解放・ボタン押下中の移動
  - `AnyMotion`: 押下・解放・移動すべて
- エンコーディングは `mouse_protocol_encoding()` に従う。
  - `Sgr`: `ESC [ < Pb ; Px ; Py M`（押下/移動/ホイール）、`m`（解放）
  - `Default` / `Utf8`: 旧来の `ESC [ M <button+32> <x+32> <y+32>` 形式
- Terminalペイン内座標（枠線を除くinner area）を1始まりの列/行へ変換し、
  ペイン範囲外へはみ出さないようクランプする。ペイン外クリックは転送せず消費する。
- crosstermの修飾キー（Shift/Alt/Ctrl）をxtermのmodifier bit（+4/+8/+16）へ変換する。
- マウスイベントは必ず `Terminal` レイヤーで消費し、背後のExplorer/Previewへ渡さない。

### ボタンコード対応（SGR）

| 操作 | 基本コード |
|---|---:|
| 左/中/右ボタン | 0 / 1 / 2 |
| ホイール上/下/左/右 | 64 / 65 / 66 / 67 |
| ドラッグ/移動 | ボタンコード + 32 |
| 解放 | 3（SGRは `m` suffix） |
| Shift/Alt/Ctrl | +4 / +8 / +16 |

- 子プロセスがマウスを有効にしていない場合（通常のシェル/エディタなど）は、
  エスケープ文字列を送らない。これにより通常のシェルにゴミ入力を出さない。
- テストでは `vt100::Parser` に `?1000h` / `?1002h` / `?1006h` 等を流して
  モード/エンコーディングを設定し、生成バイト列と範囲外クリックの無転送を検証する。

## 7. テスト・再発防止計画

### 7.1 単体・UIテスト

- `UiLayout` / `list_row_at` / `rect_contains` の境界テスト
  （枠線、ヘッダー、スクロールオフセット、空リスト、末尾行）
- ポップアップごとのマウステスト:
  - 終了確認: Yes/Noクリック、外側クリックは何も起きない
  - Guide: セクションタブ切り替え、ホイールスクロール、外側クリックは何も起きない
  - ActionMenu: 項目クリック実行、外側クリックは閉じず背後の選択も変わらない
  - ActionForm: 入力欄/Run/Cancelクリック、外側クリックで何も起きない
  - InputBox: 外側クリックで何も起きない（背後の画面も動かない）
- ビューごとのマウステスト:
  - Search/Tasksの行クリック・ダブルクリック・詳細スクロール
  - DuplicatesのGroups/Paths選択・マーク切替・Previewフォーカス
  - Previewの画像ホイールパン/テキストスクロール
- Preview/Editタイトル:
  - 初期状態は `Preview: <filename>`、編集開始で `Edit: <filename>`、
    デタッチ/終了で `Preview: <filename>` に戻る
  - タイトルに画像プロトコル名が含まれないこと
- TerminalInfo / Guide:
  - 起動時にプロトコル/ソース/フォントサイズ/バージョン情報が記録される
  - Guideの `Terminal / Version` セクションに端末情報・dd4xバージョンが表示される
  - セクション切り替え（キー/タブクリック）とスクロールが動作する
  - ヘルプを開いても新規の端末クエリが発生しない（取得関数を呼ばない構造）
- Terminalマウス転送:
  - 子プロセスがマウス無効ならイベントを消費して何も送らない
  - SGR/Defaultエンコーディング、Press/PressRelease/ButtonMotion/AnyMotion、
    枠線を除いた1始まり座標、修飾キー、範囲外クリックを検証

### 7.2 再発防止

- **排他レイヤーをテストで保証**: モーダル表示中に背景の選択状態・
  フォーカス・ファイル変更が発生しないことをクリックテストで検証する。
- **クリック対象の網羅テスト**: 各ポップアップの描画結果からボタン/項目矩形の中央を
  クリックし、期待アクションを検証する。新しいポップアップは同じテンプレートを追加。
- **共有レイアウトを強制**: コンポーネントは自前の座標計算でイベント処理せず、
  `UiLayout` に保存した矩形のみを使う規約にする。
- `feature/e2e-tests` 側へ PTY + SGRマウスシーケンスで、主要ポップアップと
  Search/Duplicatesのクリック操作テストを追加する（既存E2Eブランチは別管理）。

## 8. 実装フェーズ

1. `UiLayout` / 共通ヒットテスト / 排他的入力レイヤーの導入
2. 全ポップアップ（終了確認、Guide、ActionMenu、ActionForm、InputBox）のマウス対応と
   クリック突き抜け修正（外側クリックは消費して何もしない）
3. Search / Tasks / Duplicates の画面別マウス対応
4. Terminalペインのマウス転送（子プロセスのmouse mode/encoding追従）
5. Preview / Edit モード表示（ファイル名付きタイトル）、画像プロトコルをタイトルから削除
6. `TerminalInfo` 収集、Guideのセクション切り替えと `Terminal / Version` 表示
7. 単体/UIテスト・E2E追加、README/GEMINI/ガイド更新、手動確認

## 9. その他の改善提案

今回の設計に併せて、余力があれば以下も実施する価値がある。

### 優先度 高
- **共通 `ConfirmDialog` コンポーネント**
  - 終了確認が `mod.rs` に直書きされており、マウス・テーマ・画面サイズ対応が漏れやすい。
  - Yes/Noボタン矩形、キーボード操作、Esc/外側クリック挙動を共通化し、
    他の確認ダイアログ（削除確認など）にも再利用する。
- **モーダルの開閉状態を一元管理**
  - `action_menu_open` / `show_guide_overlay` / `input_mode` / `waiting_to_quit` が
    分散しているため、同時に複数モーダルが開く状態を型で防ぐ
    （例: `ActiveModal` enum）。入力レイヤー選択もこれから導出する。
- **フォーカス/モードの視覚的統一**
  - Preview/Edit、Explorer、Search/Tasks、Duplicatesで枠色・タイトル・ステータスヒントの
    ルールを統一する。色だけに依存せずタイトル文字列でも示す。
- **小さい端末でのレイアウト保証**
  - ポップアップの幅/高さを端末サイズへクランプし、内容はスクロール可能にする。
  - 最小サイズ未満では列を詰める/ステータスを省略するなどのフォールバックを定義する。

### 優先度 中
- **マウス操作の一貫性向上**
  - ActionMenuやGuideのスクロールバー/現在位置表示。
  - 一覧のクリック列（ExplorerのName/Size/Modifiedヘッダー）でソート切替。
  - Duplicatesのチェックボックス列クリックでマーク切替を明確化。
- **通知/ステータスの整理**
  - エラーだけでなくタスク完了・キャンセル等の通知を区別し、トースト/バナーとして
    自動消去またはEsc消去のルールを統一する。
- **ヘルプの検索性・導線**
  - 起動時のGuideに「マウス操作」「端末情報」「バージョン」のタブを設け、
    最後に開いていたセクションを記憶する。
  - ステータスバーの `[h] Guide` をクリック可能にする。
- **キーボード/マウス操作の対応表をテストで維持**
  - 画面ごとの操作一覧（キー・マウス・結果）をテストケース表として管理し、
    新機能追加時に未対応操作を検出する。

### 優先度 低（将来）
- Terminalペインのリサイズ境界をマウスドラッグで変更可能にする。
- 画像プレビューのダブルクリックでFit/Actual切替、ドラッグでパン。
- 設定でマウスホイールのスクロール量・ダブルクリック間隔を調整可能にする。

## 10. 未決事項

- Preview/Editタイトルで長いファイル名を省略する方式（末尾/中央、何文字から省略か）。
- Guideのセクション切り替えキーを `Tab` / `Left` / `Right` / 数字のどれに割り当てるか
  （キー操作ガイドとの衝突を避けるため、`Tab` と `Left/Right` の併用を推奨）。
- Terminalマウス転送の `Utf8` エンコーディング対応をどこまで厳密に行うか
  （SGRが一般的だが、Default/Utf8も基本対応する方針）。
- マウス移動イベント（Moved）を常時処理するか、子プロセスがAnyMotionを有効にした場合のみ
  有効化するか（後者を推奨）。
