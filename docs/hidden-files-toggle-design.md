# 隠しファイル表示トグル設計

状態: 実装済み（Explorer の `.` キーで隠しファイル表示を切り替える）。

## 目的

- Explorer のファイル一覧で、`.` で始まる隠しファイルの表示を実行中に切り替えられるようにする。
- 設定ファイルの `show_hidden` は起動時の初期値として維持し、実行時の切り替えで設定ファイルを書き換えない。
- 切り替え時はバックエンドへ再問い合わせせず、取得済みの一覧から即座に再構築する。
- 選択状態・プレビュー・フィルタとの一貫性を保つ。

## キー操作と対象範囲

- キー: `.`（ピリオド）を固定ショートカットとして追加する。
  - dotfile の連想で分かりやすく、既存の Explorer ショートカットと衝突しない。
  - `Ctrl+H` は端末上で Backspace と衝突するため採用しない。
- 対象: `ViewMode::Explorer` かつ `Focus::Explorer` の通常入力時のみ。
  - 入力欄・モーダル・Preview フォーカス中は対象外。
  - Go to Path の補完は従来どおり `.` 入力時のみ隠し候補を含める。
  - Search / Duplicates / Tasks の結果一覧には影響しない。
- `[input] refresh_alt_key` の予約キーに `.` を追加し、`refresh_alt_key = "."` は既存ショートカットと衝突するものとして F5 にフォールバックする。

## 実行時状態と設定

- `App` に `show_hidden: bool` を追加し、`App::new_with_auth` で `Config.show_hidden` から初期化する。
  - `image_scale_mode` / `image_background` と同じく、設定は起動時初期値、実行時の表示状態は `App` が保持する。
- `prepare_directory_entries` は `App.show_hidden` を参照する。
- 切り替えはセッション内の一時状態であり、設定ファイルへ書き戻さない。
- ディレクトリ移動・Refresh・バックエンド切替・他ビューからの復帰後も App の状態を維持する。
- 現行の単一ワークスペース固定では App 全体で共有する。将来タブを有効化する場合はタブごとの保持が必要かを別途検討する。

## 切り替え処理

`App::toggle_hidden_files` は次の順で処理する。

1. `show_hidden` を反転する。
2. 現在の選択パスと旧インデックスを記録する。
3. `prepare_directory_entries` で `directory_entries`（バックエンドから取得済みの生一覧）から `entries` を再構築する。
   - 追加の `list_directory` / `list_directory_cancellable` 呼び出しは行わない。
4. 選択を復元する。
   - 同じパスが新しい一覧にあればその位置を維持する。
   - 選択していた隠しファイルが消えた場合は旧インデックスを新一覧長へクランプした近傍を選ぶ。
   - 一覧が空なら `None` にする。
5. `explorer_revision` を進め、Explorer の行キャッシュを無効化する。
6. 選択パスが変わった場合だけ `update_preview` を実行する。同じパスなら不要なプレビュー再読込をしない。
7. マーク状態（`selected_paths` / `duplicate_marks`）は変更しない。
8. `Hidden files: shown` / `Hidden files: hidden` の Info 通知を出す。

名前フィルタは `prepare_directory_entries` 内で隠しファイル判定と同時に適用する。フィルタ中に切り替えた場合も両条件を組み合わせて再構築し、フィルタ解除時は現在の `show_hidden` を反映する。

バックエンドが返す一覧に隠しファイルが含まれない場合は、設定で `show_hidden = true` にしている場合と同様に表示できない。クライアント側の表示フィルタのみを切り替える。

## UI 表示

- Explorer のタイトルに隠しファイル表示中の状態を ` Files [Hidden] ` と表示する。
  - 読み込み中は ` Files [Hidden] [Loading...] ` / ` Files [Hidden] [Refreshing...] ` のように併記する。
- Guide の `Files: Explorer` セクションに `. : Toggle hidden files (currently shown/hidden)` を表示する。
- ステータスバーの常設ヒントは狭い画面を圧迫するため追加しない。

## ドキュメント・設定サンプル

- `README.md`: Explorer のキー操作に `.` を追加し、`show_hidden` が起動時の初期値であり実行時に切り替え可能なことを記載する。
- `tmado.toml.sample` / `src/core/config_template.toml`: `show_hidden` のコメントを初期値である旨に更新する。
- `GEMINI.md`: 実行時状態と再構築処理の実装メモを追加する。

## テスト

- 既定で隠しファイルが非表示、`.` キーで表示・再非表示になること。
- 切り替えがバックエンド再取得を行わないこと（取得後にディレクトリを削除してもキャッシュから切り替えられることで確認）。
- 選択中パスが残る場合の選択維持、選択中が隠れた場合の近傍選択とプレビュー更新。
- 名前フィルタ併用時と、表示可能なエントリが 0 件になる場合の選択解除。
- `Config.show_hidden` の初期値尊重と、切り替えが設定値を書き換えないこと。
- Explorer の `.` キー入力、Files タイトルの `[Hidden]`、Guide の現在状態表示。
- `refresh_alt_key = "."` が F5 にフォールバックすること。
