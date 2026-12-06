# QPACK のブロック解除でストリームエラーが起きたとき、ほかの解除可能なストリームを取り残す

- Created: 2026-12-06
- Completed: 2026-12-06
- Branch: feature/fix-qpack-blocked-stream-stranded
- Polished: 2026-12-06

## 目的

`Connection::retry_blocked_streams` が 1 本のストリームエラーで早期リターンしたとき、
同じ挿入で解除可能なほかのストリームを `blocked_by_ricnt` に残し、次の retry で
処理できるようにする。1 本の malformed なヘッダーブロックが、同じ挿入で解除できる
別のストリームを停止させない。

## 現状

- `Connection::retry_blocked_streams` は、解除可能な `(ricnt, stream_id)` を
  `blocked_by_ricnt` からすべて削除してから処理する。
- 各ストリームのデコードやヘッダー検証は `?` でエラーを返す。1 本目で
  `Error::StreamError` が返ると、まだ処理していない解除可能ストリームは
  `blocked_by_ricnt` に戻らない。
- 取り残されたストリームは `RequestStream::is_qpack_blocked` が true のまま残り、
  以後の `retry_blocked_streams` の対象から外れる。受信データは
  `RequestStream` の内部バッファに溜まり、解除されない。
- この挙動は、同じ挿入で解除できるストリームが複数あるときに、
  1 本の malformed なヘッダーブロックがほかのストリームの処理を止める。

## 設計方針

- 解除可能な `(ricnt, stream_id)` をまとめて削除するのをやめ、
  各エントリを処理する直前に `blocked_by_ricnt` から削除する。
- デコード結果が `DecodeOutput::Blocked` の場合は、新しい ricnt で
  `blocked_by_ricnt` に再登録する現行処理を維持する。
- デコード成功またはストリームエラーの場合は、そのエントリを再登録しない。
  ストリームエラーで早期リターンしても、まだ処理していないエントリは
  `blocked_by_ricnt` に残るため、次の `poll_event` / `drain_events` で処理される。
- `Error::ConnectionError` は従来どおり即座に返す。接続エラー時は
  残りのストリームを処理する意味がない。
- イベントの生成や公開 API の変更は行わない。ストリーム ID 付きの
  エラー報告は 0237 で扱う。

## 完了条件

- 同じ挿入で解除可能な 2 本のストリームを用意し、1 本目のヘッダー検証を
  malformed にして `Error::StreamError(ErrorCode::MessageError)` を発生させる。
  malformed にするストリームは `(ricnt, stream_id)` の昇順で最初に置く。
- 最初の `poll_event` または `drain_events` が
  `Err(Error::StreamError(ErrorCode::MessageError))` を返す。
- その直後、次の retry より前に、2 本目の `(ricnt, stream_id)` が
  `blocked_by_ricnt` に残り、1 本目のエントリは残っていないことを inline テストで確認する。
- 続けて `drain_events` を呼ぶと、戻り値に 2 本目の
  `Event::HeadersBegin` / `Event::Header` / `Event::HeadersEnd` が含まれる。
  `poll_event` を使う場合は `Event::HeadersEnd` が返るまで複数回呼ぶ。
- `stream_reset` と `Event::StreamReset` の検証は 0237 の完了条件に含める。
- `cargo test --workspace --exclude interop_h3 --exclude interop_wt`、
  `cargo fmt --all -- --check`、
  `cargo clippy --workspace --all-targets -- -D warnings` が通る。

## 関連ファイル

- `src/connection/mod.rs`: `retry_blocked_streams`、`blocked_by_ricnt`、inline テスト
- `src/stream/request.rs`: `RequestStream::is_qpack_blocked`、
  `take_qpack_blocked_header`、`qpack_blocked_buffer_len`

## 一次資料

- `refs/h3/rfc9204.txt` Section 2.2.1: Insert Count が Required Insert Count 以上になった
  時点でストリームがブロック解除される
- `refs/h3/rfc9204.txt` Section 2.1.2: Required Insert Count とブロック状態の定義
- `refs/h3/rfc9114.txt` Section 4.1.2: malformed な要求 / 応答は
  H3_MESSAGE_ERROR のストリームエラー

## 関連

- 0237: QPACK のブロック解除で検出したストリームエラーにストリーム ID を付けて返す。
  本 issue の per-entry removal を前提に、エラーを ID 付きで返す。

## 解決方法

`Connection::retry_blocked_streams` の解除可能エントリの削除を、ループ前の一括削除から
各エントリの処理直前の削除に変更した。これにより、あるストリームのストリームエラーで
早期リターンしても、未処理の解除可能エントリは `blocked_by_ricnt` に残り、次回の
`poll_event` / `drain_events` で処理される。

- `retry_blocked_streams` の doc に、エラー時の未処理エントリの扱い、
  エラーになったストリームのエントリを再登録しないこと、接続エラーは即座に返すことを追加した。
- `take_qpack_blocked_header` が None になる不変条件破れでは、`clear_qpack_blocked` で
  ブロック状態を解除してから残りの処理を続ける。
- `process_encoder_stream` / `handle_bidirectional_stream` / `poll_event` / `drain_events` の
  doc を、`poll_event` / `drain_events` 経由のブロック解除とストリームエラー後の継続に
  合わせて更新した。
- 回帰テスト `test_qpack_blocked_stream_error_keeps_other_unblockable_streams` を追加した。
  同じ挿入で解除可能な 2 本のストリームを用意し、`(ricnt, stream_id)` 昇順で先頭を
  malformed にして `poll_event` が `Error::StreamError(ErrorCode::MessageError)` を返した後、
  2 本目が `blocked_by_ricnt` に残り、次の `drain_events` で 2 本目のヘッダーイベント列が
  返ることを確認する。
- 検証は `cargo test --workspace --exclude interop_h3 --exclude interop_wt`、
  `cargo fmt --all -- --check`、
  `cargo clippy --workspace --all-targets -- -D warnings` で行った。
- `CODEBASE.md` の指示により `CHANGES.md` は更新していない。
