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

### 5.2 Guideのセクション構成と切り替え

ヘルプ(Guide)を3つの固定セクションに分け、現在の画面ごとに表示されていた
説明を各セクションへ吸収する。

| セクション | 役割 | 内容 |
|---|---|---|
| `Files` | ファイル一覧・一覧系ビューの操作 | 現在の `view_mode` に応じた操作説明を表示する。Explorer（移動/開く/マーク/検索/重複探索/アクション/パス移動/ソート/タスク/ガイド）、Duplicates（Groups/Paths選択、マーク、スマートマーク、削除）、Search（結果移動/ジャンプ/Previewフォーカス）、Tasks（履歴移動/キャンセル/結果・ターミナルを開く）を吸収する |
| `Preview/Edit` | Previewペインの閲覧/編集操作 | 現在の `PreviewPaneMode` とプレビュー内容に応じて切り替える。Preview画像（ズーム/パン/前後画像/スライドショー/背景/スケール）、Previewテキスト（スクロール/編集）、ディレクトリ/アーカイブ/ローディング/エラー、Edit（ターミナル/エディタ: `Esc`送信、`Esc Esc`/`Ctrl+]`デタッチ、`Ctrl+A`等の転送、マウス転送、`Esc`でバナーを消さない注意）を吸収する |
| `Information` | 端末・バージョン情報 | 端末環境、画像プロトコル/判定ソース（一時切替UIを含む）、セルサイズ、画面サイズ、バックエンド、dd4xバージョン、取得済みTerminal version |

- セクション切り替え操作:
  - キーボード: `Tab` / `Shift-Tab`、`Left` / `Right`、`1` / `2` / `3`
  - マウス: ヘッダーの `[1 Files] [2 Preview/Edit] [3 Information]` タブをクリック
  - `Esc` / `h` / `?` / `q` で閉じる
- **初期表示セクションは現在のフォーカスから決定**し、現状の「ペインごとに説明が
  切り替わる」体験を維持する:
  - Explorer / Duplicates / Search / Tasks のファイル一覧フォーカス → `Files`
  - Preview / Terminal（Edit）フォーカス → `Preview/Edit`
  - 開いている間の手動切り替えはそのまま維持し、閉じて再度開いた場合は
    現在のフォーカスから再決定する（セクション横断の記憶はしない）。
- `Files` / `Preview/Edit` の内容はGuideを開いている間も現在のビュー/モードに
  追従して更新される（Guide表示中に裏の状態は変わらないため実質は開いた時点の状態）。
- 各セクションは独立したスクロール位置を持ち、ホイール/PageUp/PageDown/Up/Downで
  スクロールできる。セクション切り替え時は切り替え先の位置を維持（未訪問は先頭）。
- タブの矩形を `draw` 時に保存し、外側クリックは消費して何もしない。

`Information` の表示例:

```text
 [ Information ]
 TERM            : xterm-256color
 Program         : WezTerm (or -)
 Multiplexer     : tmux (or -)
 Size            : 120 x 40
 Cell            : 10 x 20 px
 Image protocol  : Kitty (temporary; detected: Halfblocks [config])
                   [p] Next  [Shift-p] Prev  [Backspace] Reset
                   [Halfblocks] [Sixel] [Kitty*] [iTerm2]
 Backend         : Local
 dd4x            : 0.1.0
 Terminal version: WezTerm 20240203-... (or -)
```

- プロトコルの表示例: `Kitty (config)` / `iTerm2 (env)` / `Halfblocks (auto)` など。
- `dd4x` は `env!("CARGO_PKG_VERSION")` を表示する。
- `Terminal version` は起動時に取得できた場合のみ表示し、ヘルプを開いた際に
  追加の端末クエリは送らない。
- 情報は簡潔に保ち、環境変数やパスの秘匿情報（トークン等）は出さない。

### 5.3 情報セクションでの画像表示形式の一時切り替え

Informationセクションから、画像プロトコルをセッション中だけ一時的に切り替えられるようにする。

#### 状態

```rust
struct ImageProtocolState {
    detected: ProtocolType, // 起動時に解決したプロトコル
    detected_source: ProtocolSource,
    current: ProtocolType,
    temporary: bool,
}
```

- `detected` は起動時の自動判定/設定値。`current` は現在使用中のプロトコル。
- 一時切替はメモリ上のみで、設定ファイル（`dd4x.toml` 等）には書き込まない。
- アプリ再起動時は `detected` に戻る。
- `current != detected` の間は `temporary = true` とし、Informationに
  `Kitty (temporary; detected: Halfblocks [config])` のように表示する。
- 一時切替の対象は 4プロトコル: `Halfblocks` / `Sixel` / `Kitty` / `iTerm2`。
  `Auto` は表示せず、Resetで `detected` に戻す。

#### 操作

- キーボード（Guide表示中かつ `Information` セクション時のみ有効）:
  - `p`: 次のプロトコルへ循環（Halfblocks → Sixel → Kitty → iTerm2 → Halfblocks）
  - `Shift-p`（大文字 `P`）: 前のプロトコルへ循環
  - `Backspace`: `detected` に戻す（`current == detected` なら `temporary=false`）
- マウス:
  - プロトコル名チップ `[Halfblocks] [Sixel] [Kitty] [iTerm2]` を直接クリックして選択
  - 現在選択中のチップは `*` または強調表示
  - `[Reset]` 領域クリックでも `detected` に戻す
  - チップ/Resetの `Rect` を `UiLayout` に保存し、外側クリックは消費して何もしない
- 上記以外のキー/クリックは既存のGuide操作（セクション切替、スクロール、閉じる）を優先し、
  Information内の操作と衝突させない。

