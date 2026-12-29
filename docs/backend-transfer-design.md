# ストレージバックエンド間転送 設計

状態: v0.1.4 で URI（`ssh://` / `od://` / `rc://`）宛ての Copy / Move、共通転送コーディネーター、衝突画面、Local / SSH / rclone / OneDrive（SharePoint ライブラリを含む）への転送を実装済み。`tab://` 宛ての転送と複数タブを前提とする操作は将来のタブ実装で有効化する（[`tabs-design.md`](tabs-design.md)）。

## 目的

- 異なる `StorageBackend` 間（異なる SSH 接続先同士を含む）で、ファイル・ディレクトリを bounded memory でコピーし、コピー完了後に安全に移動できるようにする。
- Local / SSH / rclone / OneDrive の固有処理を TUI に持ち込まず、既存の `StorageBackend` 抽象化を維持する。
- 通常パス宛ての従来操作と、URI 宛ての安全な転送経路を明確に分ける。

## UI / 操作モデル

- 専用の `Copy to Tab` / `Move to Tab` アクションは設けない。既存の Copy / Move Backend Operation Action の宛先欄で `ssh://` / `od://` / `rc://`（将来実装のタブ有効化後は `tab://` も）を入力・補完する。
- 宛先入力は Go to Path と同じ候補操作で補完する。`tab://` 候補の仕様は [`tabs-design.md`](tabs-design.md) を参照。
- 転送先は操作開始時に正規化したバックエンド参照とディレクトリまたはファイルパスで固定し、実行中の画面移動で変化させない。
- 従来の同一バックエンドにおける「宛先が既存ディレクトリなら元の名前を追加、単一項目なら新しいファイル名も指定可」という意味は維持する。複数項目の場合は既存ディレクトリを要求する。
- 操作は既存の `TaskManager` に登録し、進捗・キャンセル・失敗詳細を共通表示する。
- 宛先が URI の Copy / Move は、同一 backend かどうかによらず共通転送コーディネーターへ送る。通常パス宛ての Copy / Move は従来のバックエンド操作（`copy_entry` / `move_entry`）と `overwrite` / `recursive` / elevated PTY 経路を使う。シェル文字列を別ドライバーの操作へ変換しない。

経路は `既存 ActionForm → 宛先補完・実体解決 → FileOperation Task → URI 判定 → coordinator または通常パス backend 操作` に一本化する。通常 URI か `tab://` かを区別するのは実体解決までで、Task の進捗・履歴・失敗詳細・キャンセルは共通とする。

宛先の backend と path は Task 登録時に固定し、実行開始時の画面状態から取り直さない。通常パス Action は従来の `overwrite` / `recursive` / `elevation` を維持する。URI 宛ては `recursive` と排他作成能力を検証し、`elevation` は拒否する。Action の `overwrite = true` は URI 宛てで自動上書きに使わず、衝突時に確認画面で項目ごとの上書き・別名保存・スキップを明示選択させる。

## 転送コーディネーター

バックエンド間転送は TUI ではなく共通コア層の転送コーディネーター（`src/core/transfer.rs`）が担う。転送元・転送先はそれぞれ backend handle とバックエンド内パスで保持し、操作は両 handle、オプション、`OperationContext` を受け取る。

1. 転送元と転送先を検証する（同一項目への転送、ディレクトリ自身または子孫へのコピー、未対応能力、パス衝突など）。
2. ディレクトリを深さ優先で列挙し、symlink を辿らない。
3. ファイル内容をメモリ使用量が一定になるチャンク転送 API で読み書きする。全ファイルを `Vec<u8>` として保持しない。
4. 進捗とキャンセルを項目単位・データ転送単位で報告する。
5. Move の場合、必要なコピーがすべて成功した後にだけ転送元を削除する。

実装では `StorageBackend::read_transfer_range` / `list_transfer_directory` / `transfer_metadata` と、destination の `begin_transfer_write`（排他作成）/ `prepare_transfer_overwrite`（安全な上書き）/ `TransferSession` を使う。書き込み session は `finish` 成功時だけ確定し、失敗・キャンセル時は `abort` する。bounded chunk（256 KiB）で読み書きし、ファイル全体をメモリに保持しない。

