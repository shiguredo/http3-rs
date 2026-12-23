//! HTTP/3 イベント
//!
//! Connection から返されるイベントを定義。

use bytes::Bytes;

use crate::varint::VarInt;

/// WebTransport セッション終了時にリセットすべきストリームの情報
///
/// (draft-ietf-webtrans-http3-17 Section 6 / Section 4.4)
///
/// `reliable_size` は draft-ietf-quic-reliable-stream-reset の `RESET_STREAM_AT`
/// に渡す reliable size。送信方向に WebTransport データストリームの stream header
/// (stream type / signal value + session_id varint) が存在する場合だけ、
/// そのヘッダー長を含める。方向ごとの値は次のとおり。
///
/// - ローカル開始双方向 / ローカル開始単方向: WT ヘッダー長
///   (開始側であるローカルが、セッション終了までにヘッダーを送信済みであること)
/// - ピア開始双方向の応答方向: 0
///   (WT ヘッダーは双方向ストリームの開始側だけが送る。
///   draft-ietf-webtrans-http3-17 Section 4.3)
/// - バッファ済み双方向ストリーム: 0
///
/// この値は送信方向の `RESET_STREAM_AT` にだけ使う。STOP_SENDING には使わず、
/// 受信方向の中断対象は `WebTransportEvent::SessionClosed.stop_sending_streams`
/// で別に通知する。`reset_stream_at` transport parameter がネゴシエートされて
/// いない経路 (draft-02/07) では呼び出し側が通常の `RESET_STREAM` に
/// フォールバックすることを想定し、本フィールドは 0 でも構わない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WtStreamReset {
    /// QUIC ストリーム ID
    pub stream_id: u64,
    /// `RESET_STREAM_AT` の reliable size
    pub reliable_size: u64,
}