#### 切り替え実行時の処理

- `App::set_preview_protocol(protocol)` 相当の共通関数を追加する:
  1. `picker.set_protocol_type(protocol)` で `App` のPickerを更新
  2. `PreviewService::set_picker(picker)` でエンコードworkerへ新しいPickerを反映
  3. `preview_encoded_cache` をクリアし、`preview_image` / `preview_render_key` /
     `preview_pending_key` を破棄
  4. `preview_generation` を更新し、現在の画像がある場合は再エンコードを要求
  5. 再エンコード完了までは既存のローディング/プレースホルダ表示を使い、
     旧プロトコルのエスケープ列を誤って描画し続けない
- デコード済み画像キャッシュ（`PreviewService` の画像LRU）はプロトコル非依存なので保持する。
- Terminal/Edit表示中（画像Previewでない）に切り替えた場合は、次に画像を表示した時点から
  新プロトコルを使う。Guide表示中は裏画面で画像描画を再開しない。
- 対応していないプロトコルへの切替も許可する（端末互換性の確認用途を想定）が、
  `(temporary; detected: ...)` と Information 内の注記
  （例: `may not display on this terminal`）で一時的な上書きであることを明示する。
- 未対応プロトコル選択時の警告は **Information内の注記のみ** とし、
  通知バナー/Info通知は出さない。GuideのInformation表示のみ更新する。
- 一時切替中も `preview_title()` にはプロトコル名を出さない（第4章の方針を維持）。

#### テスト

- `p` / `Shift-p` の循環順、`Backspace` とResetクリックで `detected` に戻ること
- チップクリックで目的のプロトコルへ直接切り替わること
- 切替後に `PreviewService` のエンコーダが新Pickerを使い、旧エンコードキャッシュが
  描画されないこと
- 現在画像がある状態で切替えた場合、再エンコード完了後に新プロトコルの表示になること
- 設定ファイルが変更されないこと、再起動相当の再生成で `detected` に戻ること
- Guide外（モーダル/Explorer等）では切替キーやチップクリックが反応しないこと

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
- **エンコーディング対応方針（決定）**: `Sgr` / `Default` / `Utf8` の3種を実装する。
  - `Default` で単一バイト座標の上限（223前後）を超える座標は、化けた入力を送らず
    イベントを消費して破棄する（必要ならデバッグログ）。
  - `Utf8` はxtermのUTF-8座標エンコーディングに従い、座標をUTF-8コードポイントとして
    送る。`Default` と同じモード切替イベント制御を使う。
- **移動イベント方針（決定）**:
  - `Moved` は子プロセスの `MouseProtocolMode::AnyMotion` 時のみ転送する。
  - `Drag` は `ButtonMotion` / `AnyMotion` 時に転送する。
  - 無視するマウスイベント（Moved/Drag等）では `should_redraw` を立てない。
  - crosstermの `EnableMouseCapture` は `?1000h/?1002h/?1003h` を一括有効化するため、
    初期化直後およびTerminalフォーカス/子モード変更時に `?1003h`/`?1003l` を
    必要に応じて切り替え、AnyMotion非要求時に外側端末から移動イベントが
    大量発生しないようにする（無効化状態への復元も `restore_terminal` で保証）。
- テストでは `vt100::Parser` に `?1000h` / `?1002h` / `?1003h` / `?1006h` 等を流して
  モード/エンコーディングを設定し、生成バイト列・範囲外クリックの無転送・
  Moved抑制/再描画なしを検証する。

## 7. テスト・再発防止計画

### 7.1 単体・UIテスト

- `UiLayout` / `list_row_at` / `rect_contains` の境界テスト
  （枠線、ヘッダー、スクロールオフセット、空リスト、末尾行）
- ポップアップごとのマウステスト:
  - 終了確認: Yes/Noクリック、外側クリックは何も起きない
  - Guide: `Files` / `Preview/Edit` / `Information` のタブ切り替え（キー/クリック）、
    フォーカスに応じた初期セクション、ホイールスクロール、外側クリックは何も起きない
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
- PreviewダブルクリックEdit:
  - Filesフォーカスから1回目でPreviewフォーカスのみ、追加2クリックでEditへ入る
    （実質トリプルクリック）
  - 既にPreviewフォーカス時は2クリックでEditへ入り、3クリック目で再発動しない
  - Previewペイン外・タイトル外・Edit/Terminal中・モーダル中では発動しない
  - Search/DuplicatesのPreviewで見ているパスを正しく編集対象にする
- TerminalInfo / Guide:
  - 起動時にプロトコル/ソース/フォントサイズ/バージョン情報が記録される
  - Guideの `Files` / `Preview/Edit` / `Information` が現在のビュー/モードに応じた
    説明を表示し、`Information` に端末情報・dd4xバージョンが表示される
  - セクション切り替え（`Tab`/矢印/数字/タブクリック）とスクロールが動作する
  - Informationの画像プロトコル一時切替（p/Shift-p/Backspace/チップ/Reset）と
    再エンコード・キャッシュ無効化が動作する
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
4. Terminalペインのマウス転送（子プロセスのmouse mode/encoding追従、Moved制御）
5. Preview / Edit モード表示（ファイル名付きタイトル）、画像プロトコルをタイトルから削除、
   PreviewダブルクリックEdit（ペイン単位ClickTracker/トリプルクリック条件）
6. `TerminalInfo` 収集、Guideの3セクション切り替え、Informationの画像プロトコル一時切替
7. `R`/代替キーリフレッシュ、通知レベル/TTL、Explorerソート/ヘッダークリック、
   Duplicatesチェックボックス、ActionMenu/スクロール表示、StatusBar Guideリンク
