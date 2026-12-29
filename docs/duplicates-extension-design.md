# 重複検出拡張・安全削除・マルチバックエンド基盤設計

状態: 実装済み。対象は重複検出の結果モデル、スキャンフィルタ、並列ハッシュ、削除前検証、重複ビュー UI 拡張、Search/重複探索の共通ファイル走査、任意ディレクトリ検索。

## 目的

- 重複検出の結果をバックエンド非依存の参照 (`FileRef`) と検証情報つきで保持し、将来の複数ストレージ / タブ対応へつなげる。
- 重複ビューでグループの要約、ソート、フィルタ、一括解除を使いやすくする。
- マーク済み重複ファイルの削除前に、スキャン後に変更されたファイルを検出して保護する。任意で BLAKE3 再計算による内容検証も行う。
- スキャンのフィルタとハッシュ並列度を設定可能にする。
- Search と重複探索でファイル走査・フィルタ処理を共有する。

## 結果モデルと共通型

### `FileRef` / `ContentHash` / `FileIdentity` (`src/core/file_ref.rs`)

- `FileRef { location: FileLocationId, scope_id: String, path: PathBuf }` は対象バックエンドの場所、キャッシュ名前空間、パスを保持する。`FileLocationId` は `BackendInstanceId` の別名。
- `ContentHash { algorithm: HashAlgorithm, value: String }`。既定アルゴリズムは `BLAKE3` (`"blake3"`)。
- `FileIdentity { device, inode }` は Unix の同一ファイル判定（ハードリンク折りたたみ・削除前検証）に使う。非対応バックエンドは `None`。
- `LocationRegistry` は `FileLocationId -> { backend, label }` を保持し、`StorageLocation` への変換も提供する。削除ワーカーは `FileRef` の location から対象バックエンドを解決する。

### `DuplicateEntry` / `DuplicateGroup` / `DuplicateValidation` (`src/core/duplicate.rs`)

- `DuplicateEntry { file: FileRef, modified: Option<DateTime<Utc>>, identity: Option<FileIdentity>, display_name: Option<String> }`
- `DuplicateGroup { hash: ContentHash, size: u64, entries: Vec<DuplicateEntry> }`
  - `reclaimable_bytes()` は `size * (entries.len() - 1)`。ハードリンクは同一 `(device, inode)` を 1 エントリに折りたたむため、一意ファイル数から回収可能サイズを算出する。
  - `entries` はパス順、`groups` は件数降順→ハッシュ昇順で返す。
- `DuplicateValidation { group_hash, size, modified, identity }` はマーク時のスキャン結果を表す。UI の `duplicate_marks: HashMap<FileRef, DuplicateValidation>` に保持する。

### タスクデータ

- `TaskData::Duplicates(Vec<DuplicateGroup>)`
- `TaskData::Deleted { deleted: Vec<FileRef>, errors: Vec<(FileRef, String)> }`
- `TaskData::SmartMark { marks: Vec<FileRef>, target_paths: Vec<FileRef> }`
- `TaskKind::DeleteFiles { targets: Vec<DeleteTarget>, verify_hash: bool }`。`DeleteTarget { file: FileRef, validation: Option<DuplicateValidation> }` とし、Explorer の通常削除は `validation: None`、重複ビューのマーク削除は検証情報つき。

## ファイル走査の共通化 (`src/core/walk.rs`)

- `walk_files(backend, root, filter, cancel, visitor)` は backends の `list_directory` をスタック走査し、symlink ファイル・ディレクトリを辿らない。
- `FileVisitor` は Search (`SearchVisitor`) と重複検出 (`CollectVisitor`) が共有する。
- `PathFilter`:
  - `include_hidden` (既定 false) は `.` で始まるパス要素を除外する。
  - `min_size` は既定 1（0 で空ファイルを含む）、`max_size` は既定 0（0 で上限なし）。`max_size > 0 && min_size > max_size` は設定エラー。
  - `include_extensions` / `exclude_extensions` は先頭 `.` と大文字小文字を無視して拡張子を比較する。include 指定時は一致する拡張子のみ、exclude は常に除外。
  - `include_globs` / `exclude_globs` は `*` / `**` / `?` / 簡易文字クラスを正規表現へ変換する。相対パス全体に加え、各パス要素境界からのサフィックスにも一致させ、`node_modules/**` が `dir/node_modules/...` にも適用される。
  - ディレクトリは hidden / exclude 条件で枝刈りする。ディレクトリに対する extension/size 条件は適用しない。
- `SearchEngine` は `PathFilter::allow_all()` で従来どおり隠しファイルも含めて検索し、結果型は `Vec<PathBuf>` のまま維持する。

## 重複検出スキャン

1. `PathFilter::from_duplicate_config(options)` で設定を検証・構築する。
2. `walk_files` でファイルを収集し、進捗を通知する。
3. サイズごとに候補を集める。サイズが1件だけのグループは除外。
4. 候補の `StorageBackend::file_identity()` を取得し、同一 `(device, inode)` は最初の1件だけ残す。
5. `hash_concurrency.max(1)` の並列度で `canonical_hash_cancellable()` を実行する（`futures::stream::buffer_unordered`）。BLAKE3 正規化ハッシュを使用し、キャッシュは `scope_id` + パス + サイズ + modified + アルゴリズムで参照する。
6. ハッシュ前後のメタデータを比較し、ハッシュ中に `size` / `modified` が変わったファイルは結果から除外する。
7. サイズ + ハッシュでグループ化し、2件以上のみ返す。
8. 進捗は `Found N files` / `Hashing files (x/y)` を通知し、`CancellationToken` で中止できる。

