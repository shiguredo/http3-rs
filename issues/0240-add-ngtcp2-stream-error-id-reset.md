# tokio-ngtcp2 が StreamErrorWithId を受けたとき対象ストリームを RESET_STREAM する

- Created: 2026-12-06
- Completed: 2026-12-07
- Branch: feature/add-ngtcp2-stream-error-id-reset
- Polished: 2026-12-07
- Deps-Closed: 0237

## 目的

`tokio-ngtcp2` の `pump` が `drain_events` から `StreamErrorWithId` を受けたとき、
`stream_id` を使って対象ストリームだけを RESET_STREAM し、
`shiguredo_http3::Connection::stream_reset` で後始末する。接続と他のストリームは
継続する。

## 現状

- 0237 で `Error::StreamErrorWithId { stream_id, error_code }` が追加され、
  `tokio-ngtcp2::Error::is_stream_error` は新しい variant も true を返す。
  `pump` のコメントも、ID 付きエラーとして保持する説明に更新済み。
- `crates/tokio-ngtcp2/src/h3.rs` の `pump` は `drain_events` の Err を
  `record_error` で保持するだけで、`quic.reset_stream` も
  `Connection::stream_reset` も呼ばない。
- `H3State` は `conn` と `events` を持ち、`pump` は `QuicConnectionRef` を受け取る。
  `Connection::stream_reset` は `stream_id`、エラーコード、`final_size` を受け取る。
- `H3State::handle_quic_event` は `StreamData` をすべて `feed_stream` に渡し、
  `StreamReset` をすべて `Connection::stream_reset` に渡す。破棄済みストリーム ID を
  記録する仕組みはない。
- `record_error` はストリームエラーを `stream_errors` に保持し、呼び出し元が
  `take_stream_error` で取り出す。リセット後もこの通知は維持する。

## 設計方針

- `stream_error_reset_target(error: &crate::Error) -> Option<(u64, u64)>` を追加する。
  `Error::Http3(shiguredo_http3::Error::StreamErrorWithId { stream_id, error_code })` の
  ときだけ `(stream_id, error_code.code())` を返し、`StreamError` (ID なし) と
  接続エラーは `None` を返す。
- `pump` の `drain_events` Err で、`stream_error_reset_target` が `Some` を返したら
  次を行う。
  - `quic.reset_stream(stream_id as StreamId, error_code)` で QUIC の対象ストリームを
    リセットする。QUIC 層ですでに閉じている場合はエラーになるため、戻り値は無視する
    (警告ログを出してもよい)。
  - `quic.stop_sending(stream_id as StreamId, error_code)` で受信方向の読み取りも
    中断する (RFC 9114 Section 4.1.1)。
  - `self.reset_target_stream(stream_id, error_code)?` で H3 層の状態を破棄する。
    `final_size` は要求 / 応答ストリームでは未使用のため 0 を渡す。
  - `self.write_pending(quic)?` で、`Connection::stream_reset` が H3 の送信バッファに
    積んだ QPACK Stream Cancellation を QUIC に書き出す。
  - `quic.flush().await?` で RESET_STREAM を送信する。`pump` の既存 flush は
    `drain_events` より前なので、リセット後の flush を追加する。
  - `self.record_error(e)?` でストリームエラーを保持し、呼び出し元への通知を維持する。
  - `self.conn.drain_events()` を `Ok` または接続エラーになるまでループする。
    返る `StreamErrorWithId` ごとに `quic.reset_stream` → `reset_target_stream` →
    `quic.flush` → `record_error` を繰り返し、`Ok(events)` のたびに
    `H3State.events` へ push する。同じストリームのエラーは
    `retry_blocked_streams` のエントリ除去と `reset_target_stream` により再返却されない。
    `StreamErrorWithId` 以外のエラーは `record_error(e)?` で処理してループを終了する。
- `H3State::reset_target_stream` は `Connection::stream_reset` を呼び、成功後に
  `discarded_streams` に `stream_id` を追加する。
- `H3State` に `discarded_streams: HashSet<u64>` を追加し、`handle_quic_event` の
  `StreamData` と `StreamReset` で破棄済み ID を無視する。これにより、QUIC の
  `reset_stream` が送信方向だけを閉じた後も受信データでストリームが再作成されず、
  `Event::StreamReset` が重複しない。
- 破棄済み ID の `StreamData` を無視する場合も、
  `quic.extend_max_stream_offset(stream_id, data.len() as u64)` を呼んで接続レベルの
  フロー制御クレジットを戻す。戻さないと、破棄ストリームの受信データで接続全体の
  ウィンドウが枯渇し、他のストリームが継続できなくなる。