8. 単体/UIテスト・E2E追加、README/GEMINI/ガイド更新、手動確認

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
- **リフレッシュショートカット `R` / 代替キー（既定 `F5`）**
  - ソートキーをフロントエンドソートのみに変更するため、明示的な再取得キーを追加する
- **キーボード/マウス操作の対応表をテストで維持**
  - 本番と同じ入力ルーターを使う操作マトリクステスト

### 優先度 低（将来）
- Terminalペインのリサイズ境界をマウスドラッグで変更可能にする。
- 画像プレビューのFit/Actual切替は、Edit用ダブルクリックと衝突しない別ジェスチャー/ボタンで検討する。
- 画像プレビューのドラッグでパン。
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
  - Guide: ` Guide [1 Files][2 Preview/Edit][3 Information] (lines 6-20/35) `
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
- セクション切り替え時は切り替え先セクションのoffsetを維持（未訪問は0）。
  Guideを閉じて再度開いた場合は、現在のフォーカスに応じた初期セクション
  （`Files` または `Preview/Edit`）から開始する。
- タブはヘッダー行に `[1 Files] [2 Preview/Edit] [3 Information]` を描画し、
  各タブの `Rect` を保存してクリック切り替え可能にする。
  `Tab` / `Shift-Tab` / `Left` / `Right` / `1` / `2` / `3` でも切り替える。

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
- Guide: `h`/Esc/qで閉じる、Tab/矢印/数字/タブクリックで `Files` / `Preview/Edit` / `Information` を切替、
  ホイール/キーでスクロール、Informationの画像プロトコル一時切替、外側クリック無反応
- ActionMenu: 矢印/ホイール/項目クリック、Enter/クリック実行、Esc/qで閉じる、
  外側クリック無反応＋背後選択不変
- ActionForm: Tab/クリックでフィールド移動、Run/Cancel、Esc
- InputBox: 文字入力/Enter/Esc、外側クリック無反応
- Explorer: 矢印/クリック選択、Enter/ダブルクリックで開く、右クリックメニュー、
  ヘッダークリックソート、`R`/代替キーリフレッシュ、ホイール
- Preview: フォーカス、画像パン/テキストスクロール、Preview/Editタイトル、
  PreviewモードでのダブルクリックEdit（Filesからのトリプルクリック条件含む）
- Search/Tasks: 行選択、Enter/ダブルクリック、キャンセル、詳細スクロール
- Duplicates: Groups/Paths選択、チェックボックスクリック、Previewフォーカス
- Terminal: キー転送、Esc単発/二度押し、Ctrl+]、マウス転送（有効/無効）、
  SGR/Defaultエンコーディング

#### 実行

- 通常の `cargo test` で実行できる純粋な単体/UIテストとして実装する。
- `feature/e2e-tests` には代表ケースのみPTY + SGRマウス入力で追加し、
  実端末でのイベント変換を確認する。

### 10.7 リフレッシュショートカット `R` / 代替キー（既定 `F5`）

ソートキー（`n/z/D`）をバックエンド再取得なしのフロントエンドソートへ変更するため、
明示的にディレクトリとプレビューを再取得するショートカットを追加する。

#### キーとスコープ

- 既定キー: **`R`**（大文字）を主キーとし、**代替キーを設定可能**にする。
  - `R`: 主キー（固定）。小文字 `r` は既存の「最後の検索結果へジャンプ」を維持し、
    競合を避ける
  - 代替キー: 既定は **`F5`**。`[input] refresh_alt_key = "F5"` で変更可能
    - `"F5"`〜`"F12"` や単一キー名（例: `"F6"`, `"Ctrl+r"` 等の限定的な表記）を
      既存のキー名パーサで解釈する
    - `"none"` または空文字で代替キーを無効化
    - 不正値・既存ショートカットとの衝突は警告ログを出し、既定 `F5` にフォールバック
  - Terminalフォーカス中は `R` / 代替キーを子プロセスへ転送する
    （`key_to_bytes` に F1〜F12 等のシーケンスを追加）
- 有効範囲:
  - Explorer / Duplicates / Search / Tasks のファイル一覧系画面
  - Previewフォーカス（現在のディレクトリ一覧と選択中プレビューを再取得）
  - Guide / ActionMenu / ActionForm / InputBox / Quit確認などのモーダル表示中は
    各モーダルが消費し、リフレッシュを実行しない
  - Terminal/Editフォーカス中は dd4x が奪わず子プロセスへ転送する
    （`key_to_bytes` に `F5` = `ESC [ 1 5 ~` 等のFキー列を追加。`R` は通常の文字として転送）
- ステータスバーのヒントは `[R/F5] Refresh`（代替キー設定に追従。無効時は `[R] Refresh`）とし、
  既存のヒント幅が足りない場合は左側から省略する（`[h] Guide` は残す）。
- `r` の「最後の検索結果ジャンプ」は変更しないため、既存操作の互換性を維持する。

#### 動作

- `App::refresh_current_view()`（仮称）を追加し、`refresh_entries()` → 選択復元 →
  `update_preview()` を1つの操作として実行する。
- 保持する状態:
  - `SortBy` / `SortDirection` は維持
  - 選択中パスが再一覧後も存在すれば同じパスを再選択
  - 消えていれば旧インデックスを件数範囲へクランプ
  - table/listのスクロールオフセットは選択が可視になるよう再計算