/// WebTransport イベント
///
/// WebTransport 関連のイベントを集約した enum。
/// `Event::WebTransport(WebTransportEvent)` として使用する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebTransportEvent {
    /// 双方向ストリーム開始
    /// (draft-ietf-webtrans-http3-15 Section 4.3)
    BidiStreamOpen {
        /// QUIC ストリーム ID
        stream_id: u64,
        /// WebTransport セッション ID
        session_id: u64,
    },
    /// 双方向ストリームデータ受信
    BidiStreamData {
        /// QUIC ストリーム ID
        stream_id: u64,
        /// データ
        data: Bytes,
    },
    /// 双方向ストリーム終了 (FIN 受信)
    BidiStreamEnd {
        /// QUIC ストリーム ID
        stream_id: u64,
    },
    /// 単方向ストリーム開始
    /// (draft-ietf-webtrans-http3-15 Section 4.2)
    UniStreamOpen {
        /// QUIC ストリーム ID
        stream_id: u64,
        /// WebTransport セッション ID
        session_id: u64,
    },
    /// 単方向ストリームデータ受信
    UniStreamData {
        /// QUIC ストリーム ID
        stream_id: u64,
        /// データ
        data: Bytes,
    },
    /// 単方向ストリーム終了 (FIN 受信)
    UniStreamEnd {
        /// QUIC ストリーム ID
        stream_id: u64,
    },
    /// セッション終了
    /// (draft-ietf-webtrans-http3-17 Section 6)
    ///
    /// セッションが終了した。送信方向の中断と受信方向の中断は別のリストで通知する。
    /// 双方向ストリームは両方のリストに含まれる。
    ///
    /// - `reset_streams`: `error_code` を使用して `RESET_STREAM_AT`
    ///   (`WtStreamReset::reliable_size` を伴う) を送信する対象。
    ///   ローカル開始双方向 / ローカル開始単方向 / ピア開始双方向を含む。
    ///   ピア開始単方向はローカルに送信方向がないため含まれない
    ///   (RFC 9000 Section 19.4 の STREAM_STATE_ERROR を避ける)。
    ///   送信方向が終端状態 (Data Recvd / Reset Recvd) のストリームには
    ///   RESET_STREAM / RESET_STREAM_AT を送ってはならない (スキップする)。
    ///   RFC 9000 Section 3.3 の MUST NOT。
    ///   `reset_stream_at` transport parameter がネゴシエートされていない経路では
    ///   通常の `RESET_STREAM` にフォールバックする。
    /// - `stop_sending_streams`: `error_code` を使用して STOP_SENDING を送信する
    ///   対象。ローカル開始双方向 / ピア開始双方向 / ピア開始単方向を含む。
    ///   ローカル開始単方向はローカルに受信方向がないため含まれない
    ///   (RFC 9000 Section 19.5 の STREAM_STATE_ERROR を避ける)。
    ///   エラーコードは `error_code` を共用する。
    ///   FIN を受信済みのストリームも含まれ得る。ピアから RESET_STREAM を
    ///   受信済みのストリームも含まれ得るが、統合層は RFC 9000 Section 3.3 に
    ///   従い、既に RESET_STREAM を受信したストリームには STOP_SENDING を
    ///   送ってはならない (スキップする)。受信完了済みのストリームは
    ///   スキップしてよい。
    ///
    /// ピア開始双方向ストリームの応答方向には WT ヘッダーがないため、
    /// `reset_streams` の `reliable_size` は 0 になる
    /// (draft-ietf-quic-reliable-stream-reset Section 4 の FRAME_ENCODING_ERROR を
    /// 避ける)。
    /// セッション終了ではアプリケーション指定オフセットを使わない。個別ストリームの
    /// 送信側中断では `Connection::wt_stream_reset_reliable_size` で計算する。
    SessionClosed {
        /// セッション ID (CONNECT ストリーム ID)
        session_id: u64,
        /// `RESET_STREAM_AT` を送信すべきストリーム情報の一覧
        ///
        /// 送信方向があるストリームだけを含む。双方向ストリームは
        /// `stop_sending_streams` にも含まれる。stream_id の昇順。
        reset_streams: Vec<WtStreamReset>,
        /// STOP_SENDING を送信すべきストリーム ID の一覧
        ///
        /// 受信方向があるストリームだけを含む。双方向ストリームは
        /// `reset_streams` にも含まれる。stream_id の昇順。エラーコードは
        /// `error_code` を共用する。
        stop_sending_streams: Vec<u64>,
        /// RESET_STREAM / STOP_SENDING に使用するエラーコード
        /// (WT_SESSION_GONE / WT_ALPN_ERROR 等)
        error_code: u64,
        /// WT_CLOSE_SESSION カプセルのアプリケーションエラーコード
        /// (draft-ietf-webtrans-http3-17 Section 6)
        /// WT_CLOSE_SESSION なしの終了 (FIN / RESET_STREAM) の場合は 0
        close_error_code: u32,
        /// WT_CLOSE_SESSION カプセルのエラーメッセージ
        /// (draft-ietf-webtrans-http3-17 Section 6)
        /// WT_CLOSE_SESSION なしの終了の場合は空文字列
        close_message: String,
    },
    /// セッション確立
    /// (draft-ietf-webtrans-http3-15 Section 3)
    ///
    /// CONNECT ストリームに 200 OK が返された。
    /// バッファリングされていたストリーム/データグラムがあれば配送される。
    SessionEstablished {
        /// セッション ID (CONNECT ストリーム ID)
        session_id: u64,
        /// フロー制御が有効かどうか (Section 5.1)
        ///
        /// 両端が SETTINGS でフロー制御を宣言した場合に `true`。
        /// `true` の場合、接続層がストリーム数/データ量の超過を検知し、
        /// WT_MAX_STREAMS / WT_MAX_DATA カプセルの生成を行う。
        flow_control_enabled: bool,
    },
    /// セッション draining
    /// (draft-ietf-webtrans-http3-15 Section 4.7)
    ///
    /// WT_DRAIN_SESSION カプセルを受信した。
    /// Section 4.7 では MAY continue だが、本実装はアプリ層の早期終了を促すため
    /// 新規ストリームやデータグラムの送信を拒否する。
    /// セッションは即座に終了しないが、グレースフルシャットダウンを開始する。
    SessionDraining {
        /// セッション ID (CONNECT ストリーム ID)
        session_id: u64,
    },
    /// フロー制御カプセル受信
    /// (draft-ietf-webtrans-http3-15 Section 5.6)
    ///
    /// CONNECT ストリーム上でフロー制御カプセルを受信した。
    /// 上位層は `webtransport::Session::process_capsule` に渡すこと。
    Capsule {
        /// WebTransport セッション ID
        session_id: u64,
        /// 受信した Capsule
        capsule: crate::webtransport::Capsule,
    },
    /// データグラム受信
    /// (draft-ietf-webtrans-http3-15 Section 4.5)
    ///
    /// QUIC DATAGRAM フレームから WebTransport データグラムを受信した。
    Datagram {
        /// WebTransport セッション ID
        session_id: u64,
        /// データグラムペイロード
        payload: Bytes,
    },
    /// データストリームのリセット受信またはローカル検出の破棄
    /// (draft-ietf-webtrans-http3-17 Section 4.4)
    ///
    /// WebTransport セッションに属するデータストリームに対して
    /// RESET_STREAM もしくは RESET_STREAM_AT を受信した、またはローカル検出の
    /// 破棄を行った。アプリケーション層はセッション ID と application error code を
    /// もとにアプリへ通知すること。
    ///
    /// 受信した Reliable Size はこのイベントに含めない。理由は次のとおり。
    ///
    /// - draft-ietf-webtrans-http3-17 Section 4.4 は送信者に
    ///   `RESET_STREAM_AT` と Reliable Size の設定を要求するが、受信者へ
    ///   受信した Reliable Size を引き渡すことは要求していない
    /// - 固定依存の QUIC ライブラリは受信した Reliable Size を公開していない。
    ///   値を供給できる経路がないフィールドを公開 API に追加しても、
    ///   ライブラリとして動作を保証できないため追加しない
    /// - Reliable Size は送信方向に WT ヘッダーがある場合だけヘッダー長を含み、
    ///   0 も有効値である。複数の `RESET_STREAM_AT` / `RESET_STREAM` では
    ///   最小値だけが有効であり、単純な対称フィールドとして扱えない
    ///   (draft-ietf-quic-reliable-stream-reset-11 Section 5 / Section 5.2)
    ///
    /// `WebTransportEvent::SessionClosed.reset_streams` の
    /// `WtStreamReset::reliable_size` は送信方向の `RESET_STREAM_AT` に設定する
    /// 値であり、本イベントの受信通知とは役割が異なる。
    /// `SessionClosed.stop_sending_streams` も STOP_SENDING の送信指示であり、
    /// 受信した Reliable Size ではない。
    ///
    /// 将来、固定依存の QUIC ライブラリが受信 Reliable Size を公開し、
    /// 受信アプリが宣言値そのものを必要とするユースケースが生じた場合は、
    /// 本イベントへのフィールド追加と `Connection::stream_reset` の引数追加を
    /// 破壊的変更として許容して再検討する。
    StreamReset {
        /// WebTransport セッション ID
        session_id: u64,
        /// QUIC ストリーム ID
        stream_id: u64,
        /// QUIC application error code
        error_code: u64,
        /// QUIC RESET_STREAM / RESET_STREAM_AT の Final Size
        /// (RFC 9000 Section 19.4 / draft-ietf-quic-reliable-stream-reset-11
        /// Section 4)
        ///
        /// ピアから `RESET_STREAM` / `RESET_STREAM_AT` を受信し、Final Size を
        /// 取得できた場合、ピアが送信方向に WT ヘッダーを送っていれば、この値は
        /// stream header (stream type / signal value + session_id varint) の
        /// バイト数以上になる。ローカル開始双方向ストリームの応答方向では
        /// ピアは WT ヘッダーを送らないため、この限りではない
        /// (draft-ietf-webtrans-http3-17 Section 4.3)。
        ///
        /// 0 は、QUIC ライブラリが Final Size を公開しない場合、バイトを
        /// 送っていない実際の Final Size 0、ローカル検出の破棄のいずれかを表し、
        /// これらを区別できない (RFC 9000 Section 4.5)。
        final_size: u64,
    },
    /// データストリームへの STOP_SENDING 受信
    /// (draft-ietf-webtrans-http3-17 Section 4.4)
    StreamStopSending {
        /// WebTransport セッション ID
        session_id: u64,
        /// QUIC ストリーム ID
        stream_id: u64,
        /// QUIC application error code
        error_code: u64,
    },
    /// バッファリング拒否
    /// (draft-ietf-webtrans-http3-16 Section 4.6)
    ///
    /// 保留していた WebTransport ストリームを WT 経路で処理できないため、
    /// `error_code` を使用して RESET_STREAM / STOP_SENDING を送信すること。
    /// 発火要因:
    /// - バッファリング上限 (ストリーム数 / データ量) を超えた
    /// - セッションが終了済み (`WT_SESSION_GONE` エラーコードで発火する場合あり)
    /// - ピアの SETTINGS が WebTransport 非対応で、保留していた bidi ストリームを
    ///   WT 経路に流せない
    BufferedStreamRejected {
        /// 拒否されたストリーム ID
        stream_id: u64,
        /// RESET_STREAM / STOP_SENDING に使用するエラーコード (WT_BUFFERED_STREAM_REJECTED)
        error_code: u64,
    },
}

