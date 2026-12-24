# 送信バッファのチャンクキュー化と所有権 API で送信経路のコピーを削減する

- Created: 2026-12-23
- Completed: 2026-12-24
- Branch: feature/change-reduce-stream-send-copies
- Polished: 2026-12-23

## 目的

Bytes 化の採用可否を決める前に、Bytes 化の検討で得られた知見のうち Bytes 型に依存しない部分を先に develop へ取り込む。送信バッファをチャンクキューにし、所有権で受け渡す API を用意することで、公開 API のバイト列型を Vec のまま維持してコピーと確保を減らす。

送信バッファの返却単位が「残り全データ」から「先頭チャンク」に変わるため、後方互換のない挙動変更として扱う。Bytes 化の検討 (issue 0241) とは独立に develop へ入れられる変更とし、0241 を採用する場合はこの変更を土台に rebase する。

## 現状

- `SendBuffer` は `Vec<u8>` と消費済みオフセットで送信データを保持している。
- `Connection::take_stream_data` は `get_stream_data` が返す借用スライスを `to_vec()` でコピーし、`consume_stream_data` で消費する。`get_stream_data` / `take_stream_data` は 1 回の呼び出しで残り全データを返す。
- `Connection::get_stream_data` / `take_stream_data` は制御ストリーム、QPACK エンコーダー / デコーダーストリーム、リクエストストリームの 4 経路を扱う。`get_stream_data` は借用スライスを返し、`take_stream_data` はどの経路でも所有権を返さず `to_vec()` でコピーする。
- `RequestStream::send_body` は `&[u8]` を `DataPayload` にコピーし、`encode_frame` がフレーム全体をもう一度コピーする。`send_encoded_headers` も同じ。
- `send_body` には所有権を受け取る API がない。
- s2n-quic アダプタは `get_stream_data` のチャンクを 1 つの `Vec<u8>` に連結してから 1 回送信する。リクエスト / レスポンスボディは `send_body` にスライスで渡している。ngtcp2 アダプタの `H3State::write_pending` は `take_stream_data` のチャンクをそのまま `write_stream` に渡す。
- Bytes 化の検討 (issue 0241) の計測では、`take_stream_data` が 726 ns -> 150 ns、スライス送信 (`send_body` + `take_stream_data`) が 2.66〜2.80 µs -> 1.56 µs、新 API の所有権送信 (`send_body_bytes` + `take_stream_data`) が 218 ns だった。このうち Bytes 型の共有所有権に依存しない部分を Vec で取り込む。

## 設計方針

- `SendBuffer` を `VecDeque<Vec<u8>>` のチャンクキューにする。`peek` は先頭チャンクの未消費スライスを返し、`take` は先頭チャンクを所有権ごと返し、`consume` は先頭チャンクから消費する。`push_vec(Vec<u8>)` を追加し、所有権で受け取ったチャンクをコピーせず積む。
- `take` は先頭チャンクの消費済みオフセットが 0 ならコピーしない。`consume_stream_data` にチャンク長未満の値を渡し、部分消費が残っている場合だけ、残りを `Vec` に詰めるコピーが 1 回発生する。この契約を doc とテストに書く。
- `RequestStream` に `take_send_data`、`ControlStreamSend` に `take_data` を追加し、`Connection::take_stream_data` はコピーせずに所有権で返す。`EncoderStream` / `DecoderStream` にも `take_data` を追加し、保留中の全データを所有権ごと返す。
- `Connection::get_stream_data` の返却単位は、リクエスト / 制御ストリームでは先頭チャンク、QPACK エンコーダー / デコーダーストリームでは保留中の全データになる。リクエスト / 制御ストリームの呼び出し側は `consume_stream_data` で消費しながら FIN / None まで繰り返す必要がある。この挙動変更を doc と README に明記する。
- `send_body(&[u8])` と `send_encoded_headers(&[u8])` はフレームヘッダーとペイロードを別チャンクに積み、`encode_frame` による全体コピーを避ける。4 KiB 以下はフレームヘッダーとペイロードを 1 チャンクにまとめ、チャンク数と確保を減らす。4 KiB を超えるペイロードはヘッダーと別チャンクにする。
- `RequestStream::send_body_vec(Vec<u8>)`、`Connection::send_body_vec(Vec<u8>)`、`ClientConnection` / `ServerConnection` のラッパーを追加し、ペイロードをコピーせずに積む。`send_body_vec` はペイロードのコピーを避けるため、4 KiB 以下でもフレームヘッダーと別チャンクにする。`send_body` は互換用として残す。
- s2n-quic アダプタのリクエスト / レスポンス送信は `take_stream_data` のチャンクを 1 つずつ `send` に渡す。途中で送信に失敗した場合は `SendStream` を drop して暗黙の FIN が飛ぶのを避け、`H3_INTERNAL_ERROR` の RESET_STREAM で閉じる。
- s2n-quic アダプタと ngtcp2 アダプタは、所有権を持つボディを `send_body_vec` で渡すよう変更する。s2n-quic の WebTransport CONNECT ストリーム送信で単発の `get_stream_data` を使っている箇所もループに変更する。
- 既存の `get_stream_data` / `take_stream_data` 呼び出しのうち、1 回で全データが返る前提のものはループまたは全チャンク取得ヘルパーに変更する。`tests/helpers` に `take_all_stream_data` を追加する。
- 送信バッファの計測用に criterion のベンチ (`stream_take`, `stream_send`) を追加し、同じベンチマーク ID で変更前後を比較する。`stream_send` は `send_body` + `take_stream_data` と `send_body_vec` + `take_stream_data` の両方を計測する。確保回数・確保バイト数はカウントアロケータで計測する。