- プレビューキャッシュ:
  - 選択中パス（およびPreviewフォーカス時はそのパス）のデコードキャッシュ・
    エンコードキャッシュを無効化して再読み込みする。
  - 更新中は既存のローディング表示（パス＋スピナー）を使う。
- リモートバックエンド（OneDrive/rclone）ではローカルファイル監視が効かないため、
  `F5` が明示的な再一覧・メタデータ更新の主要導線になる。
- 成功時の通知バナーは出さない（一覧の更新で確認できるため）。失敗時は
  `NotificationLevel::Error` を表示する。
- 再取得中に別のディレクトリへ移動した場合は、古い一覧結果が現在地を上書きしないよう
  request/generation または完了時の `current_dir` 一致確認で破棄する。

#### テスト

- Explorerで外部から追加したファイルが `R` / 代替キー後に表示され、選択中パス・ソート方向が
  保持される。
- 選択中ファイルが削除されていた場合、クランプされた有効な選択になる。
- Previewフォーカスで `R` / 代替キーを押すとプレビューが再読込される。
- Terminalフォーカスでは `R`/代替キーが子PTYへ転送され、dd4xのリフレッシュは走らない。
- `R` と代替キーが同じ最終状態（再一覧・選択保持・プレビュー更新）になる。
- Explorerの `r` が従来通り最後の検索結果ジャンプとして動作する。
- `[input] refresh_alt_key` の変更・`"none"` 無効化・不正値フォールバックが動作する。
- モーダル表示中は `R`/代替キーで背面がリフレッシュされない。
- リモート相当のモックバックエンドで `list_directory` が1回だけ再呼び出しされる。

## 11. PreviewペインダブルクリックでEditへ入る設計

Previewペインのダブルクリックでエディタ/ターミナル（Editモード）へ入る案について、
利便性と事故リスクの両面から整理し、**以下の仕様で標準ON**とする。

### 確定仕様
- 対象モード: `PreviewPaneMode::Preview` のみ（Edit/Terminal中は無効）
- 対象領域: **Previewペインの内容領域とタイトル部のみ**
  - Previewペイン外（Explorer、StatusBar、他ペイン）では発動しない
  - 枠線外・別ペインからの誤判定を防ぐため、`UiLayout.preview` とタイトルRectで判定
- 対象ファイル: 編集可能な通常ファイルのみ（`e` キーと同じ `can_edit_selected()` 判定）
- **画像表示時はEditモードへの遷移を抑止する**
  - 画像プレビュー表示中（`original_image.is_some()`）および画像パスのローディング中
  - 画像でダブルクリックしてもEditorを起動しない（将来の画像ジェスチャー領域を確保）
  - **Previewペインの `e` キーも画像表示時はEditへ入らない**（Explorerから同じ画像を
    選択している場合の `e` も `original_image.is_some()` の間は同様に抑止する）
  - テキスト等の通常ファイルプレビューではダブルクリックEditと `e` を許可する
  - `e` を押した場合は短いInfo通知（例: `Edit is disabled while viewing an image`）を出し、
    ダブルクリック時は煩雑さを避けるため無通知で消費する
  - 画像を外部エディタで開きたい場合は画像以外を表示するか、将来の明示的な
    コンテキストメニュー等の別操作を使う
- モーダル表示中は排他入力レイヤーにより無効
- ダブルクリックは設定で無効化可能にする。設定キーは
  **`[preview] double_click_to_edit = true`**（既定 true）とする。
  無効化した場合は `e` キーのみでEditへ入る
- **Files状態からの誤操作防止（トリプルクリック相当）**:
  - Filesフォーカス時のPreviewクリックは「フォーカス切替」だけを行い、
    ダブルクリック判定をアームしない（タイムスタンプを記録しない）
  - Previewにフォーカスが移った後の2回のクリックで初めてEditへ入る
  - そのためFilesからは **1回目=Previewフォーカス、2〜3回目=Edit** の
    実質トリプルクリックとなり、誤操作リスクを下げる
  - 既にPreviewフォーカス時は通常のダブルクリック（2回）でEditへ入る
- ダブルクリック成立後はクリック履歴をリセットし、3回目のクリックで再発動しない
- 対象パスが変わった場合・Preview/Editモードが変わった場合・モーダル開閉時に履歴をリセット


### 期待される利点

- マウスだけで「ファイルを開く/編集する」導線ができ、キーボード `e` を知らない利用者でも
  Editモードへ到達できる。
- Explorerのダブルクリック（ディレクトリを開く）と操作感が揃う。

### 懸念点

1. **誤操作でEditor/ターミナルに突入する**
   - Previewペインをフォーカスしようとして2回クリックした、画像/テキストを確認中に
     連打した場合に、Editorが起動しキーボード入力を奪う。
   - Editorへ入っても `Ctrl+]` / `Esc Esc` で戻れるが、ユーザーは突然画面が変わったと
     感じやすい。Vim等では終了操作を誤るリスクもある。
2. **対象パスの解決ミス**
   - 現在の `open_in_editor()` はExplorerの `table_state.selected()` を使っており、
     Search / Duplicates ビューのPreviewや、Previewフォーカス中の選択とExplorer選択が
     異なる場合に、**Previewで見ているファイルではなく別ファイルを開く**恐れがある。
   - `open_in_editor_for_path(path)` へ分離し、Previewが表示しているパスを明示的に渡す
     必要がある。
3. **編集不可/不適切な対象**
   - ディレクトリ、`.`/`..`、アーカイブ、ローディング中、エラー表示、削除済みファイル、
     リモートの仮想パスではEditor起動が失敗または不適切。
   - 画像・バイナリをデフォルトでEditorに渡すかは既存 `e` の仕様に合わせる必要があるが、
     ダブルクリックは誤操作しやすいため、少なくとも通常ファイル以外は無効化し、
     既存 `e` と同じ判定関数 `can_edit_selected()` を共有する。
