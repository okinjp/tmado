# アクションのパス値・プレースホルダー 設計

状態: v0.1.4 で実装済み。ただし他タブを宛先とする `{destination.uri}` / `{destination.path}` の解決は、単一ワークスペース固定の v0.1.4 では実質的に使用できず、複数タブ有効化後に利用可能になる（[`tabs-design.md`](tabs-design.md)）。

## 目的

- ファイル選択を表す値を単なる `String` のパスではなく、backend instance と backend 内パスを持つ `StorageLocation` として扱う。
- これを転送・Backend Operation Action へ渡し、実際の操作は解決済みの backend handle に対して行う。
- URI は表示・設定・外部へ渡すためのシリアライズ形式であり、URI 文字列だけを受け取って認証情報や backend instance を推測しない。

## Placeholder の役割を分ける

- **Backend Operation / 転送**: placeholder は `StorageLocation` に束縛し、backend handle を保持したままコア層へ渡す。例えば source と destination をそれぞれ選択済みの場所から解決する。ドライバー別のパス形式をシェル文字列として結合しない。
- **Shell Action**: 既存の単一実行コンテキストを維持する。ローカルシェルで実行するなら Local のパス、SSH リモートシェルならその SSH backend のリモートパスだけを直接使用可能とする。OneDrive / rclone や別 SSH 接続先のパスは、そのシェルの通常ファイルパスではないため、実行可能なパスであるかのように自動展開しない。
- 任意のコマンドへ backend address を引数として渡す場合は `source.uri` / `destination.uri` の明示的 opaque value placeholder を提供する。ただし受け取るプログラム側に URI と backend 解決を理解する責任があり、tmado が直接パスへ変換したり、そのまま操作可能と保証したりしない。backend 内パスのみの `source.path` / `destination.path` は同じ backend instance・同じ実行コンテキストである場合に限り許可する。

## 構文・型・クォート規則

候補 placeholder は backend / role / representation を名前空間化した構文（例: `{source.uri}`, `{source.path}`, `{destination.uri}`, `{destination.path}`）とし、現行の `{0}` 等は後方互換として維持する。`path` は backend-native path であっても backend ID なしでは一意でないため、単独値を異なる backend 間の転送入力として受理しない。SSH A と SSH B は同じ `ssh://` scheme でも接続先 authority と backend instance が異なり、OneDrive の仮想 path も tenant / account context を必要とする。canonical URI に credentials / access token を含めず、設定済み接続との照合が曖昧ならエラーにする。

特に SSH の `user@host:port` は OpenSSH config、identity、jump host 等の全接続文脈を表せず、異なる設定が同一 URI になることもある。URI は可読な外部表現であって、別セッションで元の backend を復元できる永続 ID ではない。URI に任意バイト列を載せられない backend path は損失変換せず明示エラーとし、空白・改行・引用符・区切り文字は形式ごとにエンコードする。複数選択時は legacy と同様に bulk / 個別の意味を維持し、source が複数のとき URI ごとに独立した引数として渡す。destination が未選択・複数候補のときは推測せず選択を求める。

placeholder の型は `LegacyIndex`, `SourceUri`, `SourcePath`, `DestinationUri`, `DestinationPath` のように parse 時点で区別する。legacy `{0}` 等は既存の `ActionRunner` 挙動を維持し、新 placeholder は command string 内の一つの shell word として必ず安全に quote する。ユーザーが placeholder の周囲に引用符を付けた場合の二重 quote も定義し、Local shell と SSH remote shell の双方で同じ引数境界になるテストを設ける。可能ならコマンド全体の shell string 展開を避けて argv 配列へ移行するが、既存設定互換を壊す大規模変更になる場合は別段階とする。

## 現在の実装

- Shell Action の `{source.uri}` / `{source.path}` / `{destination.uri}` / `{destination.path}` を実装している。destination は他タブがちょうど一つのときその現在ディレクトリを解決し、`.path` は実行元 backend instance でのみ有効、値は常に単独 shell word としてクォートする。v0.1.4 の単一ワークスペースでは他タブが存在しないため、複数タブ有効化後に本格的に使用可能となる。
- `{0}` / `{}` / `{1:ラベル}` などの既存 placeholder は後方互換として維持している。
- `StorageLocation` と各 `StorageBackend` の scope / URI を基に、Action 実行時の選択パスを backend handle 付きで扱う。

## 関連ドキュメント

- [`backend-action-abstraction-design.md`](backend-action-abstraction-design.md): Backend Operation / Shell Action の共通抽象化
- [`backend-transfer-design.md`](backend-transfer-design.md): バックエンド間転送と URI 宛先
- [`tabs-design.md`](tabs-design.md): 将来のタブ機能と `tab://` 仮想ストレージ参照
