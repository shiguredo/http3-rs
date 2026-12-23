//! HTTP/3 サーバー接続

use crate::error::{Error, WtStreamResetError};
use crate::event::Event;
use crate::qpack::Header;
use crate::settings::Settings;
use crate::varint::VarInt;

use bytes::Bytes;

use super::{Connection, H3InitData, Role};

/// HTTP/3 サーバー接続
///
/// サーバー専用の API を提供。
#[derive(Debug)]
pub struct ServerConnection {
    inner: Connection,
}

impl ServerConnection {
    /// 新しいサーバー接続を作成
    pub fn new(settings: Settings) -> Self {
        Self {
            inner: Connection::new(Role::Server, settings),
        }
    }

    /// デフォルト設定でサーバー接続を作成
    pub fn with_default_settings() -> Self {
        Self::new(Settings::default())
    }

    /// 制御ストリーム ID を設定
    ///
    /// 制御ストリームは 1 つのみ許可される (RFC 9114 Section 6.2.1)。
    pub fn set_control_stream_id(&mut self, stream_id: u64) -> Result<(), Error> {
        self.inner.set_control_stream_id(stream_id)
    }

    /// 制御ストリーム・QPACK encoder/decoder ストリームを一括で初期化する
    pub fn init_h3_streams(
        &mut self,
        control_stream_id: u64,
        encoder_stream_id: u64,
        decoder_stream_id: u64,
    ) -> Result<H3InitData, Error> {
        self.inner
            .init_h3_streams(control_stream_id, encoder_stream_id, decoder_stream_id)
    }

    /// QUIC からストリームデータを受信
    pub fn feed_stream(&mut self, stream_id: u64, data: &[u8], fin: bool) -> Result<(), Error> {
        self.inner.feed_stream(stream_id, data, fin)
    }

    /// QUIC からストリームデータを `Bytes` として受信
    ///
    /// リクエスト/レスポンスストリームでは入力をコピーせず保持し、
    /// フレームペイロードもゼロコピーで取り出す。
    pub fn feed_stream_bytes(
        &mut self,
        stream_id: u64,
        data: Bytes,
        fin: bool,
    ) -> Result<(), Error> {
        self.inner.feed_stream_bytes(stream_id, data, fin)
    }

    /// 受信ボディの累積上限を設定する
    ///
    /// 既に作成済みのリクエストストリームにも即座に反映する。
    /// 上限を超えた DATA を受信した接続は `H3_EXCESSIVE_LOAD` で閉じる。
    pub fn set_max_received_body_size(&mut self, size: u64) {
        self.inner.set_max_received_body_size(size);
    }

    /// 受信バッファの上限を設定する
    ///
    /// 既に作成済みのリクエストストリームにも即座に反映する。
    pub fn set_max_receive_buffer_size(&mut self, size: usize) {
        self.inner.set_max_receive_buffer_size(size);
    }

    /// 受信バッファの上限を取得する
    pub fn max_receive_buffer_size(&self) -> usize {
        self.inner.max_receive_buffer_size()
    }

    /// QPACK の encoded field section 長の実装上限を設定する
    ///
    /// 既に作成済みのリクエストストリームにも即座に反映する。
    pub fn set_max_qpack_encoded_field_section_size(&mut self, size: usize) {
        self.inner.set_max_qpack_encoded_field_section_size(size);
    }

    /// QPACK の encoded field section 長の実装上限を取得する
    pub fn max_qpack_encoded_field_section_size(&self) -> usize {
        self.inner.max_qpack_encoded_field_section_size()
    }

    /// QPACK の文字列長の実装上限を設定する
    pub fn set_max_qpack_string_length(&mut self, size: usize) {
        self.inner.set_max_qpack_string_length(size);
    }

    /// QPACK の文字列長の実装上限を取得する
    pub fn max_qpack_string_length(&self) -> usize {
        self.inner.max_qpack_string_length()
    }

    /// イベントを取得
    ///
    /// `Connection::poll_event` と同じ契約。ストリームエラーは
    /// `StreamErrorWithId` として返り、呼び出し側は対象ストリームを
    /// `stream_reset` で破棄する。
    pub fn poll_event(&mut self) -> Result<Option<Event>, Error> {
        self.inner.poll_event()
    }

