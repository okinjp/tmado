# OneDrive トークン更新・失敗抑止 設計

状態: v0.1.4 で実装済み。

## 目的

- access token の期限切れ/期限直前（5分前）に refresh token で更新し、通常の API アクセス・パス補完・バックエンド切り替えを継続できるようにする。
- 補完時もバックエンド切り替え時も同じトークン状態・失敗状態を共有し、refresh 失敗時に短時間で何度も認証エンドポイントへアクセスしない。
- refresh 失敗時にトークンや現在のバックエンド状態を破壊しない。

## 共通トークン管理

プロセス内で token path（および OneDrive 認証設定）ごとに共通の token store を保持し、通常の OneDrive backend、補完、バックエンド切り替え、Action / 転送タスクで共有する。

- `expiry` が `None` のトークンは現状どおり期限なしとして扱い、refresh しない。
- 期限が `now + 5分` より未来なら既存 access token をそのまま使用する。
- 期限切れまたは5分前以内なら refresh を試みる。
- 同じ token store に対する refresh は single-flight とし、同時要求でも HTTP リクエストを1回に集約する。
- refresh は独立した非同期タスクで実行する。パス補完が全体 timeout で待ち切られても refresh 自体はバックグラウンドで継続し、成功結果を保存して次回以降に使う。
- 成功時はメモリ上のトークンを更新し、`save_token` でディスクへ原子的に保存する。
- `save_token` に失敗した場合はメモリ上は新しいトークンを使い続け、警告ログを出す（ディスクは古いまま）。
- 同一 backend / 共有 token store の以降のアクセスはメモリ更新後のトークンを使う。

## 期限ベース更新の対象

- 通常の OneDrive API 呼び出し（一覧・メタデータ・読み書き・転送など）
- `od://` のパス補完（Go to Path・Action 宛先）
- Local / SSH / rclone から `od://` へのバックエンド切り替え

## エラー種別と抑止

refresh 失敗を一時エラーと認証エラーに分ける。

### 一時エラー

- 対象: ネットワークエラー、timeout、HTTP 5xx、HTTP 429、OAuth の `server_error` / `temporarily_unavailable` など。
- 初期バックオフは30秒。`[storage.onedrive].refresh_backoff_secs` で設定可能。
- HTTP 429 などに `Retry-After` がある場合はそれを優先する（秒数形式・HTTP-date 形式）。
- バックオフ中は refresh を再試行しない。
- バックオフ中に明示的な Go to Path / バックエンド切り替えを行った場合は、キャッシュした一時エラーを表示して失敗させる。
- パス補完は失敗を通知せず静かに候補なしとする。

### 認証エラー

- 対象: OAuth の `invalid_grant` など、refresh token 自体が無効・失効しているエラー。
- トークンファイルが外部から更新されるまで refresh を再試行しない。
- refresh 失敗時点で access token がまだ有効なら、既存 access token を使い続ける。
- access token が実際に期限切れになるなどして通常のアクセス経路で利用できなくなった時点で、認証エラーとして表面化させる。
- パス補完は失敗を通知せず静かに候補なしとする。

## 外部トークン更新の検出

- 各アクセス開始時にトークンファイルの内容を確認し、変更があればメモリへ再読み込みする。
- 外部で `tmado --onedrive-auth` を再実行するなどしてトークンファイルが更新された場合、失敗抑止を即時解除して新しい access token を使用する。
- refresh 実行中にトークンファイルが変更された場合、古い refresh の結果で新しいファイル内容を上書きせず、外部の新しいトークンを採用する。

## バックエンド切り替えとの関係

- `od://` への切り替えでも共通 token store の期限ベース refresh を使う。
- refresh 失敗または抑止中でアクセスできない場合、現在のバックエンド・ディレクトリ・フォーカス・選択状態は変更せず、エラー通知のみ行う。
- refresh 成功後に一覧取得だけが失敗した場合、トークン更新自体は成功しているため保存済みトークンは新しいままとする。

## `--ssh` 起動時の警告

`--ssh` と `od://` / `rc://` を同時に指定した場合、起動時は `--ssh` を優先して対象を SSH のリモートパスとして扱う。この挙動は維持しつつ、TUI 起動後にステータスバーへ警告を表示する。

## 関連ドキュメント

- [`action-placeholders-design.md`](action-placeholders-design.md): `od://` を含む URI と Action 宛先
- [`backend-transfer-design.md`](backend-transfer-design.md): OneDrive を転送先にしたときの upload session と中止時 cleanup
- [`ssh-remote-filer-design.md`](ssh-remote-filer-design.md): SSH モード