異なる SSH 接続先同士も対象に含める。境界防御モデルでは踏み台経由だけが許可され、サーバー間の直接通信を許可できない場合もあるため、両 endpoint への通信はそれぞれ設定済みの SSH 経路を使う。tmado クライアントが SSH A から bounded stream で読み、SSH B へ書く relay 方式とする。両接続を同時に使う間の認証 broker と pool の共有・寿命・deadlock 回避を検証している。

異なる backend instance は `BackendKind` だけでなく instance ID で区別する。同一 instance 内の操作だけ既存の backend-native operation に委譲する。instance ID は実行中の handle を区別するだけであり、異なる ID が異なる実体を意味するわけではない。SSH のエイリアス、同一ホストへの別ポート転送、複数の rclone remote などが同じファイルを指す場合もある。backend が同一性を証明できる場合は alias を含め自己・子孫コピーを拒否し、証明できない場合も衝突なしの排他的作成を必須とする。URI の文字列比較だけで同一性を保証しない。

## 整合性・失敗時の意味

- Move は異なるバックエンド間で原子的ではない。コピーがすべて成功する前に転送元を削除しない。
- コピー失敗・キャンセル・検証失敗では転送元を維持する。失敗した項目で排他作成途中の不完全ファイルは session の `abort` で削除し、それ以前に完了した項目・ディレクトリ、上書き途中のファイルは残す。タスク詳細に結果とエラーを示す。
- ディレクトリ内の一部ファイルが失敗した場合、Move 全体を失敗扱いとして転送元の削除を行わない。
- 上書きは暗黙に行わない。衝突は確認画面で項目ごとに明示選択し、既存項目を破壊する処理を開始前に行わない。上書き可能なのは、backend が pin / 検証できる通常ファイルに限る。
- ファイル内容とディレクトリ構造を転送する。所有者・POSIX mode・時刻・ACL 等のメタデータは、全バックエンドに共通の意味を定義できるまで保持を保証しない。
- symlink は辿らず、明示的な未対応エラーとして報告する。リンク先を通常ファイルとしてコピーする動作は行わない。
- 移動元の変更検知は `size` / `modified` の比較だけでは完全ではない。同値の置換、コピー後・削除前の競合、親ディレクトリの symlink 差し替えを扱うため、backend の安定 ID / version、条件付き削除またはハンドル固定を使える場合は利用する。安全な削除を保証できない backend では Move を無条件に有効化せず、その制約をユーザーに示す。
- 全コピー完了後の削除も途中失敗・キャンセルし得る。その場合は既に削除済みの元と残存する元・コピー先をタスク詳細に区別して表示する。Move 全体の原子性や元の完全な保持は保証しない。

## 排他作成・上書き・symlink の実装方針

| 対象 | 保証・限界 |
|---|---|
| Local のファイル作成 | 親ディレクトリを fd 基準で辿り、最終要素を `openat(..., O_CREAT|O_EXCL|O_NOFOLLOW)` で作成する。親シンボリックリンクは辿るが、上書き時は一覧時の親 dev/ino と開いたファイルの snapshot（dev/ino/size/ctime/mode/nlink）を再検証し、`O_NOFOLLOW` で開いて truncate する。親の置換と open の間の完全な原子性は OS 制約に従う |
| 通常パスの上書き操作 | `rename_entry` / `copy_entry` / `move_entry` は既存宛先を先に削除せず、退避または原子的置換を使って失敗時に旧宛先を残す |
| SSH/SFTP v3 のファイル作成 | `OPEN` の `CREAT|EXCL` で最終要素の重複を拒否する。排他作成の中止時は close と remove をそれぞれ最大1秒で試し、その後接続を kill する。上書きは lstat で通常ファイルを確認して `WRITE|TRUNC` で開く trusted-directory 制約付きで、中止時は部分内容を残す。親・最終要素の置換と open の間の原子的保護はない |
| ディレクトリ | 新規階層は各階層の原子的な mkdir を要求する。URI 宛てで既存通常ディレクトリと衝突する場合はマージし、配下の衝突を項目別に解決する |
| OneDrive / SharePoint | 新規ファイルは upload session の `conflictBehavior=fail`。上書きは既存アイテムの eTag を使った `If-Match` で session を作成し、eTag が取得できない場合は上書きを許可しない。転送は 4×320 KiB の upload chunk を送信し、`deferCommit` 後に全チャンクと転送元の最終確認が成功してから明示コミットする。中止時は upload URL を `DELETE` する（best-effort）。空ファイルは完了時に `conflictBehavior=fail` で作成し、既存空ファイル上書きは `If-Match` 付き PUT を使う。session 作成後の同時変更や最終コミット応答喪失に対する完全な原子性・no-clobber は Graph が保証しない |
| rclone | 宛先ディレクトリ内に一時ファイル `.tmado-part-<pid>-<seq>.tmp` を `rclone rcat` で書き、完了時に `rclone moveto` で最終名へ移動する。中止時は子プロセスを kill し一時ファイル削除を best-effort で試みる。rclone には原子的な no-clobber 保証がなく、同時変更時は既存ファイルを置換し得る。cleanup 失敗時は一時ファイルが残ることがある |
| 元の symlink | 転送走査で symlink を拒否し、リンク先を通常ファイルとしてコピーしない。リンク自体の再作成は行わない |
| 宛先の symlink | 衝突として表示し、上書きを許可しない。Local 上書きは `O_NOFOLLOW`、SSH は lstat で symlink を除外する（検査後の置換は trusted-directory 制約） |
| Move の元削除 | 全コピー成功後に size/modified/type を再確認し、コピー済み項目だけを子から非再帰削除する。Local はさらに device/inode identity を記録して削除直前に再確認し、変化時は削除せず部分失敗として報告する。skip した項目とその祖先は保持する。Local 以外の version / 条件付き削除は未実装 |

