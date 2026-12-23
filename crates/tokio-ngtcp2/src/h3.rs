//! QUIC (shiguredo_ngtcp2_tokio) と HTTP/3 (shiguredo_http3) をつなぐ処理
//!
//! QUIC のイベントを HTTP/3 の状態機械に流し込み、HTTP/3 が生成した
//! ストリームデータを QUIC に書き戻す。クライアントとサーバーで共通の処理を
//! ここに集約する。

use std::collections::{HashSet, VecDeque};
use std::time::Duration;

use bytes::Bytes;
use shiguredo_http3::webtransport::DraftVersion;
use shiguredo_http3::{ClientConnection, Event, Header, ServerConnection, Settings};
use shiguredo_ngtcp2_tokio::{
    AcceptedConnection, ClientConnection as QuicClientConnection, ConnectionEvent, StreamId,
};

use crate::{Error, Result};

/// QUIC 接続への参照
///
/// クライアント (`ClientConnection`) とサーバー (`AcceptedConnection`) は
/// 同じ操作を提供するが共通の型を持たないため、列挙型でまとめる。
pub(crate) enum QuicConnectionRef<'a> {
    /// クライアント接続
    Client(&'a mut QuicClientConnection),
    /// サーバー接続
    Server(&'a mut AcceptedConnection),
}

impl QuicConnectionRef<'_> {
    /// 未処理のイベントを 1 つ取り出す
    pub(crate) fn poll_event(&mut self) -> Option<ConnectionEvent> {
        match self {
            Self::Client(conn) => conn.poll_event(),
            Self::Server(conn) => conn.poll_event(),
        }
    }

    /// 接続が閉じているか
    pub(crate) fn is_closed(&self) -> bool {
        match self {
            Self::Client(conn) => conn.is_closed(),
            Self::Server(conn) => conn.is_closed(),
        }
    }

    /// 送信待ちのデータが残っているか
    pub(crate) fn has_pending_data(&self) -> bool {
        match self {
            Self::Client(conn) => conn.has_pending_data(),
            Self::Server(conn) => conn.has_pending_data(),
        }
    }

    /// ストリームをリセットする (RESET_STREAM)
    pub(crate) fn reset_stream(&mut self, stream_id: StreamId, error_code: u64) -> Result<()> {
        match self {
            Self::Client(conn) => conn.reset_stream(stream_id, error_code)?,
            Self::Server(conn) => conn.reset_stream(stream_id, error_code)?,
        }
        Ok(())
    }

    /// 受信方向の読み取りを中断する (STOP_SENDING)
    pub(crate) fn stop_sending(&mut self, stream_id: StreamId, error_code: u64) -> Result<()> {
        match self {
            Self::Client(conn) => conn.stop_sending(stream_id, error_code)?,
            Self::Server(conn) => conn.stop_sending(stream_id, error_code)?,
        }
        Ok(())
    }

    /// ストリームにデータを書き込む
    pub(crate) fn write_stream(
        &mut self,
        stream_id: StreamId,
        data: &[u8],
        fin: bool,
    ) -> Result<()> {
        match self {
            Self::Client(conn) => conn.write_stream(stream_id, data, fin)?,
            Self::Server(conn) => conn.write_stream(stream_id, data, fin)?,
        };
        Ok(())
    }

    /// ストリームのフロー制御クレジットを進める
    ///
    /// ストリームが既に閉じている場合のエラーは無視する。
    pub(crate) fn extend_max_stream_offset(&mut self, stream_id: StreamId, consumed: u64) {
        let result = match self {
            Self::Client(conn) => conn.extend_max_stream_offset(stream_id, consumed),
            Self::Server(conn) => conn.extend_max_stream_offset(stream_id, consumed),
        };
        let _ = result;
    }

    /// 単方向ストリームを開く
    pub(crate) fn open_uni_stream(&mut self) -> Result<StreamId> {
        let stream_id = match self {
            Self::Client(conn) => conn.open_uni_stream()?,
            Self::Server(conn) => conn.open_uni_stream()?,
        };
        Ok(stream_id)
    }

    /// 送信待ちのデータを書き出す
    pub(crate) async fn flush(&mut self) -> Result<()> {
        match self {
            Self::Client(conn) => conn.flush().await?,
            Self::Server(conn) => conn.flush().await?,
        }
        Ok(())
    }

    /// イベントを 1 つ待つ
    pub(crate) async fn recv_event(&mut self) -> Result<ConnectionEvent> {
        let event = match self {
            Self::Client(conn) => conn.recv_event().await?,
            Self::Server(conn) => conn.recv_event().await?,
        };
        Ok(event)
    }

    /// データグラムを送信する
    pub(crate) async fn send_datagram(&mut self, data: &[u8]) -> Result<()> {
        match self {
            Self::Client(conn) => conn.send_datagram(data).await?,
            Self::Server(conn) => conn.send_datagram(data).await?,
        }
        Ok(())
    }

    /// ピアが DATAGRAM を受理するか
    pub(crate) fn can_send_datagram(&self) -> bool {
        match self {
            Self::Client(conn) => conn.can_send_datagram(),
            Self::Server(conn) => conn.can_send_datagram(),
        }
    }
}