### キャッシュ

- schema v2 で `hash_algorithm` 列を追加し、既存 DB は disposable として再作成する。
- `get_hash_scoped_algorithm` / `update_hash_scoped_algorithm` を追加し、既存の `get_hash*` / `update_hash*` API は `"blake3"` を既定とする。

## 安全な削除

- `src/core/duplicate.rs::validate_delete_target(backend, target, verify_hash, cancel)` を共通検証として使う。
  - `validation: None` はそのまま許可（Explorer の通常削除）。
  - `get_metadata` と `file_identity` を再取得し、`DuplicateValidation::matches_metadata`（非ディレクトリ・非 symlink、size、modified、identity 一致）を検証する。不一致は `file changed since duplicate scan` で削除しない。
  - `verify_hash = true` の場合は `canonical_hash_cancellable` で BLAKE3 を再計算し、`group_hash` と一致しなければ `content changed since duplicate scan` で削除しない。
- `DeleteFiles` ワーカーは `LocationRegistry` で対象 `FileRef` の backend を解決し、各ファイルごとに検証→削除を行う。失敗はファイルごとに集計し、削除成功分のみ `TaskData::Deleted.deleted` に含める。部分失敗は Task Failure になり、削除されなかったファイルのマーク・選択・重複結果は保持される。
- 明示的な検証は削除 API 直前の race を完全には防がない（検証後に同時変更された場合の限界）。

## 重複ビュー UI

- Groups タイトルに表示中グループ数（フィルタ時は `表示/全体`）、reclaimable 合計、ソート列と方向を表示する。
- ソート: `z` = reclaimable size、`c` = 件数、`n` = ハッシュ。同じキーで昇順/降順を切り替える。既定は件数降順。同値はハッシュ昇順で安定化。
- フィルタ: `/` で `InputMode::DuplicateFilter` を開き、入力中にパス / 表示名 / ハッシュでライブ絞り込み。Enter で確定、Esc で元のフィルタへ復元する。Groups の選択は先頭に戻る。
- `C` は全マークを解除する。`x` は従来どおり全マーク対象を確認つきで削除し、確認ダイアログにマーク file 数と duplicate data 合計サイズを表示する。
- SmartMark は `FileRef` グループを受け取り、完了時に対象 `target_paths` の既存マークを置き換える。重複検出完了通知は `Found N duplicate groups`、SmartMark は `Smart mark: Marked N file(s)`、削除は `Deleted N file(s)`。
- Search Results の選択中パスは `search_result_marquee` で水平スクロールし、`App::marquee_animation_active` / `next_marquee_delay` の tick 対象に含める。
- Explorer の Actions メニューに、選択中ディレクトリをルートとする `Duplicate Search in Folder` を追加する（`App::run_duplicate_search_at`）。`d` キーは従来どおり現在ディレクトリ。
- Guide の Duplicates セクションに `/`、`z/c/n`、`C`、削除時検証を追記する。

## 設定

`[duplicates]` を追加する。

```toml
[duplicates]
include_hidden = false
min_size = 1
max_size = 0
include_extensions = []
exclude_extensions = []
include_globs = []
exclude_globs = []
hash_concurrency = 2
verify_hash = false
```

`[duplicates]` は部分指定可能で、未指定キーは既定値を使う。`tmado.toml.sample` と初回設定テンプレートに追記する。

## 将来のマルチバックエンド対応

- `FileRef` / `LocationRegistry` / `walk_files` / `PathFilter` / `DoubleClickTracker` / `render_scrolling_text` / `common_parent_prefix` を共通基盤として使う。
- 現状の重複検索タスク (`TaskKind::DuplicateSearch`) と重複ビューは1バックエンドを対象とする。クロスバックエンド重複検出と選択・プレビュー共通化は `docs/shared-selection-preview-design.md` の将来設計に従う。
- `DeleteFiles` は `FileRef.location` から backend を解決するため、複数 location の削除対象を同一タスクで扱える土台になっている。

## テスト

- `PathFilter`: hidden / size / extension / glob、ネストしたディレクトリへの glob、未設定 min/max の境界。
- 重複検出: BLAKE3 グルーピング、フィルタ、0 バイト、ハードリンク折りたたみ、symlink スキップ、ハッシュ中のファイル変更除外、キャンセル、並列ハッシュ設定。
- 削除検証: metadata 不一致の拒否、`verify_hash` 無効時の同一メタデータ許可、`verify_hash` 有効時の内容変更拒否。
- UI: グループ要約タイトル、ソート切替、ライブフィルタと Esc 復元、`C` 全マーク解除、SmartMark、変更済みファイル削除拒否とマーク保持、Search 結果マーキー、選択フォルダの重複検索メニュー。
- 設定: `[duplicates]` 既定値・部分上書き、`tmado.toml.sample` のパース。
