# 送信バッファのチャンクキュー化でコピーを削減する

- Created: 2026-12-23
- Completed: {YYYY-MM-DD}
- Branch: feature/refactor-reduce-stream-send-copies
- Polished: {YYYY-MM-DD}

## 目的

Bytes 化の採用可否を決める前に、Bytes 化の検討で得られた知見のうち Bytes 型に依存しない部分を先に develop へ取り込む。送信経路のチャンクキュー化と所有権 API により、公開 API のバイト列型を Vec のまま維持してコピーと確保を減らす。

## 現状

- `SendBuffer` は `Vec<u8>` と消費済みオフセットで送信データを保持している。
- `Connection::take_stream_data` は `get_stream_data` が返す借用スライスを `to_vec()` でコピーし、`consume_stream_data` で消費する。1 回の呼び出しで送信バッファ全体をコピーする。
- `RequestStream::send_body` は `&[u8]` を `DataPayload` にコピーし、`encode_frame` がフレーム全体をもう一度コピーする。
- `send_body` には所有権を受け取る API がない。
- Bytes 版の計測では、チャンクキューと所有権 API により `take_stream_data` が 726 ns -> 150 ns、`send_body_bytes` が 2.66〜2.80 µs -> 218 ns まで短縮した。このうち Bytes 型固有の共有所有権に依存しない部分を Vec で取り込む。

## 設計方針

- `SendBuffer` を `VecDeque<Vec<u8>>` のチャンクキューにする。`peek` は先頭チャンクのスライスを返し、`take` は先頭チャンクを所有権ごと返す。`consume` は先頭チャンクから消費する。
- `RequestStream` に `take_send_data` を追加し、`Connection::take_stream_data` はコピーせずに先頭チャンクを返す。`get_stream_data` は従来どおり借用で先頭チャンクを返す。
- `send_body` はフレームヘッダーとペイロードを別チャンクに積み、`encode_frame` による全体コピーを避ける。4 KiB 以下のペイロードはヘッダーと結合して 1 チャンクにする。
- `RequestStream::send_body_vec(Vec<u8>)` と `Connection::send_body_vec`、`ClientConnection` / `ServerConnection` のラッパーを追加し、ペイロードの所有権を受け取ってコピーせずに積む。`send_body(&[u8])` は互換用として残す。
- `send_encoded_headers` もフレームヘッダーとエンコード済みヘッダーを別チャンクに積む。
- s2n-quic アダプタがチャンク単位で送信するようになった場合、途中失敗で `SendStream` を drop して暗黙の FIN が飛ばないよう、`H3_INTERNAL_ERROR` の RESET_STREAM で閉じる。

## 完了条件

- `take_stream_data` が送信バッファのコピーを行わず、先頭チャンクを所有権ごと返す。
- `send_body_vec(Vec<u8>)` がペイロードをコピーせずに送信バッファへ積む。
- `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --exclude interop_h3 --exclude interop_wt` が成功する。
- criterion とカウントアロケータで、`take_stream_data` と `send_body_vec` の時間・確保回数・確保バイト数が改善している。
- `interop_h3` / `interop_wt` の既存のリンク問題を除き、アダプタのテストが成功する。