4. **Preview/Editモードの状態**
   - 既に Edit モード（`active_terminal.is_some()`）のときのダブルクリックは
     新規Editorを起動せず、Terminalの子プロセスへマウスイベントを転送する。
   - `PreviewPaneMode::Preview` の場合のみEdit遷移を許可する。
5. **ダブルクリック判定の衝突**
   - Explorerのダブルクリック判定と `last_click` を共有すると、Explorerクリック→
     Previewクリックが時間内・近座標で二重クリックと誤判定され得る。
   - `ClickTracker` をペイン/領域単位（Resolver: Explorer / Preview / Popup）に分離し、
     `(area_id, target_path, column, row, time)` で判定する必要がある。
   - 1回目のクリックでフォーカス遷移は即時に行い、2回目のクリックでのみEditへ入る。
     ダブルクリック成立後に時間をリセットし、3回目のクリックで再度発動しないようにする。
   - 選択ファイル/Preview対象/ビュー/フォーカスが変わったら履歴をリセットする。
6. **将来のPreview操作とのジェスチャー競合**
   - 画像Previewでは将来「ダブルクリックでFit/Actual切替」「ドラッグでパン」を
     検討している。ダブルクリックをEdit起動に使うと、画像でのFit切替と衝突する。
   - テキスト選択/単語選択を将来実装する場合もダブルクリックと衝突する。
7. **マウス移動抑制・モーダル排他との関係**
   - Previewダブルクリック処理は排他入力レイヤー（モーダル表示中は無効）と
     Moved抑制の上で動作させる。Guide表示中のクリック等がPreviewへ届いてはならない。
8. **発見性とアクセシビリティ**
   - ダブルクリックだけでは操作が隠れる。既存の `e` キー、Guideの `Preview/Edit`、
     ステータスヒントを維持し、可能ならEdit導線を示す明示的なラベル/クリック領域を
     設ける。
9. **リモート/エラー処理**
   - OneDrive/rcloneのファイルをローカルEditorで開く場合、既存 `e` と同じく
     パスがローカルに存在しない可能性がある。失敗時は `NotificationLevel::Error` で
     通知し、Editモードへ遷移しない。

### 実装方式の選択肢

| 方式 | 誤操作リスク | 発見性 | 実装コスト |
|---|---:|---:|---:|
| A. Preview内容領域のダブルクリックで常時Edit | 高 | 中 | 小 |
| B. Previewタイトル/枠のダブルクリックまたは `[Edit]` ラベルクリック | 低 | 中〜高 | 小〜中 |
| C. 内容領域ダブルクリックを設定で有効化（既定OFF） | 低（既定） | 低 | 中 |
| D. ダブルクリックは入れず `e` とクリック可能な `[Edit]` のみ | 最低 | 中 | 小 |

### 実装上の必須事項

- `ClickTracker` をペイン単位で分離し、Preview内容/タイトル領域・Explorer・ポップアップで
  クリック履歴を共有しない
- Filesフォーカス時のPreview初回クリックはフォーカス切替専用とし、Edit判定をアームしない
- `open_in_editor_for_path(path)` を追加し、Previewが表示しているパスを明示的に開く
- Edit対象判定は既存 `e` と共通の `can_edit_selected()` / パス検証を使う
- Edit/Terminal中・モーダル中は二重クリック判定より前に排他レイヤーで消費する
- 将来の画像Fit/Actual切替ジェスチャーはダブルクリックと衝突するため、
  別操作（ボタンや別クリック等）にする
- リモート等でエディタ起動に失敗した場合はError通知し、Editモードへ遷移しない

### 実装方式

- Previewペイン内容＋タイトルを対象にしたダブルクリック（標準ON）
- 設定で無効化するキー名は `[preview] double_click_to_edit`（既定 true）
- 誤操作リスクはFilesからの実質トリプルクリックとPreviewモード限定で低減する

## 12. 未決事項

前回までの未決事項は以下の方針で確定した。

- ファイル名省略: basenameを中央省略し、拡張子とズーム率を残す（`unicode-width` 使用）
- Guide: `Files` / `Preview/Edit` / `Information` の3セクション。
  `Tab`/`Shift-Tab`/`Left`/`Right`/`1`/`2`/`3`/タブクリック、初期表示はフォーカス依存
- GuideのInformationに画像表示形式の一時切替を追加（`p`/`Shift-p`/`Backspace`/チップクリック/
  Reset、セッション限定、検出プロトコルへ戻せる）
- Terminalマウス: `Sgr` / `Default` / `Utf8` を実装。Default範囲外は送らず消費
- Moved: `AnyMotion` 時のみ転送。無視イベントで再描画しない。外側 `?1003h` も動的制御
- 通知: Error永久、Warning6秒、Success/Info4秒。Error/Warning表示中の下位通知は破棄、
  Esc/Ctrl+]で全消去
- スクロールバー: オーバーフロー時のみ1列、タイトルに範囲表示。
  ActionMenu最大12件（端末高さでさらにクランプ）
- Explorerソート: `n/z/D` も同一列再指定でトグルし、ソートのみ実行（再取得は `R`/代替キー、`r` は最後の検索結果ジャンプを維持）
- リフレッシュショートカット: 主キー `R`、代替キーは `[input] refresh_alt_key`（既定 `F5`、
  `"none"`で無効）。`r` は最後の検索結果ジャンプを維持。Terminalフォーカス中は子へ転送
