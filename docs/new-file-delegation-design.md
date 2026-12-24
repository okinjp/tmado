# 新規ファイル作成の Terminal / Shell Action 委譲設計

## 1. 決定

組み込みの「空の新規ファイル作成」Backend Operation は追加しない。

理由:

- 既存 `StorageBackend::write_file()` は Local/SSH/rclone/OneDrive で既存ファイルを上書き・切り捨てる挙動を持ち、排他作成・競合・sudo・仮想ディレクトリ制約を全バックエンドで揃えると複雑になる
- 新規ファイル作成は単なる空ファイル作成だけでなく、名前・権限・上書き可否・確認・sudo などのポリシーがユーザー/環境ごとに異なる
- tmado は既に Terminal と Shell Action を持っており、ユーザー操作またはユーザー定義コマンドに委譲する方が安全で拡張性が高い

そのため以下は実装しない。

- `BackendOperationKind::CreateFile` / `"create_file"` / `"new_file"`
- `StorageBackend::create_file()` と `BackendCapabilities::create_file`
- 既定 Action `New File`
- `TaskKind::FileOperation` の CreateFile 分岐

## 2. 委譲先

### 2.1 Terminal（推奨: 対話的な作成）

カレントディレクトリ (`.`) の Edit を既定シェル Terminal 起動へ変更する設計（[`current-directory-shell-design.md`](current-directory-shell-design.md)）により、ユーザーは Terminal 上で直接ファイルを作成する。

例:

```bash
touch newfile.txt
# 既存ファイルを切り捨てたくない場合は noclobber を使う
( set -C; : > newfile.txt )
```

- シェル側のクォート・パス補完・エイラーメッセージをそのまま利用できる
- 任意のオプション（`touch -d`、`install`、`printf` など）をユーザーが選べる
- Terminal 終了後に既存の `poll_terminal_tasks` が一覧を Refresh する
- 注意: Terminal の作業ディレクトリは Local/SSH の現在ディレクトリ。OneDrive / SharePoint / rclone の仮想パスではローカルシェルの cwd にできない

### 2.2 ユーザー定義 Shell Action

ユーザーが `[[extra_actions]]` で作成コマンドを定義する。既定 Action には追加しない。

設定例（Local / SSH 向け）:

```toml
[[extra_actions]]
name = "New empty file"
command = "touch -- {1:file name}"
confirm = false
bulk = false
backends = ["local", "ssh"]
```

この例はサンプル設定ではコメントアウトして提供する（`tmado.toml.sample` / `src/core/config_template.toml`）。

- ActionForm に `file name` 入力欄が表示される
- コマンドは現在ディレクトリで実行される（既存 Shell Action の cwd 規約）
- `interactive = true` にすれば PTY 上で対話実行できる
- `[[actions]]` で一覧を置き換えた場合もユーザーが自由に定義できる

既存ファイルを保護したい場合はコマンド側で排他にする。

```toml
command = "sh -c 'set -C; : > \"$1\"' sh '{1:file name}'"
```

## 3. 挙動の違い

| 観点 | Terminal (`.`) | ユーザー定義 Shell Action |
|---|---|---|
| コマンド選択・引数 | ユーザーがその場で入力 | 設定ファイルに固定 |
| シェルクォート | シェルに直接入力 | `{1:...}` の置換結果をユーザーがテンプレートでクォートする責任 |
| 確認 | シェル操作に依存 | `confirm = true` で確認可能 |
| 上書き保護 | コマンド次第 | コマンド次第（`touch` は mtime 更新、`: >` は切り捨て） |
| タスク管理 | Terminal タスク。終了後に一覧 Refresh | Action/Terminal タスク。成功/失敗/出力末尾を Tasks で確認 |
| Local / SSH | 対応 | 対応 |
| OneDrive / SharePoint / rclone | **非対応**（仮想パスのためローカルシェル不可） | **非対応**（`capabilities.shell = false`） |

## 4. 懸念点の深掘り

### 4.1 クラウドバックエンドでは空ファイルを作れない

- OneDrive/SharePoint/rclone は Shell Action の対象外（`capabilities.shell = false`）であり、`.` の Terminal 起動もローカル/SSH の cwd を前提とする
- **OneDrive の新規ファイル作成は、別バックエンドで作成したファイルをコピーする操作で代替する**方針とする。例えば Local で空ファイルを作成し、それを OneDrive / SharePoint へコピーする
- ただし現行 tmado は同一プロセス内のバックエンド間コピー（Local → OneDrive 等）を未実装のため、現時点では OS のファイルマネージャーや OneDrive Web、将来のクロスバックエンド転送に依存する。tmado 内で完結させる必要がある場合は、別途クロスバックエンドコピー設計が必要
- この制約は README に明記し、組み込み操作がないことを誤認させない

### 4.2 Shell Action のプレースホルダは自動でシェルクォートされる

- `ActionRunner::format_command()` は `{0}` / `{}` のパスと `{1:...}` のフォーム入力を POSIX シェルクォートして展開する
- テンプレート側で `"{1}"` や `'{1}'` のように引用符で囲むと検証エラーになる。コマンド置換・パラメータ展開・ヒアドキュメント内のプレースホルダも拒否する
- `bulk = true` は複数パスを1コマンドへ渡すモードで、`{0}` / `{}` は単独引数としてのみ使用できる。1ファイルずつ実行する場合は `bulk = false` にして `{0}.webp` のような単語連結を使う
- サンプル設定の `touch` 例は `command = "touch -- {1:file name}"` のように引用符なしで記述する

### 4.3 `touch` と上書き保護

- `touch` は既存ファイルを切り捨てないが mtime を更新する。`: > file` や `printf '' > file` は既存内容を消す
- `set -C`（noclobber）や `test ! -e` をコマンドに含めるか、`interactive = true` でユーザーが確認する運用にする
- アプリ側で上書き防止や確認を保証しないことをドキュメントに明記する

### 4.4 `.` シェルが使えない条件

- `show_current = false` では `.` が一覧に表示されないため、`. ` を選んで Terminal を開けない
- この場合はユーザー定義 Shell Action（任意の選択項目から実行可能）を使うか、ActionMenu の Tools に常設の `Open Shell Here` を追加する必要がある（[`current-directory-shell-design.md`](current-directory-shell-design.md) の懸念参照）
- SSH では `[storage.ssh].shell_command` またはリモート `$SHELL` が使われるが、リモート側シェルの起動失敗・権限はタスク失敗として表示される

### 4.5 Task と Refresh のタイミング

- Shell Action は `needs_pty = commands.len() == 1` のため、1コマンドでも Terminal タスクとして実行される。タスク終了まで一覧に新規ファイルが現れない場合がある
- Terminal から作成したファイルも、シェル終了時（`poll_terminal_tasks`）または手動 Refresh で一覧に反映される
- 成功通知を独自に出すと二重通知になるため、既存の Task 完了通知・失敗詳細の経路に任せる

## 5. テスト・文書更新

- 組み込み `CreateFile` を追加しないため、バックエンド操作テストは追加しない
- `.` シェル起動・ユーザー定義 Shell Action の既存テストを維持し、必要なら `touch` を使った E2E スモークを追加
- `README.md` / `tmado.toml.sample` / `src/core/config_template.toml` に、既定の新規ファイル Action はなく、Terminal または `[[extra_actions]]` で定義する旨と注意点（クラウド非対応、クォート責任、上書き注意）を追記する
