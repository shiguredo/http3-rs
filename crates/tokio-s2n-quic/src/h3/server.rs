//! HTTP/3 サーバー

use std::net::SocketAddr;
use std::sync::{Arc, Mutex as StdMutex};

use bytes::Bytes;
use s2n_quic::connection::BidirectionalStreamAcceptor;
use s2n_quic::stream::SendStream;
use shiguredo_http3::{Event, Header, WebTransportEvent};
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::config::ServerConfig;
use crate::internal::classify_uni_recv;
use crate::internal::connection_state::ServerConnectionState;

/// HTTP/3 サーバー
///
/// 本サーバーは WebTransport を扱わない。WebTransport を使う場合は
/// `WtServer::bind` を使うこと。
pub struct H3Server {
    /// s2n-quic Server
    server: s2n_quic::Server,
    /// ローカルアドレス
    local_addr: SocketAddr,
    /// H3 設定
    h3_settings: shiguredo_http3::Settings,
}

impl H3Server {
    /// サーバーをバインドする
    ///
    /// `H3Server` は WebTransport を扱わないため、WebTransport を有効化した
    /// `ServerConfig` を渡した場合は `Error::InvalidState` を返す。WebTransport を
    /// 使う場合は `WtServer::bind` を使うこと。
    pub fn bind(config: ServerConfig) -> crate::Result<Self> {
        // H3Server は WebTransport を扱わない。WT 有効の設定は WtServer::bind を
        // 使うべき誤用であり、接続を受け付ける前に設定の矛盾として拒否する。
        if config.h3_settings.is_webtransport_enabled() {
            return Err(crate::Error::InvalidState(
                "WebTransport is enabled; use WtServer instead of H3Server".to_string(),
            ));
        }

        // TLS プロバイダ (ALPN / 証明書 / 秘密鍵) と limits (アイドルタイムアウト /
        // ピアのリモートストリーム上限) は ServerConfig::build_server が配線する
        let server = config.build_server()?;

        let local_addr = server
            .local_addr()
            .map_err(|e| crate::Error::Internal(format!("failed to get local addr: {e}")))?;

        Ok(Self {
            server,
            local_addr,
            h3_settings: config.h3_settings,
        })
    }

    /// 新しい接続を受け付ける
    pub async fn accept(&mut self) -> crate::Result<H3ServerConnection> {
        let connection = self
            .server
            .accept()
            .await
            .ok_or(crate::Error::ConnectionClosed)?;

        H3ServerConnection::new(connection, self.h3_settings).await
    }

    /// ローカルアドレスを取得する
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
}

/// HTTP/3 サーバー接続
pub struct H3ServerConnection {
    /// 接続状態
    state: Arc<StdMutex<ServerConnectionState>>,
    /// 双方向ストリームアクセプター
    bidi_acceptor: BidirectionalStreamAcceptor,
    /// 接続ハンドル
    _handle: s2n_quic::connection::Handle,
    /// QPACK データ送信チャンネル
    qpack_tx: mpsc::UnboundedSender<(u64, Vec<u8>)>,
    /// QPACK ブロック解除通知
    ///
    /// uni タスクが単方向ストリームの受信アクションを適用した後 (QPACK エンコーダー
    /// ストリームの更新を含む)、および QPACK 送信タスクが `StreamReset` で接続エラーを
    /// 記録した後に発火する。
    /// `accept_request` のリクエスト受信ループはこの Notify を待ってから
    /// `drain_events` を回し、ブロック解除で生成されたイベント
    /// (RFC 9204 Section 2.2.1) またはラッチ済みの接続エラー
    /// (RFC 9204 Section 4.2 / RFC 9114 Section 6.2.1) を取り出す。
    qpack_unblock_notify: Arc<Notify>,
    /// 制御ストリームタスク
    _control_task: JoinHandle<()>,
    /// 単方向ストリーム処理タスク
    _uni_task: JoinHandle<()>,
    /// QPACK ストリーム送信タスク
    _qpack_task: JoinHandle<()>,
}