    /// イベントキューの全イベントを取り出す
    ///
    /// キュー内の全イベントを `Vec` として返し、キューを空にする。
    /// `Connection::drain_events` と同じ契約。
    pub fn drain_events(&mut self) -> Result<Vec<Event>, Error> {
        self.inner.drain_events()
    }

    /// 送信可能なストリームを取得
    pub fn writable_streams(&self) -> impl Iterator<Item = u64> + '_ {
        self.inner.writable_streams()
    }

    /// ストリームの送信データを取得
    ///
    /// FIN はデータが全て消費された後の追加呼び出しで `(空, fin=true)` として交付され、
    /// 交付後は取得できない (FIN は 1 回だけ交付される)。(RFC 9114 Section 4.1)
    pub fn get_stream_data(&mut self, stream_id: u64) -> Option<(&[u8], bool)> {
        self.inner.get_stream_data(stream_id)
    }

    /// ストリームデータを取得して内部バッファから消費する
    ///
    /// FIN を設定していないストリームでは送信バッファの全データが 1 回の呼び出しで返る。
    /// FIN を設定済みのストリームでは、データが全て返った後の追加呼び出しで
    /// `(空, fin=true)` が返り、FIN 交付後は `None` を返す (FIN は 1 回だけ交付される)。
    /// 送信方向クローズ (FIN) を QUIC 層へ渡すためにはデータ消費後にもう一度呼び出すこと
    /// (RFC 9114 Section 4.1)。
    pub fn take_stream_data(&mut self, stream_id: u64) -> Option<(Bytes, bool)> {
        self.inner.take_stream_data(stream_id)
    }

    /// ストリームの送信データを消費
    pub fn consume_stream_data(&mut self, stream_id: u64, len: usize) {
        self.inner.consume_stream_data(stream_id, len);
    }

    /// レスポンスを送信
    ///
    /// 指定されたストリームにヘッダーを送信。
    ///
    /// `fin=true` の場合は送信方向クローズ (FIN) を設定する。FIN はデータが全て
    /// 消費された後に `get_stream_data` / `take_stream_data` を再度呼び出したときに
    /// 交付される (RFC 9114 Section 4.1)。
    ///
    /// WebTransport CONNECT に対する 2xx レスポンスでは、セッション確立時に
    /// バッファリング済みカプセルの検証に失敗した場合
    /// `Error::StreamError(ErrorCode::MessageError)` (H3_MESSAGE_ERROR) を返す。
    /// エラー時は encode 済みのレスポンスがストリームの送信バッファに残るため
    /// `take_stream_data` で取り出さず、必ず該当ストリームを H3_MESSAGE_ERROR で
    /// reset して破棄すること (draft-ietf-webtrans-http3-16 Section 6)。
    pub fn send_response(
        &mut self,
        stream_id: u64,
        headers: &[Header],
        fin: bool,
    ) -> Result<(), Error> {
        self.inner.send_response(stream_id, headers, fin)
    }

    /// ボディを送信
    ///
    /// `fin=true` の場合は送信方向クローズ (FIN) を設定する。FIN はデータが全て
    /// 消費された後に `get_stream_data` / `take_stream_data` を再度呼び出したときに
    /// 交付される (RFC 9114 Section 4.1)。
    pub fn send_body(&mut self, stream_id: u64, data: &[u8], fin: bool) -> Result<(), Error> {
        self.inner.send_body(stream_id, data, fin)
    }

    /// `Bytes` を所有権ごと受け取ってボディを送信
    ///
    /// 大きなペイロードでは DATA フレームのヘッダーだけを小さくエンコードし、
    /// ペイロードの `Bytes` はコピーせず送信バッファへ積む。送信データは
    /// `take_stream_data` または `get_stream_data` でチャンク単位に取り出す。
    pub fn send_body_bytes(&mut self, stream_id: u64, data: Bytes, fin: bool) -> Result<(), Error> {
        self.inner.send_body_bytes(stream_id, data, fin)
    }

    /// ピア設定を取得
    pub fn peer_settings(&self) -> Option<&Settings> {
        self.inner.peer_settings()
    }

    /// ローカル設定を取得
    pub fn local_settings(&self) -> &Settings {
        self.inner.local_settings()
    }

    /// 接続単位で選択した WebTransport のドラフト版を返す
    ///
    /// 次の順で決める (draft-ietf-webtrans-http3-17 Section 7.1)。
    /// - クライアントが本文版のコードポイントを広告し、ローカルも本文版に
    ///   対応していれば本文版
    /// - そうでなければ対応する旧 ID のうち最も優先度の高い版
    /// - どちらもなければ、ローカルが本文版に対応していれば本文版
    ///
    /// `None` を返すのは、クライアントの SETTINGS を受信していない場合と、
    /// ローカルが本文版に対応せず交差する版もない場合。
    /// ローカルが SETTINGS_WT_ENABLED を広告している場合、`None` は接続で使う版を
    /// 決められないことを意味するため、WebTransport セッションを受理してはならない
    /// (draft-ietf-webtrans-http3-17 Section 7.1)。SETTINGS_WT_ENABLED を広告しない
    /// サーバー (draft-02 / 07 / 14) では、版が未確定のまま受理する
    /// (交差なし = 非対応という仕様からの意図的な逸脱)。
    /// 将来のドラフトで変更される可能性がある
    pub fn negotiated_wt_draft_version(&self) -> Option<crate::webtransport::DraftVersion> {
        self.inner.negotiated_wt_draft_version()
    }

    /// GOAWAY を送信
    pub fn send_goaway(&mut self, id: VarInt) -> Result<(), Error> {
        self.inner.send_goaway(id)
    }

    /// ストリームをリセット (RESET_STREAM)
    ///
    /// ローカル検出の破棄にも使う。`Connection::stream_reset` の契約を参照。
    pub fn stream_reset(
        &mut self,
        stream_id: u64,
        error_code: u64,
        final_size: u64,
    ) -> Result<(), Error> {
        self.inner.stream_reset(stream_id, error_code, final_size)
    }

    /// ストリームの送信停止を要求 (STOP_SENDING)
    pub fn stop_sending(&mut self, stream_id: u64, error_code: u64) -> Result<(), Error> {
        self.inner.stop_sending(stream_id, error_code)
    }

    /// QUIC DATAGRAM フレームのペイロードを受信
    ///
    /// (draft-ietf-webtrans-http3-15 Section 4.5)
    pub fn feed_datagram(&mut self, data: &[u8]) -> Result<(), Error> {
        self.inner.feed_datagram(data)
    }

    /// WebTransport データグラムを送信用にエンコードする
    ///
    /// (draft-ietf-webtrans-http3-15 Section 4.5)
    pub fn send_datagram(&self, session_id: u64, payload: &[u8]) -> Result<Bytes, Error> {
        self.inner.send_datagram(session_id, payload)
    }

    /// WebTransport データグラムを `Bytes` の所有権ごと受け取って送信用にエンコードする
    ///
    /// 入力をコピーせずにデータグラムを構築する。
    /// (draft-ietf-webtrans-http3-15 Section 4.5)
    pub fn send_datagram_bytes(&self, session_id: u64, payload: Bytes) -> Result<Bytes, Error> {
        self.inner.send_datagram_bytes(session_id, payload)
    }

    /// ローカル開始の WebTransport ストリームを登録する
    ///
    /// サーバーが自ら開いた WebTransport ストリームをセッションに関連付ける。
    /// 対象は下記の 2 種類:
    ///
    /// - **双方向 (bidi)**: ストリーム ID の下位 2 ビットが 0x01 (RFC 9000 Section 2.1)。
    ///   登録後は `feed_stream` に渡した受信データが WebTransport ストリームとして
    ///   処理され、`BidiStreamData` / `BidiStreamEnd` イベントが発火する
    ///   (draft-ietf-webtrans-http3-16 Section 4.3)
    /// - **単方向 (uni)**: ストリーム ID の下位 2 ビットが 0x03。ローカル uni は
    ///   送信専用でピアからは STOP_SENDING のみ届く。登録することで
    ///   `WebTransportEvent::StreamStopSending` (セッション ID 付き) として通知される
    ///   (draft-ietf-webtrans-http3-16 Section 4.4)
    ///
    /// ストリームを開いた直後に呼び出すこと。
    pub fn register_local_wt_stream(
        &mut self,
        session_id: u64,
        stream_id: u64,
    ) -> Result<(), Error> {
        self.inner.register_local_wt_stream(session_id, stream_id)
    }

    /// WebTransport データストリームの送信側リセットで使う Reliable Size を計算する
    ///
    /// [`Connection::wt_stream_reset_reliable_size`] と同じ条件で計算する。
    pub fn wt_stream_reset_reliable_size(
        &self,
        stream_id: u64,
        offset: u64,
    ) -> Result<u64, WtStreamResetError> {
        self.inner.wt_stream_reset_reliable_size(stream_id, offset)
    }

    /// QUIC transport parameter に基づく WebTransport 前提条件を注入する
    ///
    /// WebTransport CONNECT 受信処理前に呼び出す必要がある。
    /// (draft-ietf-webtrans-http3-15 Section 3.1)
    pub fn set_webtransport_transport_verified(
        &mut self,
        max_datagram_frame_size_nonzero: bool,
        reset_stream_at_supported: bool,
    ) -> Result<(), Error> {
        self.inner.set_webtransport_transport_verified(
            max_datagram_frame_size_nonzero,
            reset_stream_at_supported,
        )
    }

    /// WebTransport セッションのデータ消費を通知する
    ///
    /// (draft-ietf-webtrans-http3-15 Section 5.6)
    pub fn wt_data_consumed(&mut self, session_id: u64, bytes: u64) {
        self.inner.wt_data_consumed(session_id, bytes);
    }

    /// WebTransport セッションの送信待ちカプセルを取り出す
    ///
    /// 取り出したカプセルは DATA フレームに包んで CONNECT ストリームへ送信すること。
    /// (draft-ietf-webtrans-http3-15 Section 5.6)
    pub fn take_wt_pending_capsules(
        &mut self,
        session_id: u64,
    ) -> Vec<crate::webtransport::Capsule> {
        self.inner.take_wt_pending_capsules(session_id)
    }

    /// WebTransport セッションのフロー制御が有効かどうかを取得する
    pub fn wt_session_flow_control_enabled(&self, session_id: u64) -> bool {
        self.inner.wt_session_flow_control_enabled(session_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::wt_types::{WtSession, WtSessionState};

    #[test]
    fn test_server_connection() {
        let mut server = ServerConnection::with_default_settings();
        server.set_control_stream_id(3).expect("test must succeed");

        // 制御ストリームの送信データを取得
        let (data, fin) = server.get_stream_data(3).expect("test must succeed");
        assert!(!data.is_empty());
        assert!(!fin);
    }

    #[test]
    fn test_server_receive_request() {
        let server = ServerConnection::with_default_settings();

        // テスト: サーバーがリクエストを受信できることを確認
        assert!(server.peer_settings().is_none()); // SETTINGS 未受信
    }

    #[test]
    fn test_server_connection_register_local_wt_stream() {
        // サーバーの公開 API からローカル開始 WT ストリームを登録できる
        let mut server = ServerConnection::with_default_settings();
        server.set_control_stream_id(3).expect("test must succeed");
        let mut session = WtSession::new();
        session.state = WtSessionState::Established;
        server.inner.wt_sessions.insert(0, session);

        // stream_id=1 は 1 番目の server-initiated bidi stream
        server
            .register_local_wt_stream(0, 1)
            .expect("test must succeed");

        // 登録したストリームは送信方向に WT ヘッダーがあるため、
        // Reliable Size はヘッダー長 + オフセットになる
        assert_eq!(
            server
                .wt_stream_reset_reliable_size(1, 0)
                .expect("test must succeed"),
            3
        );
        assert_eq!(
            server
                .wt_stream_reset_reliable_size(1, 7)
                .expect("test must succeed"),
            10
        );
    }

    #[test]
    fn test_server_connection_wt_flow_control_capsules() {
        // フロー制御を宣言した設定でセッションを確立すると初期カプセルが生成される
        let mut server = ServerConnection::with_default_settings();
        server.set_control_stream_id(3).expect("test must succeed");

        let wt = crate::webtransport::Settings::new()
            .wt_initial_max_data(crate::VarInt::from_static(1024));
        let mut session = WtSession::new();
        session.state = WtSessionState::Established;
        session.flow_control_enabled = true;
        session.initialize_flow_control(&wt, true);
        server.inner.wt_sessions.insert(0, session);

        assert!(
            server.wt_session_flow_control_enabled(0),
            "フロー制御が有効になっていること"
        );
        assert!(
            !server.take_wt_pending_capsules(0).is_empty(),
            "初期フロー制御カプセルが取得できること"
        );

        // データ消費を通知してもパニックしない
        server.wt_data_consumed(0, 10);
    }
}
