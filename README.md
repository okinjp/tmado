# DD4X File Manager

DD4Xは、Rustで書かれた高性能かつモジュール式のファイルマネージャーです。ローカルストレージとOneDriveのサポート、メタデータキャッシュによる重複ファイル検出、そしてモダンなTUI（Terminal UI）を特徴としています。

## 主な機能

- **マルチバックエンド対応**: ローカルディスクとOneDriveをシームレスに操作可能。
- **重複ファイル検出**: ファイルサイズによるグルーピングとBLAKE3ハッシュを用いた高速検索。
- **メタデータキャッシュ**: SQLiteベースのキャッシュにより、2回目以降の重複検索を高速化。
- **モダンなTUI**: `ratatui`を使用した、マウス操作にも対応したインタラクティブなインターフェース。
- **高速プレビュー**: ファイルのテキスト内容を瞬時にプレビュー。
- **拡張性**: モジュール式のバックエンド構成。将来的にGUIラッパー用のJSON-RPCサポートを予定。

## インストール

### 必須環境

- Rust (最新のstable)
- SQLite3 開発用ヘッダー (bundled機能を使用しない場合)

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

### キー操作

#### エクスプローラー画面
- **矢印キー / j, k**: ファイルリストの移動。
- **Enter / l / 右矢印**: ディレクトリを開く / ファイルを開く。
- **Backspace / h / 左矢印**: 親ディレクトリへ移動。
- **Space**: ファイルを選択（マーク）。
- **Tab**: フォーカスの切り替え（リスト ↔ プレビュー）。
- **s**: ファイル内容の検索（文字入力モードへ）。
- **d**: 現在のディレクトリで重複ファイル検索を開始。
- **e**: 外部エディタで開く。
- **a**: アクションメニューを表示。
- **g**: 指定したパスへ移動。
- **t**: タスク一覧を表示。
- **r**: 最後の検索結果にジャンプ。
- **x**: 選択（マーク）したファイルを削除。
- **n / z / D**: 名前順 / サイズ順 / 日付順でソート。
- **?**: ヘルプの表示。
- **q**: 終了。

#### 重複検索画面
- **Esc**: エクスプローラーモードに戻る。
- **A**: グループ内のすべてのファイルを選択。
- **I**: グループ内の選択を反転。
- **N / O**: スマート選択（新しい方を残す / 古い方を残す）。

## 設定

DD4Xは以下の優先順位で設定ファイルを参照します。

1. `--config` で指定したファイル
2. カレントディレクトリの `dd4x.toml`
3. ユーザーワイド設定: `$XDG_CONFIG_HOME/dd4x/config.toml`（未設定時は `~/.config/dd4x/config.toml`）

ユーザーワイド設定は、共通のテーマやタスク並列度などを複数プロジェクトで共有するために利用できます。

### 設定例 (`dd4x.toml`)

```toml
[storage.local]
default_path = "/home/user/Documents"

[storage.onedrive]
client_id = "your-microsoft-client-id"
tenant_id = "common"

[cache]
path = "~/.cache/dd4x/metadata.db"

[tasks]
max_concurrent = 2
max_terminals = 4
history_limit = 100
deduplicate = true
```

### タスク設定

| キー | 既定値 | 説明 |
|---|---:|---|
| `tasks.max_concurrent` | `2` | 重複検索・キーワード検索の同時実行数上限 |
| `tasks.max_terminals` | `4` | ターミナル/エディタ/アクションの同時実行数上限 |
| `tasks.history_limit` | `100` | 完了タスク履歴の保持件数 |
| `tasks.deduplicate` | `true` | 同じ検索・重複探索の実行中タスクの重複起動を抑止 |

## 開発

### テストの実行

```bash
cargo test
```

### アーキテクチャ

本プロジェクトはモジュール化された構造を採用しています：
- `src/core`: ストレージトレイト、ローカル/OneDriveバックエンド、重複検出エンジン。
- `src/tui`: ターミナルUIの実装。
- `src/rpc`: JSON-RPCインターフェース (開発中)。
- `GEMINI.md`: 詳細な設計指針およびアーキテクチャの規約。
