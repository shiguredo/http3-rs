# send_request_inner が既存ストリームを上書きして blocked_by_ricnt のエントリを孤児化し得る

- Created: 2026-12-06
- Completed: {YYYY-MM-DD}
- Branch: feature/fix-http3-request-stream-overwrite
- Polished: {YYYY-MM-DD}

## 目的

`Connection::send_request_inner` が `self.streams.insert(stream_id, stream)` で
既存ストリームを確認せず上書きするのを防ぎ、QPACK のブロック中エントリと
ストリーム状態の不整合を防ぐ。

## 現状

- `Connection::handle_bidirectional_stream` は受信データのストリームを
  `self.streams.entry(stream_id).or_insert_with(...)` で作成する。
- `Connection::send_request_inner` は `next_stream_id` を消費して `RequestStream` を
  作り、`self.streams.insert(stream_id, stream)` で無条件に挿入する。
- クライアントがまだ送信していない client-initiated bidi stream にピアがデータを
  送った場合、先に `streams` が作られ、`send_request` の insert で上書きされる。
  上書き前のストリームが `blocked_by_ricnt` に登録されていると、そのエントリが
  孤児化し、解除不能になる。
- 通常の QUIC ではピアが未作成のストリームにデータを送ることはないが、統合層が
  ストリーム作成順序を保証しない場合に到達し得る。

## 設計方針

- `send_request_inner` で `self.streams.contains_key(&stream_id)` を確認する。
- 既存ストリームがある場合は上書きせず、
  `Error::ConnectionError(ErrorCode::StreamCreationError)` を返す。ピアが未作成の
  client-initiated bidi stream にデータを送るのは QUIC のストリーム作成規則に
  反するため、接続エラーとして扱う。
- `next_stream_id` と QPACK encoder の `track_section` の順序は現行を維持し、
  既存ストリームを検出した場合は `track_section` より前に拒否する。
- テストでは `stream_id` 4 のストリームを `streams` に用意し、`blocked_by_ricnt` に
  `(1, 4)` を登録した状態で `send_request` を呼ぶ。上書きされず、
  `ConnectionError(StreamCreationError)` が返り、既存ストリームとブロック中エントリが
  残ることを確認する。

## 完了条件

- 既存ストリームがある `send_request` が既存ストリームを上書きしない。
- 既存の `blocked_by_ricnt` エントリが孤児化しない。
- `ConnectionError(StreamCreationError)` を返すテストが追加される。
- `cargo test --workspace --exclude interop_h3 --exclude interop_wt`、
  `cargo fmt --all -- --check`、
  `cargo clippy --workspace --all-targets -- -D warnings` が通る。

## 関連ファイル

- `src/connection/mod.rs`: `send_request_inner`、`handle_bidirectional_stream`、
  `blocked_by_ricnt`
- `src/stream/request.rs`: `RequestStream`

## 一次資料

- `refs/quic/rfc9000.txt` Section 2.1: ストリーム ID と開始方向
- `refs/h3/rfc9114.txt` Section 6.1: ストリーム作成エラー

## 関連

- 0237: QPACK のブロック解除で検出したストリームエラーにストリーム ID を付けて返す。