- `Connection::stream_reset` が積む `Event::StreamReset` は、他のローカル破棄と同様に
  `H3State.events` へ drain してアプリへ流す。後続の Data / Fin は
  `discarded_streams` で無視する。
- 破棄時点で `H3State.events` に既に積まれていた HTTP メッセージイベントも、
  アプリへ流さないよう除去する。
- `pump` の `drain_events` が `Ok(events)` を返したとき、破棄済みストリームの
  `HeadersBegin` / `Header` / `HeadersEnd` / `Data` / `StreamEnd` は
  `H3State.events` へ push しない。`Event::StreamReset` と WebTransport イベントは残す。
- `server.rs` / `webtransport.rs` の応答送信で `StreamNotFound` / `StreamClosed` が
  返った場合は、破棄済みストリームへの応答として警告ログのみを出し、接続を閉じない。
- `self.conn.stream_reset` が接続エラーを返した場合だけ `pump` から返す。
  `quic.reset_stream` の失敗は接続エラーにしない。
- `handle_quic_event` の `feed_stream` が `StreamError` を返した場合も、
  `quic.reset_stream` / `quic.stop_sending` と `reset_target_stream` で破棄し、
  受信したチャンクのフロー制御クレジットを戻し、`record_error` で
  ストリームエラーを通知する。QPACK Stream Cancellation は後段の
  `write_pending` / `flush` で送信する。
- `pump` の「対象ストリームを特定できる」コメントを、対象ストリームをリセットして
  接続を維持する説明に更新する。
- テストは次の点で行う。
  - `stream_error_reset_target` の単体テスト。`StreamErrorWithId` は
    `(stream_id, error_code.code())`、`StreamError` と `ConnectionError` は `None` を
    返すことを確認する。
  - `H3State::reset_target_stream` を追加し、`Connection::stream_reset` を呼ぶ。
    テストでは `H3State::new_client` の `conn` に静的 QPACK の有効なレスポンス
    HEADERS を `feed_stream` で与えて stream 4 を作り、`reset_target_stream(4, ...)` 後に
    `conn.drain_events()` が `Event::StreamReset` を含むこと、`discarded_streams` に
    4 が入ることを確認する。`feed_stream` が積むヘッダーイベントは先に drain してから
    リセットする。`H3State::poll_event` は `self.events` だけを返すため、テストでは
    `conn.drain_events` を使う。実接続の QUIC `reset_stream` は `pump` の 1 行として
    残るため、この単体テストでは QUIC 側の送信を検証しない。QUIC 側の実接続テストが
    既存のテスト基盤で可能なら追加する。
  - 破棄済みストリームの HTTP メッセージイベントを落とし、`StreamReset` と
    WebTransport イベントを残す `should_drop_discarded_http_event` の単体テスト。
  - `H3State.events` に積まれた HTTP メッセージイベントが `reset_target_stream`
    後に除去されることの単体テスト。
  - `Error::is_closed_stream_error` が `StreamNotFound` / `StreamClosed` で true に
    なることの単体テスト。
- テストのために private API を公開しない。`H3State` のテストは `h3.rs` の
  `#[cfg(test)]` に置く。

## 完了条件

- `pump` が `StreamErrorWithId` を受けたとき、対象ストリームに RESET_STREAM を送り、
  `Connection::stream_reset` で後始末する。
- RESET_STREAM の送信後に flush し、`drain_events` を再度呼んで残りのイベントと
  ストリームエラーを処理する。再 drain で別の `StreamErrorWithId` が返る場合も、
  同じ reset / flush / record の手順を `Ok` または接続エラーまで繰り返す。
- `Connection::stream_reset` が積む QPACK Stream Cancellation を `write_pending` で
  QUIC に書き出してから flush する。
- `handle_quic_event` の `feed_stream` ストリームエラー経路も、対象ストリームを
  破棄し、フロー制御クレジットを戻して `record_error` で通知する。
- `RESET_STREAM` に加えて `STOP_SENDING` を送り、受信方向の読み取りも中断する。
- `discarded_streams` により、破棄済みストリームの後続 Data / Fin と重複する
  `StreamReset` を無視する。破棄済み Data のフロー制御クレジットは
  `extend_max_stream_offset` で戻す。`Event::StreamReset` はアプリへ 1 度だけ流す。