/// HTTP/3 接続 (クライアント / サーバー)
pub(crate) enum H3Connection {
    /// クライアント接続
    Client(ClientConnection),
    /// サーバー接続
    Server(ServerConnection),
}

impl H3Connection {
    /// ストリームデータを `Bytes` として流し込む
    ///
    /// 入力の `Bytes` をコピーせずに sans-I/O 層へ渡す。
    fn feed_stream_bytes(
        &mut self,
        stream_id: u64,
        data: Bytes,
        fin: bool,
    ) -> std::result::Result<(), shiguredo_http3::Error> {
        match self {
            Self::Client(conn) => conn.feed_stream_bytes(stream_id, data, fin),
            Self::Server(conn) => conn.feed_stream_bytes(stream_id, data, fin),
        }
    }

    /// データグラムを流し込む
    fn feed_datagram(&mut self, data: &[u8]) -> Result<()> {
        match self {
            Self::Client(conn) => conn.feed_datagram(data)?,
            Self::Server(conn) => conn.feed_datagram(data)?,
        }
        Ok(())
    }

    /// RESET_STREAM を通知する
    fn stream_reset(&mut self, stream_id: u64, error_code: u64, final_size: u64) -> Result<()> {
        match self {
            Self::Client(conn) => conn.stream_reset(stream_id, error_code, final_size)?,
            Self::Server(conn) => conn.stream_reset(stream_id, error_code, final_size)?,
        }
        Ok(())
    }

    /// 発生したイベントをすべて取り出す
    fn drain_events(&mut self) -> Result<Vec<Event>> {
        let events = match self {
            Self::Client(conn) => conn.drain_events()?,
            Self::Server(conn) => conn.drain_events()?,
        };
        Ok(events)
    }

    /// 送信可能なストリーム ID の一覧
    fn writable_streams(&self) -> Vec<u64> {
        match self {
            Self::Client(conn) => conn.writable_streams().collect(),
            Self::Server(conn) => conn.writable_streams().collect(),
        }
    }

    /// ストリームの送信データを取り出す
    fn take_stream_data(&mut self, stream_id: u64) -> Option<(Bytes, bool)> {
        match self {
            Self::Client(conn) => conn.take_stream_data(stream_id),
            Self::Server(conn) => conn.take_stream_data(stream_id),
        }
    }

    /// ボディを送信する
    fn send_body(&mut self, stream_id: u64, data: Bytes, fin: bool) -> Result<()> {
        match self {
            Self::Client(conn) => conn.send_body_bytes(stream_id, data, fin)?,
            Self::Server(conn) => conn.send_body_bytes(stream_id, data, fin)?,
        }
        Ok(())
    }

    /// WebTransport データグラムを送信用にエンコードする
    fn send_datagram(&self, session_id: u64, payload: Bytes) -> Result<Bytes> {
        let encoded = match self {
            Self::Client(conn) => conn.send_datagram_bytes(session_id, payload)?,
            Self::Server(conn) => conn.send_datagram_bytes(session_id, payload)?,
        };
        Ok(encoded)
    }

    /// ピアの SETTINGS を取得する
    fn peer_settings(&self) -> Option<&Settings> {
        match self {
            Self::Client(conn) => conn.peer_settings(),
            Self::Server(conn) => conn.peer_settings(),
        }
    }

