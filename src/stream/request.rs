//! HTTP/3 リクエストストリーム (RFC 9114 Section 6.1)
//!
//! 双方向ストリームで HTTP リクエスト/レスポンスを送受信。

use crate::connection::Role;
use crate::error::{Error, ErrorCode};
use crate::frame::{self, Frame, FrameType};
use crate::limits::{DEFAULT_MAX_RECEIVE_BUFFER_SIZE, DEFAULT_MAX_RECEIVED_BODY_SIZE};
use crate::qpack::Header;
use crate::qpack::{
    DEFAULT_MAX_ENCODED_FIELD_SECTION_SIZE, DEFAULT_MAX_QPACK_BLOCKED_STREAM_BYTES,
};
use crate::varint::VarInt;
use crate::webtransport::stream::is_wt_stream_frame_type;

use bytes::{Bytes, BytesMut};

use super::{RecvBuffer, SMALL_DATA_COPY_THRESHOLD, SendBuffer, StreamKind, StreamState};

/// リクエストストリーム送信状態
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestSendState {
    /// 初期状態
    Initial,
    /// 1xx 中間レスポンス送信済み (DATA/トレーラー禁止、次の HEADERS 待ち)
    InterimResponseSent,
    /// HEADERS 送信済み (最終レスポンスまたはリクエスト)
    HeadersSent,
    /// DATA 送信中
    SendingBody,
    /// トレーラー送信済み (以降の HEADERS / DATA は不正)
    TrailersSent,
    /// 完了
    Complete,
}

/// リクエストストリーム受信状態
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestRecvState {
    /// HEADERS 待ち
    WaitingHeaders,
    /// DATA 受信中
    ReceivingBody,
    /// トレーラー受信済み (これ以降の HEADERS / DATA は不正)
    TrailersReceived,
    /// 完了
    Complete,
}

/// リクエストストリーム
#[derive(Debug)]
pub struct RequestStream {
    /// ストリーム ID
    stream_id: u64,
    /// 送信バッファ
    send_buf: SendBuffer,
    /// 受信バッファ
    recv_buf: RecvBuffer,
    /// 送信状態
    send_state: RequestSendState,
    /// 受信状態
    recv_state: RequestRecvState,
    /// ストリーム状態
    state: StreamState,
    /// 受信済みヘッダー
    recv_headers: Vec<Header>,
    /// 受信済みボディ
    recv_body: Vec<u8>,
    /// 受信ボディの累積上限 (バイト)
    ///
    /// ピアが DATA フレームを送り続けてメモリを枯渇させるのを防ぐための上限。
    /// 上限を超えた DATA を受信した場合は `H3_EXCESSIVE_LOAD` で接続を閉じる。
    max_received_body_size: u64,
    /// HEAD リクエストかどうか (クライアントが HEAD を送信した場合 true)
    ///
    /// Content-Length 検証でレスポンスの body チェックをスキップするために使用する。
    is_head_request: bool,
    /// クライアントが plain CONNECT リクエストを送信したかどうか
    ///
    /// 2xx レスポンス受信時に is_connect を設定するために使用する。
    /// (RFC 9114 Section 4.4)
    is_connect_request: bool,
    /// 通常の CONNECT ストリームかどうか (Extended CONNECT を除く)
    ///
    /// CONNECT 完了後は DATA のみ許可し、HEADERS は H3_FRAME_UNEXPECTED とする。
    /// (RFC 9114 Section 4.4)
    is_connect: bool,
    /// QPACK ブロック中かどうか (nghttp3 の NGHTTP3_STREAM_FLAG_QPACK_DECODE_BLOCKED 相当)
    ///
    /// ブロック中はフレーム解析を停止し、受信データをバッファに保持する。
    qpack_blocked: bool,
    /// QPACK ブロック中の Required Insert Count
    ///
    /// `Connection::blocked_by_ricnt` での順序付けに使用する。
    qpack_ricnt: u64,
    /// QPACK ブロック中のエンコード済みヘッダー
    ///
    /// HEADERS/Trailers フレームのペイロード。ブロック解除時にデコードする。
    qpack_blocked_header: Option<(Bytes, bool)>,
    /// QPACK ブロック中に保持する受信データの上限 (バイト)
    ///
    /// ブロック中はフレーム解析を停止するため、受信データは `recv_buf` に
    /// 溜まり続ける。接続層はこの上限を超えたら接続エラーにする
    /// (RFC 9204 Section 7.4)。既定値は
    /// [`DEFAULT_MAX_QPACK_BLOCKED_STREAM_BYTES`]。
    max_qpack_blocked_bytes: usize,
    /// HEADERS / Trailers の QPACK ペイロード長の上限 (バイト)
    ///
    /// フレームデコーダーがペイロードを `Vec` へコピーする前に検査する。
    /// request stream 上で上限を超えた場合は `QPACK_DECOMPRESSION_FAILED` の
    /// ストリームエラーになる (RFC 9204 Section 7.4)。既定値は
    /// [`DEFAULT_MAX_ENCODED_FIELD_SECTION_SIZE`]。
    max_qpack_encoded_field_section_size: usize,
    /// 受信バッファの上限 (バイト)
    ///
    /// フレーム処理後に `recv_buf` へ残った未処理データがこの上限を超えた
    /// 場合、`H3_EXCESSIVE_LOAD` で接続を閉じる (RFC 9114 Section 8.1)。
    /// 既定値は [`DEFAULT_MAX_RECEIVE_BUFFER_SIZE`]。
    max_receive_buffer_size: usize,
    /// WebTransport CONNECT ストリームかどうか
    ///
    /// WT CONNECT ストリームの DATA は Capsule データであり、`recv_body` に
    /// 累積しない (転送量に比例したメモリ消費を防ぐ)。Capsule データは
    /// `Connection::handle_wt_data_frame` が処理する。
    is_wt_connect: bool,
    /// 接続ロール
    ///
    /// WT_STREAM (0x41) をストリーム先頭で受信したときの扱いをロールで分ける
    /// (draft-ietf-webtrans-http3-17 Section 4.3)。サーバーが受信側となるクライアント
    /// 開始の双方向ストリームの先頭だけが "the very first bytes sent by the initiator
    /// of a bidirectional stream" に該当し、無視してよい。
    role: Role,
    /// 最初のフレームを処理済みかどうか
    ///
    /// WT_STREAM (0x41) の "the very first bytes" 判定に使用する
    /// (draft-ietf-webtrans-http3-17 Section 4.3)。`Frame::Unknown` のスキップを
    /// 含む最初のフレーム消費時に立てる (RFC 9114 Section 9 の未知フレームの
    /// 無視を挟んでも先頭位置の例外を正確に判定するため)。
    first_frame_processed: bool,
}

impl RequestStream {
    /// 新しいリクエストストリームを作成
    pub fn new(stream_id: u64, role: Role) -> Self {
        Self {
            stream_id,
            send_buf: SendBuffer::new(),
            recv_buf: RecvBuffer::new(),
            send_state: RequestSendState::Initial,
            recv_state: RequestRecvState::WaitingHeaders,
            state: StreamState::Open,
            recv_headers: Vec::new(),
            recv_body: Vec::new(),
            max_received_body_size: DEFAULT_MAX_RECEIVED_BODY_SIZE,
            is_head_request: false,
            is_connect_request: false,
            is_connect: false,
            qpack_blocked: false,
            qpack_ricnt: 0,
            qpack_blocked_header: None,
            max_qpack_blocked_bytes: DEFAULT_MAX_QPACK_BLOCKED_STREAM_BYTES,
            max_qpack_encoded_field_section_size: DEFAULT_MAX_ENCODED_FIELD_SECTION_SIZE,
            max_receive_buffer_size: DEFAULT_MAX_RECEIVE_BUFFER_SIZE,
            is_wt_connect: false,
            role,
            first_frame_processed: false,
        }
    }

    /// ストリーム ID を取得
    pub fn stream_id(&self) -> u64 {
        self.stream_id
    }

    /// 受信・送信の状態を持たない、登録直後の空ストリームかどうか
    ///
    /// 統合層が QUIC の双方向ストリームを開いた直後に `feed_stream(..., &[], false)` で
    /// 登録したストリームを、`send_request` が同じ ID で置き換えられるようにする。
    /// 部分フレームは `first_frame_processed` が false のまま `recv_buf` に残るため、
    /// 受信バッファと FIN も明示的に確認する。フレーム処理後のみ変化する状態は
    /// 将来の変更に備えて防御的に確認する。
    pub(crate) fn is_pristine(&self) -> bool {
        self.state == StreamState::Open
            && self.send_state == RequestSendState::Initial
            && !self.send_buf.has_pending()
            && self.recv_state == RequestRecvState::WaitingHeaders
            && self.recv_buf.pending_len() == 0
            && !self.recv_buf.is_fin()
            && self.recv_headers.is_empty()
            && self.recv_body.is_empty()
            && !self.qpack_blocked
            && !self.first_frame_processed
    }

    /// 受信ボディの累積上限を設定する
    ///
    /// 既定値は [`DEFAULT_MAX_RECEIVED_BODY_SIZE`]。`Connection` は自身の
    /// `Limits` から値を反映する。上限を超えた DATA を受信すると
    /// `H3_EXCESSIVE_LOAD` の接続エラーを返す。
    pub fn set_max_received_body_size(&mut self, size: u64) {
        self.max_received_body_size = size;
    }

    /// 受信ボディの累積上限を取得する
    pub fn max_received_body_size(&self) -> u64 {
        self.max_received_body_size
    }