impl WebTransportEvent {
    /// ストリーム ID を取得 (存在する場合)
    pub fn stream_id(&self) -> Option<u64> {
        match self {
            Self::BidiStreamOpen { stream_id, .. }
            | Self::BidiStreamData { stream_id, .. }
            | Self::BidiStreamEnd { stream_id }
            | Self::UniStreamOpen { stream_id, .. }
            | Self::UniStreamData { stream_id, .. }
            | Self::UniStreamEnd { stream_id }
            | Self::StreamReset { stream_id, .. }
            | Self::StreamStopSending { stream_id, .. }
            | Self::BufferedStreamRejected { stream_id, .. } => Some(*stream_id),
            Self::SessionClosed { session_id, .. }
            | Self::SessionEstablished { session_id, .. }
            | Self::SessionDraining { session_id }
            | Self::Capsule { session_id, .. }
            | Self::Datagram { session_id, .. } => Some(*session_id),
        }
    }
}

/// HTTP/3 イベント
#[derive(Clone, PartialEq, Eq)]
pub enum Event {
    /// SETTINGS フレーム受信
    SettingsReceived {
        /// ピアから受信した H3 設定
        settings: crate::settings::Settings,
        /// ピアから受信した WebTransport 設定
        wt_settings: Option<crate::webtransport::settings::Settings>,
    },
    /// ヘッダー受信開始
    HeadersBegin {
        /// ストリーム ID
        stream_id: u64,
    },
    /// 個別ヘッダー受信
    Header {
        /// ストリーム ID
        stream_id: u64,
        /// ヘッダー名
        name: Vec<u8>,
        /// ヘッダー値
        value: Vec<u8>,
        /// N ビット (never-indexed)
        ///
        /// RFC 9204 Section 4.5.4 / RFC 7541 Section 6.2.2。true の場合、
        /// このヘッダーは中間プロキシで圧縮してはならない。中継する場合は
        /// `Header::with_never_indexed(true)` で再構築し、Indexed Field Line
        /// に変換しないこと。
        never_indexed: bool,
    },
    /// ヘッダー受信完了
    HeadersEnd {
        /// ストリーム ID
        stream_id: u64,
    },
    /// データ受信
    Data {
        /// ストリーム ID
        stream_id: u64,
        /// データ
        data: Bytes,
    },
    /// ストリーム終了
    StreamEnd {
        /// ストリーム ID
        stream_id: u64,
    },
    /// ストリームリセット (RESET_STREAM 受信またはローカル検出の破棄)
    ///
    /// ローカル検出の破棄で `Connection::stream_reset` を呼んだ場合も発行される。
    /// 登録済みの WebTransport の CONNECT / データストリームでは
    /// `WebTransportEvent::SessionClosed` / `WebTransportEvent::StreamReset` が
    /// 発行され、このイベントは発行されない。deferred 中の CONNECT、終了済み
    /// セッション、バッファ済みストリームではどちらも発行されない。
    StreamReset {
        /// ストリーム ID
        stream_id: u64,
        /// エラーコード
        error_code: u64,
    },
    /// 送信停止要求 (STOP_SENDING 受信)
    StopSending {
        /// ストリーム ID
        stream_id: u64,
        /// エラーコード
        error_code: u64,
    },
    /// GOAWAY 受信
    GoawayReceived {
        /// GOAWAY で指定された ID (RFC 9000 Section 16 の VarInt)
        ///
        /// ロール依存: クライアント受信なら request stream ID、
        /// サーバー受信なら push ID。
        id: VarInt,
    },
    /// WebTransport イベント
    WebTransport(WebTransportEvent),
}