通常パス宛ての `rename_entry` / `copy_entry` / `move_entry` で上書きする場合、既存宛先を先に削除しない。Local は `rename(2)` の置換動作を使い、ディレクトリを置換できない場合はエラーを返して既存内容を保持する。rclone / OneDrive は既存宛先を同一親の一意な `.tmado-backup-...` 名へ退避してから操作し、成功時は退避を削除、失敗時は元の名へ戻す。復元・退避削除に失敗した場合はバックアップ名をエラーまたは警告ログに残す。rclone の退避・復元はリモート種別ごとの rename 保証に従う。

通常パス宛ての旧来の操作（特に elevated の `cp` / `mv` 等）は固定 POSIX コマンドを PTY で実行する経路を維持しており、上記 coordinator の symlink / 上書き保証を適用しない。URI 宛ての安全な上書き・排他作成は coordinator の保証対象とする。

## 再帰転送の衝突選択と symlink

既存 Copy / Move Action から開始し、衝突がある場合は専用の転送衝突モーダルで一覧・詳細・マーク・一括操作を提供する。各ファイルに **上書き / 別名保存 / スキップ** を指定でき、選択項目またはマーク済み / 全項目に同じ方針を適用できる。別名はインライン編集でき、一括別名は候補名を生成する。確定前に未指定・重複・宛先 backend 固有の無効名を検出し、既存ファイルを消さず修正を求める。両方が通常ディレクトリならマージし、配下の各衝突を選択対象にする。型の異なる衝突は安全な別名保存またはスキップに限定し、ディレクトリを自動削除しない。

宛先の symlink はリンク自体もリンク先も上書き・削除しない。既存の symlink を衝突として表示し、上書きは選べない。symlink ディレクトリは辿らず、別名保存、スキップ、またはキャンセルとする。転送中に宛先が変更された場合も安全側で停止し、事前一覧だけを根拠に上書きしない。最終要素だけでなく宛先配下の親ディレクトリも考慮する。

衝突走査と転送は既存 `FileOperation` Task の非同期経路を使う。衝突待ち状態は通知と Tasks に表示し、Tasks の Enter / ダブルクリックやステータスバーから選択画面に戻れるようにする。Task のキャンセルは選択待ちも中断し、選択確定時に source/destination backend handle と各決定を固定する。対象が走査後に変わった場合は再確認またはエラーとし、別名への書き込みは排他的作成を用いる。Move でスキップした項目とその祖先は元に残す。転送失敗・途中キャンセル時のコピー済み項目と未削除の元は Task Details で区別する。

Local の上書きは `O_NOFOLLOW` で開き、親 dev/ino とファイル snapshot を再検証してから truncate する。SFTP v3 には no-follow 指定がないため、lstat で通常ファイルを確認した上で trusted-directory 制約付きの上書きとし、親・最終要素の競合置換は防げないことを明示する。

