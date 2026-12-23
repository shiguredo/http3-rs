# request stream の QPACK 実装上限超過をストリームエラーにする

- Created: 2026-12-23
- Completed: {YYYY-MM-DD}
- Branch: feature/fix-qpack-implementation-limit-stream-error
- Polished: {YYYY-MM-DD}

## 目的

RFC 9204 Section 7.4 は、request stream で実装が扱えない大きさの値に遭遇した場合、`QPACK_DECOMPRESSION_FAILED` のストリームエラーとして扱うことを MUST としている。現状は実装上限超過を接続エラーにしているため、1 本のストリームの上限超過で接続全体が閉じる。仕様に合わせてストリームエラーにし、接続を維持する。

## 現状

- `RequestStream::process_raw` は `FrameDecodeError::EncodedFieldSectionTooLarge` を `Error::ConnectionError(ErrorCode::QpackDecompressionFailed)` に変換している。
- `Connection::decode_qpack_field_section` は `QpackError` をすべて `QPACK_DECOMPRESSION_FAILED` の接続エラーに変換している。`EncodedFieldSectionTooLarge` と `StringTooLong` も接続エラーになる。
- `Connection::check_encoded_field_section_size` と `Connection::check_qpack_blocked_buffer_limit` は、request stream 上の実装上限超過を接続エラーにしている。
- `Connection::check_qpack_blocked_buffer_limit` の doc は RFC 9204 Section 7.4 を引用しているが、エラー種別が仕様と一致していない。

## 設計方針

- request stream で発生する実装上限超過は `Error::StreamError(ErrorCode::QpackDecompressionFailed)` にする。対象は encoded field section 長、文字列長、QPACK ブロック中の保持データ上限。
- 動的テーブルの不正参照など、RFC 9204 Section 2.2.3 が接続エラーとするものは接続エラーのままにする。
- 既存のテスト名と期待値をストリームエラーに合わせて更新する。

## 完了条件

- request stream の QPACK 実装上限超過が `QPACK_DECOMPRESSION_FAILED` のストリームエラーになり、接続が閉じない。
- 不正参照など、接続エラーとすべき QPACK エラーは接続エラーのままである。
- `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --exclude interop_h3 --exclude interop_wt` が成功する。
