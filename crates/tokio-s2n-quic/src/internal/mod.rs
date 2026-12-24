//! 内部モジュール (pub(crate))

use bytes::Bytes;

pub(crate) mod connection_state;

/// 単方向ストリーム受信結果に応じた sans-I/O 層への伝達方法
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UniRecvAction {
    /// データを feed する (FIN なし)
    Data(Bytes),
    /// FIN を伝達する
    Fin,
    /// RESET_STREAM (アプリケーションエラーコード) を伝達する
    Reset(u64),
    /// 何も伝達しない (接続エラー等)
    Ignore,
}

/// 単方向ストリームの受信結果を sans-I/O 層への伝達方法に分類する
///
/// `StreamReset` 以外の `Err` (`ConnectionError` 等の接続エラー) を FIN として
/// 伝達すると、クリティカルストリーム (制御 / QPACK) で
/// `H3_CLOSED_CRITICAL_STREAM` を誤ラッチするため、何も伝達しない
/// (RFC 9114 Section 6.2.1 / RFC 9204 Section 4.2)。
pub(crate) fn classify_uni_recv(
    result: Result<Option<Bytes>, s2n_quic::stream::Error>,
) -> UniRecvAction {
    match result {
        Ok(Some(data)) => UniRecvAction::Data(data),
        Ok(None) => UniRecvAction::Fin,
        Err(s2n_quic::stream::Error::StreamReset { error, .. }) => UniRecvAction::Reset(*error),
        Err(_) => UniRecvAction::Ignore,
    }
}

/// ストリームレベルのエラーを RESET_STREAM でピアに伝える
///
/// `StreamError` / `StreamErrorWithId` はストリーム単位のエラーであり、
/// 接続を維持したまま該当ストリームを RESET_STREAM で閉じる必要がある
/// (RFC 9114 Section 8 /
/// draft-ietf-webtrans-http3-16 Section 6)。それ以外のエラー (接続エラー等) は
/// 変換しない。
///
/// `StreamErrorWithId` は対象ストリームが `send_stream` と一致する場合だけ
/// RESET_STREAM を送る。他ストリームのエラーで誤ってこのストリームを
/// リセットしないため。
///
/// RESET_STREAM の送信失敗は無視する (ストリームが既に閉じている等のため)。
pub(crate) fn reset_stream_on_stream_error(
    send_stream: &mut s2n_quic::stream::SendStream,
    err: &crate::Error,
) {
    let Some(code) = reset_error_code(err, send_stream.id()) else {
        return;
    };
    let _ = send_stream.reset(application_error(code));
}

/// H3 エラーコードから s2n-quic のアプリケーションエラーを構築する
///
/// H3 エラーコードは全て 2^62 未満 (RFC 9114 Section 8.1 の Error Code 一覧と
/// Section 11.2.3 の 62-bit space / RFC 9000 Section 16 の VarInt 値域内) のため
/// `application::Error::new` は常に成功する。
fn application_error(code: shiguredo_http3::ErrorCode) -> s2n_quic::application::Error {
    s2n_quic::application::Error::new(code.code()).expect("H3 error code fits in VarInt range")
}

/// 送信を中断したストリームを H3_INTERNAL_ERROR で閉じる
///
/// 送信途中のストリームは不完全なメッセージであるため、正常終了 (暗黙の FIN)
/// ではなく H3_INTERNAL_ERROR の RESET_STREAM で閉じる。ピアの STOP_SENDING を
/// 受けた直後は s2n-quic の transport が STOP_SENDING のエラーコードで
/// RESET_STREAM を送っているため、既にリセット済みのストリームではこの呼び出しは
/// 反映されない。RESET_STREAM の送信失敗は無視する (接続自体が既に閉じている等のため)。
pub(crate) fn reset_stream_with_internal_error(send_stream: &mut s2n_quic::stream::SendStream) {
    let _ = send_stream.reset(application_error(shiguredo_http3::ErrorCode::InternalError));
}

/// 送信途中で破棄された `SendStream` を H3_INTERNAL_ERROR で閉じるガード
///
/// `send_stream_chunks` の正常終了時は `completed` を true にして無効化する。
/// 送信・FIN 確定の失敗や、`.await` 中のキャンセルでガードがドロップされた場合は
/// `H3_INTERNAL_ERROR` の RESET_STREAM で閉じ、`discard_stream` で H3 層の
/// 未送信データを破棄する。
struct SendStreamGuard<'a, D>
where
    D: FnMut(),
{
    send_stream: &'a mut s2n_quic::stream::SendStream,
    discard_stream: D,
    completed: bool,
}