- PreviewダブルクリックEdit: Previewモード限定、Previewペイン内容＋タイトル部のみ、
  標準ON。画像表示時は Edit遷移（ダブルクリックと `e`）を抑止。Filesフォーカス時は
  フォーカス切替クリックをアームせず、実質トリプルクリックで誤操作を防止。
  無効化設定は `[preview] double_click_to_edit = true`（既定true）（第11章）
- 未対応プロトコルへの一時切替はInformation内の注記のみで、通知バナーは出さない

残る未決事項:

- 画像を外部エディタで開くための明示的な別導線（コンテキストメニュー等）を将来追加するか。
- `[input] refresh_alt_key` にCtrl付きキー等を指定した場合の既存ショートカットとの
  衝突検出ルールの詳細（起動時警告＋既定F5フォールバック案）。
- 画像Fit/Actual切替の将来ジェスチャー（Edit用ダブルクリック・画像禁止と衝突しない
  操作の決定）。

## 13. 追加UI改善設計（Filesホイール量・Refreshマウス・右クリック拡張）

### 13.1 Filesリストのホイール移動量

現状はExplorer / Search / Tasks / Duplicatesの一覧ホイールが1ノッチあたり3行移動し、
体感が大きすぎる。Files系の一覧は1ノッチ=1行へ統一する。

| 対象 | 変更後の1ノッチ移動量 |
|---|---:|
| Explorerファイル一覧 | 1行 |
| Search結果一覧 | 1行 |
| Tasks履歴一覧 | 1行 |
| Duplicates Groups一覧 | 1行 |
| Duplicates Paths一覧 | 1行 |
| ActionMenu | 1項目（現状維持） |
| Previewテキストスクロール | 3行（現状維持） |
| Preview画像パン | 現状維持（3ステップ） |
| Guideスクロール | 3行（現状維持） |

- `config.reverse_scroll = true` の場合は全一覧で上下方向を反転する
  （現状Duplicatesの手動計算だけ反転が抜けているため統一する）。
- ホイールで選択行が変わらない場合（先頭/末尾でクランプ）は `update_preview()` を
  呼び出さず、不要な再読込・再エンコードを発生させない。
- Shift+ホイール等の拡張移動は今回は追加しない。キーボードのPageUp/PageDown/Shift+上下は
  現状の移動量を維持する。
- 実装は共通ヘルパー `wheel_list_step()`（`delta = ±1`）に集約し、各コンポーネントで
  個別に `3` をハードコードしない。
- テスト:
  - 各一覧で1ノッチが1行移動し、先頭/末尾でクランプされる
  - reverse_scroll時の方向反転
  - クランプ時に `update_preview` が呼ばれない（request_id不変）
  - Preview/Guideのスクロール量が3のままであること

### 13.2 StatusBarの `[R/F5] Refresh` クリック

既存の `[h] Guide` クリックと同じ仕組みで、StatusBarのRefreshヒントをクリック可能にする。

- StatusBarのヒントを `StatusHintPart { text, action: Option<StatusHintAction> }` の列へ構造化する:

```rust
enum StatusHintAction {
    OpenGuide,
    Refresh,
}
```

- 表示ラベルは現在の設定に追従する:
  - 既定: `[R/F5] Refresh `
  - `refresh_alt_key` 変更時: `[R/F6] Refresh `
  - 代替キー無効時: `[R] Refresh `
  - Terminal/Editフォーカス中はRefreshヒント自体を表示しない（子プロセスへ転送されるため）
- 描画時に最終表示文字列内のRefresh/Guide部分文字列の位置から
  `UiLayout.status_refresh_rect` / `status_guide_rect` を計算する。
  - 狭い画面で左側ヒントを省略しても、右端のRefreshとGuideは可能な限り残す。
  - 両方を表示できない極端な幅ではGuide優先、RefreshはRectなし（クリック無効）。
- マウス動作:
  - 左クリックが `status_refresh_rect` 内 → `is_refresh_shortcut` と同じ
    `App::refresh_current_view()` を実行する（キーボード `R` / 代替キーと完全に同一処理）
  - Refresh失敗時は `NotificationLevel::Error` を表示
  - 左クリックが `status_guide_rect` 内 → Guideを開く（既存）
  - StatusBar上のその他クリックは消費して何もしない
  - モーダル表示中は排他入力レイヤーが優先され、StatusBarクリックはモーダルに消費される
- `StatusBarComponent::handle_mouse` は同期的な `bool` ではなく
  `StatusBarAction::{None, Consume, OpenGuide, Refresh}` を返し、run loop側で
  asyncなRefreshを実行する。
- テスト:
  - Refreshヒントクリックでディレクトリ再取得・選択保持・プレビュー更新が行われる
  - キーボードR/F5と結果が一致する
  - 代替キー設定変更・無効化でラベルとRectが追従する
  - TerminalフォーカスではRefreshヒント/Rectが存在しない
  - モーダル表示中のStatusBarクリックでRefreshが実行されない
  - GuideヒントクリックとのRect重複がない

### 13.3 右クリックメニューへのショートカット追加

既存の右クリックメニューは `config.actions` のみを表示している。
ファイル操作・アプリ操作の主要ショートカットをセクション付きで追加する。

#### メニューモデル

```rust
enum ContextMenuGroup {
    File,
    Tools,
    Actions,
}

struct ContextMenuItem {
    group: ContextMenuGroup,
    label: String,
    shortcut: Option<String>, // 例: "Enter", "e", "R / F5"
    enabled: bool,
    disabled_reason: Option<String>,
    action: ContextMenuAction,
}

enum ContextMenuAction {
    Open,
    Edit,
    FocusPreview,
    ToggleMark,
    Refresh,
    KeywordSearch,
    DuplicateSearch,
    GoToPath,
    TaskHistory,
    ConfiguredAction(usize),
}
```