OneDrive / rclone 宛ての上書き・別名保存は backend の制約に従う。rclone の `rcat` と `moveto` による新規作成・上書きには原子的な排他保証がない。OneDrive / SharePoint は `conflictBehavior=fail` と `If-Match` で衝突・競合を検出するが、session 作成後の同時変更や最終コミット応答喪失に対する完全な保護は保証されない。詳細は上表と「現在の実装と制限」を参照。

## 宛先補完とタスク結果への導線

- Copy / Move の宛先入力は既存 Go to Path の候補描画・キーボード / マウス操作・request ID・キャンセルの経路を共通化する。曖昧な文字列や未対応の URI をローカルの相対パスにフォールバックしない。
- 現在接続していない SSH / OneDrive / rclone の補完は UI を待たせず、接続・一覧取得を含む全体に有限の timeout を設ける。入力変更やキャンセルで古い要求を取り消し、遅れた結果を表示しない。バックグラウンド補完は認証プロンプトを開始しない。timeout / 認証要否は候補領域に明示し、手入力・再試行は可能とする。処理の打切りは子プロセス・SSH プールの後始末も含めて検証する。
- タスク詳細には、特に転送失敗時の source / destination、コピー済み・削除済み・未処理、残った部分ファイルを表示する。通知クリックや Tasks の選択から詳細・結果へ移動でき、現在の接続先によって黙って操作を拒否しない。
- 複数タブ有効化後のタブ復帰・`tab://` 候補・任意タブからの Tasks 導線は [`tabs-design.md`](tabs-design.md) を参照。

## 性能・運用上の懸念

- SSH A → SSH B の relay は tmado クライアントの回線・CPU・暗号化処理がボトルネックになり、両方のネットワーク経路を通る。bounded buffer でメモリを一定にしつつ、read と write を backpressure 付きで重ねる。直接サーバー間転送は後続最適化として扱う。
- OneDrive は upload session の 4×320 KiB chunk と `deferCommit` 後の明示コミットを使う。途中再開・自動リトライは未実装。rclone は子プロセスの終了状態・stderr・キャンセル時の kill を `ChildGuard` / `kill_on_drop` で扱う。SSH/SFTP は pool のロックや同時セッション数が転送性能に影響する。
- ディレクトリ転送は初期には順次処理し、並列数を別途設ける場合は backend connection pool とクラウド API 制限に従う。多ファイル並列化は Move の全体成功判定を複雑にする。
- 現在の coordinator は転送前に全エントリを列挙して保持するため、ファイル内容のバッファが一定でも、メモリと待ち時間は項目数に比例する。多数ファイルのツリーでは逐次走査・bounded queue、または Move 用のディスク上 manifest を含め別途検討する。
- Local の単一項目 Move は no-replace rename に成功すればファイル内容をコピーしないが、リンクを拒否するためディレクトリ配下の事前走査は残る。大規模ツリーではデータ量に比例するコピーは避けられても、項目数に比例する遅延とメモリ使用がある。
- 既定では全ファイル再ハッシュしない。転送後検証が必要な場合はサイズ・backend hash 等の利用可能性を評価し、追加 I/O・課金・遅延を可視化する。
- 転送中に転送元が変更される可能性がある。backend が snapshot/version を提供しない限り、整合性保証は各ファイルを読み込んだ時点の内容までとし、サイズ/modified の前後変化を検知した場合はエラーまたは警告にする。

### 大容量転送の基本方針

大容量ファイルをファイル全体サイズに比例したメモリ消費なしに転送できることを成立条件とする。全組合せに最適なスループット、レジューム、並列 multipart を保証することまでは含めない。未対応の組合せを暗黙に小容量バッファへフォールバックさせない。

