# s2n の QPACK 送信タスクで送信失敗時にチャンネルを閉じ接続エラーにする

- Created: 2026-12-23
- Completed: 2026-12-24
- Branch: feature/fix-s2n-qpack-send-error
- Polished: 2026-12-23

## 目的

s2n-quic アダプタの QPACK 送信タスクは、エンコーダー / デコーダーストリームへの送信に失敗するとループを抜けて `pending().await` で待機する。受信側の `qpack_rx` を保持したままなので、以後の `flush_qpack` が送信した QPACK データは誰にも消費されず、unbounded チャンネルに溜まり続ける。さらに、送信失敗がピアの STOP_SENDING による場合、RFC 9204 Section 4.2 の `H3_CLOSED_CRITICAL_STREAM` 接続エラーを満たさず、接続を維持してしまう。送信失敗時にチャンネルを閉じ、ピアによる QPACK ストリームのクローズを接続エラーとして sans-I/O 層に記録する。

## 現状

- `crates/tokio-s2n-quic/src/h3/client.rs` と `h3/server.rs` の QPACK 送信タスクは、`send_result.is_err()` でループを抜けた後、`qpack_rx` を保持したまま `std::future::pending().await` で待機する。
- `flush_qpack` は `tx.send(item)` の戻り値を無視している。受信側が生きている間は送信でき、送信失敗後は unbounded チャンネルに積まれ続ける。
- s2n-quic の `SendStream::send` はピアから STOP_SENDING を受けると `StreamReset` エラーを返す。QPACK タスクは `send_result.is_err()` を捨てるため、ピアが QPACK ストリームのクローズを要求しても接続は維持される。
- RFC 9204 Section 4.2 は「The sender MUST NOT close either of these streams, and the receiver MUST NOT request that the sender close either of these streams. Closure of either unidirectional stream type MUST be treated as a connection error of type H3_CLOSED_CRITICAL_STREAM.」と定める。
- sans-I/O 層の `Connection::stop_sending` はローカルの encoder / decoder ストリームに呼ぶと `H3_CLOSED_CRITICAL_STREAM` の接続エラーを記録する。アダプタはこの経路を呼んでいない。

## 設計方針

- QPACK 送信タスクが送信失敗を検知したとき、送信に失敗したのがローカルの QPACK encoder / decoder ストリームで、エラーが `s2n_quic::stream::Error::StreamReset` なら、sans-I/O 層の `Connection::stop_sending(stream_id, 0)` を呼んで `H3_CLOSED_CRITICAL_STREAM` の接続エラーを記録する。`stop_sending` の戻り値はラッチされた接続エラーそのものなので無視する。
- 接続エラーを記録した後、待機中の H3 API 呼び出しを起床させるために `qpack_unblock_notify` の `notify_one()` を呼ぶ。`H3ServerConnection::accept_request` と `H3Client::send_request` は `select!` で `qpack_unblock_notify` を待っており、起床後に `drain_events` がラッチ済みの接続エラーを返す。`qpack_unblock_notify` は現在 QPACK タスクの spawn 後に生成されているため、生成を前に移して QPACK タスクへ渡す。
- 送信失敗が `StreamReset` 以外 (QUIC 接続自体のクローズなど) の場合は、追加の H3 接続エラーを記録せず送信ループを終了する。タスク自体は次のとおり `pending().await` で `SendStream` を保持する。
- QPACK 送信タスクは送信ループ終了後に `qpack_rx` を drop してから `pending().await` する。アダプタは `SendStream` (encoder / decoder) に対して `reset` / `finish` / drop を実行せず、接続終了まで `pending().await` で保持する (RFC 9204 Section 4.2 の送信者側 MUST NOT)。s2n-quic の transport がピアの STOP_SENDING 受信時に自動で RESET_STREAM を送るのは transport の振る舞いであり、アダプタからは閉じない。
- `flush_qpack` の `tx.send` が失敗した場合、`SendError` に入った QPACK データはその場で破棄される。`qpack_rx` の drop 後はチャンネルに積まれない。`flush_qpack` のシグネチャは変更しない (`StreamReset` の場合は QPACK タスク側で接続エラーとして記録済み。それ以外の失敗は QUIC 接続側の問題であり、いずれも `flush_qpack` から呼び出し側へ伝播する必要はない)。
- 変更対象は `crates/tokio-s2n-quic/src/h3/client.rs` と `h3/server.rs` の 2 つの QPACK 送信タスクとする。

## 完了条件

