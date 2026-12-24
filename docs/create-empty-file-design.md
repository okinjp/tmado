# 空の新規ファイル作成設計

## 1. 現状調査

- `BackendOperationKind` は `Copy` / `Move` / `Rename` / `Mkdir` / `Delete` / `Chmod` / `Chown` のみ
- 既定 Action にファイル作成操作はない
- `StorageBackend::write_file()` は全バックエンドに存在するが、Local/SSH/rclone/OneDrive の実装は既存ファイルを上書き・切り捨てる可能性がある
- `TaskKind::FileOperation` は `Mkdir` を単一対象操作として特別扱いしているが、ファイル作成に相当する処理はない

## 2. 設計方針

### 2.1 新しい Backend Operation

`BackendOperationKind::CreateFile` を追加し、設定上の operation 名を `"create_file"` とする（`new_file` はエイリアスとして受理する案も検討）。

```toml
[[extra_actions]]
name = "New File"
operation = "create_file"
confirm = false
# overwrite = false  # 既存ファイルを許可する場合のみ true
backends = ["local", "ssh", "rclone", "onedrive"]
```

既定 Action に `New File` を追加する。

- 表示名: `New File`
- ActionForm 入力欄: `file name`
- 既定では既存ファイルを上書きしない（`overwrite = false`）
- 既定では確認ダイアログを出さない（空ファイル作成のみのため）
- ショートカットは既定では割り当てない（キー衝突を避ける。必要ならユーザーが `[[extra_actions]]` で指定）
- `[[actions]]` で既定一覧を置き換えた場合は他の既定 Action と同様に消える

### 2.2 入力とパス検証

- 入力値を trim して空ならエラー
- 入力値は現在ディレクトリからの相対パスとして解決する（既存 Mkdir と同じ `resolve_action_path` 規約）
- 末尾が `/` の名前、`.` / `..` のみ、NUL を含む名前は拒否する
- 親ディレクトリは既存であることを前提とし、存在しない場合はエラー（自動 mkdir は行わない）
- 仮想ディレクトリ（例: `od://` 仮想ルート、SharePoint サイトルート、`od://shared` ルート）への作成はバックエンド側で明示エラーにする
- 既存ファイルが存在し `overwrite=false` の場合は `File already exists: <path>` を返す

### 2.3 バックエンド API

`StorageBackend` にファイル作成専用メソッドを追加する。

```rust
async fn create_file(
    &self,
    path: &PathBuf,
    overwrite: bool,
    ctx: &OperationContext,
) -> Result<()>;
```

デフォルト実装は以下でよい。

1. `ctx.check_cancel()`
2. `overwrite == false` の場合は `get_metadata(path).await` が成功したら `File already exists` エラー
3. `write_file(path, &[])` を呼ぶ

ただしバックエンドごとに排他作成が可能な場合は上書きする。

- **Local**: `OpenOptions::create_new(true)` を使い、`overwrite=true` のときだけ `create(true).truncate(true)`。既存ファイルの内容を誤って消さない
- **SSH/SFTP**: SFTP の `OPEN` で `CREATE | EXCL` が使えるならそれを使い、使えない場合は事前 `lstat` 確認 + 空データ書き込み。リモート実装の既存 `write_file` が切り捨てる場合に注意
- **rclone**: 事前に `lsjson --stat` で存在確認し、`overwrite=false` なら拒否。`rcat` で空データを書き込む。リモート側の race を完全に防げないことは既知の制約
- **OneDrive/SharePoint**: 事前 `get_metadata` 確認に加え、空コンテンツの PUT で作成する。可能なら Graph の conflict behavior（`fail`）を使う。共有アイテムの共有フォルダ直下など API 制約がある場合は明示エラー
- `BackendCapabilities` に `create_file` を追加する場合は既存バックエンドをすべて true にする。または `write_file` 対応を正とする。どちらにするかは実装時に決める

### 2.4 既存ファイルの上書きと sudo

- `overwrite = false` を既定とする。既存ファイルを空ファイルで置き換える操作は明示的に `overwrite = true` を設定した場合のみ行う
- Local/SSH の `elevation = "sudo"` は既存 Backend Operation と同様に固定 POSIX コマンドへ変換する余地を残すが、`sudosh` 経由で排他作成（`set -C` など）を正しく扱う必要があるため、初期実装では `elevation = "none"` を既定とし、sudo 対応は別途検証する
- 権限不足・読み取り専用ディレクトリ・バックエンドの race による既存ファイル衝突はエラーとして Tasks Details に表示する

### 2.5 タスク実行と UI

- `TaskKind::FileOperation` の `CreateFile` 分岐を `Mkdir` と同様に単一対象として扱う
- 進捗は 1 件（`Creating <path>`）
- 成功時は `TaskData::FileOperation` の `completed` に作成パスを含め、既存の完了後 Refresh で一覧に反映する
- 失敗時は `TaskFailure` にパスとエラーを表示し、Error 通知を出す
- ActionForm のプレビューに `Create file: <resolved path>` と対象バックエンドを表示する
- `action_disabled_reason()` で `create_file` の capability を判定する
- 作成直後は空ファイルとして一覧に表示され、Preview/File Info で 0 bytes として扱われる

## 3. テスト計画

- Local: 空ファイルの作成、既存ファイルへの `overwrite=false` エラー、`overwrite=true` での切り捨て、親ディレクトリなしエラー、末尾 `/` / `.` / `..` 拒否
- SSH mock: 既存ファイル拒否、空データ書き込み、権限エラー
- rclone mock / OneDrive wiremock: 空ファイル作成、既存ファイル拒否
- ActionForm / ActionMenu: `create_file` の入力欄・プレビュー・disabled reason
- Task lifecycle: 作成成功後の一覧 Refresh、失敗時の Error 通知と Details
- 仮想ディレクトリ・共有ルートへの作成拒否

## 4. 懸念点

- `write_file` をそのまま使うと既存ファイルを切り捨てるため、**存在確認と書き込みの間に別プロセスがファイルを作る race** が残る。Local は `create_new`、SSH は `EXCL` が使えるなら排他する。rclone/OneDrive は API 制約上完全な排他が難しいため、事前確認を best-effort とし、既存ファイルを保護することを優先する
- 既定 Action を追加すると ActionMenu の並びや既存ユーザーの `[[actions]]` 置換動作に影響する。`[[extra_actions]]` で追加できることも併記する
- 空ファイル作成後に Graph/SharePoint の結果整合性で一覧に即時反映されない可能性がある。タスク完了後の Refresh とエラー通知で扱う
- sudo 実行を許す場合、固定コマンドの排他作成・クォート・umask の検証が必要。初期実装では sudo を対象外にするのが安全
- ファイル名に空白・日本語・`#` 等を含む場合の URL/シェル クォートを各バックエンドで共通に検証する必要がある