| 組合せ | 基本方針 | 主な制約 |
|---|---|---|
| 同一 backend がネイティブ copy/move を保証 | 既存操作を優先し、可能な場合はサーバー側処理を利用 | 同一 `BackendKind` だけで判定せず、実体・接続・drive の境界と各 backend の意味を確認 |
| Local ↔ Local / SSH | bounded read/write と明示的な排他作成。SSH は持続的 SFTP handle の利用を優先 | SFTP の RTT、packet/window、接続 pool の競合。単純な chunk ごとの open/close は高遅延環境で遅い |
| SSH A ↔ SSH B | 各々の踏み台・認証設定を保った client relay | 帯域は両経路と client の処理能力の制約を受ける。片側の障害・キャンセルで他方も停止 |
| OneDrive が転送元 | Graph の download/range を bounded に受信 | range が無視された場合や期限切れ URL は安全に扱う。取得先と認証情報の取り扱いを検証 |
| OneDrive が転送先 | Graph upload session にデータを書き、`deferCommit` 後に明示コミット | upload は 4×320 KiB chunk。session 作成後の同時変更・最終応答喪失の原子性は Graph の保証外 |
| rclone が転送元または先 | 転送元は task 単位の持続 `rclone cat` 子プロセスで範囲読み取り。転送先は宛先内の一時ファイルへ `rclone rcat` し、完了時に `rclone moveto` | 中止時は子プロセスを kill し一時ファイル削除を best-effort。原子的 no-clobber 保証なし |

固定上限の chunk と bounded buffer で read/write を重ね、全体のメモリ上限を `同時転送数 × バッファ上限` として管理する。進捗通知はデータ chunk ごとに無制限送信せず、時間またはバイト数で間引く。後続の性能改善候補は SFTP の bounded な先行 read/write、最適な chunk、同一 backend 内のネイティブ操作、backend が保証する範囲の server-side copy であり、ネゴシエーション・リモートエージェントなしで実現可能なものに限る。

大容量転送の成功は EOF / 期待サイズ・書き込み確定・サービスの成功応答を最低条件とし、ダウンロード先が不完全な段階では Move の元を削除しない。通信失敗時の途中再開やバックグラウンド永続化は保証外とし、削除されなかった一時データ・部分ファイルと再実行上の衝突を明示する。

## スコープ外

- 2ペイン間のドラッグ＆ドロップ、専用の Copy to Tab / Move to Tab アクション、独立した転送先ブラウザー。
- バックエンド固有機能を跨ぐメタデータ完全保持、原子的 Move、失敗した一部転送の自動ロールバック。
- tmado を介さない server-to-server の直接転送、転送方式のネゴシエーション、リモートエージェントの配備。
- OneDrive upload session の途中再開・自動リトライ、rclone の原子的 no-clobber 保証。

## 設計上の決定

1. **転送先と衝突**: 現在ディレクトリを宛先とし、同一項目 / 子孫への転送を拒否する。衝突はファイル単位または一括で上書き・別名保存・スキップを選ぶ。宛先 symlink の上書きは許可しない。
2. **チャンク API**: bounded な読み取りと `begin_write` の書き込み session を使う。`finish` 成功時のみ確定し、それ以前の失敗・キャンセルでは `abort` する。
3. **Placeholder API**: role / representation を明示する型付き location と URI placeholder を分ける。legacy placeholder の挙動を維持し、新規 placeholder の quoting / double-quote 規則をテストで定義する（[`action-placeholders-design.md`](action-placeholders-design.md)）。
4. **SSH 接続の同時利用**: 異なる SSH backend instance を同時に保持する。auth prompt は既存 broker で直列化し、個別接続設定を保持する。
5. **検証・整合性**: 転送元変更は各ファイルの読み込み前後で検知を試みる。クラウド API retry / resume と転送後 hash 検証は backend 別の保証として明示し、自動再試行・全体再ハッシュを既定にしない。
6. **通常パスと安全性**: 通常パス宛ての従来操作（上書き設定・elevated PTY sudo）は維持する。URI 宛ては coordinator の排他作成・明示的衝突選択・上書き検証・中止 cleanup を適用し、elevation と暗黙上書きを拒否する。
7. **子プロセスと cleanup**: 外部コマンドは `kill_on_drop` / RAII guard とキャンセル時の kill + wait を持ち、SSH 転送 session はタスク終了時に持続 handle / 接続を閉じる。中止した排他ファイルは可能な範囲で削除し、接続も kill する。

## 検証方針

