//! H3 リクエスト / レスポンスのチャンク送信の実 QUIC 統合テスト
//!
//! `H3Client` と `H3Request::send_response` のチャンク送信経路で、リクエスト・
//! レスポンスのデータと FIN が欠落なく届くことと、送信中にピアから送信停止を
//! 要求された場合にレスポンス送信がエラーを返し、ストリームを FIN ではなく
//! RESET_STREAM で閉じることを確認する。アダプタ自身の H3_INTERNAL_ERROR の
//! RESET_STREAM とキャンセル時の破棄は `internal` モジュールの単体テストで
//! 確認する。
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
use shiguredo_http3::{ClientConnection, ErrorCode, Header, Settings};
use tokio_s2n_quic::{
    ClientConfig, Error, H3Client, H3ClientRequest, H3Response, H3Server, ServerConfig,
};

/// サーバーを起動し、`accept` → `accept_request` → レスポンス送信を実行するタスクを返す
///
/// サーバーが受け付けたリクエストへ `body` をレスポンスとして送る。
async fn start_server(
    body: Vec<u8>,
) -> (
    SocketAddr,
    String,
    tokio::task::JoinHandle<Result<(), Error>>,
) {
    let (cert_pem, key_pem) = generate_certificate();
    let listen_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 0);
    let config = ServerConfig::new(listen_addr, &cert_pem, key_pem);
    let mut server = H3Server::bind(config).expect("サーバー bind に成功すること");
    let server_addr = server.local_addr();

    let server_task = tokio::spawn(async move {
        let mut connection = server
            .accept()
            .await
            .expect("サーバー側の accept に成功すること");
        let request = connection
            .accept_request()
            .await
            .expect("リクエストの受理に成功すること");
        request.send_response(H3Response::new(200).body(body)).await
    });

    (server_addr, cert_pem, server_task)
}

/// リクエストヘッダーを構築する
fn request_headers() -> Vec<Header> {
    vec![
        Header::new(b":method", b"GET").expect("リクエストヘッダーが作成できること"),
        Header::new(b":path", b"/").expect("リクエストヘッダーが作成できること"),
        Header::new(b":scheme", b"https").expect("リクエストヘッダーが作成できること"),
        Header::new(b":authority", b"example.com").expect("リクエストヘッダーが作成できること"),
    ]
}

/// `take_stream_data` を FIN 交付または `None` まで繰り返し、全チャンクを返す
fn take_all_stream_data(conn: &mut ClientConnection, stream_id: u64) -> (Vec<u8>, bool) {
    let mut data = Vec::new();
    let mut fin = false;
    while let Some((chunk, chunk_fin)) = conn.take_stream_data(stream_id) {
        data.extend_from_slice(&chunk);
        fin = chunk_fin;
        if fin {
            break;
        }
    }
    (data, fin)
}

/// 制御ストリームの SETTINGS とリクエストの HEADERS をクライアント接続で生成する
///
/// 戻り値は (制御ストリームの送信データ, リクエストの送信データ)。
fn build_client_bytes() -> (Vec<u8>, Vec<u8>) {
    let mut client = ClientConnection::new(Settings::default());
    client
        .set_control_stream_id(2)
        .expect("制御ストリーム ID の設定に成功すること");
    let (control, control_fin) = take_all_stream_data(&mut client, 2);
    assert!(!control_fin, "制御ストリームに FIN はないこと");
    assert!(
        !control.is_empty(),
        "制御ストリームの SETTINGS が生成されること"
    );

    let stream_id = client
        .send_request(&request_headers(), true)
        .expect("リクエストのエンコードに成功すること");
    assert_eq!(stream_id, 0, "最初のクライアント双方向ストリームであること");
    let (request, request_fin) = take_all_stream_data(&mut client, stream_id);
    assert!(!request.is_empty(), "リクエストの HEADERS が生成されること");
    assert!(request_fin, "リクエスト送信で FIN が交付されること");
    (control, request)
}

/// 生の s2n-quic クライアントで接続し、制御ストリームとリクエストを送る
///
/// 戻り値は (s2n-quic 接続, 制御ストリーム, リクエストの受信端)。
/// 制御ストリームは接続終了まで保持する (drop すると制御ストリームの FIN が
/// 伝わり、H3_CLOSED_CRITICAL_STREAM の別エラーになる)。
async fn connect_and_send_request(
    server_addr: SocketAddr,
    cert_pem: &str,
) -> (
    s2n_quic::Connection,
    s2n_quic::stream::SendStream,
    s2n_quic::stream::ReceiveStream,
) {
    let client = s2n_quic::Client::builder()
        .with_tls(cert_pem)
        .expect("クライアント TLS の構築に成功すること")
        .with_io("0.0.0.0:0")
        .expect("クライアント IO の構築に成功すること")
        .start()
        .expect("クライアントの起動に成功すること");
    let mut connection = client
        .connect(Connect::new(server_addr).with_server_name("localhost"))
        .await
        .expect("接続に成功すること");

    let (control_data, request_data) = build_client_bytes();

    // 制御ストリーム (id 2) にクライアント SETTINGS を送る
    let mut control = connection
        .open_send_stream()
        .await
        .expect("制御ストリームのオープンに成功すること");
    assert_eq!(control.id(), 2, "制御ストリーム ID が 2 であること");
    control
        .send(Bytes::from(control_data))
        .await
        .expect("制御ストリームの送信に成功すること");

    // リクエストストリーム (id 0) に HEADERS と FIN を送る
    let stream = connection
        .open_bidirectional_stream()
        .await
        .expect("双方向ストリームのオープンに成功すること");
    assert_eq!(stream.id(), 0, "リクエストストリーム ID が 0 であること");
    let (recv, mut send) = stream.split();
    send.send(Bytes::from(request_data))
        .await
        .expect("リクエストの送信に成功すること");
    send.finish().expect("リクエスト送信の FIN に成功すること");

    (connection, control, recv)
}

