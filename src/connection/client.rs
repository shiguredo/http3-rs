//! HTTP/3 クライアント接続

use crate::error::{Error, WtStreamResetError};
use crate::event::Event;
use crate::qpack::Header;
use crate::settings::Settings;
use crate::varint::VarInt;

use bytes::Bytes;

use super::{Connection, H3InitData, Role};

/// HTTP/3 クライアント接続
///
/// クライアント専用の API を提供。
#[derive(Debug)]
pub struct ClientConnection {
    inner: Connection,
}

impl ClientConnection {
    /// 新しいクライアント接続を作成
    pub fn new(settings: Settings) -> Self {
        Self {
            inner: Connection::new(Role::Client, settings),
        }
    }

    /// デフォルト設定でクライアント接続を作成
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

    /// リクエストを送信
    ///
    /// 新しいストリームを作成し、ヘッダーを送信。
    /// ストリーム ID を返す。
    ///
    /// `fin=true` の場合は送信方向クローズ (FIN) を設定する。FIN はデータが全て
    /// 消費された後に `get_stream_data` / `take_stream_data` を再度呼び出したときに
    /// 交付される (RFC 9114 Section 4.1)。
    ///
    /// 次に割り当てるストリーム ID に既に送受信の状態や QPACK ブロック状態を持つ
    /// ストリームがある場合は、`ConnectionError(StreamCreationError)` を返し、
    /// 接続を恒久エラー状態にする。この場合は接続を破棄する。QUIC ストリームを開いた直後に空の
    /// `feed_stream(stream_id, &[], false)` で登録したストリームは、受信状態を
    /// 持たないため同じ ID で置き換える。
    pub fn send_request(&mut self, headers: &[Header], fin: bool) -> Result<u64, Error> {
        self.inner.send_request(headers, fin)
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
    /// ローカルとピアが共に広告している版のうち最も優先度の高い版を返す。
    /// 本文版だけに対応するクライアントは SETTINGS_WT_ENABLED を送らないため、
    /// ローカルが SETTINGS_WT_ENABLED を広告せずピアが本文版のコードポイントを
    /// 広告している場合は本文版を返す (draft-ietf-webtrans-http3-17 Section 7.1)。
    ///
    /// ピアの SETTINGS を受信していない場合と、これらの条件で版が決まらない場合は
    /// `None` を返す。`None` は接続で使う版が決まらないことを意味するため、
    /// WebTransport セッションを開始してはならない。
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
    /// クライアントが自ら開いた WebTransport ストリームをセッションに関連付ける。
    /// 対象は下記の 2 種類:
    ///
    /// - **双方向 (bidi)**: ストリーム ID の下位 2 ビットが 0x00 (RFC 9000 Section 2.1)。
    ///   登録後は `feed_stream` に渡した受信データが WebTransport ストリームとして
    ///   処理され、`BidiStreamData` / `BidiStreamEnd` イベントが発火する
    ///   (draft-ietf-webtrans-http3-16 Section 4.3)
    /// - **単方向 (uni)**: ストリーム ID の下位 2 ビットが 0x02。ローカル uni は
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

    /// 0-RTT 再開時の前回接続のピア WebTransport SETTINGS を注入する
    ///
    /// draft-14 / 15 / 16 の 0-RTT 再開用である。0-RTT が受け入れられた接続でのみ
    /// 注入する (0-RTT を拒否した接続ではキャッシュした値を送信に使わない)。
    /// 詳細な条件は [`Connection::set_previous_wt_settings`] の rustdoc を参照。
    /// draft-17 を選択した接続ではこの値を使わないため、draft-17 の 0-RTT 再開では
    /// 注入しなくてよい。
    pub fn set_previous_wt_settings(&mut self, settings: crate::webtransport::Settings) {
        self.inner.set_previous_wt_settings(settings);
    }

    /// QUIC transport parameter に基づく WebTransport 前提条件を注入する
    ///
    /// WebTransport CONNECT 送信前に呼び出す必要がある。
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
    fn test_client_connection() {
        let mut client = ClientConnection::with_default_settings();
        client.set_control_stream_id(2).expect("test must succeed");

        let headers = vec![
            Header::new(b":method", b"GET").expect("test must succeed"),
            Header::new(b":path", b"/").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
        ];

        let stream_id = client
            .send_request(&headers, true)
            .expect("test must succeed");
        assert_eq!(stream_id, 0);
    }

    #[test]
    fn test_client_connection_register_local_wt_stream() {
        // クライアントの公開 API からローカル開始 WT ストリームを登録できる
        let mut client = ClientConnection::with_default_settings();
        client.set_control_stream_id(2).expect("test must succeed");
        let mut session = WtSession::new();
        session.state = WtSessionState::Established;
        client.inner.wt_sessions.insert(0, session);

        // stream_id=4 は 2 番目の client-initiated bidi stream
        client
            .register_local_wt_stream(0, 4)
            .expect("test must succeed");

        // 登録したストリームは送信方向に WT ヘッダーがあるため、
        // Reliable Size はヘッダー長 + オフセットになる
        assert_eq!(
            client
                .wt_stream_reset_reliable_size(4, 0)
                .expect("test must succeed"),
            3
        );
        assert_eq!(
            client
                .wt_stream_reset_reliable_size(4, 5)
                .expect("test must succeed"),
            8
        );
    }

    #[test]
    fn test_client_connection_wt_flow_control_capsules() {
        // フロー制御を宣言した設定でセッションを確立すると初期カプセルが生成される
        let mut client = ClientConnection::with_default_settings();
        client.set_control_stream_id(2).expect("test must succeed");

        let wt = crate::webtransport::Settings::new()
            .wt_initial_max_data(crate::VarInt::from_static(1024));
        let mut session = WtSession::new();
        session.state = WtSessionState::Established;
        session.flow_control_enabled = true;
        session.initialize_flow_control(&wt, true);
        client.inner.wt_sessions.insert(0, session);

        assert!(
            client.wt_session_flow_control_enabled(0),
            "フロー制御が有効になっていること"
        );
        assert!(
            !client.take_wt_pending_capsules(0).is_empty(),
            "初期フロー制御カプセルが取得できること"
        );
        assert!(
            client.take_wt_pending_capsules(0).is_empty(),
            "カプセルは取り出し後は空になること"
        );

        // データ消費を通知してもパニックしない
        client.wt_data_consumed(0, 10);
    }
}