impl H3ServerConnection {
    /// 新しいサーバー接続を作成する
    async fn new(
        mut connection: s2n_quic::Connection,
        h3_settings: shiguredo_http3::Settings,
    ) -> crate::Result<Self> {
        let state = Arc::new(StdMutex::new(ServerConnectionState::new(h3_settings)));

        // 制御ストリーム・QPACK ストリームを開く
        let mut control_send = connection.open_send_stream().await?;
        let mut encoder_send = connection.open_send_stream().await?;
        let mut decoder_send = connection.open_send_stream().await?;

        let init_data = {
            let mut s = state.lock().expect("mutex should not be poisoned");
            s.init_h3_streams(control_send.id(), encoder_send.id(), decoder_send.id())?
        };

        // 初期データを各ストリームに送信
        control_send
            .send(Bytes::from(init_data.control_data))
            .await?;
        encoder_send
            .send(Bytes::from(init_data.encoder_data))
            .await?;
        decoder_send
            .send(Bytes::from(init_data.decoder_data))
            .await?;

        let encoder_stream_id = init_data.encoder_stream_id;
        let decoder_stream_id = init_data.decoder_stream_id;

        // QPACK データ送信用チャンネル
        let (qpack_tx, mut qpack_rx) = mpsc::unbounded_channel::<(u64, Vec<u8>)>();

        // QPACK ブロック解除通知は `qpack_unblock_notify` フィールドの doc を参照。
        // QPACK 送信タスクも接続エラー記録後に発火するため、タスク起動前に作成する。
        let qpack_unblock_notify = Arc::new(Notify::new());

        // QPACK ストリーム送信タスク
        // エンコーダーストリームとデコーダーストリームを保持し、
        // チャンネル経由で受け取ったデータを送信する。
        // RFC 9204 Section 4.2: ストリームを閉じてはならない。
        let state_for_qpack = Arc::clone(&state);
        let notify_for_qpack = Arc::clone(&qpack_unblock_notify);
        let qpack_task = tokio::spawn(async move {
            while let Some((stream_id, data)) = qpack_rx.recv().await {
                let send_result = if stream_id == encoder_stream_id {
                    encoder_send.send(Bytes::from(data)).await
                } else if stream_id == decoder_stream_id {
                    decoder_send.send(Bytes::from(data)).await
                } else {
                    continue;
                };
                match send_result {
                    Ok(()) => {}
                    Err(s2n_quic::stream::Error::StreamReset { .. }) => {
                        // ピアが QPACK エンコーダー / デコーダーストリームのクローズを
                        // 要求した。RFC 9204 Section 4.2: クリティカルストリームの
                        // クローズは H3_CLOSED_CRITICAL_STREAM の接続エラー。
                        {
                            let mut s = state_for_qpack
                                .lock()
                                .expect("mutex should not be poisoned");
                            // stop_sending の戻り値はラッチした接続エラーそのもの
                            // クリティカルストリームではエラーコードは参照されないため 0 でよい
                            let _ = s.h3_conn.stop_sending(stream_id, 0);
                        }
                        // accept_request の select! を起床させ、
                        // drain_events から接続エラーを返させる
                        notify_for_qpack.notify_one();
                        break;
                    }
                    // StreamReset 以外は QUIC 接続自体のクローズ等であり、
                    // 追加の H3 接続エラーを記録せずに送信ループを終了する
                    Err(_) => break,
                }
            }
            // 送信失敗後にチャンネルを閉じ、未送信の QPACK データが
            // unbounded チャンネルに溜まり続けるのを防ぐ
            drop(qpack_rx);
            // ループ終了後は状態と通知の参照を保持する必要がない
            drop(state_for_qpack);
            drop(notify_for_qpack);
            // エンコーダー / デコーダーストリームは接続終了まで保持する
            // (ピアの STOP_SENDING への RESET_STREAM は transport が送る。
            //  RFC 9000 Section 3.5)
            std::future::pending::<()>().await;
        });

        // connection.split() → (Handle, StreamAcceptor) → StreamAcceptor.split()
        let (handle, stream_acceptor) = connection.split();
        let (bidi_acceptor, mut uni_acceptor) = stream_acceptor.split();

        // 制御ストリーム送信タスク (接続中保持する)
        let control_task = tokio::spawn(async move {
            let _control_send = control_send;
            std::future::pending::<()>().await;
        });

        // 単方向ストリーム受信タスク (ピアの制御ストリーム等)
        let state_for_uni = Arc::clone(&state);
        let qpack_tx_for_uni = qpack_tx.clone();
        let notify_for_uni = Arc::clone(&qpack_unblock_notify);
        let uni_task = tokio::spawn(async move {
            while let Ok(Some(mut recv_stream)) = uni_acceptor.accept_receive_stream().await {
                let state = Arc::clone(&state_for_uni);
                let qpack_tx = qpack_tx_for_uni.clone();
                let notify = Arc::clone(&notify_for_uni);
                let stream_id: u64 = recv_stream.id();
                tokio::spawn(async move {
                    loop {
                        let action = classify_uni_recv(recv_stream.receive().await);
                        // 受信アクションを sans-I/O 層へ適用する。クリティカルストリームの
                        // RESET は H3_CLOSED_CRITICAL_STREAM としてラッチされる
                        // (RFC 9114 Section 6.2.1 / RFC 9204 Section 4.2)。
                        // 接続エラー等の Err はラッチ済みのためタスクを終了する
                        // (unwrap_or_default() で false になる)
                        let cont = state
                            .lock()
                            .expect("mutex should not be poisoned")
                            .apply_uni_recv_action(stream_id, action)
                            .unwrap_or_default();
                        // SETTINGS 受信後に Set Capacity が生成される可能性がある
                        flush_qpack(&state, &qpack_tx);
                        // ブロック解除された可能性があるためリクエスト受信ループを起こす
                        notify.notify_one();
                        if !cont {
                            break;
                        }
                    }
                });
            }
        });

        Ok(Self {
            state,
            bidi_acceptor,
            _handle: handle,
            qpack_tx,
            qpack_unblock_notify,
            _control_task: control_task,
            _uni_task: uni_task,
            _qpack_task: qpack_task,
        })
    }

