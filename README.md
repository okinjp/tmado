# DD4X File Manager

DD4Xは、Rustで書かれた高性能かつモジュール式のファイルマネージャーです。ローカルストレージとOneDriveのサポート、メタデータキャッシュによる重複ファイル検出、画像・テキスト・アーカイブのリッチなプレビュー、そしてモダンなTUI（Terminal UI）を特徴としています。

## 主な機能

- **マルチバックエンド対応**: ローカルディスクとOneDriveをシームレスに操作可能。
- **重複ファイル検出**: ファイルサイズによるグルーピングとBLAKE3ハッシュを用いた高速検索。
- **メタデータキャッシュ**: SQLiteベースのキャッシュにより、2回目以降の重複検索を高速化。
- **並列タスク**: 重複検索・キーワード検索の同時実行、上限キュー、タスク単位キャンセル、履歴。
- **リッチプレビュー**:
  - 画像: Sixel / Kitty graphics / iTerm2 / Halfblocks フォールバック、ズーム・パン・スケールモード・背景切替・スライドショー
  - テキスト: シンタックスハイライト
  - アーカイブ: zip / tar / tar.gz の内容一覧
- **モダンなTUI**: `ratatui` によるコンポーネント分割されたインターフェース。マウス操作、ガイドオーバーレイ、ホットリロード対応。
- **ローカル JSON-RPC**: `127.0.0.1:5000` で改行区切り JSON の JSON-RPC サーバーを提供。
- **OneDrive 認証**: CLI からデバイスフロー認証を実行可能。

## インストール

### 必須環境

- Rust (最新のstable)
- SQLite3 開発用ヘッダー (bundled機能を使用しない場合)
- アーカイブプレビュー・通知機能は通常のクレートビルドで導入される

### ビルド

```bash
git clone https://github.com/youruser/dd4x.git
cd dd4x
cargo build --release
```

## 使い方

TUIを起動する:

```bash
cargo run
```

### OneDrive 認証

OneDrive を `od://` で利用する前に、デバイスフローで認証してトークンを保存します。

```bash
cargo run -- --onedrive-auth
# またはインストール後:
dd4x --onedrive-auth
```

`dd4x.toml`（またはユーザーワイド設定）の `[storage.onedrive]` に `client_id` / `tenant_id` を設定してから実行してください。認証情報は `~/.cache/dd4x/onedrive_token.json` に保存されます。

### キー操作

#### エクスプローラー画面
- **矢印キー**: ファイルリストの移動。
- **Enter / 右矢印**: ディレクトリを開く / ファイルを開く（アーカイブはプレビューへ移動）。
- **Backspace / 左矢印**: 親ディレクトリへ移動。
- **Space**: ファイルを選択（マーク）。
- **Tab**: フォーカスの切り替え（リスト ↔ プレビュー）。
- **s**: ファイル内容の検索。
- **d**: 現在のディレクトリで重複ファイル検索を開始。
- **e**: 外部エディタで開く。
- **a**: アクションメニューを表示。
- **g**: 指定したパスへ移動。
- **t**: タスク一覧を表示。
- **r**: 最後の検索結果にジャンプ。
- **x**: 選択（マーク）したファイルを削除。
- **n / z / D**: 名前順 / サイズ順 / 日付順でソート。
- **h / ?**: ガイドの表示切替。
- **q**: 終了。

#### プレビュー画面
- **矢印キー**: テキストスクロール / 画像パン。
- **+ / = / z / x / -**: 画像のズームイン・ズームアウト。
- **m**: 画像スケールモード切替（FitAll / FitWidth / FitHeight / ActualSize）。
- **b**: 画像背景切替（Checkerboard / Gray / None）。
- **n / p**: 次の画像 / 前の画像。
- **s**: スライドショー開始・停止。
- **e**: 編集 / ターミナルを開く。
- **h / ?**: ガイド表示。
- **Tab / Esc**: エクスプローラーへ戻る。

#### タスク画面
- **Up / Down**: 選択。
- **x / c**: 選択中タスクをキャンセル。
- **Enter / 右矢印**: 結果へジャンプ / 実行中ターミナルを開く。
- **Esc**: 戻る。
- **Ctrl-C**: タスク画面では選択中タスク、それ以外では最新の実行中タスクをキャンセル。

#### マウス操作
- **左クリック**: ファイル選択、フォーカス切替、ダブルクリックでディレクトリを開く。
- **右クリック**: ファイル上でアクションメニューを表示。
- **ホイール**: リスト移動 / プレビューのスクロール・パン。

## 設定

DD4Xは以下の優先順位で設定ファイルを参照します。

1. `--config` で指定したファイル
2. カレントディレクトリの `dd4x.toml`
3. ユーザーワイド設定: `$XDG_CONFIG_HOME/dd4x/config.toml`（未設定時は `~/.config/dd4x/config.toml`）

### 設定例 (`dd4x.toml`)

```toml
theme_color = "Yellow"
confirm_quit = true
reverse_scroll = false
preview_debounce_ms = 50
show_hidden = false
show_dotdot = true
show_current = true
duplicate_preview = true
image_scale_mode = "FitAll"
image_background = "Checkerboard"

[storage.local]
default_path = "/home/user/Documents"

[storage.onedrive]
client_id = "your-microsoft-client-id"
tenant_id = "common"
redirect_uri = "http://localhost:8080"

[preview]
max_size = 1048576
protocol = "auto"

[tasks]
max_concurrent = 2
max_terminals = 4
history_limit = 100
deduplicate = true
```

### プレビュー設定

| キー | 既定値 | 説明 |
|---|---:|---|
| `preview.max_size` | `1048576` | テキストプレビュー対象の最大ファイルサイズ（バイト） |
| `preview.protocol` | `"auto"` | 画像プロトコル。`auto` / `halfblocks` / `sixel` / `kitty` / `iterm2` |
| `preview_debounce_ms` | `50` | 連続選択時のプレビュー読み込み遅延（ミリ秒） |
| `image_scale_mode` | `"FitAll"` | 画像の初期スケールモード |
| `image_background` | `"Checkerboard"` | 画像背景（`None` / `Gray` / `Checkerboard`） |

### タスク設定

| キー | 既定値 | 説明 |
|---|---:|---|
| `tasks.max_concurrent` | `2` | 重複検索・キーワード検索・一括アクションの同時実行数上限 |
| `tasks.max_terminals` | `4` | ターミナル/エディタ/アクションの同時実行数上限 |
| `tasks.history_limit` | `100` | 完了タスク履歴の保持件数 |
| `tasks.deduplicate` | `true` | 同じ検索・重複探索の実行中タスクの重複起動を抑止 |

## 開発

### テストの実行

```bash
cargo test
```

### アーキテクチャ

- `src/core`: ストレージトレイト、Local / OneDrive / rclone バックエンド、重複検出、検索、アクション、アーカイブ、キャッシュ、設定、ターミナル。
- `src/tui`: TUI状態 (`app.rs`)、コンポーネント (`components/`)、イベント/ホットリロード (`events.rs`, `handler.rs`)、並列タスク (`tasks.rs`)。
- `src/rpc`: JSON-RPC インターフェース（`ping`, `get_version`, `list_directory`, `get_metadata`, `read_file`）。
- `GEMINI.md`: 開発者向けの設計・実装メモ。
- `tests/fixtures/visual/`: 画像プレビュー検証用フィクスチャ（出典・ライセンスは同ディレクトリの README を参照）。