    /// ストリーム状態を取得
    pub fn state(&self) -> StreamState {
        self.state
    }

    /// ストリーム状態への可変参照を取得
    pub fn state_mut(&mut self) -> &mut StreamState {
        &mut self.state
    }

    /// エンコード済みヘッダーを送信
    ///
    /// Connection が QPACK エンコードを行い、エンコード済みデータを渡す。
    /// `is_interim` が true の場合は 1xx 中間レスポンスとして扱い、
    /// DATA/トレーラーの送信を禁止する (RFC 9114 Section 4.1)。
    pub fn send_encoded_headers(
        &mut self,
        encoded: &[u8],
        fin: bool,
        is_interim: bool,
    ) -> Result<(), Error> {
        if !self.state.can_send() {
            return Err(Error::StreamClosed(self.stream_id));
        }

        // 送信状態による HEADERS 送信可否の検証 (RFC 9114 Section 4.1, 4.4)
        match self.send_state {
            // 初期状態: 最初の HEADERS (リクエストまたはレスポンス)
            RequestSendState::Initial => {}
            // 1xx 送信後: 次の HEADERS (最終レスポンスまたは次の 1xx)
            RequestSendState::InterimResponseSent => {}
            // HEADERS / DATA 送信後: トレーラーとして送信可能
            // ただし CONNECT 完了後は HEADERS 禁止 (RFC 9114 Section 4.4)
            RequestSendState::HeadersSent | RequestSendState::SendingBody => {
                if self.is_connect {
                    return Err(Error::StreamError(ErrorCode::FrameUnexpected));
                }
                if is_interim {
                    // 最終レスポンス送信後に 1xx は不正
                    return Err(Error::StreamError(ErrorCode::FrameUnexpected));
                }
            }
            // トレーラー送信後 / 完了後: HEADERS は不正 (RFC 9114 Section 4.1)
            RequestSendState::TrailersSent | RequestSendState::Complete => {
                return Err(Error::StreamError(ErrorCode::FrameUnexpected));
            }
        }

        // 中間レスポンスで FIN は不正: 最終レスポンスが必要 (RFC 9114 Section 4.1)
        // バッファに追加する前にチェックする
        if is_interim && fin {
            return Err(Error::StreamError(ErrorCode::MessageError));
        }

        // HEADERS フレームはフレームヘッダーとエンコード済みフィールドセクションを
        // 分けて積む。`encode_frame` で全体をもう一度コピーするのを避けるため、
        // 小さなペイロードは 1 チャンクにまとめ、大きなペイロードは別チャンクにする。
        let payload_len = VarInt::new(encoded.len() as u64)
            .map_err(|_| Error::StreamError(ErrorCode::InternalError))?;
        let mut header_buf = [0u8; 9];
        let header_len = frame::encode_frame_header(
            &mut header_buf,
            VarInt::from_static(FrameType::Headers as u64),
            payload_len,
        )
        .expect("HEADERS frame header fits in 9 bytes");
        if encoded.len() <= SMALL_DATA_COPY_THRESHOLD {
            let mut buf = BytesMut::with_capacity(header_len + encoded.len());
            buf.extend_from_slice(&header_buf[..header_len]);
            buf.extend_from_slice(encoded);
            self.send_buf.push_bytes(buf.freeze());
        } else {
            self.send_buf
                .push_bytes(Bytes::copy_from_slice(&header_buf[..header_len]));
            self.send_buf.push_bytes(Bytes::copy_from_slice(encoded));
        }

        // 状態遷移
        match self.send_state {
            RequestSendState::Initial | RequestSendState::InterimResponseSent => {
                if is_interim {
                    self.send_state = RequestSendState::InterimResponseSent;
                } else {
                    self.send_state = RequestSendState::HeadersSent;
                }
            }
            RequestSendState::HeadersSent | RequestSendState::SendingBody => {
                // トレーラー
                self.send_state = RequestSendState::TrailersSent;
            }
            _ => unreachable!(),
        }

        if fin {
            self.send_buf.set_fin();
            self.state.close_local();
            self.send_state = RequestSendState::Complete;
        }

        Ok(())
    }

    /// ボディ送信の状態を検証する
    ///
    /// DATA 送信可否の検証 (RFC 9114 Section 4.1, 4.4)。
    /// HEADERS 前、1xx 中間レスポンス後、トレーラー後の DATA は不正。
    fn check_send_body_state(&self) -> Result<(), Error> {
        if !self.state.can_send() {
            return Err(Error::StreamClosed(self.stream_id));
        }

        match self.send_state {
            RequestSendState::HeadersSent | RequestSendState::SendingBody => Ok(()),
            _ => Err(Error::StreamError(ErrorCode::FrameUnexpected)),
        }
    }

    /// ボディ送信の FIN を反映する
    fn apply_send_body_fin(&mut self, fin: bool) {
        if fin {
            self.send_buf.set_fin();
            self.state.close_local();
            self.send_state = RequestSendState::Complete;
        }
    }

    /// ボディを送信
    ///
    /// スライスを `Bytes` にコピーして DATA フレームを構築する。ペイロードの
    /// コピーを避けたい場合は [`Self::send_body_bytes`] を使う。
    pub fn send_body(&mut self, data: &[u8], fin: bool) -> Result<(), Error> {
        self.check_send_body_state()?;

        if !data.is_empty() {
            // DATA フレームはフレームヘッダーとペイロードを分けて積み、
            // `encode_frame` による全体の再コピーを避ける。小さなペイロードは
            // 1 チャンクにまとめる。
            let payload_len = VarInt::new(data.len() as u64)
                .map_err(|_| Error::StreamError(ErrorCode::InternalError))?;
            let mut header_buf = [0u8; 9];
            let header_len = frame::encode_frame_header(
                &mut header_buf,
                VarInt::from_static(FrameType::Data as u64),
                payload_len,
            )
            .expect("DATA frame header fits in 9 bytes");
            if data.len() <= SMALL_DATA_COPY_THRESHOLD {
                let mut buf = BytesMut::with_capacity(header_len + data.len());
                buf.extend_from_slice(&header_buf[..header_len]);
                buf.extend_from_slice(data);
                self.send_buf.push_bytes(buf.freeze());
            } else {
                self.send_buf
                    .push_bytes(Bytes::copy_from_slice(&header_buf[..header_len]));
                self.send_buf.push_bytes(Bytes::copy_from_slice(data));
            }
            self.send_state = RequestSendState::SendingBody;
        }

        self.apply_send_body_fin(fin);
        Ok(())
    }

    /// `Bytes` を所有権ごと受け取ってボディを送信
    ///
    /// 大きなペイロードでは DATA フレームのヘッダーだけを小さくエンコードし、
    /// ペイロードの `Bytes` はコピーせず送信バッファへ積む。この場合、渡した
    /// `Bytes` が大きなバッファのスライスであれば送信完了まで親の確保を保持
    /// するため、小さなスライスを送る場合は [`Self::send_body`] でコピーする。
    /// スライスを受け取る [`Self::send_body`] は互換用であり、ペイロードを
    /// コピーする。
    pub fn send_body_bytes(&mut self, data: Bytes, fin: bool) -> Result<(), Error> {
        self.check_send_body_state()?;

        if !data.is_empty() {
            let payload_len = VarInt::new(data.len() as u64)
                .map_err(|_| Error::StreamError(ErrorCode::InternalError))?;
            let mut header_buf = [0u8; 9];
            let header_len = frame::encode_frame_header(
                &mut header_buf,
                VarInt::from_static(FrameType::Data as u64),
                payload_len,
            )
            .expect("DATA frame header fits in 9 bytes");
            if data.len() <= SMALL_DATA_COPY_THRESHOLD {
                // 小さなペイロードはヘッダーと結合して 1 チャンクにする。
                // 元の `Bytes` が大きなバッファを共有していても、ここでコピーして
                // 親の確保を解放できるようにする。
                let mut buf = BytesMut::with_capacity(header_len + data.len());
                buf.extend_from_slice(&header_buf[..header_len]);
                buf.extend_from_slice(&data);
                self.send_buf.push_bytes(buf.freeze());
            } else {
                self.send_buf
                    .push_bytes(Bytes::copy_from_slice(&header_buf[..header_len]));
                self.send_buf.push_bytes(data);
            }
            self.send_state = RequestSendState::SendingBody;
        }

        self.apply_send_body_fin(fin);
        Ok(())
    }

    /// データを受信
    pub fn receive(&mut self, data: &[u8], fin: bool) {
        self.recv_buf.push(data);
        if fin {
            self.recv_buf.set_fin();
        }
    }

    /// 所有権付きの `Bytes` としてデータを受信
    ///
    /// 受信バッファが空なら入力の `Bytes` をコピーせず保持する。
    pub fn receive_bytes(&mut self, data: Bytes, fin: bool) {
        self.recv_buf.push_bytes(data);
        if fin {
            self.recv_buf.set_fin();
        }
    }

