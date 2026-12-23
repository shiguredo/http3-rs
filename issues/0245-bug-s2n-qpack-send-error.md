# s2n の QPACK 送信タスクで送信失敗時にチャンネルを閉じる

- Created: 2026-12-23
- Completed: {YYYY-MM-DD}
- Branch: feature/fix-s2n-qpack-send-error
- Polished: {YYYY-MM-DD}

## 目的

s2n-quic アダプタの QPACK 送信タスクは、エンコーダー / デコーダーストリームへの送信に失敗するとループを抜けて `pending().await` で待機する。受信側の `qpack_rx` を保持したままなので、以後の `flush_qpack` が送信した QPACK データは誰にも消費されず、unbounded チャンネルに溜まり続ける。送信失敗時にチャンネルを閉じ、QPACK データの蓄積を止める。

## 現状

- `crates/tokio-s2n-quic/src/h3/client.rs` と `h3/server.rs` の QPACK 送信タスクは、`send_result.is_err()` でループを抜けた後、`qpack_rx` を保持したまま `std::future::pending().await` で待機する。
- `flush_qpack` は `tx.send(item)` の戻り値を無視しているため、受信側が閉じていても呼び出し側は失敗に気づかない。
- QPACK データは `unbounded_channel` に積まれるため、送信失敗後もメモリ使用量が増え続ける。

## 設計方針

- QPACK 送信タスクのループを抜けた後に `drop(qpack_rx)` を呼び、送信側チャンネルを閉じる。
- `flush_qpack` の `tx.send` 失敗は、接続状態にエラーを記録するなどして呼び出し側へ伝える。少なくとも QPACK データを溜め続けない。
- エンコーダー / デコーダーストリームは接続終了まで閉じない (RFC 9204 Section 4.2)。`pending().await` によるストリーム保持は維持する。
- 送信失敗後の挙動をテストで確認する。

## 完了条件

- QPACK 送信タスクが送信失敗後に `qpack_rx` を drop する。
- 送信失敗後に QPACK データが unbounded チャンネルへ溜まり続けない。
- `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --exclude interop_h3 --exclude interop_wt` が成功する。
