//! HTTP/3 クライアント

use std::sync::{Arc, Mutex as StdMutex};

use bytes::Bytes;
use s2n_quic::client::Connect;
use shiguredo_http3::{Event, Header};
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::config::ClientConfig;
use crate::internal::classify_uni_recv;
use crate::internal::connection_state::ClientConnectionState;

/// HTTP/3 クライアント
pub struct H3Client {
    /// 接続状態
    state: Arc<StdMutex<ClientConnectionState>>,
    /// 接続ハンドル
    handle: s2n_quic::connection::Handle,
    /// QPACK データ送信チャンネル
    qpack_tx: mpsc::UnboundedSender<(u64, Vec<u8>)>,
    /// QPACK ブロック解除通知
    ///
    /// uni タスクが単方向ストリームの受信アクションを適用した後 (QPACK エンコーダー
    /// ストリームの更新を含む)、および QPACK 送信タスクが `StreamReset` で接続エラーを
    /// 記録した後に発火する。
    /// `send_request` のレスポンス受信ループはこの Notify を待ってから `drain_events`
    /// を回し、ブロック解除で生成されたイベント (RFC 9204 Section 2.2.1) または
    /// ラッチ済みの接続エラー (RFC 9204 Section 4.2 / RFC 9114 Section 6.2.1) を
    /// 取り出す。
    qpack_unblock_notify: Arc<Notify>,
    /// 制御ストリームタスク
    _control_task: JoinHandle<()>,
    /// 単方向ストリーム処理タスク
    _uni_task: JoinHandle<()>,
    /// QPACK ストリーム送信タスク
    _qpack_task: JoinHandle<()>,
}

impl H3Client {
    /// サーバーに接続する
    pub async fn connect(config: ClientConfig) -> crate::Result<Self> {
        // TLS プロバイダ (証明書検証 / ALPN) と limits (アイドルタイムアウト) は
        // ClientConfig::build_client が配線する
        let client = config.build_client()?;

        let connect = Connect::new(config.remote_addr).with_server_name(&*config.server_name);
        let mut connection = client.connect(connect).await?;

        let state = Arc::new(StdMutex::new(ClientConnectionState::new(
            config.h3_settings,
        )));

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
                        // send_request の select! を起床させ、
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

        let (handle, acceptor) = connection.split();
        let (_bidi_acceptor, mut uni_acceptor) = acceptor.split();

        // 制御ストリーム送信タスク (接続中保持する)
        let control_task = tokio::spawn(async move {
            let _control_send = control_send;
            std::future::pending::<()>().await;
        });

        // 単方向ストリーム受信タスク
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
                        // エンコーダーストリーム更新で生成された QPACK データを送信キューへ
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
            handle,
            qpack_tx,
            qpack_unblock_notify,
            _control_task: control_task,
            _uni_task: uni_task,
            _qpack_task: qpack_task,
        })
    }

    /// リクエストを送信する
    pub async fn send_request(
        &mut self,
        request: H3ClientRequest,
    ) -> crate::Result<H3ClientResponse> {
        // 双方向ストリームを開く
        let stream = self.handle.open_bidirectional_stream().await?;
        let stream_id: u64 = stream.id();
        let (mut recv_stream, mut send_stream) = stream.split();

        // Sans I/O でリクエストをエンコード
        let fin = request.body.is_empty();
        let h3_stream_id = {
            let mut s = self.state.lock().expect("mutex should not be poisoned");

            let mut headers = Vec::new();
            headers.push(Header::new(b":method", request.method.as_slice())?);
            headers.push(Header::new(b":path", request.path.as_slice())?);
            headers.push(Header::new(b":scheme", b"https")?);
            if let Some(ref authority) = request.authority {
                headers.push(Header::new(b":authority", authority.as_slice())?);
            }
            for (name, value) in &request.headers {
                headers.push(Header::new(name.as_slice(), value.as_slice())?);
            }

            let h3_stream_id = s.send_request(&headers, fin)?;

            if !fin {
                s.h3_conn.send_body_vec(h3_stream_id, request.body, true)?;
            }

            // h3_stream_id は Sans I/O が割り当てたもの
            // s2n-quic の stream_id と一致するはず
            assert_eq!(h3_stream_id, stream_id);

            h3_stream_id
        };

        // エンコード時に QPACK データが生成される可能性がある
        flush_qpack(&self.state, &self.qpack_tx);

        // リクエスト送信。送信バッファのチャンクを 1 つずつ送る。
        // FIN (送信方向クローズ) はデータ全消費後の追加呼び出しで交付される。
        // 送信方向クローズがメッセージ終端を表すことは RFC 9114 Section 4.1 が定める。
        crate::internal::send_stream_chunks(
            &mut send_stream,
            || {
                self.state
                    .lock()
                    .expect("mutex should not be poisoned")
                    .h3_conn
                    .take_stream_data(h3_stream_id)
            },
            || {
                self.state
                    .lock()
                    .expect("mutex should not be poisoned")
                    .discard_stream(h3_stream_id);
            },
        )
        .await?;

        // レスポンス受信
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
        let mut response_headers: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut response_body = Vec::new();
        let mut finished = false;
        // ピア送信端が閉じたか (s2n-quic の `ReceiveStream::receive` は `DataRead` 状態で
        // 常に即 `Ok(None)` を返すため、FIN 受信後は `select!` の receive ブランチを
        // 停止して QPACK ブロック解除通知のみを待つ)。
        let mut peer_fin = false;

        while !finished {
            // 毎ループ、既に生成済みのイベントを取り出す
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
                        response_headers.push((name, value));
                    }
                    Event::Data {
                        data: d,
                        stream_id: sid,
                    } if sid == stream_id => {
                        response_body.extend_from_slice(&d);
                    }
                    Event::StreamEnd { stream_id: sid } if sid == stream_id => {
                        finished = true;
                    }
                    _ => {}
                }
            }
            // ヘッダーデコード後に Section Ack が生成される可能性がある
            flush_qpack(&self.state, &self.qpack_tx);
            if finished {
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
                        // リクエスト送信は常に FIN 交付済みのため、s2n-quic が
                        // FIN ACK 済みストリームの reset を no-op にすることがある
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

        let status = response_headers
            .iter()
            .find(|(name, _)| name == b":status")
            .and_then(|(_, value)| std::str::from_utf8(value).ok())
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);

        Ok(H3ClientResponse {
            status,
            headers: response_headers,
            body: response_body,
        })
    }
}