    /// 受信フレームを処理 (生データを返す)
    ///
    /// Connection が QPACK デコードを行うため、エンコードされたヘッダーをそのまま返す。
    ///
    /// 受信完了 (`recv_state == Complete`) 後の HEADERS / DATA / TRAILERS は
    /// 接続層の FIN 前提に頼らず、この API 単体でも拒否する
    /// (RFC 9114 Section 4.1)。
    pub fn process_raw(&mut self) -> Result<Option<RawReceivedData>, Error> {
        loop {
            let data = self.recv_buf.peek();
            if data.is_empty() {
                if self.recv_buf.is_fin() && self.recv_state != RequestRecvState::Complete {
                    // HEADERS フレームを 1 件も受信しないまま FIN は malformed
                    // (RFC 9114 Section 4.1, 4.1.2)
                    if self.recv_state == RequestRecvState::WaitingHeaders {
                        return Err(Error::StreamError(ErrorCode::MessageError));
                    }
                    // plain CONNECT でも DATA なし FIN は許容する (RFC 9114 Section 4.4)
                    // TCP 側が即座に接続を閉じた場合に自然に発生し得る
                    self.state.close_remote();
                    self.recv_state = RequestRecvState::Complete;
                    return Ok(Some(RawReceivedData::StreamEnd));
                }
                return Ok(None);
            }

            // 不正な位置の WT_STREAM (0x41) は接続エラー H3_FRAME_UNEXPECTED。
            // length フィールドを持たないため、フレームタイプが確定した時点で判定する
            // (分割された可変長整数でも一貫して拒否できる)。
            // サーバー側の先頭位置だけが
            // "the very first bytes sent by the initiator of a bidirectional stream"
            // に該当し、MUST NOT の対象外として無視する
            // (draft-ietf-webtrans-http3-17 Section 4.3。将来のドラフトで変更される
            //  可能性がある)。
            let is_first_frame = !self.first_frame_processed;
            // 例外は、サーバーが受信側となるクライアント開始の双方向ストリームの先頭に
            // 限る (ストリームの開始者だけが "the very first bytes" を送れる)。
            let initiator_is_client = matches!(
                StreamKind::from_stream_id(self.stream_id),
                StreamKind::ClientBidi
            );
            let server_first_frame =
                self.role == Role::Server && is_first_frame && initiator_is_client;
            if !server_first_frame && is_wt_stream_frame_type(data) {
                return Err(Error::ConnectionError(ErrorCode::FrameUnexpected));
            }

            // フレームヘッダーをチェック
            let header = match frame::decode_frame_header(data) {
                Ok(h) => h,
                Err(crate::error::FrameDecodeError::BufferTooShort) => {
                    // FIN 受信済みならフレームが切断されている (RFC 9114 Section 7.1)
                    if self.recv_buf.is_fin() {
                        return Err(Error::ConnectionError(ErrorCode::FrameError));
                    }
                    return Ok(None);
                }
                // HTTP/2 専用フレームは接続エラー (RFC 9114 Section 7.2.8)
                Err(crate::error::FrameDecodeError::Http2Frame(_)) => {
                    return Err(Error::ConnectionError(ErrorCode::FrameUnexpected));
                }
                Err(crate::error::FrameDecodeError::InvalidLength) => {
                    return Err(Error::ConnectionError(ErrorCode::FrameError));
                }
                Err(e) => return Err(Error::FrameDecode(e)),
            };

            // フレーム全体を受信できているか
            // total_len が None なら 32bit プラットフォームで usize に収まらない
            // → H3_FRAME_ERROR (RFC 9114 Section 7.1)
            let Some(total_len) = header.total_len() else {
                return Err(Error::ConnectionError(ErrorCode::FrameError));
            };
            if data.len() < total_len {
                // FIN 受信済みならフレームが切断されている (RFC 9114 Section 7.1)
                if self.recv_buf.is_fin() {
                    return Err(Error::ConnectionError(ErrorCode::FrameError));
                }
                return Ok(None);
            }

            // SETTINGS はリクエストストリームでは内容に関わらず接続エラー
            // (RFC 9114 Section 7.2.4: ペイロードデコード前に判定する)
            if header.frame_type().get() == 0x04 {
                return Err(Error::ConnectionError(ErrorCode::FrameUnexpected));
            }

            // フレームをデコード
            //
            // HEADERS / Trailers のペイロードは QPACK の encoded field section
            // であり、`Vec` へコピーする前に実装上限を検査する
            // (RFC 9204 Section 7.4)。
            // フレーム全体を切り出してからデコードする。切り出した `Bytes` は
            // 入力由来ならスライス、連結済みなら `split_to().freeze()` なので
            // コピーは発生せず、ペイロードもそこからスライスされる。
            let frame_bytes = self.recv_buf.take_prefix(total_len);
            let decoded =
                frame::decode_frame_bytes(&frame_bytes, self.max_qpack_encoded_field_section_size);
            let (frame, consumed) = match decoded {
                Ok(value) => value,
                Err(error) => {
                    // デコード失敗時は切り出したフレームをバッファへ戻し、
                    // 同じストリームへ再受信しても同じエラーを返せるようにする。
                    self.recv_buf.put_front(frame_bytes);
                    return Err(match error {
                        // サーバープッシュ関連フレームは接続エラー
                        // PUSH_PROMISE は本来 request stream で受信可能だが、
                        // サーバープッシュ非対応のため H3_FRAME_UNEXPECTED で拒否する
                        // (詳細は frame/decoder.rs のコメントを参照)
                        crate::error::FrameDecodeError::ServerPushNotSupported(_) => {
                            Error::ConnectionError(ErrorCode::FrameUnexpected)
                        }
                        // request stream での QPACK の実装上限超過はストリームエラー
                        // (RFC 9204 Section 7.4)。リクエストストリームは接続を閉じず、
                        // 該当ストリームだけを QPACK_DECOMPRESSION_FAILED で閉じる。
                        crate::error::FrameDecodeError::EncodedFieldSectionTooLarge => {
                            Error::StreamError(ErrorCode::QpackDecompressionFailed)
                        }
                        other => Error::FrameDecode(other),
                    });
                }
            };
            debug_assert_eq!(
                consumed, total_len,
                "decoded frame length must match the header total length"
            );

            // 最初のフレーム消費時に先頭フレーム処理済みフラグを立てる
            // (詳細は `first_frame_processed` フィールド定義を参照)
            self.first_frame_processed = true;

            match frame {
                Frame::Headers(payload) => {
                    // 受信完了後の HEADERS (トレーラーを含む) は不正
                    // (RFC 9114 Section 4.1)
                    if self.recv_state == RequestRecvState::Complete {
                        return Err(Error::ConnectionError(ErrorCode::FrameUnexpected));
                    }
                    // トレーラー後の HEADERS は不正 (RFC 9114 Section 4.1)
                    if self.recv_state == RequestRecvState::TrailersReceived {
                        return Err(Error::ConnectionError(ErrorCode::FrameUnexpected));
                    }
                    if self.recv_state == RequestRecvState::ReceivingBody {
                        // CONNECT 完了後は HEADERS 禁止 (RFC 9114 Section 4.4)
                        if self.is_connect {
                            return Err(Error::ConnectionError(ErrorCode::FrameUnexpected));
                        }
                        // 2 回目の HEADERS はトレーラー (RFC 9114 Section 4.1)
                        self.recv_state = RequestRecvState::TrailersReceived;
                        return Ok(Some(RawReceivedData::Trailers(
                            payload.into_encoded_field_section(),
                        )));
                    } else {
                        // 最初の HEADERS
                        self.recv_state = RequestRecvState::ReceivingBody;
                    }
                    return Ok(Some(RawReceivedData::Headers(
                        payload.into_encoded_field_section(),
                    )));
                }
                Frame::Data(payload) => {
                    // 受信完了後の DATA は不正 (RFC 9114 Section 4.1)
                    if self.recv_state == RequestRecvState::Complete {
                        return Err(Error::ConnectionError(ErrorCode::FrameUnexpected));
                    }
                    // HEADERS 前の DATA は接続エラー (RFC 9114 Section 4.1)
                    // トレーラー後の DATA も接続エラー (RFC 9114 Section 4.1)
                    if self.recv_state == RequestRecvState::WaitingHeaders
                        || self.recv_state == RequestRecvState::TrailersReceived
                    {
                        return Err(Error::ConnectionError(ErrorCode::FrameUnexpected));
                    }
                    let data = payload.into_data();
                    // 小さなペイロードは元の受信バッファから独立させる。
                    let data = if data.len() <= SMALL_DATA_COPY_THRESHOLD {
                        Bytes::copy_from_slice(&data)
                    } else {
                        data
                    };
                    // WebTransport CONNECT ストリームの DATA は Capsule データであり、
                    // recv_body に累積しない (転送量に比例したメモリ消費を防ぐ)
                    if !self.is_wt_connect {
                        // ピアが DATA を送り続けてメモリを枯渇させるのを防ぐ
                        // (H3_EXCESSIVE_LOAD は RFC 9114 Section 8.1 の接続エラー)
                        let new_len = self.recv_body.len().saturating_add(data.len());
                        if new_len as u64 > self.max_received_body_size {
                            return Err(Error::ConnectionError(ErrorCode::ExcessiveLoad));
                        }
                        self.recv_body.extend_from_slice(&data);
                    }
                    return Ok(Some(RawReceivedData::Data(data)));
                }
                Frame::Unknown(_) => {
                    // RFC 9114 Section 9 / Section 7.2.8: 不明なフレームは無視する
                    // (Reserved Frame Types: 0x1f * N + 0x21)。
                    //
                    // WT_STREAM (0x41) がこのアームに到達するのは、サーバー側の
                    // 先頭位置で受信した場合だけである (それ以外の位置ではフレーム
                    // タイプ確定時点で拒否する。draft-ietf-webtrans-http3-17
                    // Section 4.3)。WT_STREAM は length を持たないため、2 番目の
                    // 可変長整数 (session ID) を本実装は length として消費する。
                    // session ID が 0 でなければ解釈がずれるが、先頭シグナルの実処理は
                    // connection 層のディスパッチが担うため、ここでは無視する。
                    // ループを継続して次のフレームを処理する
                }
                // SETTINGS/GOAWAY/MAX_PUSH_ID はリクエストストリームで受信した場合は接続エラー
                // (RFC 9114 Section 7.2.4, 7.2.6, 7.2.7)
                Frame::Settings(_) | Frame::Goaway(_) | Frame::MaxPushId(_) => {
                    return Err(Error::ConnectionError(ErrorCode::FrameUnexpected));
                }
            }
        }
    }

