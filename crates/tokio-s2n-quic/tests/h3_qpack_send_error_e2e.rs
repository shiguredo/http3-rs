//! QPACK 送信タスクの送信失敗時の実 QUIC 統合テスト
//!
//! 生の s2n-quic クライアントがサーバーの QPACK エンコーダーストリームに
//! STOP_SENDING を送り、サーバーが QPACK データの送信に失敗したときに
//! H3_CLOSED_CRITICAL_STREAM の接続エラーを記録することを確認する。
//! 反対に、生の s2n-quic サーバーがクライアントの QPACK エンコーダーストリームへ
//! STOP_SENDING を送った場合に H3Client が接続エラーを受け取ることも確認する。
//! RFC 9204 Section 4.2 / RFC 9114 Section 6.2.1。
//!
//! モック・スタブは使用しない (実 QUIC 接続を利用する)。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

// テスト間で共有するヘルパーは tests/helpers/ に置き、必要なファイルだけを
// 明示的に取り込む (モジュール全体を取り込むと未使用部分が dead code になるため)
#[path = "helpers/certs.rs"]
mod certs;

use bytes::Bytes;
use certs::generate_certificate;
use s2n_quic::client::Connect;
use shiguredo_http3::{ClientConnection, Error as H3Error, ErrorCode, Header, Settings};
use tokio_s2n_quic::{ClientConfig, Error, H3Client, H3ClientRequest, H3Server, ServerConfig};

/// QPACK エンコーダーストリームへの STOP_SENDING が接続エラーになること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qpack_encoder_stop_sending_closes_connection_with_closed_critical_stream() {
    let (cert_pem, key_pem) = generate_certificate();
    let listen_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 0);
    let config = ServerConfig::new(listen_addr, &cert_pem, key_pem);
    let mut server = H3Server::bind(config).expect("サーバー bind に成功すること");
    let server_addr = server.local_addr();

    // サーバーは accept_request の待機中に QPACK 送信タスクの接続エラーを観測する
    let server_task = tokio::spawn(async move {
        let mut connection = server
            .accept()
            .await
            .expect("サーバー側の accept に成功すること");
        connection.accept_request().await.map(|_| ())
    });

    // 生の s2n-quic クライアントで接続する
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

    // サーバーが開始する単方向ストリーム (制御 / QPACK エンコーダー / デコーダー) を受け取る
    let mut other_streams = Vec::new();
    let mut encoder_stream = None;
    for _ in 0..3 {
        let mut recv_stream = connection
            .accept_receive_stream()
            .await
            .expect("単方向ストリームの受付に成功すること")
            .expect("サーバーの単方向ストリームが届くこと");
        let data = recv_stream
            .receive()
            .await
            .expect("単方向ストリームの受信に成功すること")
            .expect("ストリーム種別のデータが届くこと");
        match data.first().copied() {
            Some(0x02) => encoder_stream = Some(recv_stream),
            Some(0x00) | Some(0x03) => other_streams.push(recv_stream),
            other => panic!("サーバーの単方向ストリーム種別を解釈できなかった: {other:?}"),
        }
    }
    let mut encoder_stream = encoder_stream.expect("QPACK エンコーダーストリームを受信できること");

    // QPACK エンコーダーストリームに STOP_SENDING を送り、ストリームが閉じられるのを待つ
    encoder_stream
        .stop_sending(
            s2n_quic::application::Error::new(0)
                .expect("アプリケーションエラーコード 0 は VarInt 範囲内"),
        )
        .expect("STOP_SENDING の送信に成功すること");
    loop {
        let result = tokio::time::timeout(Duration::from_secs(5), encoder_stream.receive())
            .await
            .expect("QPACK エンコーダーストリームのタイムアウト待ちが完了すること");
        match result {
            Ok(Some(_data)) => continue,
            Ok(None) => panic!("サーバーが QPACK エンコーダーストリームを FIN で閉じた"),
            Err(s2n_quic::stream::Error::StreamReset { .. }) => break,
            Err(other) => panic!("StreamReset を期待したが別のエラーが返った: {other}"),
        }
    }

    // クライアント制御ストリーム (id=2) に QPACK 最大テーブル容量 4096 の SETTINGS を送る。
    // 0 より大きい容量を通知することで、サーバーに Set Dynamic Table Capacity 命令を
    // 生成させ、QPACK エンコーダーストリームへの送信を発生させる。
    let mut control_send = connection
        .open_send_stream()
        .await
        .expect("制御ストリームのオープンに成功すること");
    assert_eq!(control_send.id(), 2, "制御ストリーム ID が 2 であること");
    control_send
        .send(Bytes::from_static(&[
            0x00, // 制御ストリームタイプ
            0x04, 0x03, // SETTINGS フレーム (type=0x04, length=3)
            0x01, 0x50, 0x00, // SETTINGS_QPACK_MAX_TABLE_CAPACITY = 4096
        ]))
        .await
        .expect("SETTINGS の送信に成功すること");

    // リクエスト用の bidi ストリームを開き、FIN を付けない有効な部分リクエストを送る。
    // FIN を付けないことで accept_request が正常終了する前に接続エラーを観測させる。
    let stream = connection
        .open_bidirectional_stream()
        .await
        .expect("双方向ストリームのオープンに成功すること");
    let (_recv_stream, mut send_stream) = stream.split();
    let mut h3_client = ClientConnection::new(Settings::default());
    h3_client
        .set_control_stream_id(2)
        .expect("テスト用の制御ストリーム ID 設定に成功すること");
    let headers = vec![
        Header::new(b":method", b"GET").expect("テスト用ヘッダーを作成できること"),
        Header::new(b":scheme", b"https").expect("テスト用ヘッダーを作成できること"),
        Header::new(b":path", b"/").expect("テスト用ヘッダーを作成できること"),
        Header::new(b":authority", b"example.com").expect("テスト用ヘッダーを作成できること"),
    ];
    let request_stream_id = h3_client
        .send_request(&headers, false)
        .expect("リクエストのエンコードに成功すること");
    let (request_data, _fin) = h3_client
        .take_stream_data(request_stream_id)
        .expect("リクエストデータを取得できること");
    send_stream
        .send(Bytes::from(request_data))
        .await
        .expect("部分リクエストの送信に成功すること");

    // QPACK 送信タスクの接続エラーを accept_request が返すこと
    let result = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("サーバータスクのタイムアウト待ちが完了すること")
        .expect("サーバータスクの終了に成功すること");
    match result {
        Err(Error::Http3(H3Error::ConnectionError(ErrorCode::ClosedCriticalStream))) => {}
        other => {
            panic!("H3_CLOSED_CRITICAL_STREAM の接続エラーを期待したが別の結果が返った: {other:?}")
        }
    }

    // other_streams / encoder_stream / control_send / _recv_stream / send_stream は
    // このスコープの終了まで保持される。drop すると受信ストリームから STOP_SENDING、
    // 送信ストリームから FIN が送られ、別経路で接続エラーになってしまう
}