- 破棄済みストリームの既発行 HTTP メッセージイベントはアプリへ流さない。
- 応答送信時の `StreamNotFound` / `StreamClosed` は接続エラーにしない。
- リセット後も `record_error` によりストリームエラーが保持され、接続と他のストリームは
  継続する。
- `stream_error_reset_target`、`reset_target_stream`、`discarded_streams` のテストが
  追加される。
- `cargo test --workspace --exclude interop_h3 --exclude interop_wt`、
  `cargo fmt --all -- --check`、
  `cargo clippy --workspace --all-targets -- -D warnings` が通る。

## 関連ファイル

- `crates/tokio-ngtcp2/src/h3.rs`: `pump`、`record_error`、`take_stream_error`、
  `stream_error_reset_target`、`reset_target_stream`、`handle_quic_event`、
  `discarded_streams`
- `crates/tokio-ngtcp2/src/lib.rs`: `Error::is_stream_error`（0237 で対応済み）、
  `Error::is_closed_stream_error`
- `crates/tokio-ngtcp2/src/client.rs` / `server.rs` / `webtransport.rs`:
  `pump` / `take_stream_error` / 応答送信の呼び出し元

## 一次資料

- `refs/h3/rfc9114.txt` Section 8: ストリームエラーは RESET_STREAM で通知する
- `refs/h3/rfc9114.txt` Section 4.1.1: ストリームの両方向の中断
- `refs/h3/rfc9204.txt` Section 2.2.2.2: Abandonment of a Stream (Stream Cancellation)
- `refs/quic/rfc9000.txt` Section 19.4 / 19.5: RESET_STREAM / STOP_SENDING

## 関連

- 0237: QPACK のブロック解除で検出したストリームエラーにストリーム ID を付けて返す
- 0192: `tokio-s2n-quic` の `drain_events` が `StreamError` を返した場合の
  RESET_STREAM 送出方針

## 解決方法

- `QuicConnectionRef::stop_sending` を追加し、`RESET_STREAM` と `STOP_SENDING` の
  両方を送れるようにした。
- `H3State::stream_error_reset_target` を追加し、`StreamErrorWithId` から
  `(stream_id, error_code)` を取り出すようにした。
- `pump` の `drain_events` Err で `StreamErrorWithId` を受けたら、
  `quic.reset_stream` / `quic.stop_sending` → `reset_target_stream` →
  `write_pending` → `flush` → `record_error` の順に処理し、`Ok` または接続エラーまで
  drain を繰り返す。`reset_target_stream` は `Connection::stream_reset` を呼び、
  `discarded_streams` に ID を記録する。
- `handle_quic_event` の `feed_stream` が `StreamError` を返した場合も、
  `reset_stream` / `stop_sending` の失敗を警告ログに留め、フロー制御クレジットを
  戻してから `reset_target_stream` と `record_error(StreamErrorWithId)` を行う。
- `handle_quic_event` の `StreamData` / `StreamReset` で `discarded_streams` を無視する。
  破棄済み Data でも `extend_max_stream_offset` を呼び、接続レベルのフロー制御
  クレジットを戻す。
- `pump` の `drain_events` が `Ok` のとき、破棄済みストリームの `HeadersBegin` /
  `Header` / `HeadersEnd` / `Data` / `StreamEnd` を `H3State.events` へ push しない。
  既に `H3State.events` に積まれていた分も `reset_target_stream` で除去する。
  `Event::StreamReset` と WebTransport イベントは残す。
- `Error::is_closed_stream_error` を追加し、応答送信時の `StreamNotFound` /
  `StreamClosed` を警告ログのみで継続するようにした。`server.rs` /
  `webtransport.rs` の応答送信経路に適用した。
- 単体テストを追加した。
  - `stream_error_reset_target` の 3 分岐。
  - `reset_target_stream` 後の `Event::StreamReset` 1 回通知と `discarded_streams`
    への記録。
  - 破棄済みストリームの 5 種類の HTTP メッセージイベントを落とし、
    `StreamReset` / WebTransport を残す判定。
  - `H3State.events` に積まれた HTTP メッセージイベントの除去。
  - `StreamNotFound` / `StreamClosed` の非致命判定。
- `pump` の実接続経路（QUIC の RESET_STREAM / STOP_SENDING 送出）は、既存の
  `tokio-ngtcp2` 単体テスト基盤に実接続のセットアップが無いため未検証である。
  H3 層の状態遷移とエラー分類は上記の単体テストで確認し、QUIC 側の送信は
  コードレビューで確認した。
- `CHANGES.md` は `CODEBASE.md` の指示により更新していない。