    /// 1xx 中間レスポンスを受信したことを通知する (Connection から呼び出し)
    ///
    /// 1xx 受信後に次の HEADERS (最終レスポンス) を受け入れられるよう
    /// recv_state を WaitingHeaders に戻す。
    /// RFC 9114 Section 4.1: 1xx はボディとトレーラーを持たない。
    pub fn notify_informational(&mut self) {
        if self.recv_state == RequestRecvState::ReceivingBody {
            self.recv_state = RequestRecvState::WaitingHeaders;
        }
    }

    /// デコード済みヘッダーを設定 (Connection から呼び出し)
    pub fn set_recv_headers(&mut self, headers: Vec<Header>) {
        self.recv_headers = headers;
    }

    /// 送信待ちの先頭チャンクを取得
    ///
    /// FIN はデータが全て消費された後の追加呼び出しで `(空, true)` として交付される
    /// (RFC 9114 Section 4.1: ストリームの送信方向クローズ)。
    /// FIN の交付条件は「FIN 設定済み && データ全消費済み && 未交付 (`!fin_sent`)」であり、
    /// 交付済み (`fin_sent`) の場合は FIN を返さない (FIN は 1 回だけ交付される)。
    pub fn get_send_data(&self) -> (&[u8], bool) {
        (self.send_buf.peek(), self.has_fin_pending())
    }

    /// 送信待ちの先頭チャンクを `Bytes` として取り出す
    ///
    /// ペイロードのコピーは発生しない。残りのチャンクは再度呼び出して取り出す。
    pub fn take_send_data(&mut self) -> Bytes {
        self.send_buf.take()
    }

    /// FIN を交付すべきかどうか (FIN 設定済み && データ全消費済み && 未交付)
    ///
    /// FIN はデータ全消費後にのみ交付されるため、true のとき送信データは必ず空。
    pub fn has_fin_pending(&self) -> bool {
        self.send_buf.is_fin() && self.send_buf.is_data_consumed() && !self.send_buf.is_fin_sent()
    }

    /// 送信バッファが完全に消費済みかどうか
    ///
    /// FIN 設定済みの場合は FIN 交付済み、FIN 未設定の場合はデータ全消費で真になる。
    /// `Connection` がストリームを除去する条件 (Closed && 送信完了) の判定に使う。
    pub fn is_send_complete(&self) -> bool {
        if self.send_buf.is_fin() {
            self.send_buf.is_fin_sent()
        } else {
            self.send_buf.is_data_consumed()
        }
    }

    /// 送信データを消費
    pub fn consume_send_data(&mut self, len: usize) {
        self.send_buf.consume(len);
    }

    /// 送信待ちデータと FIN を破棄する
    ///
    /// STOP_SENDING 受信時など、送信方向が閉じられて以降のデータを送れない
    /// 状態になった場合に使用する。
    pub fn discard_send_data(&mut self) {
        self.send_buf.discard();
    }

    /// FIN 送信完了をマークする
    pub fn mark_fin_sent(&mut self) {
        self.send_buf.mark_fin_sent();
    }

    /// 送信待ちデータがあるか (FIN-only も含む)
    pub fn has_pending_send(&self) -> bool {
        self.send_buf.has_pending()
    }

    /// 受信済みヘッダーを取得
    pub fn received_headers(&self) -> &[Header] {
        &self.recv_headers
    }

    /// 受信済みボディを取得
    pub fn received_body(&self) -> &[u8] {
        &self.recv_body
    }

    /// HEAD リクエストかどうかを設定 (Content-Length 検証用)
    pub fn set_is_head_request(&mut self, v: bool) {
        self.is_head_request = v;
    }

    /// HEAD リクエストかどうかを取得
    pub fn is_head_request(&self) -> bool {
        self.is_head_request
    }

    /// plain CONNECT リクエストを送信したことをマークする (クライアント専用)
    ///
    /// 2xx レスポンス受信時に is_connect を設定するために使用する。
    pub fn set_connect_request(&mut self) {
        self.is_connect_request = true;
    }

    /// plain CONNECT リクエストを送信したかどうかを取得する
    pub fn is_connect_request(&self) -> bool {
        self.is_connect_request
    }

    /// CONNECT ストリームとしてマークする (RFC 9114 Section 4.4)
    ///
    /// CONNECT 完了後は DATA のみ許可し、HEADERS (トレーラー) は H3_FRAME_UNEXPECTED とする。
    /// plain CONNECT および WebTransport CONNECT の両方で設定する。
    pub fn set_connect(&mut self) {
        self.is_connect = true;
    }

    /// WebTransport CONNECT ストリームとしてマークする
    ///
    /// WT CONNECT ストリームの DATA は Capsule データであり、`recv_body` に累積しない。
    /// クライアント側は `send_request` の戻り値から、サーバー側は受信ヘッダーから
    /// 判定して設定する。
    pub fn set_wt_connect(&mut self) {
        self.is_wt_connect = true;
    }

    /// WebTransport CONNECT ストリームかどうかを取得する
    pub fn is_wt_connect(&self) -> bool {
        self.is_wt_connect
    }

    /// QPACK ブロック中かどうかを取得する
    pub fn is_qpack_blocked(&self) -> bool {
        self.qpack_blocked
    }

    /// QPACK ブロック中に保持している受信データのバイト数を取得する
    ///
    /// ブロック解除待ちのエンコード済みヘッダーと、フレーム解析を停止して
    /// `recv_buf` に残っているデータの合計を返す。
    pub fn qpack_blocked_buffer_len(&self) -> usize {
        let blocked_header_len = self
            .qpack_blocked_header
            .as_ref()
            .map_or(0, |(encoded, _)| encoded.len());
        blocked_header_len.saturating_add(self.recv_buf.pending_len())
    }

    /// フレーム処理待ちの受信データのバイト数を取得する
    ///
    /// QPACK ブロック中のヘッダーは含まない。受信バッファ上限の判定に使用する。
    pub fn receive_buffer_len(&self) -> usize {
        self.recv_buf.pending_len()
    }

    /// QPACK ブロック中に保持する受信データの上限 (バイト) を取得する
    pub fn max_qpack_blocked_bytes(&self) -> usize {
        self.max_qpack_blocked_bytes
    }

    /// QPACK ブロック中に保持する受信データの上限 (バイト) を設定する
    ///
    /// 既定値は [`DEFAULT_MAX_QPACK_BLOCKED_STREAM_BYTES`]。`Connection` は
    /// この上限を超えたストリームを接続エラーにする。
    pub fn set_max_qpack_blocked_bytes(&mut self, size: usize) {
        self.max_qpack_blocked_bytes = size;
    }

    /// 受信バッファの上限 (バイト) を取得する
    pub fn max_receive_buffer_size(&self) -> usize {
        self.max_receive_buffer_size
    }

    /// 受信バッファの上限 (バイト) を設定する
    ///
    /// 既定値は [`DEFAULT_MAX_RECEIVE_BUFFER_SIZE`]。`Connection` はこの上限を
    /// 超えたストリームを `H3_EXCESSIVE_LOAD` の接続エラーにする
    /// (RFC 9114 Section 8.1)。
    pub fn set_max_receive_buffer_size(&mut self, size: usize) {
        self.max_receive_buffer_size = size;
    }

    /// HEADERS / Trailers の QPACK ペイロード長の上限 (バイト) を設定する
    ///
    /// 既定値は [`DEFAULT_MAX_ENCODED_FIELD_SECTION_SIZE`]。`Connection` が
    /// 自身の `Limits` から設定する。上限を超えるフレームはペイロードを
    /// `Vec` へコピーする前に `QPACK_DECOMPRESSION_FAILED` のストリーム
    /// エラーで拒否する (RFC 9204 Section 7.4)。
    pub(crate) fn set_max_qpack_encoded_field_section_size(&mut self, size: usize) {
        self.max_qpack_encoded_field_section_size = size;
    }

    /// QPACK ブロック状態を設定する
    pub fn set_qpack_blocked(
        &mut self,
        blocked: bool,
        ricnt: u64,
        blocked_header: Option<(Bytes, bool)>,
    ) {
        self.qpack_blocked = blocked;
        self.qpack_ricnt = ricnt;
        self.qpack_blocked_header = blocked_header;
    }

    /// QPACK ブロック中の Required Insert Count を取得する
    pub fn qpack_ricnt(&self) -> u64 {
        self.qpack_ricnt
    }

    /// QPACK ブロック中のエンコード済みヘッダーを取り出す
    pub fn take_qpack_blocked_header(&mut self) -> Option<(Bytes, bool)> {
        self.qpack_blocked_header.take()
    }
}

