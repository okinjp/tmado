# カレントディレクトリ (.) のシェル起動設計

## 1. 現状調査

- `open_editor_target()` には `is_current` の場合に既定シェルを起動する分岐が既に存在する
  - Local: `$SHELL`（未設定時 `/bin/bash`）
  - SSH: `[storage.ssh].shell_command` またはリモート `$SHELL`
- しかし、以下の入口で `.` が編集対象としてブロックされており、シェル起動分岐に到達しない
  - Explorer の ActionMenu: `edit_enabled` が `!is_dir` を要求するため、`.` の Edit が「Directory cannot be edited」で無効
  - Preview のダブルクリック: `preview_target_is_regular_editable()` が `.` / `..` を明示的に拒否
  - `open_in_editor()` / `open_in_editor_for_path()` の画像ガード: 画像プレビュー状態だと Edit 全体をブロック
- 一方、Explorer で `.` を選択して `e` を押す経路は `is_current` 判定が成立すれば `open_editor_target()` のシェル分岐に入るが、ActionMenu や Preview のダブルクリック経路と挙動が不統一

## 2. 設計方針

### 2.1 `.` の Edit は「シェルを開く」として扱う

- 選択中エントリが現在ディレクトリ自身（`path == current_dir` かつ `.` エントリ）の場合、Edit 操作は編集モードではなく **既定シェルで Terminal を開く** ものとする
- 対象入口を統一する:
  - Explorer の `e`
  - ActionMenu の Edit（ラベルを `Shell` または `Edit (Shell)` に変更し、disabled reason をなくす）
  - Preview の `e`
  - Preview ペインのダブルクリック
- 既存の `open_editor_target()` の `is_current` シェル分岐を再利用し、Terminal タスクとして起動する
- 既に同じ `current_dir` の Terminal が開いている場合は既存の `terminals.contains_key` による再アタッチを維持する

### 2.2 ガードの変更

- `preview_target_is_regular_editable()` は `..` と通常ディレクトリを拒否したまま、`.`（`path == current_dir`）だけを「シェル起動可能」として許可する専用判定に分ける
- `open_in_editor()` / `open_in_editor_for_path()` の画像プレビューガードは、通常ファイルの Edit に対しては維持するが、`.` のシェル起動は画像表示状態でも許可する（画像の編集ではないため）
- `..` や他のディレクトリは引き続き編集不可とする。必要なら別途「任意ディレクトリでシェルを開く」操作を追加する

### 2.3 シェルと作業ディレクトリ

- Local: `$SHELL` を `CommandBuilder` の実行ファイルとして起動。未設定・空文字なら `/bin/bash` にフォールバック。cwd は現在ディレクトリ
- SSH: 既存の `remote_shell_command()` を使い、`[storage.ssh].shell_command` またはリモート `$SHELL` を現在のリモートディレクトリで起動
- タスク説明は `Shell: <dir>`（SSH では接続先を含む）とし、Terminal ペインで通常のターミナル操作（Esc Esc / Ctrl+] デタッチ等）ができるようにする

### 2.4 UI / 文書

- Guide の Files セクションに `.` で `e` / Edit がシェルを開くことを追記する
- ActionMenu の `.` に対する Edit の表示を `Shell` 系に変更する
- README のキー操作に `.` 選択時の `e` が既定シェルを開くことを追記する

## 3. テスト計画

- `.` を選択して `e` を押すと Terminal タスクが作成され、`$SHELL` / フォールバックが使われること
- ActionMenu の `.` における Edit が有効で、クリック/Enter で Terminal が起動すること
- Preview の `.` に対するダブルクリックと `e` で Terminal が起動すること
- `..` と通常ディレクトリでは従来どおり Edit が無効であること
- 画像プレビュー表示中でも `.` のシェル起動は可能であること
- SSH モードでリモートシェルコマンドとリモート cwd が使われること
- 同じ `.` で既に Terminal が開いている場合に新規作成せず再アタッチすること

## 4. 懸念点

- `$SHELL` はユーザー環境依存であり、空文字・存在しないパス・引数付き文字列の扱いを統一する必要がある。既存実装同様、実行ファイルパスとして扱い、失敗時は TaskFailure に詳細を出す
- `.` が `show_current = false` で一覧に表示されない設定では、マウス/キーで `.` を選択できないためシェルを開く導線がない。必要なら ActionMenu の Tools に常設の `Open Shell Here` を追加するか、`show_current` と独立したキーを設けるかを別途決める
- Preview のダブルクリックは「ファイル編集」と「シェル起動」で意味が変わるため、タイトル/Guide の表示で誤認を防ぐ
- Terminal 起動直後は接続・シェル起動完了までペインが空になる既存課題がある（`docs/loading-indicators-design.md` の Terminal 起動プレースホルダ未実装）。今回の設計では起動処理自体は既存経路を使う
- `.` で起動したシェルと、同じディレクトリを対象にした別タスクの Terminal がパスキーで衝突しないか、`terminals` のキー設計を確認する必要がある
- セキュリティ上、`$SHELL` / `[storage.ssh].shell_command` はユーザー設定由来のコマンドとして既存方針どおり扱い、シェル文字列の追加クォートは行わない（既存の `remote_shell_command` の仕様に合わせる）