/// QPACK ストリームの送信待ちデータをドレインしてチャンネルに送信する
fn flush_qpack(
    state: &Arc<StdMutex<ClientConnectionState>>,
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

/// HTTP/3 クライアントリクエスト (ビルダー)
pub struct H3ClientRequest {
    /// メソッド
    method: Vec<u8>,
    /// パス
    path: Vec<u8>,
    /// authority
    authority: Option<Vec<u8>>,
    /// ヘッダー
    headers: Vec<(Vec<u8>, Vec<u8>)>,
    /// ボディ
    body: Vec<u8>,
}

impl H3ClientRequest {
    /// GET リクエストを作成する
    pub fn get(path: impl Into<Vec<u8>>) -> Self {
        Self {
            method: b"GET".to_vec(),
            path: path.into(),
            authority: None,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// POST リクエストを作成する
    pub fn post(path: impl Into<Vec<u8>>) -> Self {
        Self {
            method: b"POST".to_vec(),
            path: path.into(),
            authority: None,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// authority を設定する
    pub fn authority(mut self, authority: impl Into<Vec<u8>>) -> Self {
        self.authority = Some(authority.into());
        self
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

/// HTTP/3 クライアントレスポンス
pub struct H3ClientResponse {
    /// ステータスコード
    status: u16,
    /// レスポンスヘッダー
    headers: Vec<(Vec<u8>, Vec<u8>)>,
    /// レスポンスボディ
    body: Vec<u8>,
}

impl H3ClientResponse {
    /// ステータスコードを取得する
    pub fn status(&self) -> u16 {
        self.status
    }

    /// ヘッダーを取得する
    pub fn headers(&self) -> &[(Vec<u8>, Vec<u8>)] {
        &self.headers
    }

    /// ボディを取得する
    pub fn body(&self) -> &[u8] {
        &self.body
    }
}
