# ローカル破棄したストリームの Section Acknowledgment が deferred_section_acks に残る

- Created: 2026-12-06
- Completed: {YYYY-MM-DD}
- Branch: feature/fix-qpack-deferred-section-ack-discard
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