- メニュー項目は描画時にApp状態（選択エントリ、画像表示中か、マーク状態、
  `refresh_alt_key`、`config.actions`）から動的に生成する。
- 表示順（Explorerのファイル右クリック時）:

| Group | ラベル | ショートカット表示 | 有効条件 / 動作 |
|---|---|---|---|
| File | Open | Enter | 選択エントリを開く（Dirは移動、archiveはPreview、fileは既存Enter動作） |
| File | Edit | e | 通常ファイル。画像表示中・ディレクトリは無効（理由表示） |
| File | Preview | Tab | Previewへフォーカス |
| File | Mark / Unmark | Space | 選択中ファイルのマーク状態でラベル切替 |
| Tools | Refresh | R / alt | `refresh_current_view()` |
| Tools | Keyword Search | s | Search入力へ |
| Tools | Duplicate Search | d | 重複検索を開始 |
| Tools | Go to Path | g | Path入力へ |
| Tools | Task History | t | Tasksビューへ |
| Actions | 各 `config.actions` | 設定shortcut | 既存のAction実行/フォーム表示 |

- セパレータでGroupを区切り、Action追加時は既存どおり短縮キー表示を併記する。
- Editが無効な場合（画像表示中など）はグレー表示し、選択・実行しない。
  クリック時は何もせず消費する（必要ならInfo通知で理由を表示）。
- 各メニュー操作はキー処理と重複実装せず、共通のAppメソッドへ委譲する:
  - `App::activate_selected_entry()` をExplorerのEnter処理から抽出して Open で使用
  - Editは `open_in_editor()`（画像抑止ガードを共有）
  - Markは `toggle_mark()` + `update_preview()`
  - Refreshは `refresh_current_view()`
  - Search/Path/Tasksは既存の入力モード/ビュー遷移と同一処理
- キーボード/マウス操作:
  - Up/Down/PageUp/PageDownとホイールは「有効な項目」だけを移動し、セパレータ/無効項目をスキップ
  - Enter/クリックで実行。無効項目クリックは消費して何もしない
  - 外側クリックは従来通り消費して何もしない
  - Esc/qで閉じる
- 見た目・レイアウト:
  - 幅は `max(label幅) + 2 + max(shortcut幅) + 余白` から計算し、
    端末幅へクランプ（最小25、最大は端末幅-2）
  - 高さは行数+枠2を端末高さへクランプし、12行超はスクロールバー+タイトル範囲表示
  - ラベルは左、ショートカットは右寄せで表示（例: ` Refresh              R / F5 `）
  - タイトルは ` Actions & Shortcuts (start-end/total) ` のように範囲表示
- 将来拡張:
  - 同じ `ContextMenuItem` モデルでSearch/Tasks/Duplicatesの右クリックメニューも追加可能
    （Search: Jump/Open location、Tasks: Open/Cancel、Duplicates: Mark All/Invert/Delete 等）
  - 今回はExplorerの右クリックメニュー拡張を実装対象とする
- テスト:
  - メニュー項目の生成順・ショートカット表示・Mark/Unmarkラベル切替
  - 画像表示中にEditが無効になりクリックで何も起きない
  - 各項目実行が対応キー操作と同じApp状態になること
  - セパレータ/無効項目のキーボードスキップ、ホイール移動、外側クリック無反応
  - 狭い端末での幅/高さクランプ、スクロールバー/範囲表示、クリック座標一致
  - 既存のAction実行・Actionフォーム遷移が壊れないこと

### 13.4 狭い画面でのポップアップ全画面化

#### 背景

現在のポップアップは固定/割合サイズのため、狭い端末では以下の問題が起きる。

| ポップアップ | 現状サイズ | 狭い画面での問題 |
|---|---|---|
| ActionMenu / 右クリックメニュー | 幅25、最大12件+枠 | ラベル+ショートカット列が入らず切れる。アンカー位置によっては端で窮屈 |
| ActionForm | 画面の70%×60% | フィールド・コマンドプレビュー・ボタンが潰れる。最小幅未満で操作不能 |
| InputBox | 幅50%×高さ3 | 長いパス/検索語がほとんど見えない。幅20セル程度になる |
| Guide | 80%×80% | タブ4つ+本文が折り返し過多。スクロール領域が数行しかない |
| Quit確認 | 40%×20%、最小30×5 | ボタンが収まらない/枠外へはみ出す可能性 |

#### 基本方針

**狭い画面ではモーダル/ポップアップを「コンテンツ領域の全画面」に切り替える。**
ステータスバー1行は残し、通知・モード表示・グローバルな状況を隠さない。

```
┌──────────────────────────────────────┐
│                                      │
│          Popup (full content)        │
│                                      │
├──────────────────────────────────────┤
│ StatusBar (1 line, visible)          │
└──────────────────────────────────────┘
```

- 全画面領域: `Rect { x: frame.x, y: frame.y, width: frame.width, height: frame.height.saturating_sub(1).max(1) }`
  - ステータスバー領域は描画・クリックともモーダル排他レイヤーが優先されるため、
    「見えるがクリックはモーダルに消費される」状態になる。
- 完全な端末全面（ステータスバーも覆う）は通知/状態が見えなくなるため不採用。
- 全画面時も枠線・タイトル（例: ` Actions & Shortcuts `, ` Action: Copy `, ` Guide `）は残し、
  ウィンドウ表示時と同じタイトル/操作系を維持する。

