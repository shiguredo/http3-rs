//! HTTP/3 ストリーム (RFC 9114 Section 6)
//!
//! HTTP/3 で使用されるストリームの管理とバッファリングを提供。

mod control;
pub mod request;

use std::collections::VecDeque;

use bytes::{Bytes, BytesMut};

pub(crate) use control::{ControlStreamRecv, ControlStreamSend};
pub use request::RequestStream;

/// 小さなデータをコピーして親の確保から独立させる上限 (バイト)
///
/// 入力 `Bytes` から切り出した小さなデータを長く保持すると、元の受信バッファ
/// 全体が解放されない。この上限以下のデータはコピーして独立させる。
pub(crate) const SMALL_DATA_COPY_THRESHOLD: usize = 4 * 1024;

/// 単方向ストリームタイプ (RFC 9114 Section 6.2)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum UniStreamType {
    /// Control Stream (0x00)
    Control = 0x00,
    /// Push Stream (0x01) - 未サポート
    Push = 0x01,
    /// QPACK Encoder Stream (0x02)
    QpackEncoder = 0x02,
    /// QPACK Decoder Stream (0x03)
    QpackDecoder = 0x03,
    /// WebTransport Stream (0x54) - draft-ietf-webtrans-http3-15
    WebTransport = 0x54,
}

impl UniStreamType {
    /// ストリームタイプから `UniStreamType` を作成
    pub fn from_type(t: u64) -> Option<Self> {
        match t {
            0x00 => Some(Self::Control),
            0x01 => Some(Self::Push),
            0x02 => Some(Self::QpackEncoder),
            0x03 => Some(Self::QpackDecoder),
            0x54 => Some(Self::WebTransport),
            _ => None,
        }
    }

    /// 予約されたストリームタイプかどうか (0x1f * N + 0x21)
    pub fn is_reserved(t: u64) -> bool {
        t >= 0x21 && (t - 0x21).is_multiple_of(0x1f)
    }
}

/// ストリーム ID からストリーム種別を判定
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    /// クライアント開始の双方向ストリーム
    ClientBidi,
    /// サーバー開始の双方向ストリーム
    ServerBidi,
    /// クライアント開始の単方向ストリーム
    ClientUni,
    /// サーバー開始の単方向ストリーム
    ServerUni,
}

impl StreamKind {
    /// ストリーム ID から種別を判定
    ///
    /// QUIC ストリーム ID の下位 2 ビットで判定:
    /// - 0b00: Client-Initiated, Bidirectional
    /// - 0b01: Server-Initiated, Bidirectional
    /// - 0b10: Client-Initiated, Unidirectional
    /// - 0b11: Server-Initiated, Unidirectional
    pub fn from_stream_id(stream_id: u64) -> Self {
        match stream_id & 0x03 {
            0x00 => Self::ClientBidi,
            0x01 => Self::ServerBidi,
            0x02 => Self::ClientUni,
            0x03 => Self::ServerUni,
            _ => unreachable!(),
        }
    }

    /// 双方向ストリームかどうか
    pub fn is_bidirectional(self) -> bool {
        matches!(self, Self::ClientBidi | Self::ServerBidi)
    }

    /// 単方向ストリームかどうか
    pub fn is_unidirectional(self) -> bool {
        matches!(self, Self::ClientUni | Self::ServerUni)
    }

    /// クライアント開始のストリームかどうか
    pub fn is_client_initiated(self) -> bool {
        matches!(self, Self::ClientBidi | Self::ClientUni)
    }

    /// サーバー開始のストリームかどうか
    pub fn is_server_initiated(self) -> bool {
        matches!(self, Self::ServerBidi | Self::ServerUni)
    }
}

/// ストリーム状態
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StreamState {
    /// オープン
    #[default]
    Open,
    /// ローカル側が FIN 送信済み
    LocalClosed,
    /// リモート側が FIN 送信済み
    RemoteClosed,
    /// 完全にクローズ
    Closed,
    /// リセット済み (RESET_STREAM 受信)
    Reset,
}

impl StreamState {
    /// ローカル側をクローズ
    pub fn close_local(&mut self) {
        *self = match *self {
            Self::Open => Self::LocalClosed,
            Self::RemoteClosed => Self::Closed,
            other => other,
        };
    }