    /// リクエストを受け付ける
    ///
    /// 現状の実装は「1 接続 1 リクエスト逐次処理」を前提とする (`&mut self`)。
    /// 呼び出し側は `H3Request` を保持したまま次を accept してはならない。
    ///
    /// ピア側にも「同時に 1 本のリクエストストリームしか開かない」ことを暗黙に要求する。
    /// ピアが並行して 2 本目のリクエストストリームを開いた場合、本メソッドが接続共有
    /// イベントキューを排他的にドレインする構造上、他ストリームの `Event::Header` /
    /// `Event::HeadersEnd` / `Event::Data` / `Event::StreamEnd` は `_ => {}` で捨てられ、
    /// そのストリームは復旧できない。並行リクエストは未対応である。
    ///
    /// `H3Server` は WebTransport を扱わないため、ピアの 0x41 (WT_STREAM) の
    /// 双方向ストリームが sans-I/O 層で `BufferedStreamRejected` 等の WT イベントに
    /// なった時点で `Error::InvalidState` を返す。`BufferedStreamRejected` の場合は
    /// イベントの `error_code` (WT_BUFFERED_STREAM_REJECTED) で RESET_STREAM と
    /// STOP_SENDING をピアへ送ってから返す
    /// (draft-ietf-webtrans-http3-16 Section 4.3 / 4.6)。
    pub async fn accept_request(&mut self) -> crate::Result<H3Request> {
        let stream: s2n_quic::stream::BidirectionalStream = self
            .bidi_acceptor
            .accept_bidirectional_stream()
            .await
            .map_err(crate::Error::transport)?
            .ok_or(crate::Error::ConnectionClosed)?;

        let stream_id: u64 = stream.id();
        let (mut recv_stream, mut send_stream) = stream.split();

        // Sans I/O にストリームの存在を通知
        {
            let mut s = self.state.lock().expect("mutex should not be poisoned");
            let _ = s.h3_conn.feed_stream(stream_id, &[], false);
        }

        // リクエストデータを受信して Sans I/O に feed する
        //
        // QPACK エンコーダーストリームの更新が uni タスク側で後追いに到着してブロック解除される
        // 場合に備え、`recv_stream.receive()` / `self.qpack_unblock_notify.notified()` を
        // `tokio::select!` で待つ。ループ先頭の `drain_events` で QPACK ブロック解除で
        // 生成されたイベント (ヘッダー・ボディ・StreamEnd 等) を毎回取り出す
        // (RFC 9204 Section 2.2.1: Required Insert Count が Insert Count 以下になった時点で解除)。
        //
        // 受信ブランチも `feed_stream_only` で feed のみ実施し、イベントの取り出しはループ先頭に
        // 一本化する。`process_stream_data` (feed + drain) を使うと戻り値の `Vec<Event>` を
        // 受信ブランチ内で破棄することになり、ヘッダー・ボディ・StreamEnd が失われる。
        let mut headers: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut body = Vec::new();
        let mut headers_complete = false;
        let mut stream_ended = false;
        // ピア送信端が閉じたか (s2n-quic の `ReceiveStream::receive` は `DataRead` 状態で
        // 常に即 `Ok(None)` を返すため、FIN 受信後は `select!` の receive ブランチを
        // 停止して QPACK ブロック解除通知のみを待つ)。
        let mut peer_fin = false;

        while !(headers_complete && stream_ended) {
            let events = self
                .state
                .lock()
                .expect("mutex should not be poisoned")
                .drain_events()?;
            for event in events {
                match event {
                    Event::Header {
                        name,
                        value,
                        stream_id: sid,
                        ..
                    } if sid == stream_id => {
                        headers.push((name, value));
                    }
                    Event::HeadersEnd { stream_id: sid } if sid == stream_id => {
                        headers_complete = true;
                    }
                    Event::Data {
                        data: d,
                        stream_id: sid,
                    } if sid == stream_id => {
                        body.extend_from_slice(&d);
                    }
                    Event::StreamEnd { stream_id: sid } if sid == stream_id => {
                        stream_ended = true;
                    }
                    // H3Server は WebTransport を扱わない。ピアの 0x41 bidi ストリームは
                    // sans-I/O 層で WT 経路に流せず `BufferedStreamRejected` 等の
                    // WT イベントとして発火する。これを捨てるとヘッダー / FIN が
                    // 来ないまま 10ms ポーリングが回り続けるため、即エラー終了する
                    // (draft-ietf-webtrans-http3-16 Section 4.3 / 4.6)。
                    Event::WebTransport(WebTransportEvent::BufferedStreamRejected {
                        stream_id: sid,
                        error_code,
                    }) if sid == stream_id => {
                        // イベント契約どおり error_code (WT_BUFFERED_STREAM_REJECTED)
                        // で両方向を閉じてからエラー終了する。送信失敗は無視する
                        // (ストリームが既に閉じている等のため)。
                        let error = s2n_quic::application::Error::new(error_code)
                            .expect("WebTransport error code fits in VarInt range");
                        let _ = send_stream.reset(error);
                        let _ = recv_stream.stop_sending(error);
                        return Err(crate::Error::InvalidState(
                            "WebTransport is not supported by H3Server".to_string(),
                        ));
                    }
                    // BufferedStreamRejected 以外の WT イベントも H3Server では
                    // 処理できないためエラー終了する。`stream_id()` はセッション系
                    // イベントでは `session_id` を返すため、WT セッションを扱う変更を
                    // 入れる場合はこのガードを見直すこと。
                    Event::WebTransport(wt) if wt.stream_id() == Some(stream_id) => {
                        return Err(crate::Error::InvalidState(
                            "WebTransport is not supported by H3Server".to_string(),
                        ));
                    }
                    _ => {}
                }
            }
            // ヘッダーデコード後に Section Ack が生成される可能性がある
            flush_qpack(&self.state, &self.qpack_tx);
            if headers_complete && stream_ended {
                break;
            }

            tokio::select! {
                received = recv_stream.receive(), if !peer_fin => {
                    let (data, fin) = match received {
                        Ok(Some(data)) => (data.to_vec(), false),
                        Ok(None) => (vec![], true),
                        Err(e) => {
                            // ピアの RESET_STREAM を sans-I/O 層に通知し、QPACK Stream
                            // Cancellation と blocked 状態の掃除、ストリーム状態の破棄を
                            // 行う (RFC 9114 Section 8 / RFC 9204 Section 2.2.2.2)。
                            if let s2n_quic::stream::Error::StreamReset { error, .. } = &e {
                                let _ = self
                                    .state
                                    .lock()
                                    .expect("mutex should not be poisoned")
                                    .stream_reset(stream_id, **error);
                                flush_qpack(&self.state, &self.qpack_tx);
                            }
                            return Err(crate::Error::transport(e));
                        }
                    };
                    if let Err(e) = self
                        .state
                        .lock()
                        .expect("mutex should not be poisoned")
                        .feed_stream_only(stream_id, &data, fin)
                    {
                        // ストリームレベルのエラーは RESET_STREAM でピアに伝える
                        // (接続は維持する: RFC 9114 Section 8)。
                        crate::internal::reset_stream_on_stream_error(&mut send_stream, &e);
                        return Err(e);
                    }
                    flush_qpack(&self.state, &self.qpack_tx);
                    if fin {
                        peer_fin = true;
                    }
                }
                _ = self.qpack_unblock_notify.notified() => {
                    // uni タスクの更新または QPACK 送信タスクの接続エラー記録で
                    // 起床し、ループ先頭の drain_events で処理する。
                    //
                    // `Notify` は permit を最大 1 つ保持するため、待機登録前の
                    // notify_one() も取りこぼさない。起床のたびに drain_events で
                    // 全イベントを取り出すため、タイマーによるフォールバックは不要。
                }
            }
        }

        Ok(H3Request {
            headers,
            stream_id,
            body,
            state: Arc::clone(&self.state),
            qpack_tx: self.qpack_tx.clone(),
            send_stream: StdMutex::new(Some(send_stream)),
        })
    }
}