/// 受信データの種類 (生データ)
///
/// QPACK デコード前のデータを返す。Connection が動的テーブルを使用してデコードする。
#[derive(Debug, Clone)]
pub enum RawReceivedData {
    /// エンコードされたフィールドセクション (ヘッダーセクション)
    Headers(Bytes),
    /// エンコードされたトレーラーセクション (RFC 9114 Section 4.1)
    Trailers(Bytes),
    /// ボディデータ
    Data(Bytes),
    /// ストリーム終了
    StreamEnd,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::qpack::{Encoder as QpackEncoder, Header};

    #[test]
    fn test_request_stream_send_encoded_headers() {
        let mut stream = RequestStream::new(0, Role::Server);
        let headers = vec![
            Header::new(b":method", b"GET").expect("テスト用の処理に成功すること"),
            Header::new(b":path", b"/").expect("テスト用の処理に成功すること"),
            Header::new(b":scheme", b"https").expect("テスト用の処理に成功すること"),
            Header::new(b":authority", b"example.com").expect("テスト用の処理に成功すること"),
        ];

        // QPACK エンコード
        let mut encoder = QpackEncoder::new();
        let mut qpack_buf = vec![0u8; 4096];
        let qpack_len = encoder
            .encode(&mut qpack_buf, &headers, 0)
            .expect("テスト用の処理に成功すること");
        qpack_buf.truncate(qpack_len);

        stream
            .send_encoded_headers(&qpack_buf, false, false)
            .expect("テスト用の処理に成功すること");
        assert!(stream.has_pending_send());

        let (data, fin) = stream.get_send_data();
        assert!(!data.is_empty());
        assert!(!fin);
    }

    #[test]
    fn test_request_stream_send_body() {
        let mut stream = RequestStream::new(0, Role::Server);
        let headers = vec![Header::new(b":method", b"POST").expect("テスト用の処理に成功すること")];

        // QPACK エンコード
        let mut encoder = QpackEncoder::new();
        let mut qpack_buf = vec![0u8; 4096];
        let qpack_len = encoder
            .encode(&mut qpack_buf, &headers, 0)
            .expect("テスト用の処理に成功すること");
        qpack_buf.truncate(qpack_len);

        stream
            .send_encoded_headers(&qpack_buf, false, false)
            .expect("テスト用の処理に成功すること");
        stream
            .send_body(b"hello", true)
            .expect("テスト用の処理に成功すること");

        let (data, _fin) = stream.get_send_data();
        assert!(!data.is_empty());
        // FIN は最後のデータ消費後に true になる
    }

    #[test]
    fn test_request_stream_get_send_data_fin_delivery() {
        // FIN はデータ全消費後の追加呼び出しで (空, fin=true) として交付される
        // (RFC 9114 Section 4.1)
        let mut stream = RequestStream::new(0, Role::Server);
        let headers = vec![Header::new(b":method", b"POST").expect("テスト用の処理に成功すること")];

        // QPACK エンコード
        let mut encoder = QpackEncoder::new();
        let mut qpack_buf = vec![0u8; 4096];
        let qpack_len = encoder
            .encode(&mut qpack_buf, &headers, 0)
            .expect("テスト用の処理に成功すること");
        qpack_buf.truncate(qpack_len);

        stream
            .send_encoded_headers(&qpack_buf, false, false)
            .expect("テスト用の処理に成功すること");
        stream
            .send_body(b"hello", true)
            .expect("テスト用の処理に成功すること");

        // データ消費前は fin=false (FIN はデータと同時に交付されない)
        let (data, fin) = stream.get_send_data();
        assert!(!data.is_empty());
        assert!(!fin);

        // 送信データは複数チャンクに分かれるため、すべて消費するまで FIN は
        // 交付されない。全チャンク消費後の追加呼び出しで (空, fin=true) が交付される。
        stream.consume_send_data(data.len());
        loop {
            let (data, fin) = stream.get_send_data();
            if data.is_empty() {
                assert!(fin);
                break;
            }
            assert!(!fin);
            stream.consume_send_data(data.len());
        }

        // mark_fin_sent 後は FIN が交付されない (FIN は 1 回だけ)
        stream.mark_fin_sent();
        let (_, fin) = stream.get_send_data();
        assert!(!fin);
    }

    #[test]
    fn test_request_stream_http2_frame_is_connection_error() {
        let mut stream = RequestStream::new(0, Role::Server);
        // HTTP/2 PRIORITY フレーム (0x02) はリクエストストリームで接続エラー
        // (RFC 9114 Section 7.2.8)
        let data = [0x02, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00];
        stream.receive(&data, false);
        let result = stream.process_raw();
        assert!(
            matches!(
                result,
                Err(Error::ConnectionError(ErrorCode::FrameUnexpected))
            ),
            "H3_FRAME_UNEXPECTED になること: {result:?}"
        );
    }

    #[test]
    fn test_request_stream_settings_frame_is_connection_error() {
        let mut stream = RequestStream::new(0, Role::Server);
        // SETTINGS フレーム (0x04) はリクエストストリームで接続エラー (RFC 9114 Section 7.2.4)
        let data = [0x04, 0x00];
        stream.receive(&data, false);
        let result = stream.process_raw();
        assert!(
            matches!(
                result,
                Err(Error::ConnectionError(ErrorCode::FrameUnexpected))
            ),
            "H3_FRAME_UNEXPECTED になること: {result:?}"
        );
    }

    #[test]
    fn test_request_stream_settings_with_invalid_payload_is_connection_error() {
        // 不正ペイロード (HTTP/2 専用設定 ID = 0x02) を持つ SETTINGS でも
        // ペイロード内容に関わらず ConnectionError(FrameUnexpected) を返す
        // (RFC 9114 Section 7.2.4)
        let mut stream = RequestStream::new(0, Role::Server);
        // SETTINGS フレーム: type=0x04, len=2, payload=[0x02, 0x01]
        // 0x02 は ENABLE_PUSH (HTTP/2 専用設定 ID)
        let data = [0x04, 0x02, 0x02, 0x01];
        stream.receive(&data, false);
        let result = stream.process_raw();
        assert!(
            matches!(
                result,
                Err(Error::ConnectionError(ErrorCode::FrameUnexpected))
            ),
            "H3_FRAME_UNEXPECTED になること: {result:?}"
        );
    }

    #[test]
    fn test_request_stream_goaway_frame_is_connection_error() {
        let mut stream = RequestStream::new(0, Role::Server);
        // GOAWAY フレーム (0x07) はリクエストストリームで接続エラー (RFC 9114 Section 7.2.6)
        let data = [0x07, 0x01, 0x00];
        stream.receive(&data, false);
        let result = stream.process_raw();
        assert!(
            matches!(
                result,
                Err(Error::ConnectionError(ErrorCode::FrameUnexpected))
            ),
            "H3_FRAME_UNEXPECTED になること: {result:?}"
        );
    }

    #[test]
    fn test_request_stream_fin_without_headers_is_message_error() {
        // HEADERS なしで FIN は malformed (RFC 9114 Section 4.1, 4.1.2)
        let mut stream = RequestStream::new(0, Role::Server);
        stream.receive(&[], true);
        let result = stream.process_raw();
        assert!(
            matches!(result, Err(Error::StreamError(ErrorCode::MessageError))),
            "expected StreamError(MessageError), got {result:?}"
        );
    }

    #[test]
    fn test_request_stream_fin_after_headers_is_stream_end() {
        // HEADERS 受信後の FIN は正常終了
        let mut stream = RequestStream::new(0, Role::Server);
        // HEADERS フレーム (QPACK: RIC=0, DeltaBase=0, Indexed :method GET)
        let data = [0x01, 0x03, 0x00, 0x00, 0xd1];
        stream.receive(&data, false);
        let _ = stream.process_raw().expect("テスト用の処理に成功すること"); // Headers
        stream.receive(&[], true);
        let result = stream.process_raw().expect("テスト用の処理に成功すること");
        assert!(
            matches!(result, Some(RawReceivedData::StreamEnd)),
            "expected StreamEnd, got {result:?}"
        );
    }

    #[test]
    fn test_request_stream_receive_raw() {
        let mut stream = RequestStream::new(0, Role::Server);

        // HEADERS フレーム (QPACK: RIC=0, DeltaBase=0, Indexed :method GET)
        let data = [0x01, 0x03, 0x00, 0x00, 0xd1];
        stream.receive(&data, false);

        let result = stream
            .process_raw()
            .expect("テスト用の処理に成功すること")
            .expect("テスト用の処理に成功すること");
        if let RawReceivedData::Headers(encoded) = result {
            // エンコードされたフィールドセクションが返される
            assert_eq!(encoded, vec![0x00, 0x00, 0xd1]);
        } else {
            panic!("expected Headers");
        }
    }

    #[test]
    fn test_request_stream_qpack_encoded_field_section_size_limit() {
        // HEADERS のペイロードが上限を超える場合は、フレームデコーダーが
        // ペイロードを Vec へコピーする前に QPACK_DECOMPRESSION_FAILED の
        // ストリームエラーで拒否すること (RFC 9204 Section 7.4)。
        let mut stream = RequestStream::new(0, Role::Server);
        stream.set_max_qpack_encoded_field_section_size(3);
        stream.receive(&[0x01, 0x04, 0x00, 0x00, 0x00, 0x00], false);
        let result = stream.process_raw();
        assert!(
            matches!(
                result,
                Err(Error::StreamError(ErrorCode::QpackDecompressionFailed))
            ),
            "上限超過の HEADERS は QPACK_DECOMPRESSION_FAILED のストリームエラーになること: {result:?}"
        );

        // 上限ちょうどの HEADERS は受理され、エンコード済みヘッダーとして
        // 返ること。
        let mut stream = RequestStream::new(0, Role::Server);
        stream.set_max_qpack_encoded_field_section_size(3);
        stream.receive(&[0x01, 0x03, 0x00, 0x00, 0xd1], false);
        let result = stream
            .process_raw()
            .expect("テスト用フレームの処理に成功すること")
            .expect("HEADERS として返ること");
        assert!(
            matches!(result, RawReceivedData::Headers(_)),
            "上限ちょうどの HEADERS は受理されること"
        );
    }