## 完了条件

- `SendBuffer` がチャンクキューになり、`take_stream_data` が `to_vec` をやめて所有権で返す。部分消費後の `take` のコピー契約が doc とテストで確認できる。
- 部分消費が残っていない場合に、リクエスト / 制御 / QPACK エンコーダー / QPACK デコーダーの 4 経路すべてで `take_stream_data` がコピーせずに返す。
- `send_body_vec(Vec<u8>)` がペイロードをコピーせずに積み、s2n-quic アダプタと ngtcp2 アダプタが使う。
- `send_body` / `send_encoded_headers` が `encode_frame` の全体コピーを避け、4 KiB 以下の結合規則がテストで確認できる。
- `get_stream_data` / `take_stream_data` のチャンク返却への変更に合わせて、既存テスト・helpers・examples・README・doc を更新する。
- s2n-quic アダプタがチャンクを順に送信し、途中失敗時に `H3_INTERNAL_ERROR` の RESET_STREAM で閉じることをテストで確認する。
- criterion の `stream_take` / `stream_send` で変更前後を計測する。`take_stream_data` は同じ ID の変更前後、`send_body_vec` は `send_body` (スライス) との比較で改善し、悪化した経路がないこと。確保回数・確保バイト数も減っていること。結果を解決方法に記載する。
- `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --exclude interop_h3 --exclude interop_wt` が成功する。
- `interop_h3` / `interop_wt` の既存のリンク問題を除き、アダプタのテストが成功する。

## 解決方法

