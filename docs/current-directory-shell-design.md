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
- 既に同じ `current_dir` の Terminal が開いている場合は既存の `terminals.contains_key`（`TerminalKey { backend_instance_id, path }`）による再アタッチを維持する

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

## 4. 懸念点の深掘り

### 4.1 `$SHELL` / リモートシェルの解決とフォールバック

- Local の `$SHELL` は環境依存。空文字・未設定時は `/bin/bash` にフォールバックする。`/bin/zsh -l` のように引数付きの値が入っている場合、現在の `TerminalSession::new` は単一の実行ファイルパスとして扱うため起動に失敗する。実行ファイルパスとして扱う方針を維持し、失敗時は TaskFailure に詳細を出して通知する（引数分割は行わない）
- `$SHELL` が存在しないパスを指す場合も同様に失敗を通知する。存在チェックで別シェルへ暗黙フォールバックするかは環境差が大きいため、未設定時のみ `/bin/bash` とする
- SSH は `[storage.ssh].shell_command` があればそれを優先し、なければリモート `$SHELL` を使う既存 `remote_shell_command` の挙動を維持する。リモートシェル起動失敗・権限エラーは既存の Task 失敗詳細に出す
- シェル起動時の cwd: Local は `current_dir`、SSH は既存の `cd -- '<remote cwd>'` ラップを使う。SSH のローカル PTY cwd にはリモートパスを設定しない

### 4.2 仮想バックエンドでは `.` シェルを許可しない

- OneDrive / SharePoint / rclone の `current_dir` は仮想パスであり、ローカルシェルの cwd にはできない
- `.` の Edit/シェル起動は **Local と SSH のみ**許可し、それ以外のバックエンドでは ActionMenu の Edit と `e` / ダブルクリックを無効化または「Shell is not available on <backend>」と通知する
- これは新規ファイル作成を Terminal / Shell Action に委譲する場合の制約（クラウドでは空ファイルを作れない）にも直結する。[`new-file-delegation-design.md`](new-file-delegation-design.md) と整合させる

### 4.3 `show_current = false` の導線

- `.` が非表示の設定では `.` を選択できず、Explorer の `e` / Preview のダブルクリックからシェルへ入れない
- 代替として ActionMenu の Tools に常設の `Open Shell Here` を追加するか、ユーザー定義 Shell Action を使う運用にする。`Open Shell Here` を追加する場合、選択中エントリに依存せず `current_dir` で Local/SSH シェルを起動し、実装を `open_current_dir_shell()` に集約する

### 4.4 画像プレビューガードとの関係

- 通常ファイルの Edit は画像表示中にブロックする既存仕様を維持する
- `.` のシェル起動は画像編集ではないため、`is_image_preview_active()` のガードより先に「`path == current_dir` なら Shell」を判定して許可する
- ただし Preview 上で選択中パスが `.` でない場合は従来どおり画像ガードが効く。`open_editor_target` の `is_current` 判定と `preview_target_is_shell_openable` を共通化し、入口間で判定がずれないようにする

### 4.5 Terminal のパスキーと再アタッチ

- `terminals` は `TerminalKey { backend_instance_id, path }` をキーにしている。現在ディレクトリのシェルは現在の backend instance の `current_dir` をキーにし、同じディレクトリで再度シェルを開くと既存セッションへ再アタッチされる
- ファイル編集のターゲットはファイルパスなので衝突しないが、ユーザー定義 Action の PTY ターゲット（`__action_...`）や他のタスクと同一ディレクトリを共有した場合の扱いをテストする
- シェル終了後は既存の `poll_terminal_tasks` が Refresh するため、Terminal で作成したファイルは終了後に一覧へ反映される。デタッチ後はバックグラウンド継続し、再度 `.` の Edit で再アタッチできる

### 4.6 セキュリティ

- `$SHELL` / `[storage.ssh].shell_command` はユーザー自身の設定・環境由来のコマンドとして既存方針どおり扱い、追加のサニタイズは行わない
- パスや cwd はシェル文字列に連結せず、既存の `ssh::remote_shell_command` の `cd -- '<quoted path>'` 経路を使う
- ユーザー定義 Shell Action で新規ファイルを作る場合は、`{1:...}` がシェルクォートされない既存仕様に注意する（[`new-file-delegation-design.md`](new-file-delegation-design.md) 参照）