    /// 接続単位で選択した WebTransport のドラフト版を取得する
    fn negotiated_wt_draft_version(&self) -> Option<DraftVersion> {
        match self {
            Self::Client(conn) => conn.negotiated_wt_draft_version(),
            Self::Server(conn) => conn.negotiated_wt_draft_version(),
        }
    }

    /// ローカル開始の WebTransport ストリームを登録する
    fn register_local_wt_stream(&mut self, session_id: u64, stream_id: u64) -> Result<()> {
        match self {
            Self::Client(conn) => conn.register_local_wt_stream(session_id, stream_id)?,
            Self::Server(conn) => conn.register_local_wt_stream(session_id, stream_id)?,
        }
        Ok(())
    }

    /// WebTransport の前提条件を注入する
    fn set_webtransport_transport_verified(
        &mut self,
        max_datagram_frame_size_nonzero: bool,
        reset_stream_at_supported: bool,
    ) -> Result<()> {
        match self {
            Self::Client(conn) => conn.set_webtransport_transport_verified(
                max_datagram_frame_size_nonzero,
                reset_stream_at_supported,
            )?,
            Self::Server(conn) => conn.set_webtransport_transport_verified(
                max_datagram_frame_size_nonzero,
                reset_stream_at_supported,
            )?,
        }
        Ok(())
    }
}

/// HTTP/3 接続の状態
pub(crate) struct H3State {
    /// HTTP/3 接続
    conn: H3Connection,
    /// 受信済みで未処理のイベント
    events: VecDeque<Event>,
    /// 接続を維持したまま保持しているストリームエラー
    ///
    /// ストリームエラーは該当ストリームのみの問題であり、接続を閉じる根拠に
    /// ならない (RFC 9114 Section 8.1)。接続を破棄せず、呼び出し元の次の API
    /// 呼び出しで返すために保持する。
    stream_errors: VecDeque<Error>,
    /// リセットして破棄したストリーム ID
    ///
    /// QUIC の `reset_stream` は送信方向だけを閉じるため、受信データで同じ
    /// ストリームが再作成されないようにする。`StreamReset` の重複通知も防ぐ。
    discarded_streams: HashSet<u64>,
}

impl H3State {
    /// クライアント接続の状態を作成する
    pub(crate) fn new_client(settings: Settings) -> Self {
        Self {
            conn: H3Connection::Client(ClientConnection::new(settings)),
            events: VecDeque::new(),
            stream_errors: VecDeque::new(),
            discarded_streams: HashSet::new(),
        }
    }

    /// サーバー接続の状態を作成する
    pub(crate) fn new_server(settings: Settings) -> Self {
        Self {
            conn: H3Connection::Server(ServerConnection::new(settings)),
            events: VecDeque::new(),
            stream_errors: VecDeque::new(),
            discarded_streams: HashSet::new(),
        }
    }

    /// 制御ストリーム・QPACK ストリームを開いて初期データを送信する
    pub(crate) async fn init_h3_streams(&mut self, quic: &mut QuicConnectionRef<'_>) -> Result<()> {
        let control_stream_id = quic.open_uni_stream()? as u64;
        let encoder_stream_id = quic.open_uni_stream()? as u64;
        let decoder_stream_id = quic.open_uni_stream()? as u64;
        let init = match &mut self.conn {
            H3Connection::Client(conn) => {
                conn.init_h3_streams(control_stream_id, encoder_stream_id, decoder_stream_id)?
            }
            H3Connection::Server(conn) => {
                conn.init_h3_streams(control_stream_id, encoder_stream_id, decoder_stream_id)?
            }
        };
        quic.write_stream(
            init.control_stream_id as StreamId,
            &init.control_data,
            false,
        )?;
        quic.write_stream(
            init.encoder_stream_id as StreamId,
            &init.encoder_data,
            false,
        )?;
        quic.write_stream(
            init.decoder_stream_id as StreamId,
            &init.decoder_data,
            false,
        )?;
        quic.flush().await?;
        Ok(())
    }

