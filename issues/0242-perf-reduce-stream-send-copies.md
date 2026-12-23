# 送信バッファのチャンクキュー化と所有権 API で送信経路のコピーを削減する

- Created: 2026-12-23
- Completed: {YYYY-MM-DD}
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