impl<D> Drop for SendStreamGuard<'_, D>
where
    D: FnMut(),
{
    fn drop(&mut self) {
        if !self.completed {
            reset_stream_with_internal_error(self.send_stream);
            (self.discard_stream)();
        }
    }
}

/// 送信バッファのチャンクを順に QUIC ストリームへ送る
///
/// `take_chunk` は H3 層の送信バッファから次のチャンクと FIN 交付を取り出す。
/// 送信または FIN の確定に失敗した場合は `H3_INTERNAL_ERROR` の RESET_STREAM で
/// 閉じ、`discard_stream` で H3 層に残る未送信データを破棄してエラーを返す。
/// `.await` 中に呼び出し側の future がキャンセルされた場合も、同じ破棄処理を
/// ガードのドロップで行う。
pub(crate) async fn send_stream_chunks<T, D>(
    send_stream: &mut s2n_quic::stream::SendStream,
    mut take_chunk: T,
    discard_stream: D,
) -> crate::Result<()>
where
    T: FnMut() -> Option<(Vec<u8>, bool)>,
    D: FnMut(),
{
    let mut guard = SendStreamGuard {
        send_stream,
        discard_stream,
        completed: false,
    };
    while let Some((data, fin)) = take_chunk() {
        if !data.is_empty() {
            guard
                .send_stream
                .send(Bytes::from(data))
                .await
                .map_err(crate::Error::transport)?;
        }
        if fin {
            guard
                .send_stream
                .finish()
                .map_err(crate::Error::transport)?;
            break;
        }
    }
    guard.completed = true;
    Ok(())
}

/// RESET_STREAM に使用するストリームエラーコードを返す
///
/// `StreamErrorWithId` は `stream_id` が一致する場合だけ対象にする。
/// `StreamError` は呼び出し元のストリームのエラーとして扱うため `stream_id` を見ない。
fn reset_error_code(err: &crate::Error, stream_id: u64) -> Option<shiguredo_http3::ErrorCode> {
    match err {
        crate::Error::Http3(shiguredo_http3::Error::StreamError(code)) => Some(*code),
        crate::Error::Http3(shiguredo_http3::Error::StreamErrorWithId {
            stream_id: error_stream_id,
            error_code,
        }) if *error_stream_id == stream_id => Some(*error_code),
        _ => None,
    }
}

