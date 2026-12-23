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
詳細は次節「10. 優先度中項目の詳細設計」で定義する。

- **マウス操作の一貫性向上**
  - ActionMenu / Guide のスクロール位置表示とウィンドウ計算の共通化
  - Explorerヘッダークリックによるソート切替・方向表示
  - Duplicatesチェックボックス列クリックによるマーク切替
- **通知/ステータスの整理**
  - 通知レベル・自動消去/手動消去・優先順位の統一
- **ヘルプの導線**
  - ステータスバーの `[h] Guide` をクリック可能にする
- **キーボード/マウス操作の対応表をテストで維持**
  - 本番と同じ入力ルーターを使う操作マトリクステスト

### 優先度 低（将来）
- Terminalペインのリサイズ境界をマウスドラッグで変更可能にする。
- 画像プレビューのダブルクリックでFit/Actual切替、ドラッグでパン。
- 設定でマウスホイールのスクロール量・ダブルクリック間隔を調整可能にする。

## 10. 優先度中項目の詳細設計

### 10.1 スクロールウィンドウと位置表示（ActionMenu / Guide）

#### 共通モデル

リスト・メニュー・Guideでスクロール計算を共通化する。

```rust
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ScrollWindow {
    offset: usize,
    visible: usize,
    total: usize,
}

fn scroll_window_for_selection(
    selected: usize,
    current_offset: usize,
    total: usize,
    viewport: usize,
) -> ScrollWindow;
```

- `selected` が常に `[offset, offset + visible)` に入るよう offset を調整する。
- `offset` は `total.saturating_sub(visible)` でクランプ。
- 空リスト/`viewport == 0` は `offset=0, visible=0`。
- ページ移動量は `visible.saturating_sub(1).max(1)`。

#### 位置表示

- タイトルに現在範囲と総数を表示する。
  - ActionMenu: ` Actions (4-10/18) `
  - Guide: ` Guide [Keys 1/2] (lines 6-20/35) `
- コンテンツ領域右端に1セル幅のスクロールバーを描画する（オーバーフロー時のみ）。
  - 上端に `▲`、下端に `▼`、トラックに `│`、サムに `█`。
  - サム高さ = `max(1, viewport * viewport / total)`
  - サム位置 = `offset * (viewport - thumb_height) / max(1, max_offset)`
  - 内側コンテンツ幅から1列を予約し、狭い場合はバーを省略してタイトルの数値のみ残す。
- 表示計算は `ScrollWindow` から行い、クリック行計算と描画で同じ値を使う。

#### ActionMenu

- 最大高さは端末高さからクランプ（`min(actions.len(), 12)` 件 + 枠2行）。
- ホイール上/下: 選択を1件上下（クランプ、末尾で止まる）。
  PageUp/PageDownはビューポート分。
- クリック: `Window.offset` を加味して項目indexを算出。
- スクロールで選択が変わっても `action_menu_state` の選択と表示を同期する。
- 外側クリックは消費して何もしない（第3章の決定通り）。

#### Guide

- セクションごとに `ScrollState { offset_lines: usize, max_lines: usize }` を保持する。
- 折り返し後の総行数は現在幅の `Paragraph::line_count(inner_width)` 相当で求める。
  幅変更時は再計算し、offsetをクランプする。
- スクロール操作:
  - ホイール: 3行
  - Up/Down: 1行
  - PageUp/PageDown / Space / BackSpace: 1ページ（`viewport - 1` 行）
- セクション切り替え時は対象セクションのoffsetを維持（初回は0）。
  Guideを閉じて再度開いた場合は、最後に選択していたセクションを保持する
  （アプリ起動中のみ。再起動時は `Keys` から開始）。
- タブはヘッダー行に描画し、各タブの `Rect` を保存してクリック切り替え可能にする。
  `Tab` / `Shift-Tab` / `Left` / `Right` でも切り替える。

#### テスト

- `scroll_window_for_selection`: 先頭/中央/末尾/空/0高さ/選択移動時のoffset。
- スクロールバー計算: オーバーフローなし、サム1セル最小、末尾で下端一致。
- ActionMenu: 12件超でホイール/PageUp/Down/クリックのindexが一致し、
  外側クリックで選択・開閉状態が変わらない。
- Guide: 長文を小さい領域で描画し、ホイール/ページ移動/セクション切替/再オープン時の
  offsetとタイトル表示を検証する。

### 10.2 Explorerヘッダークリックによるソート

#### ソート状態

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortDirection {
    Ascending,
    Descending,
}

