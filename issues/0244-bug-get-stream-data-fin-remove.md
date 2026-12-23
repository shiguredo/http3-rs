# get_stream_data の FIN 交付後にストリームを除去する

- Created: 2026-12-23
- Completed: {YYYY-MM-DD}
- Branch: feature/fix-get-stream-data-fin-remove
- Polished: {YYYY-MM-DD}

## 目的

`Connection::get_stream_data` で FIN を交付した後も `streams` にエントリが残り、受信ボディなどを保持し続ける。`take_stream_data` は FIN 交付時に `remove_stream_if_done` を呼んでいるため、`get_stream_data` だけがストリームを解放しない非対称が生じている。FIN 交付後にストリームを除去し、リソースを解放する。

## 現状

- `Connection::get_stream_data` の `fin_pending` 分岐は `mark_fin_sent` と WebTransport セッションの終了だけを行い、`remove_stream_if_done` を呼んでいない。
- `Connection::take_stream_data` の同じ分岐は `remove_stream_if_done` を呼んでいる。
- `get_stream_data` を使う統合層では、FIN 交付後もストリームが `streams` に残り続ける。

## 設計方針

- `Connection::get_stream_data` の `fin_pending` 分岐で、`terminate_wt_session` の後に `remove_stream_if_done(stream_id)` を呼ぶ。
- FIN 交付後に `get_stream_data` が `None` を返すことをテストで確認する。
- `take_stream_data` と同じ挙動になることをテストで確認する。

## 完了条件

- `get_stream_data` で FIN を交付したストリームが `streams` から除去される。
- FIN 交付後に `get_stream_data` が `None` を返す。
- `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --exclude interop_h3 --exclude interop_wt` が成功する。
