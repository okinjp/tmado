# キャッシュ・状態データ設計

## 背景

従来の tmado は生成物の配置が統一されておらず、次の問題があった。

- SQLite のハッシュキャッシュが `~/.cache/tmado/metadata.db` に固定され、XDG 環境変数を尊重しない。
- OneDrive の認証トークンがキャッシュディレクトリ内にあり、「キャッシュは削除してよい」という性質と矛盾する。
- キャッシュ DB を開けない場合に TUI 起動自体が失敗する。
- ハッシュキャッシュの行数・保存期間に上限がなく、重複検索を繰り返すと肥大化する。

本設計では、生成物を **キャッシュ** と **状態データ** に分離し、キャッシュを XDG Cache 配下の単一 SQLite DB に集約する。公開前のため旧パス・旧 DB からの移行フォールバックは設けない。

## 保存先

| データ | パス | 性質 |
|---|---|---|
| ハッシュキャッシュ DB | `$XDG_CACHE_HOME/tmado/cache.db`（未設定時 `~/.cache/tmado/cache.db`） | 削除しても自動再生成される |
| OneDrive 認証トークン | `$XDG_STATE_HOME/tmado/onedrive_token.json`（未設定時: macOS `~/Library/Application Support/tmado/onedrive_token.json`、その他 `~/.local/state/tmado/onedrive_token.json`） | 削除すると再認証が必要 |

- 解決処理は `src/core/paths.rs` に集約する。`XDG_*` が空文字列の場合は未設定としてフォールバックする。
- macOS で `XDG_STATE_HOME` が未設定の場合、OneDrive トークンは Apple 標準の Application Support 配下へ保存する（`~/.local/state` が利用できない環境でも認証できるようにするため）。旧 `~/.local/state/tmado/onedrive_token.json` が存在し新パスに無い場合は読み込みのみフォールバックし、更新時は新パスへ保存する。
- `XDG_CACHE_HOME` / `XDG_STATE_HOME` / `HOME` のいずれも解決できない場合、キャッシュは無効化して継続し、OneDrive 認証は明示エラーにする。
- CWD や設定ディレクトリに実行時 DB を作らない。旧版の `./dd4x_cache.db` や `~/.cache/tmado/metadata.db` は読まない・移行しない。
- 認証トークンは Unix で `0600` に設定し、既存ファイルの権限も保存時に補正する。保存は同一ディレクトリ内の一時ファイルへの書き込み後に `rename` する原子的な方式とし、失敗時は対象パスを含むエラーを返す。

## キャッシュ DB

- SQLite ファイルは `cache.db` の1本のみとし、将来のキャッシュも別 DB を増やさずテーブルとして追加する。
- スキーマバージョンは `PRAGMA user_version` で管理する。現行バージョンは `2`。
- バージョン不一致時はキャッシュが disposable である前提で既存テーブルを破棄して再作成する。データ移行は行わない。
- 接続時に `busy_timeout = 2s` を設定し、複数プロセス起動時の一時的なロック競合を吸収する。

### スキーマ v2

```sql
CREATE TABLE file_metadata (
    path TEXT PRIMARY KEY,      -- scope 付きパスキー（例: "ssh://host:22:/path"）
    size INTEGER NOT NULL,
    modified TEXT,              -- RFC3339。未取得時は NULL
    hash TEXT NOT NULL,
    hash_algorithm TEXT NOT NULL, -- 例: "blake3"
    last_used INTEGER NOT NULL  -- Unix 秒。参照・更新時に更新
);
CREATE INDEX idx_file_metadata_last_used ON file_metadata(last_used);
```

- `modified IS ?` で NULL も一致判定する。
- ハッシュ参照は `size` / `modified` / `hash_algorithm` が一致する行のみをヒットとする。重複検出は BLAKE3 正規化ハッシュ (`hash_algorithm = "blake3"`) を使用する。
- v1 からのデータ移行は行わず、バージョン不一致時にテーブルを再作成する（キャッシュは disposable なため）。
- キャッシュヒット時は `last_used` を現在時刻へ更新する。
- 書き込み時は同一パスの行を upsert する。

## 肥大化対策

`[cache]` で上限を設定できる。

```toml
[cache]
max_entries = 100000   # 0 で件数上限なし
max_age_days = 90      # 0 で期限なし
```

### 整理のタイミング

1. **起動時**: `Cache` 初期化直後に期限切れ削除 → 上限超過分の LRU 削除 → 削除があった場合のみ `VACUUM` を実行してファイルサイズを回収する。
2. **実行中**: 書き込み 1024 回ごとに期限切れ・件数上限を確認して削除する。実行中の `VACUUM` は行わず、空きページは再利用する。物理サイズは次回起動時に回収される。

### 削除順序

1. `last_used < now - max_age_days * 86400` の行を削除する（`max_age_days > 0` のとき）。
2. 残件数が `max_entries` を超える場合、`(last_used ASC, path ASC)` の古い行から超過分のみ削除する（`max_entries > 0` のとき）。

## 障害時の扱い

キャッシュは高速化のみを目的とし、正しさや起動可否を依存させない。

- DB の作成・オープン・スキーマ初期化・起動時整理に失敗した場合、警告ログを出して no-op の無効キャッシュで継続する。
- 実行中の読み書き・定期整理でエラーが発生した場合も警告を一度だけ出し、そのセッションではキャッシュを無効化して処理を継続する。
- 無効キャッシュの `get` は常にミス（`None`）、`update` は何もしない。重複検出はキャッシュミス時と同様にハッシュを再計算する。

## テスト方針

- パス解決: XDG 優先・空文字フォールバック・HOME フォールバック・解決不能。
- キャッシュ: 読み書き/scoped キー/NULL modified/アルゴリズム別ヒット、旧スキーマの再作成、TTL と件数上限の LRU 削除、ヒット時の `last_used` 更新、開けないパスでの無効化フォールバック。
- トークン: 保存・読み込みラウンドトリップとUnix権限 `0600`。
- 設定: `[cache]` の既定値と上書き。