- Local の一時ディレクトリを使い、ファイル / 空ディレクトリ / ネストしたディレクトリ、衝突、キャンセル、部分失敗、Move 時にコピー失敗で元を消さないことを確認する。
- 再帰衝突は個別・一括の上書き / 別名 / スキップ、同名ディレクトリのマージ、異なる型や symlink の衝突、同じ別名の重複、確定後の宛先差し替えを検証する。Move ではスキップした元とその祖先を保持する。
- 選択待ちタスクを Tasks・ステータスバーから開き直す操作、SaveAs 再入力時の決定復元、ショートカット競合、キャンセルと遅延イベント、狭い画面やマウスによる選択を検証する。
- モックバックエンドで Local / SSH / OneDrive / rclone の異種・同種別 instance の組合せを検証し、特に SSH A → SSH B の転送、URI と backend instance の取り違え防止、bounded streaming を確認する。
- 大容量ファイルは backend 組合せごとに成功条件、ピークメモリ上限、エラー時の部分成果物、キャンセルと進捗通知の応答性を検証する。
- OneDrive / rclone / SSH は外部サービスや接続先を要求しないテストを追加し、利用可能な環境でのみ実機スモークテストを行う。

## 現在の実装と制限

### 転送コーディネーター

- 転送元は深さ優先で事前走査し、symlink を拒否する。ディレクトリはパス重複・自己 / 子孫コピーを検証し、エントリ数に比例するメモリを使用する。ファイルは 256 KiB ずつ `read_transfer_range` で読み、`TransferWriteSession` で書く。全体再ハッシュ・自動再試行・再開・メタデータ（owner / mode / mtime 等）保存は行わない。
- 転送先は Local / SSH / rclone / OneDrive（SharePoint ライブラリを含む）。Local は `openat` の `O_EXCL|O_NOFOLLOW` で排他作成し、親の symlink は辿るが上書き時に親 dev/ino とファイル snapshot を再検証する。SSH は SFTP v3 `OPEN EXCL` で排他作成し、上書きは lstat 通常ファイル確認 + `WRITE|TRUNC` の trusted-directory 制約付き。SFTP v3 は親・最終要素の置換を原子的に防げない。
- OneDrive / SharePoint は upload session の `conflictBehavior=fail` と `deferCommit`、上書きは eTag / `If-Match`、中止時は upload URL を `DELETE` する。Business / SharePoint のコミットは零長 POST（Content-Length: 0）、OneDrive Personal は `@microsoft.graph.sourceUrl` 付き metadata PUT を使う。eTag が取得できない既存アイテムは上書き対象にしない。空ファイルは完了時に `conflictBehavior=fail` で作成し、既存空ファイル上書きは `If-Match` 付き PUT を使う。
- rclone は宛先内の一時ファイル `.tmado-part-<pid>-<seq>.tmp` に `rcat` し、完了時に `moveto` する。abort は子プロセスを kill し一時ファイル削除を best-effort で試みる。転送元はタスク単位の持続 `rclone cat` 子プロセスで範囲読み取りする。
- SSH 転送はタスク単位の `SshTransferSession` が最大 16 個の持続 read handle と最大 2 本の idle writer 接続を所有する。接続が不要になった時点で close / kill し、connect / open / read / write 中のキャンセルは子プロセスグループを kill する。排他作成の `abort` は close と remove をそれぞれ最大 1 秒で試した後に接続を kill し、途中ファイルを削除する。上書き途中の `abort` は部分ファイルを残す。
- rclone の全子プロセスは `ChildGuard` + `kill_on_drop` とキャンセル時の kill + wait で終了する。SSH watcher、外部プレビュー、BulkAction の捕捉コマンドもキャンセル・ドロップ時に子プロセスを終了する。OneDrive のコピー監視はキャンセルで HTTP 待機と監視 sleep を中断する。
- Local 同士の単一項目 Move は Linux の `renameat2(RENAME_NOREPLACE)` と macOS の `renameatx_np(RENAME_EXCL)` を試し、`EXDEV` / 未対応等では通常転送へフォールバックする。Android (Termux) を含むその他の OS では原子的 no-replace 移動が未実装で、常に通常転送へフォールバックする（#42）。その他の組合せはストリームコピーし、全コピー成功後に size / modified / type を再確認してから、コピー済み項目だけを子から非再帰削除する。削除中の失敗・キャンセルでは移動元の一部が残る。
- Move で skip した項目とその祖先は元に残す。`TaskData::FileOperation { operation, completed, skipped, errors }` の `skipped` にスキップした移動元を記録し、完了メッセージと Task Details に件数・一覧を表示する。errors も skipped も空のときだけ単純成功表示とする。
- 失敗・キャンセル時は転送元を削除せず、排他作成途中の不完全ファイルは `abort` で削除する。それ以前に完了したファイル・ディレクトリ、上書き途中のファイルは残ることがある。
- 転送先が URI の Copy / Move は `execute_backend_operation` から共通 coordinator に入り、宛先 backend / path を Task 登録時に固定する。URI 宛ての elevated は拒否する。Action の `overwrite=true` は自動上書きに使わず、衝突は確認画面で明示選択する。