impl core::fmt::Debug for Event {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::SettingsReceived {
                settings,
                wt_settings,
            } => f
                .debug_struct("SettingsReceived")
                .field("settings", settings)
                .field("wt_settings", wt_settings)
                .finish(),
            Self::HeadersBegin { stream_id } => f
                .debug_struct("HeadersBegin")
                .field("stream_id", stream_id)
                .finish(),
            Self::Header {
                stream_id,
                name,
                value,
                never_indexed,
            } => {
                // 機密ヘッダーの値はログやエラーメッセージに残さないよう伏せる。
                // `Header` の `Debug` と同じ判定を使う。
                let value: std::borrow::Cow<'_, str> =
                    if crate::qpack::is_sensitive_header_name(name) {
                        std::borrow::Cow::Borrowed("<redacted>")
                    } else {
                        String::from_utf8_lossy(value)
                    };
                f.debug_struct("Header")
                    .field("stream_id", stream_id)
                    .field("name", &String::from_utf8_lossy(name))
                    .field("value", &value)
                    .field("never_indexed", never_indexed)
                    .finish()
            }
            Self::HeadersEnd { stream_id } => f
                .debug_struct("HeadersEnd")
                .field("stream_id", stream_id)
                .finish(),
            Self::Data { stream_id, data } => f
                .debug_struct("Data")
                .field("stream_id", stream_id)
                .field("data", data)
                .finish(),
            Self::StreamEnd { stream_id } => f
                .debug_struct("StreamEnd")
                .field("stream_id", stream_id)
                .finish(),
            Self::StreamReset {
                stream_id,
                error_code,
            } => f
                .debug_struct("StreamReset")
                .field("stream_id", stream_id)
                .field("error_code", error_code)
                .finish(),
            Self::StopSending {
                stream_id,
                error_code,
            } => f
                .debug_struct("StopSending")
                .field("stream_id", stream_id)
                .field("error_code", error_code)
                .finish(),
            Self::GoawayReceived { id } => {
                f.debug_struct("GoawayReceived").field("id", id).finish()
            }
            Self::WebTransport(event) => f.debug_tuple("WebTransport").field(event).finish(),
        }
    }
}

