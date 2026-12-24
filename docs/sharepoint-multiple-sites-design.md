# SharePoint Online 複数サイト対応設計

## 1. 背景と現状

現行の OneDrive バックエンド (`src/core/onedrive.rs`) は、Microsoft Graph の `/drive/root`（ユーザーの既定ドライブ）だけを前提としている。

- `item_url` / `parent_reference` / `list_directory` / `create_dir` / `read_file` / `write_file` / `delete` などがすべて `/drive/root` をハードコードしている
- `StorageBackend::scope_id()` は常に `"od://"` を返す
- Graph のコレクション応答は `value` だけを読み、`@odata.nextLink` を追わない
- パスは OneDrive ルートからの相対パスのみを想定しており、サイトやドキュメントライブラリのコンテキストを持たない

SharePoint Online (SPO) では、テナント内に複数のサイトがあり、各サイトは複数のドキュメントライブラリ（Graph の `drive`）を持つ。現状では最初の/既定の OneDrive ドライブしか開けず、複数サイトを扱えない。

## 2. Graph API の前提

### 2.1 サイト・ドライブの解決

- サイト一覧はリソースモデル上の `/sites` ではなく、検索エンドポイントを使う
  - `GET /sites?search=*`
  - 委任された `Sites.Read.All` が必要
  - ユーザーがアクセスできるサイトだけが返る（security-trimmed）
  - `@odata.nextLink` によるページングあり
  - `isPersonalSite: true` の個人用 OneDrive サイトは除外する
- サイトのドキュメントライブラリ一覧
  - `GET /sites/{site-id}/drives`
  - `driveType: "documentLibrary"` を基本対象とする
  - サイトの既定ライブラリだけなら `GET /sites/{site-id}/drive` も利用可能だが、複数ライブラリ対応のため `/drives` を基本とする
- ドライブ内のアイテム操作
  - `/drives/{drive-id}/root`
  - `/drives/{drive-id}/root:/{path}:/children`
  - `/drives/{drive-id}/root:/{path}:/content`
  - 既存の `/me/drive` 系と同じ `DriveItem` API を使う

### 2.2 権限

現在の認証スコープは以下のみ。

- `files.readwrite.all`
- `offline_access`

サイト検索には **`Sites.Read.All`** が追加で必要。実テナントで現行トークンを使うと `/sites?search=*` は `403 accessDenied` になることを確認済み。

- デバイスフローの要求スコープに `Sites.Read.All` を追加する
- 既存トークンには `Sites.Read.All` が含まれないため、初回のみ `tmado --onedrive-auth` の再実行が必要
- 個人用 Microsoft アカウントでは `/sites` 系は利用不可。OneDrive for Business のみ利用できる環境への配慮が必要

## 3. パスモデル

### 3.1 仮想ルート

`od://` のルート（空パス）を **仮想ルート** とし、以下を列挙する。

```text
od://                             仮想ルート
  OneDrive                        OneDrive for Business（ユーザーの既定ドライブ）
  sites/<site-key>                SharePoint Online サイト
```

- ルート一覧には `OneDrive` と各 SPO サイトが並ぶ
- サイトを開くと、そのサイトのドキュメントライブラリ一覧を表示する
- ライブラリを開くと、従来どおりフォルダ・ファイルの一覧を表示する

```text
od://OneDrive/...                        OneDrive for Business
od://sites/<site-key>/                  サイトのドキュメントライブラリ一覧
od://sites/<site-key>/<library-key>/...  ライブラリ内のパス
```

例:

```text
od://
od://OneDrive/Documents/report.docx
od://sites/Marketing/Documents/2026/plan.xlsx
```

### 3.2 キー生成

Graph の site ID / drive ID は不透明な文字列のため、パスには表示用のキーを使う。

- **site key**: サイトの `displayName`（空なら `name`）をサニタイズして使用。重複時は `-2`, `-3` を付与し、順序は site ID / webUrl で安定化する
- **library key**: drive の `name` をサニタイズして使用。サイト内で重複時は同様に連番を付与
- サニタイズ対象: `/`, `\`, 制御文字、前後空白。空になった場合は `site` / `library` にフォールバック
- サイト名・ライブラリ名の変更でキーが変わる可能性がある。セッション内では discovery 結果のマップを保持し、ルート再取得で更新する
- 安定したパスが必要になった場合は、将来設定で site alias を定義できる余地を残す

### 3.3 既存 `od://` パスの互換性

従来の `od://<path>` は OneDrive ルートからの相対パスだった。仮想ルート化に伴い、以下の規則で互換性を維持する。

