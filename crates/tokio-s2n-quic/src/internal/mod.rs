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
    // H3 エラーコードは全て 2^62 未満 (RFC 9114 Section 8.1 の Error Code
    // registry は 62-bit space / RFC 9000 Section 16 の VarInt 値域内) のため
    // application::Error::new は常に成功する
    let error =
        s2n_quic::application::Error::new(code.code()).expect("H3 error code fits in VarInt range");
    let _ = send_stream.reset(error);
}

/// チャンク列を順に送信し、途中失敗時は RESET_STREAM で閉じる
///
/// 途中で `send` が失敗したまま `SendStream` を drop すると、s2n-quic は
/// 暗黙に FIN を送る。すると先頭チャンクだけが届いた状態で正常終了したように
/// 見え、sans-I/O 層は全チャンクを消費済みで再送できない。失敗時は
/// `H3_INTERNAL_ERROR` で RESET_STREAM を送り、異常終了をピアへ伝える。
pub(crate) async fn send_chunks(
    send_stream: &mut s2n_quic::stream::SendStream,
    chunks: impl IntoIterator<Item = Bytes>,
) -> crate::Result<()> {
    for chunk in chunks {
        if let Err(err) = send_stream.send(chunk).await {
            // H3 エラーコードは全て VarInt 値域内のため変換は成功する
            let reset_error =
                s2n_quic::application::Error::new(shiguredo_http3::ErrorCode::InternalError.code())
                    .expect("H3 error code fits in VarInt range");
            let _ = send_stream.reset(reset_error);
            return Err(crate::Error::transport(err));
        }
    }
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