/// 受信バイト列から DATA フレームのペイロードを連結し、HEADERS フレーム数を返す
fn parse_response_frames(bytes: &[u8]) -> (usize, Vec<u8>) {
    let mut pos = 0;
    let mut headers_frames = 0;
    let mut body = Vec::new();
    while pos < bytes.len() {
        let header = shiguredo_http3::frame::decode_frame_header(&bytes[pos..])
            .expect("レスポンスのフレームヘッダーをデコードできること");
        let total_len = header.total_len().expect("フレーム長が usize に収まること");
        assert!(
            total_len <= bytes.len() - pos,
            "フレーム長が残りのバイト数を超えないこと"
        );
        let payload_start = pos + header.header_len();
        let payload_end = pos + total_len;
        let payload = &bytes[payload_start..payload_end];
        match header.frame_type().get() {
            0x01 => headers_frames += 1,
            0x00 => body.extend_from_slice(payload),
            other => panic!("未知のレスポンスフレームタイプ: {other}"),
        }
        pos += total_len;
    }
    (headers_frames, body)
}

/// 4 KiB を超えるボディをチャンク送信経路で送り、ピアが全データと FIN を受け取る
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_response_delivers_body_and_fin() {
    let body: Vec<u8> = (0..(32 * 1024u32))
        .map(|i| (i.wrapping_mul(31) % 251) as u8)
        .collect();
    let (server_addr, cert_pem, server_task) = start_server(body.clone()).await;

    let (_connection, _control, mut recv) = connect_and_send_request(server_addr, &cert_pem).await;

    // レスポンスの FIN まで読み切る
    let mut received = Vec::new();
    while let Some(data) = tokio::time::timeout(Duration::from_secs(5), recv.receive())
        .await
        .expect("レスポンス受信のタイムアウト待ちが完了すること")
        .expect("レスポンス受信に成功すること")
    {
        received.extend_from_slice(&data);
    }

    let (headers_frames, received_body) = parse_response_frames(&received);
    assert_eq!(
        headers_frames, 1,
        "レスポンスの HEADERS フレームが 1 件であること"
    );
    assert_eq!(
        received_body, body,
        "4 KiB を超えるボディが欠落せず届くこと"
    );

    let result = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("サーバータスクのタイムアウト待ちが完了すること")
        .expect("サーバータスクの終了に成功すること");
    assert!(result.is_ok(), "レスポンス送信が成功すること: {result:?}");
}

/// 送信失敗で、レスポンス送信がエラーを返す
///
/// ピアがリクエスト送信前に STOP_SENDING で送信停止を要求していると、サーバーの
/// レスポンス送信は送信ループ内で失敗する。アダプタは送信失敗を検出してエラーを
/// 返し、ストリームを FIN として閉じない。s2n-quic の transport は STOP_SENDING の
/// エラーコードを RESET_STREAM にコピーする (RFC 9000 Section 3.5)。ここでは
/// H3_REQUEST_CANCELLED を使い、transport 由来の RESET_STREAM が届くことを確認する。
/// アダプタ自身が H3_INTERNAL_ERROR の RESET_STREAM を送る処理は、STOP_SENDING を
/// 受けた直後には transport が既にリセット済みのため、`internal` モジュールの
/// 単体テストで確認する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_response_failure_returns_error() {
    let (server_addr, cert_pem, server_task) = start_server(vec![0xABu8; 8 * 1024]).await;

    // 生の s2n-quic クライアントで接続し、リクエスト送信前に STOP_SENDING を送る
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

    let (control_data, request_data) = build_client_bytes();
    let mut control = connection
        .open_send_stream()
        .await
        .expect("制御ストリームのオープンに成功すること");
    control
        .send(Bytes::from(control_data))
        .await
        .expect("制御ストリームの送信に成功すること");

    let stream = connection
        .open_bidirectional_stream()
        .await
        .expect("双方向ストリームのオープンに成功すること");
    let (mut recv, mut send) = stream.split();
    // リクエスト送信前に H3_REQUEST_CANCELLED (0x10c) で送信停止を要求する。
    // サーバーのレスポンス送信はこの時点で失敗する。
    recv.stop_sending(
        s2n_quic::application::Error::new(ErrorCode::RequestCancelled.code())
            .expect("H3 エラーコードは VarInt 範囲内"),
    )
    .expect("STOP_SENDING の送信に成功すること");
    send.send(Bytes::from(request_data))
        .await
        .expect("リクエストの送信に成功すること");
    send.finish().expect("リクエスト送信の FIN に成功すること");

    // STOP_SENDING 後は受信端が送信停止のエラーコードでエラーになる
    let err = tokio::time::timeout(Duration::from_secs(5), recv.receive())
        .await
        .expect("受信端のタイムアウト待ちが完了すること")
        .expect_err("STOP_SENDING 後は受信端がエラーになること");
    match err {
        s2n_quic::stream::Error::StreamReset { error, .. } => {
            assert_eq!(
                *error,
                ErrorCode::RequestCancelled.code(),
                "STOP_SENDING のエラーコード (H3_REQUEST_CANCELLED) で停止したこと"
            );
        }
        other => panic!("StreamReset を期待したが別のエラーが返った: {other}"),
    }

    let result = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("サーバータスクのタイムアウト待ちが完了すること")
        .expect("サーバータスクの終了に成功すること");
    match result {
        Err(Error::Transport(_)) => {}
        Err(other) => panic!("Transport エラーを期待したが別のエラーが返った: {other}"),
        Ok(()) => panic!("送信停止後のレスポンス送信がエラーになること"),
    }
}