- `od://`（空パス）: 新しい仮想ルート
- `od://OneDrive[/path]`: 明示的な OneDrive for Business
- `od://sites/...`: SharePoint サイト名前空間（予約語）
- それ以外の `od://<path>`: 従来の OneDrive パスとして扱う（レガシー互換）

ただしルート直下に `OneDrive` / `sites` という名前のフォルダがある場合は予約語と衝突するため、`od://OneDrive/...` 等の明示パスを使う必要がある。README に移行注意を記載する。

### 3.4 仮想ディレクトリの意味論

以下は実ドライブのアイテムではなく仮想ディレクトリとして扱う。

- `/`
- `/OneDrive`
- `/sites/<site-key>`
- `/sites/<site-key>/<library-key>`（ドライブルートの入口）

`get_metadata()` はこれらのパスに対して `is_dir: true` の合成メタデータを返す。`create_dir` / `write_file` / `delete` / `copy` / `move` を仮想ディレクトリ自体へ実行した場合は明示エラーにする。

## 4. バックエンド設計

### 4.1 Drive コンテキストの導入

`OneDriveBackend` 内に Graph のドライブ解決コンテキストを追加する。

```rust
enum DriveRef {
    Me,                 // /me/drive
    DriveId(String),    // /drives/{drive-id}
}
```

パスを以下のいずれかに解決してから API URL を組み立てる。

```rust
enum ResolvedGraphPath {
    VirtualRoot,
    OneDrive { relative: PathBuf },
    Site { site_id: String, key: String },
    Drive { drive: DriveRef, scope: String, relative: PathBuf },
}
```

- `item_url` / `parent_reference` / `list_directory` / `create_dir` / `read_file` / `read_range` / `write_file` / `delete` / `delete_entry` / `copy_or_move` をすべて `DriveRef` ベースへ置き換える
- OneDrive は `/me/drive`、SPO は `/drives/{drive-id}` を使う
- パスは URL 構築時に適切にパーセントエンコードする（空白・日本語・`#`・`%` など）

### 4.2 サイト・ドライブ discovery

`OneDriveBackend` にセッション内キャッシュを追加する。

- サイト一覧:
  - `GET /sites?search=*`
  - ページングを最後まで取得
  - `isPersonalSite == true` を除外
  - `displayName` / `name` / `webUrl` / `id` / `lastModifiedDateTime` を保持
- サイトのライブラリ一覧:
  - `GET /sites/{site-id}/drives`
  - `driveType == "documentLibrary"` を対象
  - ページング対応
- site key → site 情報、library key → drive ID のマップを `RwLock` で保持
- ルート `/` の `list_directory` はサイト一覧を再取得してキャッシュを更新する
- 既存セッションでサイトが削除・アクセス不可になった場合は 404/403 を分かりやすいエラーにする

### 4.3 ページング

以下の Graph コレクションは `@odata.nextLink` を最後まで辿る共通ヘルパーを使う。

- `/sites?search=*`
- `/sites/{site-id}/drives`
- `/drives/{drive-id}/root/children` などの children 系

ページサイズは Graph の既定に任せ、必要なら `$top` を指定する。大量サイトのテナントではルート表示に時間がかかるため、既存の非同期 Directory Loader / Activity 表示の対象にする。

## 5. scope・キャッシュ・検索

### 5.1 パス単位の scope

複数サイト・複数ライブラリで同じ `/path` が存在するため、`scope_id` を固定の `"od://"` にはできない。重複検出キャッシュや画像キャッシュで衝突する。

`StorageBackend` にパス対応の scope 取得を追加する。

```rust
fn scope_id_for_path(&self, path: &Path) -> String {
    self.scope_id()
}
```

OneDrive 実装の返却例:

- 仮想ルート: `od://root`
- OneDrive: `od://me`
- SPO: `od://sites/{site-id}/drives/{drive-id}`

以下を `scope_id_for_path(path)` に切り替える。

- 重複検出 (`DuplicateDetector`) のハッシュキャッシュキー
- 画像プレビューキャッシュのスコープ
- その他、パスをキーにした永続キャッシュ

重複探索を仮想ルート `/` から実行した場合は複数ドライブを横断する可能性があるため、探索中はファイルごとに解決した drive scope を使う。大規模テナントでの全サイト走査は高コストなので、ルートからの重複探索は制限するか、対象を明示させるかを実装時に決める。

## 6. 操作・対応方針

### 6.1 同一ドライブ内の操作

