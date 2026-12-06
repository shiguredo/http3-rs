# ローカル破棄したストリームの Section Acknowledgment が deferred_section_acks に残る

- Created: 2026-12-06
- Completed: 2026-12-07
- Branch: なし
- Polished: {YYYY-MM-DD}

## 目的

`Connection::stream_reset` でローカル検出の破棄を行うとき、`deferred_section_acks` から
当該ストリーム ID を削除する。削除しないと、デコーダーストリーム初期化後に、
Stream Cancellation を送るストリームへ不要な Section Acknowledgment も送ってしまい、
ピアの状態によっては QPACK_DECODER_STREAM_ERROR の原因になる。

## 現状

- `Connection::emit_header_events` は、デコーダーストリーム未初期化時、
  Required Insert Count > 0 のヘッダーに対して `deferred_section_acks` に
  `stream_id` を積む。
- `Connection::init_h3_streams` はデコーダーストリーム初期化時に
  `deferred_section_acks` を flush し、Section Acknowledgment を送る。
- `Connection::stream_reset` は QPACK Stream Cancellation を送る、または
  `deferred_stream_cancellations` に積むが、`deferred_section_acks` から
  当該 `stream_id` を削除しない。
- そのため、ローカル検出の破棄で `stream_reset` を呼んだ後にデコーダーストリームを
  初期化すると、破棄済みストリームの Section Acknowledgment が送られる。

## 設計方針

- `Connection::stream_reset` で `deferred_section_acks.retain(|id| *id != stream_id)` を
  行う。
- `deferred_stream_cancellations` の扱いは現行のままとする。破棄時は
  Stream Cancellation を送る、または初期化時に flush する。
- ピアの RESET_STREAM 受信による `stream_reset` でも同じ削除を行う。セクションは
  キャンセルされるため、Section Acknowledgment は不要。
- テストでは `deferred_section_acks` に `stream_id` を積んだ状態で `stream_reset` を
  呼び、デコーダーストリーム初期化後の送信データに当該ストリームの
  Section Acknowledgment が含まれず、Stream Cancellation は含まれることを確認する。

## 完了条件

- `stream_reset` 後に `deferred_section_acks` に当該 `stream_id` が残らない。
- デコーダーストリーム初期化後の送信データに、破棄したストリームの
  Section Acknowledgment が含まれない。
- 既存の Section Acknowledgment / Stream Cancellation のテストが通る。
- `cargo test --workspace --exclude interop_h3 --exclude interop_wt`、
  `cargo fmt --all -- --check`、
  `cargo clippy --workspace --all-targets -- -D warnings` が通る。

## 関連ファイル

- `src/connection/mod.rs`: `stream_reset`、`deferred_section_acks`、
  `deferred_stream_cancellations`、`init_h3_streams`、`emit_header_events`
- `src/qpack/decoder_stream.rs`: Section Acknowledgment / Stream Cancellation のエンコード

## 一次資料

- `refs/h3/rfc9204.txt` Section 2.2.2.1: Section Acknowledgment
- `refs/h3/rfc9204.txt` Section 2.2.2.2: Stream Cancellation
- `refs/h3/rfc9204.txt` Section 4.4.1: 未送信・ack 済みストリームへの
  Section Acknowledgment は QPACK_DECODER_STREAM_ERROR

## 関連

- 0237: QPACK のブロック解除で検出したストリームエラーにストリーム ID を付けて返す。
  ローカル破棄で `stream_reset` を使う契約。

## 解決方法

本 issue は対応不要と判断した。現行実装では、`emit_header_events` がデコード完了した
フィールドセクションに対して `deferred_section_acks` に ack を積み、
`set_decoder_stream_id` が ack をすべて flush した後に
`deferred_stream_cancellations` を flush する。したがって、`stream_reset` 後も ack は
Stream Cancellation より先に送られ、RFC 9204 Section 4.4.1 の「ack 済みセクションしか
ないストリームへの Section Acknowledgment」に該当しない。

また、RFC 9204 Section 2.2.2.1 は、動的テーブル参照を含むフィールドセクションを
デコードし終えた時点で Section Acknowledgment を送ることを MUST としている。
`deferred_section_acks` から当該ストリームの ack を削除するとこの MUST に反するため、
ack の削除は行わない。Stream Cancellation は参照の解放を通知するものであり、
Section Acknowledgment の代替ではない (Section 2.2.2.2)。

コード変更は行わず、既存の ack → cancellation の順序を維持する。`CHANGES.md` も
`CODEBASE.md` の指示により更新しない。