pub struct SortState {
    pub by: SortBy,
    pub direction: SortDirection,
}
```

- 列ごとの初期方向:
  - Name: `Ascending`
  - Size: `Descending`
  - Date: `Descending`
- キーボード `n` / `z` / `D` は対応する列を選び、その列が既に選択中なら方向を
  トグルする（ヘッダークリックと同じ規則にする）。
- 比較時のタイブレークは名前（同値ならパス）で常に昇順にし、ソート結果を安定させる。
- `..` / `.` の特殊エントリは従来通りソート対象外。

#### 描画とヒット領域

- ヘッダーの各列ラベルに方向マーカーを付ける:
  - `Name ▲` / `Name ▼` / `Size ▲` / `Size ▼` / `Modified ▲` / `Modified ▼`
  - アクティブ列はボールド、非アクティブは通常。
- Tableの列制約（55% / 15% / 30%）と同じ `Layout::horizontal` でヘッダー行を分割し、
  各列の `Rect` を `UiLayout.explorer_header_columns: [Rect; 3]` に保存する。
  - 枠線内側の先頭行（`area.y + 1`）がヘッダー。
  - 描画とヒットテストの両方で同じ分割結果を使う。
- クリック動作（左ボタンのみ）:
  - 非アクティブ列: `sort_by` をその列、方向を初期方向に設定
  - アクティブ列: 方向を反転
  - ソート後は `sort_entries()` とキャッシュ無効化（`explorer_revision`）のみ行い、
    **バックエンドの再一覧取得は行わない**。
  - 選択中パスを保持し、可能なら再ソート後も同じファイルを選択する。
  - ソートで選択位置が変わってもPreviewの再読込は不要（同じファイルなら）。
- 右クリック/ホイール/ヘッダー外クリックは通常のExplorer処理へ（行選択など）。

#### テスト

- 各列クリックで `SortState` が期待通りになり、一覧順序が変わる。
- 同じ列を再クリックすると昇順/降順が反転し、マーカーが一致する。
- 再ソート後も選択中ファイルが保持される。
- ヘッダークリックで行選択・ディレクトリ移動が発生しない。
- 狭い幅でも列Rectが枠内に収まり、描画列とクリック列が一致する。

### 10.3 Duplicatesのチェックボックス列クリック

#### レイアウトと行構造

- Duplicates画面の矩形を `UiLayout` に保存:
  - `duplicate_groups: Rect`
  - `duplicate_paths: Rect`
  - `duplicate_preview: Option<Rect>`
- Pathsリストの各行は先頭4セルをマーク列とする:
  - 未マーク: `[ ] `
  - マーク済み: `[x] `
  - マーク列の幅は `MARK_COLUMN_WIDTH = 4` 定数。
- 行の当たり判定は共通 `list_row_at(paths_area, &path_list_state, paths_len, has_header=false, y)` で行う。
- マーク列Rectは `x = paths_area.x + 1`（枠線内側）、幅4セル、
  y = 行の描画位置。行Rectから `x < row.x + 4` で判定する。

#### クリック動作

| クリック位置 | 動作 |
|---|---|
| Groups行 | そのグループを選択、Paths先頭へリセット、Preview更新、フォーカスをGroupsへ |
| Paths行のマーク列 | その行を選択しフォーカスをPathsへ。`marked_paths` の該当パスをトグル。Preview更新 |
| Paths行のそれ以外 | その行を選択しフォーカスをPathsへ。マークは変更しない。Preview更新 |
| Preview領域 | Previewフォーカス |
| リスト/Preview外 | 消費して何もしない |

- ホイールはポインタ位置に応じてGroups/Pathsの選択移動（+Preview更新）またはPreviewスクロール。
- チェックボックスのトグル後は同じ行を選択状態に保ち、即座に再描画する。
- マーク切替はキーボード `Space` と同じ `App::toggle_mark` 経路を通す。

#### テスト

- Groups行クリックでグループ・Paths選択・Previewが更新される。
- Pathsのマーク列クリックで該当行だけがトグルし、選択とPreviewが追随する。
- Pathsのテキスト部分クリックではマークが変わらない。
- スクロール後の行でも、マーク列を含めて正しい行を選択/トグルする。
- Previewクリックでフォーカス移動し、背後のExplorer選択が変わらない。

### 10.4 通知/バナー管理

#### データモデル

`error_message: Option<String>` を置き換え、通知をレベル別に扱う。

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum NotificationLevel {
    Info = 0,
    Success = 1,
    Warning = 2,
    Error = 3,
}

#[derive(Clone, Debug)]
pub struct Notification {
    pub id: u64,
    pub level: NotificationLevel,
    pub message: String,
    pub expires_at: Option<Instant>,
    pub dismissible: bool,
}

pub struct NotificationCenter {
    active: Option<Notification>,
    next_id: u64,
}

impl App {
    pub fn notify(&mut self, level: NotificationLevel, message: impl Into<String>);
    pub fn notify_with_ttl(
        &mut self,
        level: NotificationLevel,
        message: impl Into<String>,
        ttl: Option<Duration>,
    );
    pub fn dismiss_notifications(&mut self);
}
```