- `SendBuffer` を `VecDeque<Vec<u8>>` のチャンクキューに変更し、`push_vec`・`take` を追加した。`take` は先頭チャンクの消費済みオフセットが 0 ならコピーせず所有権で返し、部分消費が残っている場合だけ残りを `Vec` に詰めるコピーが 1 回発生する。`consume` は先頭チャンクを超える長さも後続チャンクへ消費する。境界と部分消費の単体テスト、チャンク境界をモデル化した PBT を追加した。
- `RequestStream::take_send_data`、`ControlStreamSend::take_data`、`EncoderStream::take_data`、`DecoderStream::take_data` を追加し、`Connection::take_stream_data` は 4 経路すべてでコピーせず所有権で返すようにした。`get_stream_data` の返却単位はリクエスト / 制御ストリームでは先頭チャンク、QPACK エンコーダー / デコーダーストリームでは保留中の全データとなり、`README.md` と rustdoc に明記した。
- `RequestStream::send_body` と `send_encoded_headers` は、4 KiB 以下のペイロードをフレームヘッダーと 1 チャンクにまとめ、4 KiB を超える場合はヘッダーとペイロードを別チャンクに積むようにして `encode_frame` による全体コピーを避けた。`send_body_vec(Vec<u8>)` を `RequestStream`、`Connection`、`ClientConnection`、`ServerConnection` に追加し、ペイロードをコピーせずに積めるようにした。4 KiB 以下でもヘッダーと別チャンクにし、空のボディでは DATA フレームを積まない。
- s2n-quic アダプタは共通ヘルパー `send_stream_chunks` で送信バッファのチャンクを 1 つずつ送信し、H3 クライアントのリクエスト、H3 サーバーのレスポンス、WebTransport の CONNECT リクエスト、受理応答、拒否応答をチャンク送信に統一した。送信または FIN 確定の失敗時と、`.await` 中のキャンセル時は `SendStreamGuard` が `H3_INTERNAL_ERROR` の RESET_STREAM を送り、`discard_stream` で H3 層の未送信データを破棄する。ピアの STOP_SENDING 直後は s2n-quic の transport が STOP_SENDING のエラーコードで RESET_STREAM を送るため、アダプタ自身のリセットは効かないが、キャンセル時や transport が自動リセットしない送信失敗では有効になる。ヘルパー直接呼び出しとキャンセル経路の実 QUIC 単体テストで、ピアが `H3_INTERNAL_ERROR` を受け取ることと破棄処理が呼ばれることを確認した。
- ngtcp2 アダプタは `send_body_vec` を使い、ボディの所有権をそのまま渡すようにした。`init_h3_streams` は制御ストリームなどに複数チャンクが積まれていても全チャンクを連結して返すよう `take_all_stream_data` で取り出すようにし、GOAWAY を積んだ場合のテストを追加した。
- 既存テスト・examples・doc・README をチャンク返却に合わせて更新し、`tests/helpers/stream_data.rs` に `take_all_stream_data` を追加した。`get_stream_data` + `consume_stream_data` の 2 段階 API と `take_stream_data` の両方について、DATA フレームのペイロードが送信ボディと一致する PBT を追加した。
- criterion の `stream_take` / `stream_send` ベンチを追加し、カウントアロケータで確保回数と確保バイト数を計測した。いずれも 16 KiB ボディのリクエストを FIN 交付まで取得する操作を 1 回として計測しており、issue 0241 の単発 `take_stream_data` 呼び出しの数値とは計測単位が異なる。変更前は develop (5615ba6) で計測した。
  - `stream_take/take_stream_data`: 985 ns〜1.31 µs、確保 1 回 / 16406 バイト → 411.93〜463.33 ns (中央値 439.50 ns)、確保 0 回 / 0 バイト
  - `stream_send/send_body` (16 KiB を `send_body` して全チャンク取得): 1.26〜1.42 µs、確保 4 回 / 65585 バイト → 1.05〜1.13 µs (中央値 1.0963 µs)、確保 2 回 / 16389 バイト
  - `stream_send/send_body_vec` (16 KiB を `send_body_vec` して全チャンク取得): 470.01〜502.41 ns (中央値 487.53 ns)、確保 1 回 / 5 バイト
- E2E テストに、`H3Client` が 16 KiB のリクエストボディを送信して `H3Server` が受け取ること、同じ接続で 2 件目のリクエストを送れること、`H3Request::send_response` が 4 KiB を超えるレスポンスを送ることを追加した。STOP_SENDING を受けたレスポンス送信がエラーを返すことも確認した。
- `review-diff-code` を 3 周実行し、致命的・重大の指摘が 0 件になった。指摘に合わせて、`init_h3_streams` の全チャンク取得、送信失敗・キャンセル時の RESET_STREAM と破棄処理、PBT のチャンク境界モデル、テストの `.expect` 日本語化、`README.md` と doc の表現統一を行った。
- `CHANGES.md` は `CODEBASE.md` の指示により更新していない。
- 検証コマンド: `cargo fmt --all -- --check`、`cargo clippy --workspace --exclude interop_h3 --exclude interop_wt --all-targets -- -D warnings`、`cargo test --workspace --exclude interop_h3 --exclude interop_wt` が成功。`cargo check -p interop_h3 --tests` と `cargo check -p interop_wt --tests` も成功した。
