# request stream の QPACK 実装上限超過をストリームエラーにする

- Created: 2026-12-23
- Completed: {YYYY-MM-DD}
- Branch: feature/fix-qpack-implementation-limit-stream-error
- Polished: 2026-12-23

## 目的

RFC 9204 Section 7.4 は、request stream で実装が扱えない大きさの値に遭遇した場合、`QPACK_DECOMPRESSION_FAILED` のストリームエラーとして扱うことを MUST としている。現状は実装上限超過を接続エラーにしているため、1 本のストリームの上限超過で接続全体が閉じる。対象を encoded field section 長の上限超過と文字列長の上限超過に絞り、仕様に合わせてストリームエラーにして接続を維持する。

## 現状

- `RequestStream::process_raw` は `FrameDecodeError::EncodedFieldSectionTooLarge` を `Error::ConnectionError(ErrorCode::QpackDecompressionFailed)` に変換している。
- `Connection::decode_qpack_field_section` は `QpackError` をすべて `QPACK_DECOMPRESSION_FAILED` の接続エラーに変換している。`EncodedFieldSectionTooLarge` と `StringTooLong` も接続エラーになる。
- `Connection::check_encoded_field_section_size` は request stream 上の encoded field section 長の上限超過を接続エラーにしている。
- `Connection::decode_qpack_field_section` は `process_stream_frames` だけでなく `Connection::retry_blocked_streams` からも呼ばれる。`retry_blocked_streams` は `poll_event` / `drain_events` から呼ばれ、呼び出し側はストリーム ID を知らない。そのまま `Error::StreamError` を返すと `Error::StreamErrorWithId` の契約を満たさず、ブロック中のヘッダーを消費した後にストリームがブロック状態のまま残る。
- QPACK ブロック中の保持データ上限 (`Connection::check_qpack_blocked_buffer_limit` / `RequestStream::max_qpack_blocked_bytes`) は、ブロック中に溜まる生ストリームデータ量のリソース上限であり、RFC 9204 Section 7.4 の対象ではない。本 issue では変更せず、現行の接続エラーのままにする。
- 整数値・整数エンコード長の上限超過は `QpackError::DecodeFailed` として返され、他の不正エンコードと区別されていないため、本 issue の対象外とする。

## 設計方針

- request stream で発生する次の実装上限超過を `Error::StreamError(ErrorCode::QpackDecompressionFailed)` にする。
  - encoded field section 長 (`FrameDecodeError::EncodedFieldSectionTooLarge` / `QpackError::EncodedFieldSectionTooLarge`)
  - 文字列長 (`QpackError::StringTooLong`)
- `process_stream_frames` / `feed_stream` 経路では `Error::StreamError` をそのまま返す。呼び出し側は `feed_stream` の引数からストリーム ID を知っている。
- `retry_blocked_streams` 経路 (`poll_event` / `drain_events`) では、`decode_qpack_field_section` が返したストリームエラーを `Connection::stream_error_with_id` で `Error::StreamErrorWithId { stream_id, error_code: QpackDecompressionFailed }` に変換する。対象ストリームの QPACK ブロック状態を解除し、`qpack_blocked_header` と `blocked_by_ricnt` の不整合を残さない。接続エラーは従来どおり即座に返す。
- RFC 9204 Section 2.2.3 / 3.1 / 4.5.1.1 が接続エラーとする不正な参照、不正な Required Insert Count、不正なエンコードは接続エラーのままにする。
- QPACK ブロック中の保持データ上限の挙動は変更しない。現在の doc / コメントはこの上限を RFC 9204 Section 7.4 の実装上限として説明しているため、7.4 の対象外であるリソース上限であることと、現行の接続エラーは実装独自の上限超過であることを示す記述に改める。あわせて RFC 9204 Section 2.2.1 がブロック中のデータをフロー制御ウィンドウに残すことを SHOULD とし、メモリ枯渇への脆弱性に言及していることを根拠として示す。
- 既存テストのうち実装上限超過を検証するもの (RequestStream の encoded field section 長テスト、Connection の encoded field section 長テスト 2 件、文字列長テスト 1 件) の名前と期待値をストリームエラーに合わせて更新する。不正なフィールドセクションのデコード失敗とエンコーダーストリームの上限超過のテストは接続エラーのままにする。
- 接続が閉じないことを確認するテストを追加する。上限超過のストリームエラー後に別ストリームの有効なリクエストを `feed_stream` し、ヘッダーイベントが取得できることを確認する。
- retry 経路のテストを追加する。ブロックされたストリームを解除したときに文字列長の上限を超える入力で `poll_event` / `drain_events` が `StreamErrorWithId` を返し、対象ストリームのブロック状態が解除され、他のブロック中ストリームの処理が継続することを確認する。

## 完了条件

- request stream の encoded field section 長と文字列長の上限超過が `QPACK_DECOMPRESSION_FAILED` のストリームエラーになり、接続が閉じない。
- `feed_stream` 経路では `Error::StreamError`、`retry_blocked_streams` 経路では `Error::StreamErrorWithId` として返る。
- retry 経路でストリームエラーが発生した後も、対象ストリームのブロック状態が解除され、他のブロック中ストリームの処理が継続する。
- 不正参照など、接続エラーとすべき QPACK エラーは接続エラーのままである。
- QPACK ブロック中の保持データ上限の挙動は変更しない。この上限に関する doc / コメントから RFC 9204 Section 7.4 の誤った引用を除き、リソース上限であることを明記する。
- 既存テストの期待値を更新し、上記の接続維持と retry 経路のテストを追加する。
- `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --exclude interop_h3 --exclude interop_wt` が成功する。