    /// WebTransport の前提条件を注入する
    ///
    /// QUIC DATAGRAM と RESET_STREAM_AT に対応しているものとして扱う。
    /// 相互運用テストで接続する s2n-quic / quinn (h3-webtransport) は
    /// QUIC DATAGRAM を transport parameter で広告しないが、WebTransport の
    /// ストリーム機能は利用できるため、tokio-s2n-quic と同じ扱いに合わせる。
    pub(crate) fn set_webtransport_transport_verified(&mut self) -> Result<()> {
        self.conn.set_webtransport_transport_verified(true, true)
    }

    /// 未処理のイベントを 1 つ取り出す
    pub(crate) fn poll_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    /// 接続を維持したまま保持しているストリームエラーを 1 つ取り出す
    pub(crate) fn take_stream_error(&mut self) -> Option<Error> {
        self.stream_errors.pop_front()
    }

    /// ストリームエラーが発生した対象ストリームを H3 層で破棄する
    ///
    /// 破棄したストリーム ID を記録し、以後の受信データと `StreamReset` を無視する。
    fn reset_target_stream(&mut self, stream_id: u64, error_code: u64) -> Result<()> {
        if self.discarded_streams.contains(&stream_id) {
            return Ok(());
        }
        self.conn.stream_reset(stream_id, error_code, 0)?;
        self.discarded_streams.insert(stream_id);
        // 破棄時点で H3State.events に積まれていた HTTP メッセージイベントも
        // アプリへ流さない。
        let discarded = &self.discarded_streams;
        self.events
            .retain(|event| !should_drop_discarded_http_event(event, discarded));
        Ok(())
    }

    /// 接続を維持したまま保持しているストリームエラーを警告ログに出す
    ///
    /// サーバー側はハンドラーがイベントだけを受け取るため、ストリームエラーを
    /// アプリケーションへ返す経路が無い。接続は継続させ、警告ログのみ残す。
    pub(crate) fn log_stream_errors(&mut self) {
        while let Some(error) = self.take_stream_error() {
            eprintln!("[tokio-ngtcp2] HTTP/3 stream error (connection kept): {error}");
        }
    }

    /// HTTP/3 のエラーを分類して記録する
    ///
    /// ストリームエラーは接続を維持したまま保持し、呼び出し元の次の API 呼び出しで
    /// 返す。それ以外 (HTTP/3 の接続エラー、QUIC 層のエラー) は回復不能なため
    /// そのまま呼び出し元へ返す。
    fn record_error(&mut self, error: Error) -> Result<()> {
        if error.is_stream_error() {
            self.stream_errors.push_back(error);
            Ok(())
        } else {
            Err(error)
        }
    }

    /// ピアの SETTINGS を取得する
    pub(crate) fn peer_settings(&self) -> Option<&Settings> {
        self.conn.peer_settings()
    }

    /// 接続単位で選択した WebTransport のドラフト版を取得する
    pub(crate) fn negotiated_wt_draft_version(&self) -> Option<DraftVersion> {
        self.conn.negotiated_wt_draft_version()
    }

    /// リクエストを送信する (クライアント専用)
    pub(crate) fn send_request(&mut self, headers: &[Header], fin: bool) -> Result<u64> {
        let stream_id = match &mut self.conn {
            H3Connection::Client(conn) => conn.send_request(headers, fin)?,
            H3Connection::Server(_) => {
                return Err(Error::InvalidState("send_request is client only"));
            }
        };
        Ok(stream_id)
    }

    /// レスポンスを送信する (サーバー専用)
    pub(crate) fn send_response(
        &mut self,
        stream_id: u64,
        headers: &[Header],
        fin: bool,
    ) -> Result<()> {
        match &mut self.conn {
            H3Connection::Server(conn) => conn.send_response(stream_id, headers, fin)?,
            H3Connection::Client(_) => {
                return Err(Error::InvalidState("send_response is server only"));
            }
        }
        Ok(())
    }

    /// ボディを送信する
    pub(crate) fn send_body(&mut self, stream_id: u64, data: Bytes, fin: bool) -> Result<()> {
        self.conn.send_body(stream_id, data, fin)
    }

    /// WebTransport ストリームを登録する
    pub(crate) fn register_local_wt_stream(
        &mut self,
        session_id: u64,
        stream_id: u64,
    ) -> Result<()> {
        self.conn.register_local_wt_stream(session_id, stream_id)
    }