### 衝突選択・SaveAs・再入力

- 衝突モーダルは項目一覧・詳細に加え、選択 / マーク（`Space`）、個別（`o` / `k` / `s`）、一括（`O` / `K` / `S`）、マウスボタン操作を提供する。両方が通常ディレクトリならマージし、既存 symlink・型違い・出所不明の項目への上書きは許可しない。
- 上書きは backend が安全な上書き target を準備できた通常ファイルに限る（Local は snapshot / parent dev/ino 検証、SSH は trusted-directory 制約、rclone は通常ファイル、OneDrive は eTag 取得済み通常ファイル）。宛先 symlink は上書きできない。別名保存・排他作成は backend の排他書き込みを使う（rclone / OneDrive の限界は前述）。
- ファイル名検証は UI と core で共有する `validate_transfer_basename` を使う。Local / SSH / rclone は空・`.`・`..`・NUL・`/` を拒否し、それ以外のバイト（`\`・制御文字・非 UTF-8 を含む）は許可する。OneDrive は UTF-8 必須で制御文字・`\ / : * ? " < > |`・末尾空白 / ピリオドを拒否する。非 UTF-8 名の候補は lossy 表示で編集し、core が最終名を実際の規則で再検証する。
- core は SaveAs の名前・同じ親・存在・項目間の宛先重複を転送直前に再検証し、失敗時は全競合とメッセージを分解能プロンプトへ戻して前回の決定を復元させる。同一決定の再試行が失敗する場合は無限ループせずエラーにし、最大 32 回で打ち切る。
- 衝突待ちタスクは Tasks に `[CONFLICT]`、Task Details に Interaction 行を表示し、通知とステータスバーにも件数を表示する。Tasks の Enter / ダブルクリック、ステータスバー競合表示クリック、通知表示のクリック（ステータスバー左領域）からモーダルを開き直せる。SaveAs 再入力時は前回モーダルを開いていた場合に自動で再表示する。
- `Ctrl+C` は待機タスクをキャンセル、`t` は名前編集中以外でモーダルを閉じ、`Esc` は編集中なら編集取消、そうでなければモーダルを閉じる。`Ctrl+]` はグローバル復旧キーとしてモーダルを閉じる。将来のタブ有効化時はモーダルが `Alt` タブショートカットを消費し、タブバークリック後はモーダルを閉じる（[`tabs-design.md`](tabs-design.md)）。

### 残る制限

- OneDrive / rclone の転送先は best-effort の安全策であり、rclone は原子的 no-clobber 保証なし、OneDrive は session 作成後の同時変更や最終コミット応答喪失に対する完全な原子的保証なし。upload session の途中再開・自動リトライは未実装。rclone の一時ファイルは cleanup 失敗時にリモートへ残ることがある。
- 長時間転送は逐次処理で、事前に全エントリを列挙する。項目数に比例するメモリと待ち時間があり、途中再開・自動リトライ・転送後 hash 検証はない。
- SFTP v3 の上書き・排他作成・Move 元削除は trusted-directory 制約下にあり、親や最終要素の競合置換を原子的に防げない。Local 上書きも親 fd と開いたファイルの再検証後は OS のファイル操作に従う。
- 通常パス宛ての elevated 操作は従来の POSIX コマンドを PTY で実行するため、coordinator の symlink 保護・排他作成・キャンセル cleanup は適用されない。通常パスの型変換上書きも拒否される。
- ファイル名の別名保存は UTF-8 のインラインエディタで入力するため、元ファイル名が非 UTF-8 の場合は置換文字による候補になり、元のバイト列をそのまま保存できない。