    #[test]
    fn test_request_stream_received_body_limit() {
        // 受信ボディの累積上限を超えた DATA は H3_EXCESSIVE_LOAD で拒否する
        let mut stream = RequestStream::new(0, Role::Server);
        stream.set_max_received_body_size(4);
        assert_eq!(stream.max_received_body_size(), 4);

        // HEADERS フレーム (QPACK: RIC=0, DeltaBase=0, Indexed :method GET)
        let headers_frame = [0x01, 0x03, 0x00, 0x00, 0xd1];
        stream.receive(&headers_frame, false);
        let _ = stream
            .process_raw()
            .expect("テスト用の処理に成功すること")
            .expect("テスト用の処理に成功すること");

        // 上限ちょうどの DATA は受理される
        let data_frame = [0x00, 0x04, b'h', b'e', b'l', b'l'];
        stream.receive(&data_frame, false);
        let result = stream.process_raw().expect("テスト用の処理に成功すること");
        assert!(
            matches!(result, Some(RawReceivedData::Data(_))),
            "上限ちょうどの DATA は受理されること"
        );
        assert_eq!(stream.received_body(), b"hell");

        // 上限を超える DATA は H3_EXCESSIVE_LOAD (RFC 9114 Section 8.1)
        let data_frame = [0x00, 0x01, b'o'];
        stream.receive(&data_frame, false);
        let result = stream.process_raw();
        assert!(
            matches!(
                result,
                Err(Error::ConnectionError(ErrorCode::ExcessiveLoad))
            ),
            "上限を超える DATA は H3_EXCESSIVE_LOAD になること"
        );
    }

    #[test]
    fn test_request_stream_wt_connect_body_is_not_limited() {
        // WebTransport CONNECT ストリームの DATA は Capsule データであり、
        // recv_body に累積しないためボディ上限の対象外である
        let mut stream = RequestStream::new(0, Role::Server);
        stream.set_wt_connect();
        stream.set_max_received_body_size(1);

        let headers_frame = [0x01, 0x03, 0x00, 0x00, 0xd1];
        stream.receive(&headers_frame, false);
        let _ = stream
            .process_raw()
            .expect("テスト用の処理に成功すること")
            .expect("テスト用の処理に成功すること");

        let data_frame = [0x00, 0x05, b'h', b'e', b'l', b'l', b'o'];
        stream.receive(&data_frame, false);
        let result = stream.process_raw().expect("テスト用の処理に成功すること");
        assert!(
            matches!(result, Some(RawReceivedData::Data(_))),
            "WT CONNECT の DATA はボディ上限の対象外であること"
        );
        assert!(
            stream.received_body().is_empty(),
            "WT CONNECT の DATA は recv_body に累積しないこと"
        );
    }

    #[test]
    fn test_request_stream_second_headers_is_trailers() {
        // ヘッダー → DATA → 2 回目 HEADERS はトレーラーとして Trailers バリアントを返す
        // (RFC 9114 Section 4.1)
        let mut stream = RequestStream::new(0, Role::Server);

        // 1 回目 HEADERS フレーム
        let headers_frame = [0x01, 0x03, 0x00, 0x00, 0xd1];
        stream.receive(&headers_frame, false);
        let result = stream
            .process_raw()
            .expect("テスト用の処理に成功すること")
            .expect("テスト用の処理に成功すること");
        assert!(
            matches!(result, RawReceivedData::Headers(_)),
            "expected Headers, got {result:?}"
        );

        // DATA フレーム
        let data_frame = [0x00, 0x05, b'h', b'e', b'l', b'l', b'o'];
        stream.receive(&data_frame, false);
        let result = stream
            .process_raw()
            .expect("テスト用の処理に成功すること")
            .expect("テスト用の処理に成功すること");
        assert!(
            matches!(result, RawReceivedData::Data(_)),
            "expected Data, got {result:?}"
        );

        // 2 回目 HEADERS フレーム (トレーラー)
        stream.receive(&headers_frame, false);
        let result = stream
            .process_raw()
            .expect("テスト用の処理に成功すること")
            .expect("テスト用の処理に成功すること");
        assert!(
            matches!(result, RawReceivedData::Trailers(_)),
            "expected Trailers, got {result:?}"
        );
    }

    #[test]
    fn test_request_stream_notify_informational_resets_state() {
        // notify_informational() で ReceivingBody → WaitingHeaders に戻る
        // (1xx 受信後に最終レスポンス HEADERS を受け入れられるようにする)
        let mut stream = RequestStream::new(0, Role::Server);

        // 1 回目 HEADERS (1xx として扱う)
        let headers_frame = [0x01, 0x03, 0x00, 0x00, 0xd1];
        stream.receive(&headers_frame, false);
        let result = stream
            .process_raw()
            .expect("テスト用の処理に成功すること")
            .expect("テスト用の処理に成功すること");
        assert!(matches!(result, RawReceivedData::Headers(_)));

        // 1xx 通知 (状態を WaitingHeaders に戻す)
        stream.notify_informational();

        // 2 回目 HEADERS は最終レスポンスとして Headers を返す (Trailers ではない)
        stream.receive(&headers_frame, false);
        let result = stream
            .process_raw()
            .expect("テスト用の処理に成功すること")
            .expect("テスト用の処理に成功すること");
        assert!(
            matches!(result, RawReceivedData::Headers(_)),
            "expected Headers for final response after 1xx, got {result:?}"
        );

        // DATA も正常に受信できる
        let data_frame = [0x00, 0x03, b'f', b'o', b'o'];
        stream.receive(&data_frame, false);
        let result = stream
            .process_raw()
            .expect("テスト用の処理に成功すること")
            .expect("テスト用の処理に成功すること");
        assert!(
            matches!(result, RawReceivedData::Data(_)),
            "expected Data after final response, got {result:?}"
        );
    }

    #[test]
    fn test_request_stream_headers_after_trailers_is_error() {
        // トレーラー受信後の HEADERS は接続エラー (RFC 9114 Section 4.1)
        let mut stream = RequestStream::new(0, Role::Server);

        // 1 回目 HEADERS
        let headers_frame = [0x01, 0x03, 0x00, 0x00, 0xd1];
        stream.receive(&headers_frame, false);
        let _ = stream
            .process_raw()
            .expect("テスト用の処理に成功すること")
            .expect("テスト用の処理に成功すること"); // Headers

        // 2 回目 HEADERS (トレーラー)
        stream.receive(&headers_frame, false);
        let _ = stream
            .process_raw()
            .expect("テスト用の処理に成功すること")
            .expect("テスト用の処理に成功すること"); // Trailers

        // 3 回目 HEADERS は接続エラー
        stream.receive(&headers_frame, false);
        let result = stream.process_raw();
        assert!(
            matches!(
                result,
                Err(Error::ConnectionError(ErrorCode::FrameUnexpected))
            ),
            "H3_FRAME_UNEXPECTED になること: {result:?}"
        );
    }

    #[test]
    fn test_request_stream_server_first_frame_wt_stream_is_ignored() {
        // サーバー側のリクエストストリーム先頭位置の WT_STREAM (0x41) は
        // "the very first bytes sent by the initiator of a bidirectional stream" に
        // 該当し MUST NOT の対象外として無視される
        // (draft-ietf-webtrans-http3-17 Section 4.3 / RFC 9114 Section 9)
        //
        // connection 層経由ではこの経路に到達しない (サーバーはクライアント開始の
        // 新規双方向ストリームの先頭 varint を dispatch_client_bidi_stream で判定し、
        // 0x41 なら WT 経路・保留・拒否のいずれかに回す)。公開 RequestStream API を
        // 直接使う場合の防御的な挙動である。
        let mut stream = RequestStream::new(0, Role::Server);
        // type=0x41 (2 バイト varint) + len=0
        // ワイヤ実態としては session ID=0 の WT ストリームヘッダーとバイト同一
        // (session ID=0 は StreamHeader として合法なため実ワイヤ到達可能)
        let wt_stream = [0x40, 0x41, 0x00];
        stream.receive(&wt_stream, false);
        let result = stream.process_raw().expect("テスト用の処理に成功すること");
        assert!(result.is_none(), "WT_STREAM は無視されること: {result:?}");

        // 無視後もストリームは正常に動作し、後続の HEADERS が処理される
        let headers_frame = [0x01, 0x03, 0x00, 0x00, 0xd1];
        stream.receive(&headers_frame, false);
        let result = stream
            .process_raw()
            .expect("テスト用の処理に成功すること")
            .expect("テスト用の処理に成功すること");
        assert!(
            matches!(result, RawReceivedData::Headers(_)),
            "WT_STREAM の無視後に HEADERS が処理されること: {result:?}"
        );
    }