#### 自動消去ルール

| レベル | 既定TTL | 手動消去 | 用途例 |
|---|---:|---|---|
| `Error` | なし（永続） | Esc / Ctrl+] | タスク失敗、ファイル削除失敗、起動エラー |
| `Warning` | 6秒 | Esc / Ctrl+] | 一部失敗、注意を要する状態 |
| `Success` | 4秒 | Esc / Ctrl+] | ファイル削除成功、アクション完了 |
| `Info` | 4秒 | Esc / Ctrl+] | タスクキャンセル、キャンセル受付 |

- `NotificationLevel` の優先順位:
  - `Error` は常に現在の通知を置き換える（最新のエラーを優先）
  - `Warning` は `Error` 以外を置き換える
  - `Success` / `Info` は `Error` / `Warning` 表示中は置き換えず破棄（ログのみ）
  - 同レベルは新しい通知で置き換える
- 自動消去は `Instant` の期限で管理し、固定Tickを追加しない:
  - `App::next_tick_delay()` が最近の `expires_at` までの残り時間を返す
  - `Tick` 処理で期限切れを確認し、通知が変わったら再描画
- Terminalフォーカス中:
  - Escは子プロセスへ送るため通知を消さない
  - ステータスバーの案内は `(Esc to clear)` ではなく `(Ctrl+] to clear)` または無表示にする
  - `Ctrl+]` のグローバル復旧で通知もクリアする

#### 既存メッセージの移行

- 成功/失敗/情報を分類して移行する:
  - `Deleted N file(s)` → `Success`
  - 一部削除失敗 → `Error`（永続）
  - `Task '...' cancelled` / `Cancelling task '...'` → `Info`
  - `Task already running` / `Task is still running` / `Terminal is no longer running` → `Error`
  - バックグラウンドタスクの `TaskUpdate::Failed` → `Error`
  - タスク完了は原則バナーを出さない（Tasks画面で確認）が、必要なら `Success` TTL付き。
- 既存の `error_message` 参照は `NotificationCenter` の現在通知へ置換し、
  テスト用に `current_notification()` ヘルパーを設ける。

#### ステータスバー表示

- 通知表示時:
  - ` Error: <msg> (Esc to clear) ` 赤背景・白文字
  - ` Warning: <msg> ... ` 黄色系
  - ` OK: <msg> ` 緑系
  - ` Info: <msg> ` 青/シアン系
  - 色だけでなくラベル文字列でレベルを判別可能にする。
- 実行中タスク表示・通常ステータス表示は通知がない時のみ従来通り。

#### テスト

- レベル優先順位と置換/破棄規則。
- TTL経過による自動消去と `next_tick_delay()` の期限計算（期限なしならNone）。
- Escで消去、Terminalフォーカス中はEscで消えず子へ転送、Ctrl+]で消去。
- ステータスバーのラベル/色/ヒント表示（Terminal時含む）。
- 既存のタスクキャンセル・削除・エラー系テストの期待値更新。

### 10.5 ステータスバーの `[h] Guide` クリック

#### 実装

- ステータスバーの右側ヒントを固定文字列から構造化する:

```rust
struct StatusHint {
    key: &'static str,
    label: &'static str,
    action: StatusHintAction,
}

enum StatusHintAction {
    OpenGuide,
    // 将来: CancelTask, ToggleSlideshow, Detach 等
}
```

- `[h] Guide` は全ビュー/フォーカスで常に右端に表示する
  （Tasksビュー等で現在欠けているヒントにも追加）。
- 描画時に `UiLayout.status_guide_rect` を計算して保存する:
  - `guide_width = "[h] Guide ".chars().count()`（ASCIIなので文字数=表示幅）
  - 右端から `guide_width` を確保し、そのRectをクリック領域とする。
  - 他のヒントが幅に収まらない場合は左側から省略し、Guideヒントは常に残す。
- マウス動作:
  - StatusBar領域内の左クリックが `status_guide_rect` 内なら Guideを開く。
    （既に開いている場合は何もしない）
  - それ以外のStatusBarクリックは消費して何もしない（背後の画面へ渡さない）。
  - モーダル表示中は排他レイヤーが優先されるため、StatusBarへは届かない。