#### 狭い画面の判定

共通ヘルパーで判定し、各コンポーネントが個別に閾値を持たない。

```rust
const NARROW_WIDTH: u16 = 64;
const NARROW_HEIGHT: u16 = 20;

pub fn modal_popup_area(frame: Rect) -> PopupMode {
    if frame.width < NARROW_WIDTH || frame.height < NARROW_HEIGHT {
        PopupMode::Fullscreen // full content area above status bar
    } else {
        PopupMode::Windowed
    }
}
```

- 端末サイズが `幅 < 64` または `高さ < 20` のとき **狭い（Fullscreen）** と判定する。
- 通常サイズ（例: 80x24）では従来のウィンドウ表示を維持する。
- 動的にサイズを計算する右クリックメニューは、通常モードでも計算後の幅/高さが
  利用可能領域を超える場合はFullscreenへフォールバックする。
- しきい値はコード定数とし、今回は設定化しない（必要になれば `[ui]` 設定へ）。

#### 全画面時の各ポップアップ仕様

| ポップアップ | 全画面時のレイアウト |
|---|---|
| ActionMenu / 右クリックメニュー | 右クリック位置を無視して全画面。ラベル左・ショートカット右寄せの2列を横幅いっぱいで表示。行数が溢れる場合は既存のスクロールバー/範囲表示。タイトルに選択範囲 |
| ActionForm | 枠内を全幅で使用。入力フィールドを縦に並べ、コマンドプレビューを残り高さで表示、Run/Cancelを最下段に固定。フィールドが高さを超える場合はフィールド領域を縦スクロールし、選択中フィールドを可視に保つ |
| InputBox | 枠内先頭行に入力欄を表示し、残りは空き領域（将来の候補一覧/説明用）。入力が幅を超える場合は末尾が見えるよう横スクロールオフセットを維持 |
| Guide | タブ行を先頭に固定し、本文領域を全画面の残り高さで表示。既存のセクション別スクロール/スクロールバーをそのまま使用 |
| Quit確認 | 質問文を上部中央、Yes/Noボタンを下部に配置。幅が狭い場合はボタンを縦並び（Yesが上、Noが下）にして各ボタンを全幅に近づける |

- **外側クリックは全画面時も従来通り消費して何もしない**
  - 全画面ではポップアップ外の空白がないため、実質的に枠内クリックのみ届く。
  - ステータスバー領域へのクリックもモーダルに消費され、Guide/Refreshは発火しない。
- キーボード操作（Esc/Enter/矢印/数字/ショートカット）とマウス操作の意味は
  ウィンドウ/全画面で変更しない。
- リサイズでウィンドウ↔全画面を跨いでも、モーダルの選択位置・入力内容・スクロール量は
  保持し、新しい矩形へ合わせてスクロール/選択をクランプする。
- 全画面時も描画で使用した矩形をそのまま `UiLayout`/コンポーネントのヒット領域へ保存し、
  描画とクリック判定を一致させる。

#### 注意点・トレードオフ

- 全画面では背後の一覧/プレビューが見えなくなるが、狭い画面では操作可能性を優先する。
- ステータスバーを残すことで、通知バナー・接続状態・ヒントが確認できる。
  ただしモーダル表示中はクリックできない（排他ルール維持）。
- ActionMenuのアンカー位置（右クリック座標）は全画面時は無視されるが、
  通常サイズへ戻れば再びアンカー表示になる。
- ActionFormのコマンドプレビューが長い場合は全画面でも折り返し/スクロールが必要。
  Wrapを有効にし、極端に低い画面ではボタンを常に可視に保つ。
- 全画面ポップアップの枠線/タイトルが長い場合は既存のタイトル幅クランプに従う。

#### 実装配置

- `src/tui/ui.rs` に `PopupMode`, `modal_popup_area`, 共通のクランプ/中央配置ヘルパーを追加。
- ActionMenu / ActionForm / InputBox / Guide / QuitConfirmの各 `draw` の先頭で
  `modal_popup_area(f.area())` を参照し、Windowed時のみ従来の割合/アンカー計算を行う。
- `UiLayout` に各ポップアップの最終矩形を記録（必要に応じて既存コンポーネント
  フィールドと併用）し、テストから矩形を取得できるようにする。

#### テスト

- 境界サイズ:
  - `64x20`: Windowed（従来配置）
  - `63x24` / `80x19`: Fullscreen
  - `40x12` / `20x5`: Fullscreenで描画・クリックがパニックしない
- 各ポップアップについて Fullscreen 時に:
  - 高さが `frame.height - 1`（ステータスバー1行を除く）である
  - ステータスバーが描画され、モーダルへのクリックはStatusBarへ届かない
  - 主要ボタン/タブ/チップ/項目のRectが画面内に収まり、クリックが正しく動作する
  - Windowed時とキーボード操作の結果が同一
- リサイズ遷移:
  - `80x24` で開く → `50x15` に変更して再描画するとFullscreenへ切り替わり、
    入力内容・選択・スクロールが保持される
  - 再度 `80x24` に戻すとWindowedへ戻る
- ActionMenu:
  - 右クリック位置が端でも全画面時はRectangleがコンテンツ全領域になる
  - 全画面で12件超のスクロール・クリック行計算が一致する
- ActionForm:
  - フィールド数が多い全画面で選択中フィールドが可視、Run/Cancelが常に画面内
- QuitConfirm:
  - 狭い幅でYes/Noが縦配置になり、クリックで正しく実行/キャンセルできる