- QPACK 送信タスクが送信失敗後に `qpack_rx` を drop し、後続の QPACK データが unbounded チャンネルへ溜まり続けない。private なチャンネルのため E2E テストでは観測せず、送信ループ終了後、`pending().await` の前に drop するコード構造で確認する。
- ピアの STOP_SENDING による QPACK encoder / decoder ストリームの送信失敗で、`H3_CLOSED_CRITICAL_STREAM` の接続エラーが sans-I/O 層に記録される。
- 接続エラーを記録した後に `qpack_unblock_notify` の `notify_one()` を呼ぶ。`select!` 待機中の `accept_request` / `send_request` が起床して `H3_CLOSED_CRITICAL_STREAM` を返すことは、通知呼び出しのコード構造で確認する (E2E では単方向ストリームタスクの既存通知と区別できず、タイミング次第で QPACK タスクの通知がなくても同じ結果になるため、E2E の完了条件には含めない)。
- `StreamReset` 以外の送信失敗では、追加の H3 接続エラーを記録せず送信ループを終了する。
- アダプタは QPACK の encoder / decoder `SendStream` に対して `reset` / `finish` / drop を実行しない。
- 接続エラーが記録されることを確認する E2E テストを `crates/tokio-s2n-quic/tests/` に追加する。実 QUIC 接続を使い (モック・スタブなし)、生の s2n-quic クライアントがサーバーの QPACK encoder ストリームを受け取って STOP_SENDING を送り、ストリームが閉じられるのを待ってから、`SETTINGS_QPACK_MAX_TABLE_CAPACITY` を 0 より大きくした SETTINGS を送る。サーバーは Set Dynamic Table Capacity 命令を生成するので、QPACK encoder ストリームへの送信失敗で `H3_CLOSED_CRITICAL_STREAM` が記録される。その後リクエスト用の bidi ストリームを開いて FIN を付けない有効な部分リクエストデータを送り、`H3ServerConnection::accept_request` が `Error::Http3(ConnectionError(ClosedCriticalStream))` を返すことを確認する。制御ストリームはテスト終了まで保持する。クライアント側も同じ送信失敗処理を実装する。
- `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --exclude interop_h3 --exclude interop_wt` が成功する。

## 解決方法

- `H3Client::connect` と `H3ServerConnection::new` で `qpack_unblock_notify` を QPACK 送信タスクの spawn 前に生成し、タスクへ `Arc` を渡すようにした。送信タスクが `StreamReset` を検知すると、`Connection::stop_sending(stream_id, 0)` を呼んでローカルの QPACK エンコーダー / デコーダーストリームのクローズを `H3_CLOSED_CRITICAL_STREAM` の接続エラーとして sans-I/O 層に記録し、ロックを解放してから `qpack_unblock_notify.notify_one()` を呼ぶ。待機中の `H3Client::send_request` / `H3ServerConnection::accept_request` は起床して `drain_events` から接続エラーを受け取る。
- `Connection::stop_sending` はローカルのクリティカルストリームではエラーコードを参照しないため、第 2 引数は 0 を渡している。`StreamReset` 以外の送信失敗 (QUIC 接続自体のクローズなど) は追加の H3 接続エラーを記録せず送信ループを終了する。
- QPACK 送信タスクは送信ループ終了後に `qpack_rx` を drop し、送信失敗後の QPACK データが unbounded チャンネルに溜まり続けないようにした。ループ終了後は状態と通知の `Arc` も drop する。アダプタは QPACK の `SendStream` に対して `reset` / `finish` / drop を実行せず、`pending().await` で接続終了まで保持する (RFC 9204 Section 4.2)。ピアの STOP_SENDING に対する RESET_STREAM は s2n-quic の transport が送る (RFC 9000 Section 3.5)。
- `crates/tokio-s2n-quic/tests/h3_qpack_send_error_e2e.rs` に実 QUIC 接続の E2E テストを 2 件追加した。
  - 生の s2n-quic クライアントがサーバーの QPACK エンコーダーストリームに STOP_SENDING を送り、ストリームのリセットを待ってから `SETTINGS_QPACK_MAX_TABLE_CAPACITY` を 4096 にした SETTINGS を送る。サーバーが Set Dynamic Table Capacity 命令を送信しようとして失敗し、FIN なしの部分リクエストを送った後に `H3ServerConnection::accept_request` が `Error::Http3(ConnectionError(ClosedCriticalStream))` を返すことを確認する。
  - 反対に、生の s2n-quic サーバーがクライアントの QPACK エンコーダーストリームへ STOP_SENDING を送り、SETTINGS で QPACK 最大テーブル容量 4096 を通知した後に `H3Client::send_request` が `Error::Http3(ConnectionError(ClosedCriticalStream))` を返すことを確認する。
- `review-diff-code` を 3 周実行し、致命的・重大の指摘が 0 件になった。1 周目にクライアント側 QPACK 送信タスクの分岐が未テストと指摘されたため、クライアント側 E2E テストを追加した。あわせて通知の doc / コメントの実態合わせ、エラーコード 0 と `StreamReset` 以外の分岐の意図コメント、テストの手順理由コメントとメッセージの日本語化を行った。E2E テストは 10 回以上反復して失敗がないことを確認した。
- `CHANGES.md` は `CODEBASE.md` の指示により更新していない。
- 検証コマンド: `cargo fmt --all -- --check`、`cargo clippy --workspace --exclude interop_h3 --exclude interop_wt --all-targets -- -D warnings`、`cargo test --workspace --exclude interop_h3 --exclude interop_wt` が成功。