- キーボード `h` / `?` と同一の `App::toggle_guide_overlay` / open処理を使う。
- 開く際のセクションは、前回最後に表示していたセクションを保持する
  （未表示なら `Keys`）。

#### テスト

- 各フォーカス/ビューで `[h] Guide` が描画され、クリックでGuideが開く。
- 極端に狭い幅でもGuideヒントのRectと描画位置が一致する。
- StatusBarの他領域クリックで状態が変化しない。
- Popup/モーダル表示中のStatusBarクリックはモーダルに消費され、Guideは開かない。

### 10.6 キーボード/マウス操作マトリクステスト

#### 目的

画面・ポップアップごとの「キー操作」と「マウス操作」の対応表をテストで維持し、
新機能追加時に操作の抜けやクリック突き抜けを検出する。

#### 構造

- `run_app` 内の入力ルーティングをテスト可能な `InputRouter` / `route_input_event`
  へ抽出し、本番とテストで同じ経路を使う。
- テスト用の共通ハーネス `UiTestHarness` を用意する:
  - 一時ディレクトリの `App`
  - `TestBackend` 端末で描画し、`UiLayout` を確定させる
  - `click_rect_center(rect)` / `click(row, col)` / `scroll(row, col, Up/Down)` /
    `key_event(code, modifiers)` を生成
  - 描画後の `UiLayout` からクリック座標を取得し、テストにハードコード座標を書かない

- テスト表のケース型:

```rust
struct MatrixCase {
    context: &'static str,
    action: &'static str,
    keys: Vec<KeyEvent>,
    mouse: Option<MouseGesture>,
    verify: fn(&UiTestHarness) -> bool,
}
```

- カバレッジ確認:
  - `InputLayer` の全バリアントがテスト表に登場すること。
  - 主要なコンテキスト（QuitConfirm / Guide / ActionMenu / ActionForm / InputBox /
    Explorer / Preview / Search / Tasks / Duplicates / Terminal）ごとに、
    キー操作とマウス操作を最低1ケースずつ持つこと。
  - キーとマウスで同じ意味の操作（選択移動、実行、キャンセル、ソート、マーク等）は
    同じ最終状態になることを検証する。

#### 必須ケース例

- QuitConfirm: `y`/Yesクリックで終了、`n`/Esc/Noクリックで維持、外側クリック無反応
- Guide: `h`/Esc/qで閉じる、Tab/矢印/タブクリックで切替、ホイール/キーでスクロール、
  外側クリック無反応
- ActionMenu: 矢印/ホイール/項目クリック、Enter/クリック実行、Esc/qで閉じる、
  外側クリック無反応＋背後選択不変
- ActionForm: Tab/クリックでフィールド移動、Run/Cancel、Esc
- InputBox: 文字入力/Enter/Esc、外側クリック無反応
- Explorer: 矢印/クリック選択、Enter/ダブルクリックで開く、右クリックメニュー、
  ヘッダークリックソート、ホイール
- Preview: フォーカス、画像パン/テキストスクロール、Preview/Editタイトル
- Search/Tasks: 行選択、Enter/ダブルクリック、キャンセル、詳細スクロール
- Duplicates: Groups/Paths選択、チェックボックスクリック、Previewフォーカス
- Terminal: キー転送、Esc単発/二度押し、Ctrl+]、マウス転送（有効/無効）、
  SGR/Defaultエンコーディング

#### 実行

- 通常の `cargo test` で実行できる純粋な単体/UIテストとして実装する。
- `feature/e2e-tests` には代表ケースのみPTY + SGRマウス入力で追加し、
  実端末でのイベント変換を確認する。

## 11. 未決事項

- Preview/Editタイトルで長いファイル名を省略する方式（末尾/中央、何文字から省略か）。
- Guideのセクション切り替えキーを `Tab` / `Left` / `Right` / 数字のどれに割り当てるか
  （キー操作ガイドとの衝突を避けるため、`Tab` と `Left/Right` の併用を推奨）。
- Terminalマウス転送の `Utf8` エンコーディング対応をどこまで厳密に行うか
  （SGRが一般的だが、Default/Utf8も基本対応する方針）。
- マウス移動イベント（Moved）を常時処理するか、子プロセスがAnyMotionを有効にした場合のみ
  有効化するか（後者を推奨）。
- 通知の既定TTL（Error永続、Warning6秒、Success/Info4秒案）と、
  Success/InfoをError表示中に破棄するかキューに積むか（本設計では破棄案）。
- スクロールバーの見た目（枠内1列バー）と、ActionMenuの最大表示件数（12件案）。
- Explorerソートでキーボード入力を「同じ列を再指定したらトグル」に変更してよいか
  （既存のn/z/Dの挙動との互換性確認が必要）。