impl Event {
    /// ストリーム ID を取得 (存在する場合)
    pub fn stream_id(&self) -> Option<u64> {
        match self {
            Self::HeadersBegin { stream_id }
            | Self::Header { stream_id, .. }
            | Self::HeadersEnd { stream_id }
            | Self::Data { stream_id, .. }
            | Self::StreamEnd { stream_id }
            | Self::StreamReset { stream_id, .. }
            | Self::StopSending { stream_id, .. } => Some(*stream_id),
            Self::WebTransport(wt) => wt.stream_id(),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_event_stream_id() {
        let event = Event::HeadersBegin { stream_id: 4 };
        assert_eq!(event.stream_id(), Some(4));

        let event = Event::SettingsReceived {
            settings: crate::settings::Settings::new(),
            wt_settings: None,
        };
        assert_eq!(event.stream_id(), None);
    }

    #[test]
    fn test_webtransport_event_stream_id() {
        // stream_id フィールドを持つバリアント
        let wt = WebTransportEvent::BidiStreamOpen {
            stream_id: 10,
            session_id: 0,
        };
        assert_eq!(wt.stream_id(), Some(10));

        // session_id フィールドを持つバリアント
        let wt = WebTransportEvent::SessionEstablished {
            session_id: 20,
            flow_control_enabled: false,
        };
        assert_eq!(wt.stream_id(), Some(20));

        // Event::WebTransport 経由で取得
        let event = Event::WebTransport(WebTransportEvent::UniStreamEnd { stream_id: 30 });
        assert_eq!(event.stream_id(), Some(30));
    }

    #[test]
    fn test_event_header_debug_redacts_sensitive_value() {
        // 機密ヘッダーの値は Debug 出力に含めない
        let event = Event::Header {
            stream_id: 0,
            name: b"cookie".to_vec(),
            value: b"session=secret".to_vec(),
            never_indexed: false,
        };
        let debug = format!("{event:?}");
        assert!(
            !debug.contains("session=secret"),
            "Cookie の値が Debug 出力に含まれないこと: {debug}"
        );
        assert!(
            debug.contains("<redacted>"),
            "Cookie の値が伏せられていること: {debug}"
        );

        let event = Event::Header {
            stream_id: 0,
            name: b"authorization".to_vec(),
            value: b"Bearer secret-token".to_vec(),
            never_indexed: false,
        };
        let debug = format!("{event:?}");
        assert!(
            !debug.contains("secret-token"),
            "Authorization の値が Debug 出力に含まれないこと: {debug}"
        );

        // QPACK デコーダー経路では大文字の機密ヘッダー名も到達し得るため、
        // 大文字小文字を無視して値を伏せること。
        let event = Event::Header {
            stream_id: 0,
            name: b"AUTHORIZATION".to_vec(),
            value: b"Bearer secret-token".to_vec(),
            never_indexed: false,
        };
        let debug = format!("{event:?}");
        assert!(
            !debug.contains("secret-token"),
            "大文字 AUTHORIZATION の値が Debug 出力に含まれないこと: {debug}"
        );
        assert!(
            debug.contains("<redacted>"),
            "大文字 AUTHORIZATION の値が伏せられていること: {debug}"
        );
    }

    #[test]
    fn test_event_header_debug_keeps_non_sensitive_value() {
        // 機密でないヘッダーの値はデバッグ用にそのまま出力する
        let event = Event::Header {
            stream_id: 0,
            name: b"x-test".to_vec(),
            value: b"hello".to_vec(),
            never_indexed: false,
        };
        let debug = format!("{event:?}");
        assert!(
            debug.contains("hello"),
            "機密でないヘッダーの値は表示されること: {debug}"
        );
    }

    #[test]
    fn test_event_header_debug_shows_never_indexed() {
        // N ビット (never-indexed) は中継時の圧縮可否を決めるため、
        // Debug 出力からも読み取れること。
        let event = Event::Header {
            stream_id: 0,
            name: b"x-test".to_vec(),
            value: b"hello".to_vec(),
            never_indexed: true,
        };
        let debug = format!("{event:?}");
        assert!(
            debug.contains("never_indexed: true"),
            "N=1 が Debug 出力に表示されること: {debug}"
        );
    }
}