以下は従来どおり対応する。

- 一覧、メタデータ、preview（read_file / read_range）
- mkdir、write、delete（recursive 含む）
- rename、move、copy（同一ドライブ内）
- chmod / chown は非対応
- Shell Action / elevation は非対応（既存 OneDrive と同じ）

### 6.2 ドライブをまたぐ操作

例: OneDrive → SPO サイト、サイト A → サイト B。

- 既存の `parentReference.path` 前提の実装はドライブをまたぐと動かない
- Graph の copy は `parentReference: { driveId, id }` で別ドライブへコピーできる可能性がある
- move の別ドライブ対応は Graph/SharePoint 制約の確認が必要
- 初期実装では **同一ドライブ内のみ許可** とし、異なるドライブ間の copy/move/rename は明示エラーにする案を推奨
- 必要なら別フェーズで Graph の cross-drive copy（copy monitor 含む）と move を検証して対応する

### 6.3 BackendKind / Action

- `od://` 配下の OneDrive と SPO は同じ Graph ファイルバックエンドとして扱い、既存の `BackendKind::OneDrive` / `backends = ["onedrive"]` を維持する
- Action の capability は既存 OneDrive と同じ（Shell / chmod / chown / elevation なし）
- Guide / Information の Backend 表示は `OneDrive` または `SharePoint: <site>` を表示できるようにする余地を残す
- 新規バックエンド種別を増やすと `backends` 設定の互換性が壊れるため、原則として追加しない

## 7. 認証・ドキュメント

- 認証スコープに `Sites.Read.All` を追加する
- `--onedrive-auth` の再実行が必要であることを README / トラブルシューティングに記載する
- `redirect_uri` は引き続き任意（device_flow では未使用）
- 認証方式 `auth_method = "device_flow"` は変更しない
- 権限不足（403）時は「SharePoint サイト一覧には Sites.Read.All が必要。`tmado --onedrive-auth` を再実行」と明示する
- 個人用 Microsoft アカウントなど SPO が利用できない場合は OneDrive エントリのみ表示するフォールバックを検討する

## 8. テスト計画

### wiremock / 単体テスト

- `/sites?search=*` のページング、personal site 除外、サイトキー重複時の連番付与
- `/sites/{id}/drives` のページング、documentLibrary フィルタ、ライブラリキー生成
- 仮想ルート `/`、`/sites/<key>`、`/sites/<key>/<library>` の `list_directory` / `get_metadata`
- 各 API が `/drives/{drive-id}/root...` を使うこと
- `od://OneDrive/...` とレガシー `od://<path>` の解決
- `scope_id_for_path` がドライブごとに異なること
- 異なるドライブ間の copy/move が明示エラーになること
- 403/404 とページング失敗時のエラーメッセージ
- パスに空白・日本語・`#` を含む場合の URL エンコード

### 実環境スモークテスト

実テナントのトークンで以下を確認する。

1. `od://` で OneDrive for Business と複数 SPO サイトが表示される
2. サイト選択で複数ドキュメントライブラリが表示される
3. ライブラリ内の一覧・preview・作成・削除・copy/move（同一ドライブ）が動作する
4. `Sites.Read.All` 未付与の旧トークンで分かりやすい権限エラーになる
5. 再認証後に複数サイトが表示される

## 9. 実装順序

1. `StorageBackend::scope_id_for_path` と `OneDriveBackend` のパス解決・仮想ディレクトリ基盤
2. Graph のページングヘルパー、サイト discovery、ライブラリ discovery
3. `od://` 仮想ルート、サイト一覧、ライブラリ一覧、drive 内 URL の `/drives/{id}` 対応
4. 既存操作（read / write / delete / mkdir / same-drive copy/move）の drive 対応
5. OAuth スコープ追加、README / GEMINI / AGENTS 更新
6. wiremock テスト、実テナントスモーク、cross-drive 対応可否の判断

## 10. 未決事項

実装前に決める候補:

- ルート一覧のサイト名を `displayName` ベースのキーにするか、URL の site path slug を優先するか
- OneDrive for Business を `/me/drive` 固定とするか、`/me/drives` の複数 business drive も列挙するか
- ルート `/` からの重複探索・検索を許可するか、ドライブ内に限定するか
- 異なるドライブ間の copy/move を初期対応するか、明示エラーで後回しにするか
- 大量のサイトがあるテナント向けに、設定によるサイト絞り込みや検索 UI を用意するか
- 既存 `od://` パスの互換エイリアスをどの範囲で維持するか