/// H3Client が 4 KiB を超えるボディをチャンク送信経路で送り、サーバーが受け取る
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h3_client_sends_large_request_body() {
    let body: Vec<u8> = (0..(16 * 1024u32))
        .map(|i| (i.wrapping_mul(37) % 251) as u8)
        .collect();
    let expected_body = body.clone();

    let (cert_pem, key_pem) = generate_certificate();
    let listen_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 0);
    let config = ServerConfig::new(listen_addr, &cert_pem, key_pem);
    let mut server = H3Server::bind(config).expect("サーバー bind に成功すること");
    let server_addr = server.local_addr();

    let server_task = tokio::spawn(async move {
        let mut connection = server
            .accept()
            .await
            .expect("サーバー側の accept に成功すること");
        let expected_requests: [(&[u8], &[u8]); 2] = [(b"POST", b"/echo"), (b"POST", b"/second")];
        let mut received_bodies = Vec::new();
        for (method, path) in expected_requests {
            let request = connection
                .accept_request()
                .await
                .expect("リクエストの受理に成功すること");
            assert_eq!(request.method(), method, "メソッドが一致すること");
            assert_eq!(request.path(), path, "パスが一致すること");
            let received = request.body().to_vec();
            request
                .send_response(H3Response::new(200).body(received.clone()))
                .await
                .expect("レスポンス送信に成功すること");
            received_bodies.push(received);
        }
        received_bodies
    });

    let client_config = ClientConfig::new(server_addr, "localhost").ca_cert(cert_pem);
    let mut client = H3Client::connect(client_config)
        .await
        .expect("クライアント接続に成功すること");
    let request = H3ClientRequest::post(b"/echo".to_vec())
        .authority(b"localhost".to_vec())
        .body(body);
    let response = tokio::time::timeout(Duration::from_secs(5), client.send_request(request))
        .await
        .expect("リクエスト送信のタイムアウト待ちが完了すること")
        .expect("リクエスト送信に成功すること");

    assert_eq!(
        response.status(),
        200,
        "レスポンスのステータスが 200 であること"
    );
    assert_eq!(
        response.body(),
        expected_body.as_slice(),
        "レスポンスボディがリクエストボディと一致すること"
    );

    // 同じ接続で 2 件目のリクエストを送り、接続を再利用できることを確認する
    let second_request = H3ClientRequest::post(b"/second".to_vec())
        .authority(b"localhost".to_vec())
        .body(b"second".to_vec());
    let second_response =
        tokio::time::timeout(Duration::from_secs(5), client.send_request(second_request))
            .await
            .expect("2 件目のリクエスト送信のタイムアウト待ちが完了すること")
            .expect("2 件目のリクエスト送信に成功すること");
    assert_eq!(
        second_response.status(),
        200,
        "2 件目のレスポンスのステータスが 200 であること"
    );
    assert_eq!(
        second_response.body(),
        b"second",
        "2 件目のレスポンスボディが一致すること"
    );

    let received = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("サーバータスクのタイムアウト待ちが完了すること")
        .expect("サーバータスクの終了に成功すること");
    assert_eq!(
        received.len(),
        2,
        "サーバーが 2 件のリクエストを受け取ること"
    );
    assert_eq!(
        received[0], expected_body,
        "サーバーが 4 KiB を超えるリクエストボディを欠落なく受け取ること"
    );
    assert_eq!(
        received[1],
        b"second".to_vec(),
        "サーバーが 2 件目のリクエストボディを受け取ること"
    );
}