    #[test]
    fn test_request_stream_server_first_frame_wt_stream_len_nonzero_is_ignored() {
        // サーバー側の先頭位置の WT_STREAM (0x41) は未知フレームとして無視される
        // (draft-ietf-webtrans-http3-17 Section 4.3 / RFC 9114 Section 9)。
        //
        // WT_STREAM は length を持たないため、ワイヤ上の 2 番目の可変長整数は
        // session ID である。本実装はサーバー側の先頭位置に限り HTTP/3 フレームとして
        // length に解釈して消費する (session ID が 0 以外なら解釈がずれるが、
        // 先頭シグナルとしての利用は connection 層のディスパッチが担う)。
        let mut stream = RequestStream::new(0, Role::Server);
        // type=0x41 (2 バイト varint), len=1, payload=[0x00]
        // 人工構築: session ID は 4 の倍数制約があるため実ワイヤのヘッダーとは
        // 一致しないが、length 前置のフレームとして解釈される場合の消費量を検証する
        let wt_stream = [0x40, 0x41, 0x01, 0x00];
        stream.receive(&wt_stream, false);
        let result = stream.process_raw().expect("テスト用の処理に成功すること");
        assert!(result.is_none(), "WT_STREAM は無視されること: {result:?}");

        // 無視後もストリームは正常に動作し、後続の HEADERS が処理される
        let headers_frame = [0x01, 0x03, 0x00, 0x00, 0xd1];
        stream.receive(&headers_frame, false);
        let result = stream
            .process_raw()
            .expect("テスト用の処理に成功すること")
            .expect("テスト用の処理に成功すること");
        assert!(
            matches!(result, RawReceivedData::Headers(_)),
            "WT_STREAM の無視後に HEADERS が処理されること: {result:?}"
        );
    }

    #[test]
    fn test_request_stream_server_first_frame_wt_stream_split_chunks_is_ignored() {
        // 先頭の WT_STREAM (0x41) が複数チャンクに分割されて到着しても
        // フレーム全体の消費時に先頭フレーム処理済みフラグが立つため、
        // 先頭位置の扱い (無視) が維持される
        let mut stream = RequestStream::new(0, Role::Server);
        // type=0x41 (2 バイト varint) を 2 チャンクに分割
        let chunk1 = [0x40];
        stream.receive(&chunk1, false);
        let result = stream.process_raw().expect("テスト用の処理に成功すること");
        assert!(result.is_none(), "型が未確定の間は待機すること: {result:?}");

        // 残りの varint バイト + len=0
        let chunk2 = [0x41, 0x00];
        stream.receive(&chunk2, false);
        let result = stream.process_raw().expect("テスト用の処理に成功すること");
        assert!(result.is_none(), "WT_STREAM は無視されること: {result:?}");
    }

    #[test]
    fn test_request_stream_truncated_frame_is_frame_error() {
        // 可変長整数が途中で終わる入力は WT_STREAM 型の判定対象にせず、
        // 一般のフレーム途中切れとして H3_FRAME_ERROR のままにすること
        // (RFC 9114 Section 7.1)
        let mut stream = RequestStream::new(0, Role::Server);

        // 1 フレーム目: 予約フレーム (0x21) は無視される (RFC 9114 Section 7.2.8)
        let reserved = [0x21, 0x00];
        stream.receive(&reserved, false);
        let result = stream.process_raw().expect("テスト用の処理に成功すること");
        assert!(result.is_none(), "予約フレームは無視されること: {result:?}");

        // 2 フレーム目: type=0x41 の 1 バイト目だけで FIN する (型を確定できない)
        stream.receive(&[0x40], true);
        let result = stream.process_raw();
        assert!(
            matches!(result, Err(Error::ConnectionError(ErrorCode::FrameError))),
            "H3_FRAME_ERROR になること: {result:?}"
        );
    }

    #[test]
    fn test_request_stream_server_second_frame_wt_stream_without_length_is_frame_unexpected() {
        // WT_STREAM は length を持たないため、フレームタイプの可変長整数だけで
        // 不正位置と判定できること (draft-ietf-webtrans-http3-17 Section 4.3)
        let mut stream = RequestStream::new(0, Role::Server);

        // 1 フレーム目: 予約フレーム (0x21) は無視される (RFC 9114 Section 7.2.8)
        let reserved = [0x21, 0x00];
        stream.receive(&reserved, false);
        let result = stream.process_raw().expect("テスト用の処理に成功すること");
        assert!(result.is_none(), "予約フレームは無視されること: {result:?}");

        // 2 フレーム目: フレームタイプ 0x41 までで length が存在しない入力でも
        // 接続エラーになること
        let wt_stream_type_only = [0x40, 0x41];
        stream.receive(&wt_stream_type_only, false);
        let result = stream.process_raw();
        assert!(
            matches!(
                result,
                Err(Error::ConnectionError(ErrorCode::FrameUnexpected))
            ),
            "H3_FRAME_UNEXPECTED になること: {result:?}"
        );
    }

    #[test]
    fn test_request_stream_server_initiated_stream_wt_stream_is_frame_unexpected() {
        // サーバー開始の双方向ストリーム (stream_id = 1) の受信方向は開始者が
        // サーバーであり、クライアント開始 bidi の先頭例外は適用されない。
        // 先頭の WT_STREAM (0x41) も H3_FRAME_UNEXPECTED になること
        // (draft-ietf-webtrans-http3-17 Section 4.3)。
        let mut stream = RequestStream::new(1, Role::Server);
        stream.receive(&[0x40, 0x41], false);
        let result = stream.process_raw();
        assert!(
            matches!(
                result,
                Err(Error::ConnectionError(ErrorCode::FrameUnexpected))
            ),
            "サーバー開始ストリームでは先頭例外を適用しないこと: {result:?}"
        );
    }

    #[test]
    fn test_request_stream_client_uni_stream_wt_stream_is_frame_unexpected() {
        // 単方向ストリーム (stream_id = 2 は ClientUni) は双方向ストリームではないため、
        // 先頭の WT_STREAM (0x41) にも例外を適用しない
        // (draft-ietf-webtrans-http3-17 Section 4.3)。
        let mut stream = RequestStream::new(2, Role::Server);
        stream.receive(&[0x40, 0x41], false);
        let result = stream.process_raw();
        assert!(
            matches!(
                result,
                Err(Error::ConnectionError(ErrorCode::FrameUnexpected))
            ),
            "単方向ストリームでは先頭例外を適用しないこと: {result:?}"
        );
    }

    #[test]
    fn test_request_stream_wt_stream_with_incomplete_length_is_frame_unexpected() {
        // WT_STREAM の型が確定した後は、後続の可変長整数が不完全でも
        // 型の受信時点で H3_FRAME_UNEXPECTED になること
        // (draft-ietf-webtrans-http3-17 Section 4.3: WT_STREAM は length を持たない
        //  ため、後続バイトを length として解釈しない)
        let mut stream = RequestStream::new(0, Role::Server);

        // 1 フレーム目: 予約フレーム (0x21) は無視される (RFC 9114 Section 7.2.8)
        stream.receive(&[0x21, 0x00], false);
        let result = stream.process_raw().expect("テスト用の処理に成功すること");
        assert!(result.is_none(), "予約フレームは無視されること: {result:?}");

        // 2 フレーム目: 型 0x41 + 8 バイト可変長整数の途中 (2 バイト目まで)
        stream.receive(&[0x40, 0x41, 0xc0, 0x00], false);
        let result = stream.process_raw();
        assert!(
            matches!(
                result,
                Err(Error::ConnectionError(ErrorCode::FrameUnexpected))
            ),
            "型が確定すれば length が不完全でも H3_FRAME_UNEXPECTED になること: {result:?}"
        );
    }

    #[test]
    fn test_request_stream_server_wt_stream_after_ignored_first_frame_is_frame_unexpected() {
        // サーバー側の先頭位置で WT_STREAM を無視した後、2 個目の WT_STREAM は
        // 先頭位置ではないため接続エラーにする
        // (draft-ietf-webtrans-http3-17 Section 4.3)。
        // 先頭フレーム処理済みフラグが `Frame::Unknown` の消費時にも立つことを固定する。
        let mut stream = RequestStream::new(0, Role::Server);

        // 1 フレーム目: 先頭位置の WT_STREAM は無視される
        stream.receive(&[0x40, 0x41, 0x00], false);
        let result = stream.process_raw().expect("テスト用の処理に成功すること");
        assert!(
            result.is_none(),
            "先頭位置の WT_STREAM は無視されること: {result:?}"
        );

        // 2 フレーム目: 同じ WT_STREAM でも 2 個目は接続エラー
        stream.receive(&[0x40, 0x41, 0x00], false);
        let result = stream.process_raw();
        assert!(
            matches!(
                result,
                Err(Error::ConnectionError(ErrorCode::FrameUnexpected))
            ),
            "先頭以外の WT_STREAM は H3_FRAME_UNEXPECTED になること: {result:?}"
        );
    }