    /// WebTransport セッションの送信待ちカプセルを DATA フレームとして取り出す
    pub(crate) fn take_wt_capsules(&mut self, session_id: u64) -> Vec<Vec<u8>> {
        let capsules = match &mut self.conn {
            H3Connection::Client(conn) => conn.take_wt_pending_capsules(session_id),
            H3Connection::Server(conn) => conn.take_wt_pending_capsules(session_id),
        };
        capsules
            .iter()
            .map(|capsule| {
                let mut buf = Vec::new();
                capsule.encode_as_data_frame(&mut buf);
                buf
            })
            .collect()
    }

    /// WebTransport セッションのデータ消費を通知する
    pub(crate) fn wt_data_consumed(&mut self, session_id: u64, bytes: u64) {
        match &mut self.conn {
            H3Connection::Client(conn) => conn.wt_data_consumed(session_id, bytes),
            H3Connection::Server(conn) => conn.wt_data_consumed(session_id, bytes),
        }
    }

    /// WebTransport セッションのフロー制御が有効かどうか
    pub(crate) fn wt_session_flow_control_enabled(&self, session_id: u64) -> bool {
        match &self.conn {
            H3Connection::Client(conn) => conn.wt_session_flow_control_enabled(session_id),
            H3Connection::Server(conn) => conn.wt_session_flow_control_enabled(session_id),
        }
    }

    /// WebTransport データグラムを送信する
    pub(crate) async fn send_wt_datagram(
        &mut self,
        quic: &mut QuicConnectionRef<'_>,
        session_id: u64,
        payload: Bytes,
    ) -> Result<()> {
        if !quic.can_send_datagram() {
            return Err(Error::InvalidState("peer does not support DATAGRAM"));
        }
        let encoded = self.conn.send_datagram(session_id, payload)?;
        quic.send_datagram(&encoded).await?;
        Ok(())
    }

    /// QUIC のイベントを HTTP/3 に反映する
    ///
    /// 戻り値は接続が閉じたかどうか。
    fn handle_quic_event(
        &mut self,
        event: ConnectionEvent,
        quic: &mut QuicConnectionRef<'_>,
    ) -> Result<()> {
        match event {
            ConnectionEvent::StreamData {
                stream_id,
                data,
                fin,
            } => {
                let data_len = data.len() as u64;
                if self.discarded_streams.contains(&(stream_id as u64)) {
                    // 破棄済みストリームでも接続レベルのフロー制御クレジットは戻す。
                    quic.extend_max_stream_offset(stream_id, data_len);
                    return Ok(());
                }
                match self
                    .conn
                    .feed_stream_bytes(stream_id as u64, Bytes::from(data), fin)
                {
                    Ok(()) => {}
                    // ストリームエラーは該当ストリームをリセットして接続を維持する
                    Err(shiguredo_http3::Error::StreamError(code)) => {
                        let error_code = code.code();
                        if let Err(error) = quic.reset_stream(stream_id, error_code) {
                            eprintln!(
                                "[tokio-ngtcp2] RESET_STREAM failed for stream {stream_id}: {error}"
                            );
                        }
                        if let Err(error) = quic.stop_sending(stream_id, error_code) {
                            eprintln!(
                                "[tokio-ngtcp2] STOP_SENDING failed for stream {stream_id}: {error}"
                            );
                        }
                        quic.extend_max_stream_offset(stream_id, data_len);
                        self.reset_target_stream(stream_id as u64, error_code)?;
                        self.record_error(Error::Http3(
                            shiguredo_http3::Error::StreamErrorWithId {
                                stream_id: stream_id as u64,
                                error_code: code,
                            },
                        ))?;
                        return Ok(());
                    }
                    Err(e) => return Err(e.into()),
                }
                quic.extend_max_stream_offset(stream_id, data_len);
            }
            ConnectionEvent::StreamReset {
                stream_id,
                final_size,
                app_error_code,
            } => {
                if self.discarded_streams.contains(&(stream_id as u64)) {
                    return Ok(());
                }
                self.conn
                    .stream_reset(stream_id as u64, app_error_code, final_size)?;
            }
            ConnectionEvent::Datagram { data } => {
                self.conn.feed_datagram(&data)?;
            }
            ConnectionEvent::ConnectionClosed { .. } => {}
            _ => {}
        }
        Ok(())
    }