/// メッセージエラーが指定ストリームのものかどうか
///
/// `StreamError` は呼び出し元のストリームのエラーとして扱う。
/// `StreamErrorWithId` は `stream_id` が一致する場合だけ true を返す。
pub(crate) fn is_message_error_for_stream(err: &crate::Error, stream_id: u64) -> bool {
    matches!(
        reset_error_code(err, stream_id),
        Some(shiguredo_http3::ErrorCode::MessageError)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 送信を中断したストリームが H3_INTERNAL_ERROR の RESET_STREAM で閉じること
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_reset_stream_with_internal_error_sends_internal_error_code() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::time::Duration;

        use s2n_quic::client::Connect;

        let cert = rcgen::generate_simple_self_signed(vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
        ])
        .expect("自己署名証明書の生成に成功すること");
        let cert_pem = cert.cert.pem();
        let key_pem = cert.signing_key.serialize_pem();

        let listen_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 0);
        let mut server = s2n_quic::Server::builder()
            .with_tls((cert_pem.as_str(), key_pem.as_str()))
            .expect("サーバー TLS の構築に成功すること")
            .with_io(listen_addr)
            .expect("サーバー IO の構築に成功すること")
            .start()
            .expect("サーバーの起動に成功すること");
        let server_addr = server
            .local_addr()
            .expect("サーバーのアドレス取得に成功すること");
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

        let server_task = tokio::spawn(async move {
            let mut connection = server.accept().await.expect("接続の受理に成功すること");
            let stream = connection
                .accept_bidirectional_stream()
                .await
                .expect("双方向ストリームの受付に成功すること")
                .expect("双方向ストリームが届くこと");
            let (_recv, mut send) = stream.split();
            // ピアからの送信停止を待たずに、送信失敗時の reset 処理を直接呼ぶ
            reset_stream_with_internal_error(&mut send);
            // クライアントが RESET_STREAM を確認するまで接続を保持する
            let _ = release_rx.await;
        });

        let client = s2n_quic::Client::builder()
            .with_tls(cert_pem.as_str())
            .expect("クライアント TLS の構築に成功すること")
            .with_io("0.0.0.0:0")
            .expect("クライアント IO の構築に成功すること")
            .start()
            .expect("クライアントの起動に成功すること");
        let mut connection = client
            .connect(Connect::new(server_addr).with_server_name("localhost"))
            .await
            .expect("接続に成功すること");
        let stream = connection
            .open_bidirectional_stream()
            .await
            .expect("双方向ストリームのオープンに成功すること");
        let (mut recv, _send) = stream.split();

        let err = tokio::time::timeout(Duration::from_secs(5), recv.receive())
            .await
            .expect("RESET_STREAM のタイムアウト待ちが完了すること")
            .expect_err("FIN ではなく RESET_STREAM を期待した");
        match err {
            s2n_quic::stream::Error::StreamReset { error, .. } => {
                assert_eq!(
                    *error,
                    shiguredo_http3::ErrorCode::InternalError.code(),
                    "H3_INTERNAL_ERROR (0x102) で reset されること"
                );
            }
            other => panic!("StreamReset を期待したが別のエラーが返った: {other}"),
        }
        release_tx.send(()).expect("サーバーへ終了を通知できること");

        server_task
            .await
            .expect("サーバータスクの終了に成功すること");
    }

    /// 送信のキャンセルで中断したストリームが H3_INTERNAL_ERROR の RESET_STREAM で
    /// 閉じられ、H3 層の未送信データが破棄されること
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_send_stream_chunks_cancel_resets_stream_and_discards() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        use s2n_quic::client::Connect;

        let cert = rcgen::generate_simple_self_signed(vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
        ])
        .expect("自己署名証明書の生成に成功すること");
        let cert_pem = cert.cert.pem();
        let key_pem = cert.signing_key.serialize_pem();

        let listen_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 0);
        let mut server = s2n_quic::Server::builder()
            .with_tls((cert_pem.as_str(), key_pem.as_str()))
            .expect("サーバー TLS の構築に成功すること")
            .with_io(listen_addr)
            .expect("サーバー IO の構築に成功すること")
            .start()
            .expect("サーバーの起動に成功すること");
        let server_addr = server
            .local_addr()
            .expect("サーバーのアドレス取得に成功すること");
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
        let (read_tx, read_rx) = tokio::sync::oneshot::channel::<()>();

        let server_task = tokio::spawn(async move {
            let mut connection = server.accept().await.expect("接続の受理に成功すること");
            let stream = connection
                .accept_bidirectional_stream()
                .await
                .expect("双方向ストリームの受付に成功すること")
                .expect("双方向ストリームが届くこと");
            let (mut recv, _send) = stream.split();
            ready_tx
                .send(())
                .expect("ストリーム受付をクライアントへ通知できること");
            // フロー制御で送信が待機するよう、キャンセルされるまで受信しない
            let _ = read_rx.await;
            loop {
                match recv.receive().await {
                    Ok(Some(_data)) => continue,
                    Ok(None) => panic!("キャンセル時に FIN ではなく RESET_STREAM が届くこと"),
                    Err(e) => return e,
                }
            }
        });

        let client = s2n_quic::Client::builder()
            .with_tls(cert_pem.as_str())
            .expect("クライアント TLS の構築に成功すること")
            .with_io("0.0.0.0:0")
            .expect("クライアント IO の構築に成功すること")
            .start()
            .expect("クライアントの起動に成功すること");
        let mut connection = client
            .connect(Connect::new(server_addr).with_server_name("localhost"))
            .await
            .expect("接続に成功すること");
        let stream = connection
            .open_bidirectional_stream()
            .await
            .expect("双方向ストリームのオープンに成功すること");
        let (_recv, mut send) = stream.split();
        ready_rx
            .await
            .expect("サーバーのストリーム受付を確認できること");

        let discarded = Arc::new(AtomicBool::new(false));
        let discarded_in_closure = Arc::clone(&discarded);
        let result = tokio::time::timeout(
            Duration::from_millis(50),
            send_stream_chunks(
                &mut send,
                || Some((vec![0u8; 64 * 1024], false)),
                || {
                    discarded_in_closure.store(true, Ordering::SeqCst);
                },
            ),
        )
        .await;
        assert!(
            result.is_err(),
            "フロー制御待ちの送信がタイムアウトでキャンセルされること"
        );
        assert!(
            discarded.load(Ordering::SeqCst),
            "キャンセル時に H3 層の未送信データが破棄されること"
        );
        read_tx
            .send(())
            .expect("サーバーへ読み取り開始を通知できること");

        let err = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("サーバータスクのタイムアウト待ちが完了すること")
            .expect("サーバータスクの終了に成功すること");
        match err {
            s2n_quic::stream::Error::StreamReset { error, .. } => {
                assert_eq!(
                    *error,
                    shiguredo_http3::ErrorCode::InternalError.code(),
                    "キャンセル時に H3_INTERNAL_ERROR (0x102) で reset されること"
                );
            }
            other => panic!("StreamReset を期待したが別のエラーが返った: {other}"),
        }
    }

    #[test]
    fn test_classify_uni_recv_data_and_fin() {
        // Ok(Some) はデータ、Ok(None) は FIN として伝達する
        assert_eq!(
            classify_uni_recv(Ok(Some(Bytes::from_static(b"abc")))),
            UniRecvAction::Data(Bytes::from_static(b"abc"))
        );
        assert_eq!(classify_uni_recv(Ok(None)), UniRecvAction::Fin);
    }

    #[test]
    fn test_classify_uni_recv_stream_reset() {
        // ピアの RESET_STREAM はエラーコード付きで伝達する
        let err = s2n_quic::stream::Error::stream_reset(
            s2n_quic::application::Error::new(0x10e).expect("0x10e は VarInt 範囲内"),
        );
        assert_eq!(classify_uni_recv(Err(err)), UniRecvAction::Reset(0x10e));
    }

    #[test]
    fn test_classify_uni_recv_connection_error_is_ignored() {
        // 接続エラー (誤ラッチの実トリガー) は FIN として伝達しない
        let err = s2n_quic::stream::Error::from(s2n_quic::connection::Error::unspecified());
        assert!(
            matches!(err, s2n_quic::stream::Error::ConnectionError { .. }),
            "ConnectionError が生成されること"
        );
        assert_eq!(classify_uni_recv(Err(err)), UniRecvAction::Ignore);
    }

    #[test]
    fn test_classify_uni_recv_other_stream_error_is_ignored() {
        // ConnectionError 以外の StreamReset でないエラーも同様に伝達しない
        let err = s2n_quic::stream::Error::non_readable();
        assert_eq!(classify_uni_recv(Err(err)), UniRecvAction::Ignore);
    }

    #[test]
    fn test_reset_error_code_matches_stream() {
        // StreamError は呼び出し元のストリームのエラーとして扱う
        let stream_error = crate::Error::Http3(shiguredo_http3::Error::StreamError(
            shiguredo_http3::ErrorCode::MessageError,
        ));
        assert_eq!(
            reset_error_code(&stream_error, 4),
            Some(shiguredo_http3::ErrorCode::MessageError)
        );

        // StreamErrorWithId は対象ストリームが一致する場合だけ対象にする
        let stream_error_with_id = crate::Error::Http3(shiguredo_http3::Error::StreamErrorWithId {
            stream_id: 4,
            error_code: shiguredo_http3::ErrorCode::MessageError,
        });
        assert_eq!(
            reset_error_code(&stream_error_with_id, 4),
            Some(shiguredo_http3::ErrorCode::MessageError)
        );
        assert_eq!(reset_error_code(&stream_error_with_id, 0), None);

        // 接続エラーは対象にしない
        let connection_error = crate::Error::Http3(shiguredo_http3::Error::ConnectionError(
            shiguredo_http3::ErrorCode::FrameUnexpected,
        ));
        assert_eq!(reset_error_code(&connection_error, 4), None);
    }

    #[test]
    fn test_is_message_error_for_stream() {
        // StreamError(MessageError) は呼び出し元のストリームのエラーとして扱う
        let stream_error = crate::Error::Http3(shiguredo_http3::Error::StreamError(
            shiguredo_http3::ErrorCode::MessageError,
        ));
        assert!(is_message_error_for_stream(&stream_error, 4));

        // StreamErrorWithId は対象ストリームが一致する場合だけ true
        let stream_error_with_id = crate::Error::Http3(shiguredo_http3::Error::StreamErrorWithId {
            stream_id: 4,
            error_code: shiguredo_http3::ErrorCode::MessageError,
        });
        assert!(is_message_error_for_stream(&stream_error_with_id, 4));
        assert!(!is_message_error_for_stream(&stream_error_with_id, 0));

        // メッセージエラー以外は対象外
        let other_error = crate::Error::Http3(shiguredo_http3::Error::StreamError(
            shiguredo_http3::ErrorCode::FrameUnexpected,
        ));
        assert!(!is_message_error_for_stream(&other_error, 4));
    }
}