    #[test]
    fn test_request_stream_server_second_frame_wt_stream_split_varint_is_frame_unexpected() {
        // WT_STREAM 型の可変長整数が 2 チャンクに分割されて到着しても、
        // 型が確定した時点で不正位置と判定できること
        // (draft-ietf-webtrans-http3-17 Section 4.3)
        let mut stream = RequestStream::new(0, Role::Server);

        // 1 フレーム目: 予約フレーム (0x21) は無視される (RFC 9114 Section 7.2.8)
        let reserved = [0x21, 0x00];
        stream.receive(&reserved, false);
        let result = stream.process_raw().expect("テスト用の処理に成功すること");
        assert!(result.is_none(), "予約フレームは無視されること: {result:?}");

        // 2 フレーム目: type=0x41 の 1 バイト目だけでは型を確定できないため待機する
        let chunk1 = [0x40];
        stream.receive(&chunk1, false);
        let result = stream.process_raw().expect("テスト用の処理に成功すること");
        assert!(result.is_none(), "型が未確定の間は待機すること: {result:?}");

        // 2 バイト目で型が 0x41 に確定するため、length の到着を待たずに接続エラー
        let chunk2 = [0x41];
        stream.receive(&chunk2, false);
        let result = stream.process_raw();
        assert!(
            matches!(
                result,
                Err(Error::ConnectionError(ErrorCode::FrameUnexpected))
            ),
            "H3_FRAME_UNEXPECTED になること: {result:?}"
        );
    }

    #[test]
    fn test_request_stream_client_first_frame_wt_stream_without_length_is_frame_unexpected() {
        // クライアント側でも length を持たない WT_STREAM 型だけで判定できること
        // (draft-ietf-webtrans-http3-17 Section 4.3)
        let mut stream = RequestStream::new(0, Role::Client);
        let wt_stream_type_only = [0x40, 0x41];
        stream.receive(&wt_stream_type_only, false);
        let result = stream.process_raw();
        assert!(
            matches!(
                result,
                Err(Error::ConnectionError(ErrorCode::FrameUnexpected))
            ),
            "H3_FRAME_UNEXPECTED になること: {result:?}"
        );
    }

    #[test]
    fn test_request_stream_client_second_frame_wt_stream_is_frame_unexpected() {
        // クライアント側のリクエストストリーム 2 フレーム目以降の WT_STREAM (0x41) も
        // H3_FRAME_UNEXPECTED 接続エラー (draft-ietf-webtrans-http3-17 Section 4.3)
        let mut stream = RequestStream::new(0, Role::Client);

        // 1 フレーム目: 予約フレーム (0x21) は無視される (RFC 9114 Section 7.2.8)
        let reserved = [0x21, 0x00];
        stream.receive(&reserved, false);
        let result = stream.process_raw().expect("テスト用の処理に成功すること");
        assert!(result.is_none(), "予約フレームは無視されること: {result:?}");

        // 2 フレーム目: WT_STREAM (0x41) は接続エラー
        let wt_stream = [0x40, 0x41, 0x00];
        stream.receive(&wt_stream, false);
        let result = stream.process_raw();
        assert!(
            matches!(
                result,
                Err(Error::ConnectionError(ErrorCode::FrameUnexpected))
            ),
            "H3_FRAME_UNEXPECTED になること: {result:?}"
        );
    }

    #[test]
    fn test_request_stream_data_payload_starting_with_wt_stream_value_is_accepted() {
        // アプリケーションデータのペイロード中に WT_STREAM と同じバイト列が現れても、
        // フレームタイプの位置ではないため WT_STREAM として扱わないこと
        // (draft-ietf-webtrans-http3-17 Section 4.3)
        let mut stream = RequestStream::new(0, Role::Server);

        let headers_frame = [0x01, 0x03, 0x00, 0x00, 0xd1];
        stream.receive(&headers_frame, false);
        let _ = stream
            .process_raw()
            .expect("テスト用の処理に成功すること")
            .expect("テスト用の処理に成功すること");

        // DATA フレーム (type=0x00, len=2) のペイロードが 0x40 0x41 で始まる
        let data_frame = [0x00, 0x02, 0x40, 0x41];
        stream.receive(&data_frame, false);
        let result = stream
            .process_raw()
            .expect("テスト用の処理に成功すること")
            .expect("テスト用の処理に成功すること");
        assert!(
            matches!(result, RawReceivedData::Data(ref data) if data.as_ref() == [0x40, 0x41]),
            "ペイロード中の 0x41 は WT_STREAM として扱わないこと: {result:?}"
        );
    }

    /// 受信完了 (FIN 受信) 後の HEADERS / DATA / TRAILERS を拒否し、
    /// 受信状態と bodyLen を変えないこと。接続層の FIN 前提に頼らず、
    /// 公開 `RequestStream` API 単体でも安全であることを固定する。
    #[test]
    fn test_request_stream_rejects_frames_after_complete() {
        let mut stream = RequestStream::new(0, Role::Server);

        // HEADERS → DATA → FIN の順で受信し、受信完了状態にする。
        let headers_frame = [0x01, 0x03, 0x00, 0x00, 0xd1];
        stream.receive(&headers_frame, false);
        let _ = stream
            .process_raw()
            .expect("テスト用の処理に成功すること")
            .expect("テスト用の処理に成功すること"); // Headers
        let data_frame = [0x00, 0x02, b'h', b'i'];
        stream.receive(&data_frame, false);
        let result = stream
            .process_raw()
            .expect("テスト用の処理に成功すること")
            .expect("テスト用の処理に成功すること");
        assert!(
            matches!(result, RawReceivedData::Data(_)),
            "受信完了前の DATA は受理されること: {result:?}"
        );
        assert_eq!(
            stream.received_body(),
            b"hi",
            "受信完了前のボディが保持されていること"
        );

        stream.receive(&[], true);
        let result = stream.process_raw().expect("テスト用の処理に成功すること");
        assert!(
            matches!(result, Some(RawReceivedData::StreamEnd)),
            "FIN で StreamEnd が返ること: {result:?}"
        );
        assert_eq!(
            stream.recv_state,
            RequestRecvState::Complete,
            "FIN 受信で受信完了状態になること"
        );
        assert_eq!(
            stream.state(),
            StreamState::RemoteClosed,
            "FIN 受信でリモート側がクローズされること"
        );

        // 受信完了後の HEADERS (トレーラーも HEADERS フレームで表現される) は
        // 接続エラーで拒否し、受信状態と bodyLen を変えない。
        stream.receive(&headers_frame, false);
        let result = stream.process_raw();
        assert!(
            matches!(
                result,
                Err(Error::ConnectionError(ErrorCode::FrameUnexpected))
            ),
            "受信完了後の HEADERS / TRAILERS は H3_FRAME_UNEXPECTED になること: {result:?}"
        );
        assert_eq!(
            stream.recv_state,
            RequestRecvState::Complete,
            "拒否後も受信状態が Complete のままであること"
        );
        assert_eq!(
            stream.state(),
            StreamState::RemoteClosed,
            "拒否後もストリーム状態が変わらないこと"
        );
        assert_eq!(
            stream.received_body(),
            b"hi",
            "拒否後も bodyLen が変わらないこと"
        );

        // 受信完了後の DATA も接続エラーで拒否し、bodyLen を変えない。
        stream.receive(&data_frame, false);
        let result = stream.process_raw();
        assert!(
            matches!(
                result,
                Err(Error::ConnectionError(ErrorCode::FrameUnexpected))
            ),
            "受信完了後の DATA は H3_FRAME_UNEXPECTED になること: {result:?}"
        );
        assert_eq!(
            stream.recv_state,
            RequestRecvState::Complete,
            "拒否後も受信状態が Complete のままであること"
        );
        assert_eq!(
            stream.received_body(),
            b"hi",
            "拒否後も bodyLen が変わらないこと"
        );
    }

    #[test]
    fn test_send_body_bytes_combines_small_payload_into_one_chunk() {
        // 4 KiB 以下のペイロードは DATA ヘッダーと結合して 1 チャンクになること。
        // 元の Bytes が大きなバッファを共有していても、コピーで独立させる。
        let mut stream = RequestStream::new(0, Role::Client);
        stream
            .send_encoded_headers(&[0x00], false, false)
            .expect("HEADERS の送信に成功すること");
        let headers_chunk = stream.take_send_data();
        assert!(
            !headers_chunk.is_empty(),
            "HEADERS チャンクが取得できること"
        );

        stream
            .send_body_bytes(Bytes::from_static(b"hello"), true)
            .expect("ボディの送信に成功すること");
        // DATA フレーム (型 0x00、長さ 5) と "hello" が 1 チャンクに収まる
        let data_chunk = stream.take_send_data();
        assert_eq!(data_chunk.as_ref(), &b"\x00\x05hello"[..]);
        // データを消費した後は FIN の交付待ちになる
        assert!(
            stream.has_fin_pending(),
            "データ消費後に FIN が交付待ちになること"
        );
    }

    #[test]
    fn test_send_body_bytes_keeps_large_payload_as_separate_chunk() {
        // 4 KiB を超えるペイロードはヘッダーと分離し、ペイロードをコピーしないこと。
        let mut stream = RequestStream::new(0, Role::Client);
        stream
            .send_encoded_headers(&[0x00], false, false)
            .expect("HEADERS の送信に成功すること");
        let _ = stream.take_send_data();

        let payload = Bytes::from(vec![b'x'; SMALL_DATA_COPY_THRESHOLD + 1]);
        let expected_len = payload.len();
        stream
            .send_body_bytes(payload.clone(), false)
            .expect("ボディの送信に成功すること");
        // 1 チャンク目は DATA ヘッダーのみ、2 チャンク目はペイロードそのもの
        let header_chunk = stream.take_send_data();
        assert!(
            header_chunk.len() < expected_len,
            "DATA ヘッダーのみのチャンクが取得できること"
        );
        let payload_chunk = stream.take_send_data();
        assert_eq!(payload_chunk.len(), expected_len);
        assert!(
            payload_chunk.as_ptr() == payload.as_ptr(),
            "ペイロードがコピーされずに同じ確保を共有すること"
        );
    }
}