    /// HTTP/3 が生成した送信データを QUIC に書き込む
    fn write_pending(&mut self, quic: &mut QuicConnectionRef<'_>) -> Result<()> {
        for stream_id in self.conn.writable_streams() {
            while let Some((data, fin)) = self.conn.take_stream_data(stream_id) {
                let fin_only = data.is_empty() && fin;
                quic.write_stream(stream_id as StreamId, &data, fin)?;
                if fin_only {
                    break;
                }
            }
        }
        Ok(())
    }

    /// QUIC と HTTP/3 のデータを 1 往復やり取りする (待たない)
    ///
    /// 接続エラーは呼び出し元へ返す。ストリームエラーは接続を維持したまま
    /// `take_stream_error` で取り出せるよう保持する。
    pub(crate) async fn pump(&mut self, quic: &mut QuicConnectionRef<'_>) -> Result<()> {
        let mut closed = false;
        while let Some(event) = quic.poll_event() {
            if matches!(event, ConnectionEvent::ConnectionClosed { .. }) {
                closed = true;
            }
            if let Err(e) = self.handle_quic_event(event, quic) {
                self.record_error(e)?;
            }
        }
        if !closed {
            self.write_pending(quic)?;
        }
        quic.flush().await?;
        while let Some(event) = quic.poll_event() {
            // flush で発生したイベントも取り込む (終了イベントは次の pump で扱う)
            if let Err(e) = self.handle_quic_event(event, quic) {
                self.record_error(e)?;
            }
        }
        if !closed {
            self.write_pending(quic)?;
            quic.flush().await?;
        }
        // QPACK ブロック解除などで発生したストリームエラーも、接続を閉じる根拠に
        // しない。対象ストリームを RESET_STREAM と H3 の stream_reset で破棄し、
        // ストリームエラーは呼び出し元へ通知する (RFC 9114 Section 8)。
        loop {
            match self.conn.drain_events() {
                Ok(events) => {
                    for event in events {
                        if !should_drop_discarded_http_event(&event, &self.discarded_streams) {
                            self.events.push_back(event);
                        }
                    }
                    break;
                }
                Err(e) => {
                    if let Some((stream_id, error_code)) = stream_error_reset_target(&e) {
                        if let Err(error) = quic.reset_stream(stream_id as StreamId, error_code) {
                            eprintln!(
                                "[tokio-ngtcp2] RESET_STREAM failed for stream {stream_id}: {error}"
                            );
                        }
                        if let Err(error) = quic.stop_sending(stream_id as StreamId, error_code) {
                            eprintln!(
                                "[tokio-ngtcp2] STOP_SENDING failed for stream {stream_id}: {error}"
                            );
                        }
                        self.reset_target_stream(stream_id, error_code)?;
                        self.write_pending(quic)?;
                        quic.flush().await?;
                        self.record_error(e)?;
                        continue;
                    }
                    self.record_error(e)?;
                    break;
                }
            }
        }
        Ok(())
    }

    /// イベントが発生するか `timeout` が経過するまで接続を駆動する
    ///
    /// 接続エラーのみ `Err` を返す。ストリームエラーは接続を維持したまま保持され、
    /// `take_stream_error` で取り出せる。
    pub(crate) async fn pump_wait(
        &mut self,
        quic: &mut QuicConnectionRef<'_>,
        timeout: Duration,
    ) -> Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            self.pump(quic).await?;
            if quic.is_closed() {
                break;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            match tokio::time::timeout(deadline - now, quic.recv_event()).await {
                Ok(Ok(event)) => {
                    let closed = matches!(event, ConnectionEvent::ConnectionClosed { .. });
                    if let Err(e) = self.handle_quic_event(event, quic) {
                        self.record_error(e)?;
                    }
                    if closed {
                        break;
                    }
                }
                // 接続終了 (ConnectionClosed) や回復不能なエラーでは駆動をやめる。
                // 受信済みのイベントは呼び出し側が poll_event で取り出せる。
                Ok(Err(_)) => break,
                Err(_) => break,
            }
        }
        self.pump(quic).await?;
        Ok(())
    }
}