/// QPACK ストリームの送信待ちデータをドレインしてチャンネルに送信する
fn flush_qpack(
    state: &Arc<StdMutex<ServerConnectionState>>,
    tx: &mpsc::UnboundedSender<(u64, Vec<u8>)>,
) {
    let data = state
        .lock()
        .expect("mutex should not be poisoned")
        .drain_qpack_data();
    for item in data {
        let _ = tx.send(item);
    }
}

/// HTTP/3 リクエスト
pub struct H3Request {
    /// リクエストヘッダー
    headers: Vec<(Vec<u8>, Vec<u8>)>,
    /// ストリーム ID
    stream_id: u64,
    /// リクエストボディ
    body: Vec<u8>,
    /// 接続状態
    state: Arc<StdMutex<ServerConnectionState>>,
    /// QPACK データ送信チャンネル
    qpack_tx: mpsc::UnboundedSender<(u64, Vec<u8>)>,
    /// 送信ストリーム (&self で使うため StdMutex<Option<>> で保持)
    send_stream: StdMutex<Option<SendStream>>,
}

impl H3Request {
    /// ヘッダーを取得する
    pub fn headers(&self) -> &[(Vec<u8>, Vec<u8>)] {
        &self.headers
    }

    /// メソッドを取得する
    pub fn method(&self) -> &[u8] {
        for (name, value) in &self.headers {
            if name == b":method" {
                return value;
            }
        }
        b""
    }