/// QPACK エンコーダーストリームへの STOP_SENDING を H3Client が接続エラーとして観測すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qpack_encoder_stop_sending_closes_client_connection_with_closed_critical_stream() {
    let (cert_pem, key_pem) = generate_certificate();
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
        let mut other_streams = Vec::new();
        let mut encoder_stream = None;
        for _ in 0..3 {
            let mut recv_stream = connection
                .accept_receive_stream()
                .await
                .expect("単方向ストリームの受付に成功すること")
                .expect("クライアントの単方向ストリームが届くこと");
            let data = recv_stream
                .receive()
                .await
                .expect("単方向ストリームの受信に成功すること")
                .expect("ストリーム種別のデータが届くこと");
            match data.first().copied() {
                Some(0x02) => encoder_stream = Some(recv_stream),
                Some(0x00) | Some(0x03) => other_streams.push(recv_stream),
                other => panic!("クライアントの単方向ストリーム種別を解釈できなかった: {other:?}"),
            }
        }
        let mut encoder_stream =
            encoder_stream.expect("クライアントの QPACK エンコーダーストリームを受信できること");

        encoder_stream
            .stop_sending(
                s2n_quic::application::Error::new(0)
                    .expect("アプリケーションエラーコード 0 は VarInt 範囲内"),
            )
            .expect("STOP_SENDING の送信に成功すること");
        loop {
            let result = tokio::time::timeout(Duration::from_secs(5), encoder_stream.receive())
                .await
                .expect("QPACK エンコーダーストリームのタイムアウト待ちが完了すること");
            match result {
                Ok(Some(_data)) => continue,
                Ok(None) => panic!("クライアントが QPACK エンコーダーストリームを FIN で閉じた"),
                Err(s2n_quic::stream::Error::StreamReset { .. }) => break,
                Err(other) => panic!("StreamReset を期待したが別のエラーが返った: {other}"),
            }
        }

        // サーバー制御ストリーム (id=3) に QPACK 最大テーブル容量 4096 の SETTINGS を送る。
        // クライアントに Set Dynamic Table Capacity 命令を生成させ、
        // STOP_SENDING された QPACK エンコーダーストリームへの送信を発生させる。
        let mut control_send = connection
            .open_send_stream()
            .await
            .expect("制御ストリームのオープンに成功すること");
        assert_eq!(control_send.id(), 3, "制御ストリーム ID が 3 であること");
        control_send
            .send(Bytes::from_static(&[
                0x00, // 制御ストリームタイプ
                0x04, 0x03, // SETTINGS フレーム (type=0x04, length=3)
                0x01, 0x50, 0x00, // SETTINGS_QPACK_MAX_TABLE_CAPACITY = 4096
            ]))
            .await
            .expect("SETTINGS の送信に成功すること");

        // クライアントが接続エラーを観測するまで接続とストリームを保持する
        let _ = release_rx.await;
    });

    let client_config = ClientConfig::new(server_addr, "localhost").ca_cert(cert_pem);
    let mut client = H3Client::connect(client_config)
        .await
        .expect("クライアント接続に成功すること");
    let request = H3ClientRequest::get(b"/".to_vec()).authority(b"localhost".to_vec());
    let result = tokio::time::timeout(Duration::from_secs(5), client.send_request(request))
        .await
        .expect("リクエスト送信のタイムアウト待ちが完了すること");
    match result {
        Err(Error::Http3(H3Error::ConnectionError(ErrorCode::ClosedCriticalStream))) => {}
        Err(e) => {
            panic!("H3_CLOSED_CRITICAL_STREAM の接続エラーを期待したが別のエラーが返った: {e:?}")
        }
        Ok(_) => panic!("H3_CLOSED_CRITICAL_STREAM の接続エラーを期待したが成功した"),
    }

    release_tx.send(()).expect("サーバーへ終了を通知できること");
    tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("サーバータスクのタイムアウト待ちが完了すること")
        .expect("サーバータスクの終了に成功すること");
}