/// リセット対象のストリーム ID とエラーコードを取り出す
fn stream_error_reset_target(error: &Error) -> Option<(u64, u64)> {
    if let Error::Http3(shiguredo_http3::Error::StreamErrorWithId {
        stream_id,
        error_code,
    }) = error
    {
        Some((*stream_id, error_code.code()))
    } else {
        None
    }
}

/// 破棄済みストリームの HTTP メッセージイベントかどうか
///
/// `Event::StreamReset` は破棄の通知として残し、WebTransport イベントも
/// セッション状態を運ぶため残す。
fn should_drop_discarded_http_event(event: &Event, discarded: &HashSet<u64>) -> bool {
    let Some(stream_id) = event.stream_id() else {
        return false;
    };
    if !discarded.contains(&stream_id) {
        return false;
    }
    matches!(
        event,
        Event::HeadersBegin { .. }
            | Event::Header { .. }
            | Event::HeadersEnd { .. }
            | Event::Data { .. }
            | Event::StreamEnd { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use shiguredo_http3::{QpackEncoder, WebTransportEvent};

    #[test]
    fn test_record_error_keeps_stream_error() {
        // ストリームエラーは接続を維持したまま保持されること
        let mut state = H3State::new_client(Settings::default());
        let error = Error::Http3(shiguredo_http3::Error::StreamError(
            shiguredo_http3::ErrorCode::MessageError,
        ));
        state
            .record_error(error)
            .expect("ストリームエラーは呼び出し元へ返さないこと");

        let queued = state
            .take_stream_error()
            .expect("保持したストリームエラーを取り出せること");
        assert!(
            queued.is_stream_error(),
            "取り出したエラーがストリームエラーであること"
        );
        assert!(
            state.take_stream_error().is_none(),
            "取り出した後に保持領域が空になること"
        );
    }

    #[test]
    fn test_record_error_keeps_stream_error_with_id() {
        // ストリーム ID 付きのストリームエラーも接続を維持したまま保持されること
        let mut state = H3State::new_client(Settings::default());
        let error = Error::Http3(shiguredo_http3::Error::StreamErrorWithId {
            stream_id: 4,
            error_code: shiguredo_http3::ErrorCode::MessageError,
        });
        state
            .record_error(error)
            .expect("ストリームエラーは呼び出し元へ返さないこと");

        let queued = state
            .take_stream_error()
            .expect("保持したストリームエラーを取り出せること");
        assert!(
            matches!(
                queued,
                Error::Http3(shiguredo_http3::Error::StreamErrorWithId {
                    stream_id: 4,
                    error_code: shiguredo_http3::ErrorCode::MessageError
                })
            ),
            "取り出したエラーがストリーム ID 付きのストリームエラーであること"
        );
        assert!(
            state.take_stream_error().is_none(),
            "取り出した後に保持領域が空になること"
        );
    }

    #[test]
    fn test_record_error_returns_connection_error() {
        // HTTP/3 の接続エラーは呼び出し元へ返し、保持しないこと
        let mut state = H3State::new_client(Settings::default());
        let error = Error::Http3(shiguredo_http3::Error::ConnectionError(
            shiguredo_http3::ErrorCode::FrameUnexpected,
        ));
        assert!(
            state.record_error(error).is_err(),
            "接続エラーは呼び出し元へ返すこと"
        );
        assert!(
            state.take_stream_error().is_none(),
            "接続エラーはストリームエラーとして保持しないこと"
        );
    }

    #[test]
    fn test_record_error_returns_non_http3_error() {
        // QUIC 層のエラー等 (HTTP/3 以外) は接続エラーとして呼び出し元へ返すこと
        let mut state = H3State::new_client(Settings::default());
        assert!(
            state.record_error(Error::Timeout).is_err(),
            "HTTP/3 以外のエラーは呼び出し元へ返すこと"
        );
        assert!(
            state.take_stream_error().is_none(),
            "HTTP/3 以外のエラーはストリームエラーとして保持しないこと"
        );
    }

    #[test]
    fn test_stream_error_reset_target() {
        // StreamErrorWithId だけがリセット対象になること
        let error = Error::Http3(shiguredo_http3::Error::StreamErrorWithId {
            stream_id: 4,
            error_code: shiguredo_http3::ErrorCode::MessageError,
        });
        assert_eq!(
            stream_error_reset_target(&error),
            Some((4, shiguredo_http3::ErrorCode::MessageError.code()))
        );

        let error = Error::Http3(shiguredo_http3::Error::StreamError(
            shiguredo_http3::ErrorCode::MessageError,
        ));
        assert_eq!(stream_error_reset_target(&error), None);

        let error = Error::Http3(shiguredo_http3::Error::ConnectionError(
            shiguredo_http3::ErrorCode::FrameUnexpected,
        ));
        assert_eq!(stream_error_reset_target(&error), None);
    }

    #[test]
    fn test_should_drop_discarded_http_events() {
        // 破棄済みストリームの HTTP メッセージイベントだけを捨てること
        let mut discarded = HashSet::new();
        discarded.insert(0);
        assert!(should_drop_discarded_http_event(
            &Event::HeadersBegin { stream_id: 0 },
            &discarded
        ));
        assert!(should_drop_discarded_http_event(
            &Event::StreamEnd { stream_id: 0 },
            &discarded
        ));
        assert!(!should_drop_discarded_http_event(
            &Event::HeadersBegin { stream_id: 4 },
            &discarded
        ));
        assert!(!should_drop_discarded_http_event(
            &Event::StreamReset {
                stream_id: 0,
                error_code: 0,
            },
            &discarded
        ));
        assert!(!should_drop_discarded_http_event(
            &Event::WebTransport(WebTransportEvent::SessionDraining { session_id: 0 }),
            &discarded
        ));
    }

    #[test]
    fn test_reset_target_stream_drops_queued_http_events() {
        // 破棄時点で H3State.events に積まれていた HTTP メッセージイベントも除去すること
        let mut state = H3State::new_client(Settings::default());
        state.events.push_back(Event::HeadersBegin { stream_id: 4 });
        state.events.push_back(Event::Header {
            stream_id: 4,
            name: b":status".to_vec(),
            value: b"200".to_vec(),
            never_indexed: false,
        });
        state.events.push_back(Event::HeadersEnd { stream_id: 4 });
        state.events.push_back(Event::Data {
            stream_id: 4,
            data: Bytes::from_static(b"body"),
        });
        state.events.push_back(Event::StreamEnd { stream_id: 4 });

        state
            .reset_target_stream(4, shiguredo_http3::ErrorCode::MessageError.code())
            .expect("対象ストリームを破棄できること");
        assert!(
            state.events.is_empty(),
            "破棄済みストリームの HTTP メッセージイベントが残らないこと: {:?}",
            state.events
        );
    }

    #[test]
    fn test_reset_target_stream_discards_and_notifies() {
        // 対象ストリームを H3 層で破棄し、StreamReset を通知し、ID を記録すること
        let mut state = H3State::new_client(Settings::default());
        let mut encoder = QpackEncoder::new();
        let headers =
            vec![Header::new(b":status", b"200").expect("テスト用ヘッダーの構築に成功すること")];
        let mut block = vec![0u8; 64];
        let block_len = encoder
            .encode(&mut block, &headers, 0)
            .expect("テスト用ヘッダーのエンコードに成功すること");
        assert!(block_len < 64, "HEADERS の長さが 1 バイトに収まること");
        let mut frame = vec![0x01, block_len as u8];
        frame.extend_from_slice(&block[..block_len]);
        state
            .conn
            .feed_stream_bytes(4, Bytes::from(frame), false)
            .expect("レスポンス HEADERS の受信に成功すること");
        let _ = state
            .conn
            .drain_events()
            .expect("ヘッダーイベントを取得できること");

        let error_code = shiguredo_http3::ErrorCode::MessageError.code();
        state
            .reset_target_stream(4, error_code)
            .expect("対象ストリームを破棄できること");
        assert!(
            state.discarded_streams.contains(&4),
            "破棄したストリーム ID が記録されること"
        );
        let events = state
            .conn
            .drain_events()
            .expect("StreamReset を取得できること");
        let reset_count = events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    Event::StreamReset {
                        stream_id: 4,
                        error_code: code,
                    } if *code == error_code
                )
            })
            .count();
        assert_eq!(
            reset_count, 1,
            "対象ストリームの StreamReset が 1 度だけ通知されること: {events:?}"
        );
    }
}