    /// パスを取得する
    pub fn path(&self) -> &[u8] {
        for (name, value) in &self.headers {
            if name == b":path" {
                return value;
            }
        }
        b""
    }

    /// ボディを取得する
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// ストリーム ID を取得する
    pub fn stream_id(&self) -> u64 {
        self.stream_id
    }

    /// レスポンスを送信する
    pub async fn send_response(&self, response: H3Response) -> crate::Result<()> {
        // Sans I/O でレスポンスをエンコード
        {
            let mut s = self.state.lock().expect("mutex should not be poisoned");

            let mut headers = vec![Header::new(
                b":status",
                response.status.to_string().as_bytes(),
            )?];
            for (name, value) in &response.headers {
                headers.push(Header::new(name.as_slice(), value.as_slice())?);
            }

            s.prepare_response(self.stream_id, &headers, response.body)?;
        }

        // エンコード時に QPACK データが生成される可能性がある
        flush_qpack(&self.state, &self.qpack_tx);

        // SendStream を take して送信
        let mut send_stream = self
            .send_stream
            .lock()
            .expect("mutex should not be poisoned")
            .take()
            .ok_or_else(|| crate::Error::InvalidState("response already sent".to_string()))?;

        // レスポンス送信。送信バッファのチャンクを 1 つずつ送る。
        // FIN (送信方向クローズ) はデータ全消費後の追加呼び出しで交付される。
        // 送信方向クローズがメッセージ終端を表すことは RFC 9114 Section 4.1 が定める。
        crate::internal::send_stream_chunks(
            &mut send_stream,
            || {
                self.state
                    .lock()
                    .expect("mutex should not be poisoned")
                    .h3_conn
                    .take_stream_data(self.stream_id)
            },
            || {
                self.state
                    .lock()
                    .expect("mutex should not be poisoned")
                    .discard_stream(self.stream_id);
            },
        )
        .await?;

        Ok(())
    }
}

/// HTTP/3 レスポンス (ビルダー)
pub struct H3Response {
    /// ステータスコード
    status: u16,
    /// レスポンスヘッダー
    headers: Vec<(Vec<u8>, Vec<u8>)>,
    /// レスポンスボディ
    body: Vec<u8>,
}

impl H3Response {
    /// 新しいレスポンスを作成する
    pub fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// ヘッダーを追加する
    pub fn header(mut self, name: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// ボディを設定する
    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }
}