    /// リモート側をクローズ
    pub fn close_remote(&mut self) {
        *self = match *self {
            Self::Open => Self::RemoteClosed,
            Self::LocalClosed => Self::Closed,
            other => other,
        };
    }

    /// リセット状態に遷移
    pub fn reset(&mut self) {
        *self = Self::Reset;
    }

    /// リセット済みかどうか
    pub fn is_reset(self) -> bool {
        matches!(self, Self::Reset)
    }

    /// 送信可能かどうか
    pub fn can_send(self) -> bool {
        matches!(self, Self::Open | Self::RemoteClosed)
    }

    /// 受信可能かどうか
    pub fn can_receive(self) -> bool {
        matches!(self, Self::Open | Self::LocalClosed)
    }
}

/// 送信バッファ
#[derive(Debug, Default)]
pub struct SendBuffer {
    /// 送信待ちのチャンク
    chunks: VecDeque<Bytes>,
    /// 先頭チャンクの消費済みオフセット
    consumed: usize,
    /// FIN フラグ
    fin: bool,
    /// FIN が QUIC 層に引き渡し済みか
    fin_sent: bool,
}

impl SendBuffer {
    /// 新しい送信バッファを作成
    pub fn new() -> Self {
        Self::default()
    }

    /// 送信データを追加
    ///
    /// スライスを `Bytes` にコピーしてチャンクとして積む。所有権付きの
    /// `Bytes` がある場合は [`Self::push_bytes`] を使う。
    pub fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.chunks.push_back(Bytes::copy_from_slice(data));
    }

    /// 所有権付きの `Bytes` を送信データとして追加
    ///
    /// ペイロードのコピーは発生しない。
    pub fn push_bytes(&mut self, data: Bytes) {
        if data.is_empty() {
            return;
        }
        self.chunks.push_back(data);
    }

    /// FIN を設定
    pub fn set_fin(&mut self) {
        self.fin = true;
    }

    /// FIN が設定されているか
    pub fn is_fin(&self) -> bool {
        self.fin
    }

    /// 送信可能な先頭チャンクのデータを取得
    ///
    /// 送信待ちのチャンクが無い場合は空スライスを返す。
    pub fn peek(&self) -> &[u8] {
        self.chunks
            .front()
            .map_or(&[], |chunk| &chunk[self.consumed..])
    }

    /// 先頭チャンクから指定バイト数を消費
    ///
    /// チャンクを使い切った場合は次のチャンクへ進む。
    pub fn consume(&mut self, len: usize) {
        let mut remaining = len;
        while remaining > 0 {
            let Some(front) = self.chunks.front() else {
                break;
            };
            let available = front.len().saturating_sub(self.consumed);
            if remaining < available {
                self.consumed += remaining;
                remaining = 0;
            } else {
                remaining -= available;
                self.chunks.pop_front();
                self.consumed = 0;
            }
        }
        debug_assert_eq!(remaining, 0, "consume length exceeds pending data");
    }

    /// 送信待ちの先頭チャンクを `Bytes` として取り出す
    ///
    /// 消費済みの先頭部分はコピーせずスライスで切り落とす。送信待ちの
    /// チャンクが複数ある場合、残りのチャンクは次の呼び出しで取り出す。
    pub fn take(&mut self) -> Bytes {
        let Some(chunk) = self.chunks.pop_front() else {
            return Bytes::new();
        };
        let consumed = std::mem::replace(&mut self.consumed, 0);
        if consumed == 0 {
            chunk
        } else {
            chunk.slice(consumed..)
        }
    }

    /// 送信待ちデータと FIN を破棄する
    ///
    /// STOP_SENDING 受信時など、送信方向が閉じられて以降のデータを送れない
    /// 状態になった場合に使用する。破棄後は `is_data_consumed` が true になるため、
    /// 両方向クローズ後に `Connection::remove_stream_if_done` で除去される。
    pub fn discard(&mut self) {
        self.chunks.clear();
        self.consumed = 0;
        self.fin = false;
        self.fin_sent = false;
    }

    /// 送信待ちのチャンクがあるか (FIN-only も含む)
    pub fn has_pending(&self) -> bool {
        !self.chunks.is_empty() || (self.fin && !self.fin_sent)
    }

    /// 送信待ちのチャンクが全て消費済みかどうか
    ///
    /// `has_pending` と違い FIN を含まないデータ専用の判定であり、
    /// 「FIN 設定済み && データ全消費済み && 未交付」の FIN 交付条件に使う。
    pub fn is_data_consumed(&self) -> bool {
        self.chunks.is_empty()
    }

    /// FIN を引き渡し済みとしてマークする
    pub fn mark_fin_sent(&mut self) {
        self.fin_sent = true;
    }

    /// FIN が引き渡し済みかどうか
    pub fn is_fin_sent(&self) -> bool {
        self.fin_sent
    }

    /// すべてのチャンクが送信済みで FIN も送信済みか
    pub fn is_complete(&self) -> bool {
        self.chunks.is_empty() && self.fin && self.fin_sent
    }
}

/// 受信バッファの内部表現
#[derive(Debug, Default)]
enum RecvData {
    /// データなし
    #[default]
    Empty,
    /// 入力の `Bytes` をそのまま保持する (ゼロコピー)
    Shared(Bytes),
    /// 連結が必要なデータを追記可能な `BytesMut` に保持する
    Accum(BytesMut),
}

impl RecvData {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Empty => &[],
            Self::Shared(bytes) => bytes,
            Self::Accum(buf) => buf,
        }
    }

    fn len(&self) -> usize {
        self.as_slice().len()
    }
}

/// 受信バッファ
#[derive(Debug, Default)]
pub struct RecvBuffer {
    /// バッファデータ
    data: RecvData,
    /// FIN 受信済み
    fin: bool,
}

impl RecvBuffer {
    /// 新しい受信バッファを作成
    pub fn new() -> Self {
        Self::default()
    }

    /// 借用スライスのデータを追加
    ///
    /// 入力が `&[u8]` の経路は所有権を受け取れないため、受信バッファが空でも
    /// ゼロコピーの fast-path は使わず、`BytesMut` へコピーして保持する。
    /// 未処理データが残っている場合は既存の `BytesMut` へ追記するため、
    /// チャンク分割されても追記が償却 O(1) になる。
    pub fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        match &mut self.data {
            RecvData::Empty => {
                let mut buf = BytesMut::new();
                buf.extend_from_slice(data);
                self.data = RecvData::Accum(buf);
            }
            RecvData::Shared(_) => {
                let RecvData::Shared(existing) = std::mem::replace(&mut self.data, RecvData::Empty)
                else {
                    unreachable!()
                };
                let mut buf = BytesMut::new();
                buf.extend_from_slice(&existing);
                buf.extend_from_slice(data);
                self.data = RecvData::Accum(buf);
            }
            RecvData::Accum(buf) => buf.extend_from_slice(data),
        }
    }

    /// 所有権付きの `Bytes` を追加
    ///
    /// バッファが空ならコピーせずに保持する。未処理データが残っている場合だけ
    /// 連結するが、いったん `BytesMut` に移行した後は追記を繰り返しても
    /// 既存データをコピーし直さない。
    pub fn push_bytes(&mut self, data: Bytes) {
        if data.is_empty() {
            return;
        }
        match &mut self.data {
            RecvData::Empty => self.data = RecvData::Shared(data),
            RecvData::Shared(_) => {
                let RecvData::Shared(existing) = std::mem::replace(&mut self.data, RecvData::Empty)
                else {
                    unreachable!()
                };
                // 受信バッファの上限は呼び出し側が検査する。
                let mut buf = BytesMut::new();
                buf.extend_from_slice(&existing);
                buf.extend_from_slice(&data);
                self.data = RecvData::Accum(buf);
            }
            RecvData::Accum(buf) => buf.extend_from_slice(&data),
        }
    }

    /// FIN を受信
    pub fn set_fin(&mut self) {
        self.fin = true;
    }

    /// FIN を受信済みか
    pub fn is_fin(&self) -> bool {
        self.fin
    }

    /// 読み取り可能なデータを取得
    pub fn peek(&self) -> &[u8] {
        self.data.as_slice()
    }

    /// 先頭 `len` バイトを `Bytes` として切り出し、バッファから消費する
    ///
    /// フレームデコーダーがペイロードをコピーせずスライスできるよう、
    /// 入力由来の `Bytes` はスライスで、連結した `BytesMut` は
    /// `split_to().freeze()` で切り出す。どちらもコピーは発生しない。
    pub fn take_prefix(&mut self, len: usize) -> Bytes {
        debug_assert!(
            len <= self.pending_len(),
            "take_prefix length exceeds buffered data"
        );
        match std::mem::replace(&mut self.data, RecvData::Empty) {
            RecvData::Empty => Bytes::new(),
            RecvData::Shared(bytes) => {
                let taken = bytes.slice(..len);
                let rest = bytes.slice(len..);
                if !rest.is_empty() {
                    self.data = RecvData::Shared(rest);
                }
                taken
            }
            RecvData::Accum(mut buf) => {
                let taken = buf.split_to(len).freeze();
                if !buf.is_empty() {
                    self.data = RecvData::Accum(buf);
                }
                taken
            }
        }
    }

    /// 先頭へ `Bytes` を戻す
    ///
    /// フレームのデコードに失敗した場合に、切り出したデータをバッファへ
    /// 戻すために使用する。通常の受信経路では呼ばれないため、ここでの
    /// 連結コピーはエラー経路に限られる。
    pub fn put_front(&mut self, data: Bytes) {
        if data.is_empty() {
            return;
        }
        match std::mem::replace(&mut self.data, RecvData::Empty) {
            RecvData::Empty => self.data = RecvData::Shared(data),
            RecvData::Shared(rest) => {
                let mut buf = BytesMut::new();
                buf.extend_from_slice(&data);
                buf.extend_from_slice(&rest);
                self.data = RecvData::Accum(buf);
            }
            RecvData::Accum(rest) => {
                let mut buf = BytesMut::new();
                buf.extend_from_slice(&data);
                buf.extend_from_slice(&rest);
                self.data = RecvData::Accum(buf);
            }
        }
    }

    /// 未消費の受信データのバイト数を取得
    pub fn pending_len(&self) -> usize {
        self.data.len()
    }

    /// データを消費
    pub fn consume(&mut self, len: usize) {
        if len == 0 {
            return;
        }
        match std::mem::replace(&mut self.data, RecvData::Empty) {
            RecvData::Empty => {}
            RecvData::Shared(bytes) => {
                if len < bytes.len() {
                    self.data = RecvData::Shared(bytes.slice(len..));
                }
            }
            RecvData::Accum(mut buf) => {
                if len < buf.len() {
                    let _ = buf.split_to(len);
                    self.data = RecvData::Accum(buf);
                }
            }
        }
    }

    /// 読み取り可能なデータがあるか
    pub fn has_data(&self) -> bool {
        !self.data.as_slice().is_empty()
    }

    /// すべてのデータを読み取り済みで FIN も受信済みか
    pub fn is_complete(&self) -> bool {
        !self.has_data() && self.fin
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_uni_stream_type() {
        assert_eq!(UniStreamType::from_type(0x00), Some(UniStreamType::Control));
        assert_eq!(UniStreamType::from_type(0x01), Some(UniStreamType::Push));
        assert_eq!(
            UniStreamType::from_type(0x02),
            Some(UniStreamType::QpackEncoder)
        );
        assert_eq!(
            UniStreamType::from_type(0x03),
            Some(UniStreamType::QpackDecoder)
        );
        assert_eq!(
            UniStreamType::from_type(0x54),
            Some(UniStreamType::WebTransport)
        );
        assert_eq!(UniStreamType::from_type(0x99), None);
    }

    #[test]
    fn test_uni_stream_type_reserved() {
        assert!(UniStreamType::is_reserved(0x21)); // 0x1f * 0 + 0x21
        assert!(UniStreamType::is_reserved(0x40)); // 0x1f * 1 + 0x21
        assert!(!UniStreamType::is_reserved(0x00));
        assert!(!UniStreamType::is_reserved(0x20));
    }

    #[test]
    fn test_stream_kind() {
        assert_eq!(StreamKind::from_stream_id(0), StreamKind::ClientBidi);
        assert_eq!(StreamKind::from_stream_id(1), StreamKind::ServerBidi);
        assert_eq!(StreamKind::from_stream_id(2), StreamKind::ClientUni);
        assert_eq!(StreamKind::from_stream_id(3), StreamKind::ServerUni);
        assert_eq!(StreamKind::from_stream_id(4), StreamKind::ClientBidi);
    }

    #[test]
    fn test_stream_kind_properties() {
        assert!(StreamKind::ClientBidi.is_bidirectional());
        assert!(!StreamKind::ClientBidi.is_unidirectional());
        assert!(StreamKind::ClientBidi.is_client_initiated());

        assert!(StreamKind::ServerUni.is_unidirectional());
        assert!(!StreamKind::ServerUni.is_bidirectional());
        assert!(StreamKind::ServerUni.is_server_initiated());
    }

    #[test]
    fn test_stream_state() {
        let mut state = StreamState::Open;
        assert!(state.can_send());
        assert!(state.can_receive());

        state.close_local();
        assert_eq!(state, StreamState::LocalClosed);
        assert!(!state.can_send());
        assert!(state.can_receive());

        state.close_remote();
        assert_eq!(state, StreamState::Closed);
        assert!(!state.can_send());
        assert!(!state.can_receive());
    }

    #[test]
    fn test_stream_state_close_remote_then_local() {
        // close_local → close_remote とは逆順でも Closed に到達する
        let mut state = StreamState::Open;
        state.close_remote();
        assert_eq!(state, StreamState::RemoteClosed);
        assert!(state.can_send());
        assert!(!state.can_receive());

        state.close_local();
        assert_eq!(state, StreamState::Closed);
        assert!(!state.can_send());
        assert!(!state.can_receive());
    }

    #[test]
    fn test_send_buffer() {
        let mut buf = SendBuffer::new();
        assert!(!buf.has_pending());

        buf.push(b"hello");
        assert!(buf.has_pending());
        assert_eq!(buf.peek(), b"hello");
        assert!(!buf.is_data_consumed());

        buf.consume(3);
        assert_eq!(buf.peek(), b"lo");
        assert!(!buf.is_data_consumed());

        buf.set_fin();
        assert!(buf.is_fin());
        assert!(!buf.is_complete());

        buf.consume(2);
        // データは全て消費されたが FIN はまだ引き渡されていない
        assert!(buf.is_data_consumed());
        assert!(!buf.is_complete());
        assert!(buf.has_pending()); // FIN-only が残っている

        buf.mark_fin_sent();
        assert!(buf.is_fin_sent());
        assert!(buf.is_complete());
        assert!(!buf.has_pending());
    }

    #[test]
    fn test_recv_buffer() {
        let mut buf = RecvBuffer::new();
        assert!(!buf.has_data());

        buf.push(b"world");
        assert!(buf.has_data());
        assert_eq!(buf.peek(), b"world");

        buf.consume(2);
        assert_eq!(buf.peek(), b"rld");

        buf.set_fin();
        assert!(buf.is_fin());
        assert!(!buf.is_complete());

        buf.consume(3);
        assert!(buf.is_complete());
    }

    #[test]
    fn test_recv_buffer_accumulates_and_takes_prefix() {
        // チャンクを跨いで追加しても未処理データが失われないこと
        let mut buf = RecvBuffer::new();
        buf.push_bytes(Bytes::from_static(b"abc"));
        buf.push_bytes(Bytes::from_static(b"def"));
        assert_eq!(buf.peek(), b"abcdef");

        // 先頭 4 バイトを切り出すと残りは "ef" になること
        let taken = buf.take_prefix(4);
        assert_eq!(taken.as_ref(), &b"abcd"[..]);
        assert_eq!(buf.peek(), b"ef");

        // デコード失敗時に戻したデータが先頭に復元されること
        buf.put_front(taken);
        assert_eq!(buf.peek(), b"abcdef");
    }

    #[test]
    fn test_send_buffer_take_after_partial_consume() {
        // 部分消費後の take が消費済みオフセットを落とさないこと
        let mut buf = SendBuffer::new();
        buf.push_bytes(Bytes::from_static(b"abcdef"));
        buf.consume(2);
        assert_eq!(buf.take().as_ref(), &b"cdef"[..]);
        assert!(buf.take().is_empty());
    }
}
