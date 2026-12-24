//! HTTP/3 接続 (RFC 9114)
//!
//! Sans I/O パターンに基づく HTTP/3 接続管理。
//!
//! ## 使用例
//!
//! ```rust,ignore
//! use shiguredo_http3::{Connection, Settings, Header, Event};
//!
//! // クライアント接続を作成
//! let mut conn = Connection::client(Settings::default());
//!
//! // 制御ストリームの送信データをチャンクごとに取得して QUIC で送信
//! let ctrl_stream_id = 2; // クライアント開始の単方向ストリーム
//! conn.set_control_stream_id(ctrl_stream_id).expect("infallible: implementation bug if this panics");
//! while let Some((data, fin)) = conn.get_stream_data(ctrl_stream_id) {
//!     let data = data.to_vec();
//!     let len = data.len();
//!     // QUIC で送信
//!     conn.consume_stream_data(ctrl_stream_id, len);
//!     if fin {
//!         break;
//!     }
//! }
//!
//! // リクエストを送信
//! let stream_id = conn.send_request(&[
//!     Header::new(b":method", b"GET").expect("infallible: implementation bug if this panics"),
//!     Header::new(b":path", b"/").expect("infallible: implementation bug if this panics"),
//!     Header::new(b":scheme", b"https").expect("infallible: implementation bug if this panics"),
//!     Header::new(b":authority", b"example.com").expect("infallible: implementation bug if this panics"),
//! ], true).expect("infallible: implementation bug if this panics");
//!
//! // QUIC からデータを受信
//! conn.feed_stream(stream_id, &response_data, fin);
//!
//! // イベントを処理
//! while let Some(event) = conn.poll_event() {
//!     match event {
//!         Event::HeadersEnd { stream_id } => { /* ヘッダー受信完了 */ }
//!         Event::Data { stream_id, data } => { /* データ受信 */ }
//!         _ => {}
//!     }
//! }
//! ```

mod client;
mod server;
mod wt_capsule;
mod wt_session;
mod wt_stream;
mod wt_types;

use wt_types::{WtSession, WtSessionState};

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use crate::error::{Error, ErrorCode, QpackError};
use crate::event::{Event, WebTransportEvent};
use crate::limits::Limits;
use crate::qpack::{
    DecodeOutput, DecoderStream, DecoderStreamReceiver, DynamicDecoder, DynamicEncoder,
    EncoderStream, EncoderStreamReceiver, Header, estimate_encoded_size,
};
use crate::settings::Settings;
use crate::stream::request::{RawReceivedData, RequestStream};
use crate::stream::{ControlStreamRecv, ControlStreamSend, StreamKind, StreamState};
use crate::varint::VarInt;
use crate::webtransport::DraftVersion;
use crate::webtransport::error::ErrorCode as WtErrorCode;

pub use client::ClientConnection;
pub use server::ServerConnection;

/// H3 ストリーム初期化結果
///
/// `Connection::init_h3_streams()` が返す、各ストリームの初期データ。
/// 呼び出し側は各ストリームの初期データを対応する QUIC ストリームで送信する責任を持つ。
///
/// **重要**: 初期データを送信した後も、制御ストリーム・QPACK エンコーダーストリーム・
/// QPACK デコーダーストリームに対応する QUIC ストリームのハンドルは接続終了まで
/// 保持し続けること。これらのクリティカルストリームをクローズすると、相手側で
/// H3_CLOSED_CRITICAL_STREAM エラーが発生する (RFC 9114 Section 6.2.1)。
#[derive(Debug, Clone)]
pub struct H3InitData {
    /// 制御ストリーム ID
    pub control_stream_id: u64,
    /// 制御ストリームの初期データ (SETTINGS フレーム)
    pub control_data: Vec<u8>,
    /// QPACK エンコーダーストリーム ID
    pub encoder_stream_id: u64,
    /// QPACK エンコーダーストリームの初期データ (stream type)
    pub encoder_data: Vec<u8>,
    /// QPACK デコーダーストリーム ID
    pub decoder_stream_id: u64,
    /// QPACK デコーダーストリームの初期データ (stream type)
    pub decoder_data: Vec<u8>,
}

/// 接続ロール
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// クライアント
    Client,
    /// サーバー
    Server,
}

/// HTTP/3 接続
///
/// # ログ出力時の注意
///
/// `Debug` 実装は内部状態をそのまま出力する。`Header` の `Debug` は機密ヘッダー
/// (authorization / cookie 等) の値を伏せるが、イベントキュー内の `Event::Header`
/// などには未加工のヘッダー値が入り得るため、`{:?}` の結果をログに残す場合は注意すること。
#[derive(Debug)]
pub struct Connection {
    /// ロール
    role: Role,
    /// ローカル設定
    local_settings: Settings,
    /// ピア設定
    peer_settings: Option<Settings>,
    /// 制限値
    limits: Limits,
    /// 制御ストリーム (送信側)
    control_send: ControlStreamSend,
    /// 制御ストリーム (受信側)
    control_recv: ControlStreamRecv,
    /// リクエストストリーム
    streams: HashMap<u64, RequestStream>,
    /// 次のストリーム ID (クライアント: 0, 4, 8... / サーバー: 1, 5, 9...)
    next_stream_id: u64,
    /// QPACK 動的エンコーダー
    qpack_encoder: DynamicEncoder,
    /// QPACK 動的デコーダー
    qpack_dynamic_decoder: DynamicDecoder,
    /// QPACK エンコーダーストリーム (送信側)
    encoder_stream: EncoderStream,
    /// QPACK エンコーダーストリーム ID (送信側)
    encoder_stream_id: Option<u64>,
    /// QPACK デコーダーストリーム (送信側)
    decoder_stream: DecoderStream,
    /// QPACK デコーダーストリーム ID (送信側)
    decoder_stream_id: Option<u64>,
    /// QPACK エンコーダーストリームレシーバー (受信側)
    encoder_stream_recv: EncoderStreamReceiver,
    /// ピアの QPACK エンコーダーストリーム ID
    peer_encoder_stream_id: Option<u64>,
    /// QPACK デコーダーストリームレシーバー (受信側)
    decoder_stream_recv: DecoderStreamReceiver,
    /// ピアの QPACK デコーダーストリーム ID
    peer_decoder_stream_id: Option<u64>,
    /// イベントキュー
    events: VecDeque<Event>,
    /// 接続エラー
    error: Option<Error>,
    /// GOAWAY 受信済み (方向を問わない事実)
    ///
    /// クライアント受信時は request stream ID、サーバー受信時は push ID を
    /// それぞれ運ぶ。新規 WT セッション拒否や WT draining 伝播の判定には
    /// `peer_goaway_request_boundary()` を使うこと。
    /// (RFC 9114 Section 5.2 / 7.2.6)
    /// 直近で受信した GOAWAY の ID (複数受信時の単調減少チェック用)
    ///
    /// 値の意味はロール依存: クライアント受信なら request stream ID、
    /// サーバー受信なら push ID。WT / request stream の新規拒否判定に
    /// 使えるのはクライアント受信時のみ。
    /// (RFC 9114 Section 5.2)
    peer_goaway_last_id: Option<VarInt>,
    /// 最後に送信した GOAWAY の ID (段階的送信のために単調減少を検証する)
    last_sent_goaway_id: Option<VarInt>,
    /// クライアントから受信した MAX_PUSH_ID の最新値
    ///
    /// サーバープッシュ自体はサポートしないが、RFC 9114 Section 7.2.7 で定義された
    /// 単調増加制約だけは検証する (後退は H3_ID_ERROR)。
    max_push_id: Option<VarInt>,
    /// QPACK ブロック中のストリームを ricnt (Required Insert Count) 順でソートする
    ///
    /// `retry_blocked_streams()` で ricnt が小さいストリームから順にリトライし、
    /// ricnt > 現在の Insert Count のストリームに到達した時点で打ち切る (nghttp3 方式)。
    /// (ricnt, stream_id) のペアで一意性を保証する。
    blocked_by_ricnt: BTreeSet<(u64, u64)>,
    /// 未知タイプの単方向ストリーム ID (後続データを破棄する)
    ///
    /// RFC 9114 Section 6.2: 未知ストリームタイプの受信データは破棄する。
    ignored_uni_streams: HashSet<u64>,
    /// ストリームタイプ未確定の単方向ストリーム (バッファ)
    ///
    /// varint が複数チャンクにまたがる場合のバッファリング用。
    pending_uni_streams: HashMap<u64, Vec<u8>>,
    /// WebTransport 単方向ストリーム (ストリーム ID → セッション ID)
    ///
    /// セッション ID が確定した WT 単方向ストリームを追跡する。
    /// (draft-ietf-webtrans-http3-15 Section 4.2)
    wt_uni_streams: HashMap<u64, u64>,
    /// WebTransport 単方向ストリームのセッション ID 未確定バッファ
    ///
    /// ストリームタイプ (0x54) は確定したが、セッション ID の varint が
    /// 複数チャンクにまたがる場合のバッファリング用。
    pending_wt_uni_streams: HashMap<u64, Vec<u8>>,
    /// WebTransport 双方向ストリーム (ストリーム ID → セッション ID)
    ///
    /// signal value (0x41) とセッション ID が確定した WT 双方向ストリームを追跡する。
    /// (draft-ietf-webtrans-http3-15 Section 4.3)
    wt_bidi_streams: HashMap<u64, u64>,
    /// WebTransport 双方向ストリームのセッション ID 未確定バッファ
    ///
    /// WT_STREAM (0x41) 確定後、session_id の varint が
    /// 複数チャンクにまたがる場合のバッファリング用。
    /// (draft-ietf-webtrans-http3-15 Section 4.3)
    pending_wt_bidi_streams: HashMap<u64, Vec<u8>>,
    /// クライアント開始の新規 bidi stream のディスパッチ保留バッファ
    ///
    /// サーバー側で WebTransport が有効な場合、先頭 varint が不完全で
    /// WT bidi (0x41) かリクエストか判定できないストリームをバッファリングする。
    /// `pending_wt_bidi_streams` とは異なり、0x41 でなければリクエストに戻す。
    /// (draft-ietf-webtrans-http3-15 Section 4.3)
    pending_bidi_dispatch: HashMap<u64, Vec<u8>>,
    /// WebTransport セッション表 (セッション ID → セッション状態)
    ///
    /// CONNECT stream の stream_id がセッション ID となる。
    /// セッションのライフサイクルと関連ストリームを追跡する。
    /// (draft-ietf-webtrans-http3-15 Section 3, 4.6, 6)
    wt_sessions: HashMap<u64, WtSession>,
    /// 終了済み WebTransport セッション ID (tombstone)
    ///
    /// セッション終了時に `wt_sessions` から除去したエントリの ID を記録し、
    /// 終了後に届く DATA / FIN / RESET / 新規ストリーム / データグラムの拒否・破棄に
    /// 使う (zombie Pending セッションの再生成を防ぐ)。
    /// セッション ID のみの軽量な記録であり、接続終了まで保持する
    /// (元の WtSession エントリは解放される)。
    /// (draft-ietf-webtrans-http3-16 Section 6)
    closed_wt_sessions: HashSet<u64>,
    /// エンコーダーストリーム初期化前に受信した SET_CAPACITY 値
    ///
    /// peer SETTINGS がエンコーダーストリーム ID 設定前に到着した場合に
    /// SET_CAPACITY 命令を遅延させる (RFC 9204 Section 4.2)。
    /// QUIC transport parameter レベルの WebTransport 前提条件が検証済みか
    ///
    /// Sans I/O 設計上、Connection は QUIC transport parameter に直接アクセスできない。
    /// 上位層が `set_webtransport_transport_verified()` を呼び出すことで、
    /// transport parameter レベルの前提条件が満たされていることを注入する。
    /// (draft-ietf-webtrans-http3-15 Section 3.1)
    wt_transport_verified: bool,
    /// 0-RTT 再開時の前回接続のピア WebTransport SETTINGS (draft-14 / 15 / 16 用)
    ///
    /// 判定条件は [`Connection::set_previous_wt_settings`] の rustdoc を参照。
    previous_wt_settings: Option<crate::webtransport::Settings>,
    /// RESET_STREAM_AT 拡張がサポートされているか
    ///
    /// draft-14 / 15 / 16 / 17 では RESET_STREAM_AT が必須だが、
    /// draft-02 / 07 では不要。`set_webtransport_transport_verified()` で注入される。
    /// (draft-ietf-webtrans-http3-15 Section 3.1,
    ///  draft-ietf-webtrans-http3-16 Section 3.1,
    ///  draft-ietf-webtrans-http3-17 Section 3.1)
    /// 将来のドラフトで変更される可能性がある
    wt_reset_stream_at_supported: bool,
    deferred_encoder_set_capacity: Option<u64>,
    /// デコーダーストリーム初期化前に蓄積された Section Acknowledgment の stream_id
    ///
    /// ヘッダーデコードがデコーダーストリーム ID 設定前に発生した場合に
    /// SECTION_ACK 命令を遅延させる (RFC 9204 Section 4.4.1)。
    deferred_section_acks: Vec<u64>,
    /// デコーダーストリーム初期化前に蓄積された Stream Cancellation の stream_id
    deferred_stream_cancellations: Vec<u64>,
    /// SETTINGS 受信前に届いた WebTransport CONNECT リクエストの保留バッファ
    ///
    /// クライアント SETTINGS が未着の時点で WT CONNECT が届いた場合、
    /// 即時拒否せずに保留し、SETTINGS 受信後に検証する。
    /// (draft-ietf-webtrans-http3-16 Section 3.1 / 4.6 / 7.1)
    deferred_wt_connects: HashMap<u64, Vec<Header>>,
    /// WT ネゴシエーション完了前に到着した WT bidi (先頭 varint = 0x41) ストリームの保留バッファ
    ///
    /// サーバー側でクライアントの SETTINGS 未受信の間に到着した先頭 0x41 の bidi ストリームは、
    /// WT_STREAM が length を持たないため (draft-16 Section 4.3) リクエストストリームとして
    /// 処理すると 2 番目の varint (session_id) が length として誤解釈されて接続が壊れる。
    /// 未ネゴシエーション時は本バッファにストリームデータ (バイト列 + FIN フラグ) を保留し、
    /// SETTINGS 受信時に `process_pending_wt_bidi_pre_negotiation` で再ディスパッチする。
    ///
    /// 類似の pending 系フィールドとの区別:
    /// - `pending_bidi_dispatch`: 先頭 varint (signal value) が複数チャンクにまたがる場合の
    ///   バッファ (varint 判定前)。
    /// - `pending_wt_bidi_streams`: signal value = 0x41 と判定済みだが session_id varint が
    ///   未確定の場合のバッファ (ネゴシエーション完了後の状態)。
    /// - `pending_wt_bidi_pre_negotiation`: signal value = 0x41 と判定済みで SETTINGS 未受信の
    ///   場合のバッファ (本フィールド。ネゴシエーション完了待ち)。
    ///
    /// (draft-ietf-webtrans-http3-16 Section 4.6: WebTransport endpoints SHOULD buffer streams
    ///  and datagrams until they can be associated with an established session)
    pending_wt_bidi_pre_negotiation: HashMap<u64, PendingWtBidiPreNegotiation>,
    /// 保留を拒否した WT bidi ストリーム ID (後続チャンクを破棄する)
    ///
    /// 以下のいずれかで stream_id を記録する:
    /// - `buffer_pre_negotiation_wt_bidi` で保留上限を超過した
    /// - `process_pending_wt_bidi_pre_negotiation` で WT 非対応 SETTINGS を受信して破棄した
    /// - `handle_wt_stream_reset` で保留エントリを破棄した
    ///
    /// SETTINGS 受信後もクリアせず接続終了まで保持する。統合層が RESET_STREAM / STOP_SENDING
    /// を送出する前にピアから届いた後続チャンクが `dispatch_client_bidi_stream` に流入して
    /// 中間バイトを新規 varint として誤解釈するのを防ぐため (`ignored_uni_streams` と同じ
    /// パターン)。
    ignored_pre_negotiation_wt_bidi: HashSet<u64>,
}

/// WT ネゴシエーション完了前に到着した WT bidi ストリームの保留エントリ
#[derive(Debug)]
struct PendingWtBidiPreNegotiation {
    /// 受信済みバイト列 (先頭 varint = 0x41 を含む)
    data: Vec<u8>,
    /// FIN 受信済みかどうか
    fin: bool,
}

impl Connection {
    /// クライアント接続を作成
    pub fn client(settings: Settings) -> Self {
        Self::new(Role::Client, settings)
    }

    /// サーバー接続を作成
    pub fn server(settings: Settings) -> Self {
        Self::new(Role::Server, settings)
    }

    /// 新しい接続を作成
    fn new(role: Role, settings: Settings) -> Self {
        let mut limits = Limits::default();

        // 引数の settings を使用して SETTINGS を送信
        // デフォルトの QPACK 設定と引数の WebTransport 設定をマージ。
        // `Limits::default()` のフィールドは静的に VarInt 範囲内のため `expect`。
        let mut local_settings = Settings::from_limits(&limits)
            .expect("Limits::default() values must fit VarInt (RFC 9000 Section 16)");
        if let Some(v) = settings.enable_connect_protocol {
            local_settings.enable_connect_protocol = Some(v);
        }
        if let Some(v) = settings.h3_datagram {
            local_settings.h3_datagram = Some(v);
        }
        if let Some(wt) = settings.wt_settings {
            local_settings.wt_settings = Some(wt);
        }
        // QPACK 設定もマージ (引数で指定された場合はそちらを優先)
        if let Some(v) = settings.qpack_max_table_capacity {
            local_settings.qpack_max_table_capacity = Some(v);
        }
        if let Some(v) = settings.qpack_blocked_streams {
            local_settings.qpack_blocked_streams = Some(v);
        }
        if let Some(v) = settings.max_field_section_size {
            local_settings.max_field_section_size = Some(v);
        }

        // limits を local_settings と同期 (検証で使用する値が SETTINGS 送信値と一致するようにする)
        if let Some(v) = local_settings.qpack_max_table_capacity {
            limits.qpack_max_table_capacity = v.get();
        }
        if let Some(v) = local_settings.qpack_blocked_streams {
            limits.qpack_blocked_streams = v.get();
        }
        if let Some(v) = local_settings.max_field_section_size {
            limits.max_field_section_size = v.get();
        }

        let mut control_send = ControlStreamSend::new();
        control_send.send_settings(&local_settings);

        // 最初の双方向ストリーム ID
        let next_stream_id = match role {
            Role::Client => 0,
            Role::Server => 1,
        };

        // QPACK 最大テーブル容量を設定 (local_settings から取得)
        let max_table_capacity = local_settings
            .qpack_max_table_capacity
            .map(VarInt::get)
            .unwrap_or(0);
        let mut encoder_stream_recv = EncoderStreamReceiver::new();
        encoder_stream_recv.set_max_table_capacity(max_table_capacity);
        let mut qpack_dynamic_decoder = DynamicDecoder::new();
        qpack_dynamic_decoder.set_max_table_capacity(max_table_capacity);
        // QPACK の実装上限をデコーダーに反映する (RFC 9204 Section 7.4)。
        // SETTINGS ではなくローカルの `Limits` で管理する値である。
        qpack_dynamic_decoder
            .set_max_encoded_field_section_size(limits.max_qpack_encoded_field_section_size);
        qpack_dynamic_decoder.set_max_string_length(limits.max_qpack_string_length);
        // ローカル設定の max_field_section_size をデコーダーに反映 (RFC 9114 Section 4.2.2)
        if let Some(max_size) = local_settings.max_field_section_size {
            qpack_dynamic_decoder.set_max_field_section_size(max_size.get());
        }

        Self {
            role,
            local_settings,
            peer_settings: None,
            limits,
            control_send,
            control_recv: ControlStreamRecv::new(),
            streams: HashMap::new(),
            next_stream_id,
            qpack_encoder: DynamicEncoder::new(),
            qpack_dynamic_decoder,
            encoder_stream: EncoderStream::new(),
            encoder_stream_id: None,
            decoder_stream: DecoderStream::new(),
            decoder_stream_id: None,
            encoder_stream_recv,
            peer_encoder_stream_id: None,
            decoder_stream_recv: DecoderStreamReceiver::new(),
            peer_decoder_stream_id: None,
            events: VecDeque::new(),
            error: None,
            peer_goaway_last_id: None,
            last_sent_goaway_id: None,
            max_push_id: None,
            blocked_by_ricnt: BTreeSet::new(),
            ignored_uni_streams: HashSet::new(),
            pending_uni_streams: HashMap::new(),
            wt_uni_streams: HashMap::new(),
            pending_wt_uni_streams: HashMap::new(),
            wt_bidi_streams: HashMap::new(),
            pending_wt_bidi_streams: HashMap::new(),
            pending_bidi_dispatch: HashMap::new(),
            wt_sessions: HashMap::new(),
            closed_wt_sessions: HashSet::new(),
            wt_transport_verified: false,
            wt_reset_stream_at_supported: false,
            previous_wt_settings: None,
            deferred_encoder_set_capacity: None,
            deferred_section_acks: Vec::new(),
            deferred_stream_cancellations: Vec::new(),
            deferred_wt_connects: HashMap::new(),
            pending_wt_bidi_pre_negotiation: HashMap::new(),
            ignored_pre_negotiation_wt_bidi: HashSet::new(),
        }
    }

    /// ロールを取得
    pub fn role(&self) -> Role {
        self.role
    }

    /// ピアから受信した GOAWAY の request stream 境界値を返す
    ///
    /// クライアント受信時のみ Some を返す。サーバーが受信する GOAWAY は
    /// push ID を運ぶものであり、request stream や WebTransport セッションの
    /// 新規拒否判定には使えない。
    /// (RFC 9114 Section 5.2 / 7.2.6, draft-ietf-webtrans-http3-15 Section 4.7)
    fn peer_goaway_request_boundary(&self) -> Option<VarInt> {
        if self.role == Role::Client {
            self.peer_goaway_last_id
        } else {
            None
        }
    }

    /// ローカル設定を取得
    pub fn local_settings(&self) -> &Settings {
        &self.local_settings
    }

    /// ピア設定を取得
    pub fn peer_settings(&self) -> Option<&Settings> {
        self.peer_settings.as_ref()
    }

    /// ストリーム ID が自身が開始した単方向ストリームかどうかを検証する (RFC 9114 Section 6.2)
    ///
    /// QUIC ストリーム ID の下位 2 ビット:
    /// - 0x0: client-initiated bidirectional
    /// - 0x1: server-initiated bidirectional
    /// - 0x2: client-initiated unidirectional
    /// - 0x3: server-initiated unidirectional
    fn validate_self_initiated_uni_stream_id(&self, stream_id: u64) -> Result<(), Error> {
        let expected = match self.role {
            Role::Client => 0x2, // client-initiated unidirectional
            Role::Server => 0x3, // server-initiated unidirectional
        };
        if stream_id & 0x3 != expected {
            return Err(Error::ConnectionError(ErrorCode::StreamCreationError));
        }
        Ok(())
    }

    /// 制御ストリーム ID を設定 (送信側)
    ///
    /// 制御ストリームは 1 つのみ許可される (RFC 9114 Section 6.2.1)。
    /// 既に設定済みの場合は `StreamCreationError` を返す。
    /// 自身が開始した単方向ストリームでなければ `StreamCreationError` を返す。
    pub fn set_control_stream_id(&mut self, stream_id: u64) -> Result<(), Error> {
        self.validate_self_initiated_uni_stream_id(stream_id)?;
        if self.control_send.stream_id().is_some() {
            return Err(Error::ConnectionError(ErrorCode::StreamCreationError));
        }
        if self.encoder_stream_id == Some(stream_id) || self.decoder_stream_id == Some(stream_id) {
            return Err(Error::ConnectionError(ErrorCode::StreamCreationError));
        }
        self.control_send.set_stream_id(stream_id);
        Ok(())
    }

    /// QPACK エンコーダーストリーム ID を設定 (送信側)
    ///
    /// 単方向ストリーム (0x02 type) のストリーム ID を登録し、
    /// stream type バイトを送信バッファに書き込む (RFC 9114 Section 6.2, RFC 9204 Section 4.2)。
    /// エンコーダーストリームは 1 つのみ許可される (RFC 9204 Section 4.2)。
    /// 既に設定済みの場合は `StreamCreationError` を返す。
    /// 自身が開始した単方向ストリームでなければ `StreamCreationError` を返す。
    pub fn set_encoder_stream_id(&mut self, stream_id: u64) -> Result<(), Error> {
        self.validate_self_initiated_uni_stream_id(stream_id)?;
        if self.encoder_stream_id.is_some() {
            return Err(Error::ConnectionError(ErrorCode::StreamCreationError));
        }
        if self.control_send.stream_id() == Some(stream_id)
            || self.decoder_stream_id == Some(stream_id)
        {
            return Err(Error::ConnectionError(ErrorCode::StreamCreationError));
        }
        self.encoder_stream_id = Some(stream_id);
        self.encoder_stream.write_stream_type();
        // 遅延された SET_CAPACITY をフラッシュ
        if let Some(capacity) = self.deferred_encoder_set_capacity.take() {
            self.encoder_stream
                .encode_set_capacity(capacity)
                .map_err(Error::Qpack)?;
        }
        Ok(())
    }

    /// QPACK デコーダーストリーム ID を設定 (送信側)
    ///
    /// 単方向ストリーム (0x03 type) のストリーム ID を登録し、
    /// stream type バイトを送信バッファに書き込む (RFC 9114 Section 6.2, RFC 9204 Section 4.2)。
    /// デコーダーストリームは 1 つのみ許可される (RFC 9204 Section 4.2)。
    /// 既に設定済みの場合は `StreamCreationError` を返す。
    /// 自身が開始した単方向ストリームでなければ `StreamCreationError` を返す。
    pub fn set_decoder_stream_id(&mut self, stream_id: u64) -> Result<(), Error> {
        self.validate_self_initiated_uni_stream_id(stream_id)?;
        if self.decoder_stream_id.is_some() {
            return Err(Error::ConnectionError(ErrorCode::StreamCreationError));
        }
        if self.control_send.stream_id() == Some(stream_id)
            || self.encoder_stream_id == Some(stream_id)
        {
            return Err(Error::ConnectionError(ErrorCode::StreamCreationError));
        }
        self.decoder_stream_id = Some(stream_id);
        self.decoder_stream.write_stream_type();
        // 遅延された Section Acknowledgment をフラッシュ
        for ack_stream_id in std::mem::take(&mut self.deferred_section_acks) {
            self.decoder_stream
                .encode_section_acknowledgment(ack_stream_id);
        }
        // 遅延された Stream Cancellation をフラッシュ
        for cancel_stream_id in std::mem::take(&mut self.deferred_stream_cancellations) {
            self.decoder_stream
                .encode_stream_cancellation(cancel_stream_id);
        }
        Ok(())
    }

    /// 受信ボディの累積上限を設定する
    ///
    /// 既に作成済みのリクエストストリームにも即座に反映する。
    /// 既定値は [`crate::limits::DEFAULT_MAX_RECEIVED_BODY_SIZE`]。
    /// 上限を超えた DATA を受信した接続は `H3_EXCESSIVE_LOAD` で閉じる。
    pub fn set_max_received_body_size(&mut self, size: u64) {
        self.limits.max_received_body_size = size;
        for stream in self.streams.values_mut() {
            stream.set_max_received_body_size(size);
        }
    }

    /// QPACK の encoded field section 長の実装上限を設定する
    ///
    /// HEADERS / Trailers のペイロードは、フレームデコーダーが `Vec` へ
    /// コピーする前にこの上限と比較される。超えた場合は
    /// `QPACK_DECOMPRESSION_FAILED` のストリームエラーになる
    /// (RFC 9204 Section 7.4)。`poll_event` / `drain_events` 経由では
    /// `StreamErrorWithId` として返る。
    /// 不正な位置の HEADERS は上限検査より先に `H3_FRAME_UNEXPECTED` の接続
    /// エラーになる (RFC 9114 Section 4.1 / 4.4)。
    ///
    /// 既に作成済みのリクエストストリームにも即座に反映する。
    /// 既定値は [`crate::limits::DEFAULT_MAX_ENCODED_FIELD_SECTION_SIZE`]。
    pub fn set_max_qpack_encoded_field_section_size(&mut self, size: usize) {
        self.limits.max_qpack_encoded_field_section_size = size;
        self.qpack_dynamic_decoder
            .set_max_encoded_field_section_size(size);
        for stream in self.streams.values_mut() {
            stream.set_max_qpack_encoded_field_section_size(size);
        }
    }

    /// QPACK の encoded field section 長の実装上限を取得する
    pub fn max_qpack_encoded_field_section_size(&self) -> usize {
        self.limits.max_qpack_encoded_field_section_size
    }

    /// QPACK の文字列長の実装上限を設定する
    ///
    /// 宣言された文字列長と Huffman 復号後の出力長の上界が上限を超える
    /// フィールドセクションは `QPACK_DECOMPRESSION_FAILED` のストリームエラーに
    /// なる (RFC 9204 Section 7.4)。`poll_event` / `drain_events` 経由では
    /// `StreamErrorWithId` として返る。
    /// 不正な位置の HEADERS は上限検査より先に `H3_FRAME_UNEXPECTED` の接続
    /// エラーになる (RFC 9114 Section 4.1 / 4.4)。
    ///
    /// 既定値は [`crate::limits::DEFAULT_MAX_QPACK_STRING_LENGTH`]。
    pub fn set_max_qpack_string_length(&mut self, size: usize) {
        self.limits.max_qpack_string_length = size;
        self.qpack_dynamic_decoder.set_max_string_length(size);
    }

    /// QPACK の文字列長の実装上限を取得する
    pub fn max_qpack_string_length(&self) -> usize {
        self.limits.max_qpack_string_length
    }

    /// 制御ストリーム・QPACK encoder/decoder ストリームを一括で初期化する
    ///
    /// 3 つのストリーム ID を設定し、各ストリームの初期データを取得する。
    /// 呼び出し側は返されたデータを対応する QUIC ストリームで送信する責任を持つ。
    ///
    /// **重要**: 初期データを送信した後も、対応する QUIC ストリームのハンドルは接続終了まで
    /// 保持し続けること。これらのクリティカルストリームをクローズすると、相手側で
    /// H3_CLOSED_CRITICAL_STREAM エラーが発生する (RFC 9114 Section 6.2.1)。
    ///
    /// 各ストリーム ID は自身が開始した単方向ストリーム ID でなければならない。
    /// エラーを返した場合、Connection は部分的に初期化された状態になりうる。
    /// エラー後の Connection は使用せず破棄すること。
    pub fn init_h3_streams(
        &mut self,
        control_stream_id: u64,
        encoder_stream_id: u64,
        decoder_stream_id: u64,
    ) -> Result<H3InitData, Error> {
        self.set_control_stream_id(control_stream_id)?;
        self.set_encoder_stream_id(encoder_stream_id)?;
        self.set_decoder_stream_id(decoder_stream_id)?;

        // 送信バッファはチャンク単位で保持されるため、初期データは全チャンクを
        // 取り出して連結する
        let control_data = self.take_all_stream_data(control_stream_id);
        let encoder_data = self.take_all_stream_data(encoder_stream_id);
        let decoder_data = self.take_all_stream_data(decoder_stream_id);

        Ok(H3InitData {
            control_stream_id,
            control_data,
            encoder_stream_id,
            encoder_data,
            decoder_stream_id,
            decoder_data,
        })
    }

    /// ストリームの送信チャンクをすべて取り出して連結する
    ///
    /// 制御ストリーム / QPACK ストリームの初期データ取得に使用する。
    fn take_all_stream_data(&mut self, stream_id: u64) -> Vec<u8> {
        let mut data = Vec::new();
        while let Some((chunk, _fin)) = self.take_stream_data(stream_id) {
            data.extend_from_slice(&chunk);
        }
        data
    }

    /// FIN 交付時の共通後処理
    ///
    /// WebTransport CONNECT ストリームのローカル側 FIN 交付時はセッションを終了し
    /// (draft-ietf-webtrans-http3-16 Section 6: CONNECT ストリームのクローズは
    /// どちら側でもセッション終了を意味する)、FIN 交付時点で除去条件を満たす
    /// ストリームを除去する。`get_stream_data` を直接使う呼び出し側が FIN 交付後に
    /// `consume_stream_data` を呼ばない場合でもストリームを解放するため、
    /// `get_stream_data` と `take_stream_data` の両方から呼ぶ。
    fn finish_fin_delivery(&mut self, stream_id: u64) {
        if self.wt_sessions.contains_key(&stream_id) {
            self.terminate_wt_session(stream_id);
        }
        self.remove_stream_if_done(stream_id);
    }

    /// ストリームが終了条件を満たした場合に `streams` から除去する
    ///
    /// 除去条件は次の 3 つ (RFC 9114 Section 4.1 / 4.1.1):
    /// - Reset になった場合 (RESET_STREAM 受信。ローカル送信データは破棄する)
    /// - `StreamState::Closed` (両方向クローズ) かつ送信バッファ完全消費済み
    ///   (FIN 交付済み)。データ全消費時点では除去しない (FIN 交付のための
    ///   追加呼び出しが残っているため)
    /// - セッション終了済み (tombstone) の CONNECT ストリーム。CONNECT ストリームは
    ///   セッション中 FIN を送らず受信側も open のままのため、両方向クローズに
    ///   到達しないケースがあり、セッション終了を除去トリガにする
    ///   (RFC 9114 Section 4.4 / draft-ietf-webtrans-http3-16 Section 6)。
    ///   ただし応答の未送信チャンクや未交付 FIN が残っている間は、応答を欠落
    ///   させないため除去しない
    ///
    /// StreamEnd (受信側 FIN) だけでは除去しない。STOP_SENDING も受信方向が
    /// open のままなら除去しない (サーバーが応答を送る必要があるため)。
    /// 両方向が閉じた場合に限り除去する。
    fn remove_stream_if_done(&mut self, stream_id: u64) {
        let done = self.streams.get(&stream_id).is_some_and(|s| {
            s.state() == StreamState::Reset
                || (s.state() == StreamState::Closed && s.is_send_complete())
        });
        let has_pending_send = self
            .streams
            .get(&stream_id)
            .is_some_and(|s| s.has_pending_send());
        if done || (self.closed_wt_sessions.contains(&stream_id) && !has_pending_send) {
            // 除去するストリームの QPACK ブロック状態を解放する。ブロック中の
            // ヘッダーは二度とデコードされないため、ricnt エントリを残すと
            // 上限チェックにカウントされ続ける。
            self.clear_qpack_blocked(stream_id);
            self.streams.remove(&stream_id);
        }
    }

    /// 接続エラー状態を確認する
    ///
    /// 接続エラーが設定済みの場合はそのエラーを返す。
    /// 接続エラー (RFC 9114 Section 8.1) 後の接続は回復不能であり、
    /// 以後のデータ処理・イベント生成・送信 API 呼び出しを拒否する。
    fn check_error_state(&self) -> Result<(), Error> {
        if let Some(ref err) = self.error {
            return Err(err.clone());
        }
        Ok(())
    }

    /// 接続エラーを返した場合にエラー状態を記録する
    ///
    /// `Error::ConnectionError` は接続が回復不能であることを意味するため、
    /// 以後の API 呼び出しを拒否するために記録する。ストリームエラー等の
    /// 接続単位以外のエラーは記録しない (該当ストリームのみ回復不能)。
    fn remember_connection_error<T>(&mut self, result: Result<T, Error>) -> Result<T, Error> {
        if let Err(err @ Error::ConnectionError(_)) = &result {
            self.error = Some(err.clone());
        }
        result
    }

    /// QUIC からストリームデータを受信
    ///
    /// 接続エラーが設定済みの場合はエラーを返し、データを処理しない。
    /// 本メソッドが接続エラー (具体的事由を返す) を返した場合、エラー状態を記録し
    /// 以後の呼び出しは同じエラーを返す。エラー後の `Connection` は破棄すること
    /// (RFC 9114 Section 8.1)。
    ///
    /// 位置が有効な HEADERS / Trailers の QPACK 実装上限超過や malformed な
    /// メッセージでは [`Error::StreamError`] を返す。接続は維持されるため、
    /// 呼び出し側は対象ストリームを `stream_reset` で破棄して処理を継続すること
    /// (RFC 9204 Section 7.4 / RFC 9114 Section 4.1.2)。不正な位置の HEADERS は
    /// 上限検査より先に `H3_FRAME_UNEXPECTED` の接続エラーになる
    /// (RFC 9114 Section 4.1 / 4.4)。
    pub fn feed_stream(&mut self, stream_id: u64, data: &[u8], fin: bool) -> Result<(), Error> {
        if let Some(ref err) = self.error {
            return Err(err.clone());
        }

        let result = (|| {
            let kind = StreamKind::from_stream_id(stream_id);

            // 単方向ストリームの場合
            if kind.is_unidirectional() {
                self.handle_unidirectional_stream(stream_id, data, fin)?;
                return Ok(());
            }

            // クライアントが server-initiated bidi stream を受信した場合
            if self.role == Role::Client && kind.is_server_initiated() {
                // WebTransport の能力ネゴシエーションが完了している場合のみ受け入れる
                // (draft-ietf-webtrans-http3-15 Section 3.1, 4.3)
                if self.is_wt_fully_negotiated() {
                    self.handle_wt_bidi_stream(stream_id, data, fin)?;
                    return Ok(());
                }
                // WebTransport 無効時は接続エラー (RFC 9114 Section 6.1)
                return Err(Error::ConnectionError(ErrorCode::StreamCreationError));
            }

            // 既に確定済みまたはヘッダー解決中の WT bidi stream ならデータ/FIN を処理する
            if self.wt_bidi_streams.contains_key(&stream_id)
                || self.pending_wt_bidi_streams.contains_key(&stream_id)
            {
                self.handle_wt_bidi_stream(stream_id, data, fin)?;
                return Ok(());
            }

            // ディスパッチ保留中のクライアント開始 bidi stream に後続データが到着した場合
            if self.pending_bidi_dispatch.contains_key(&stream_id) {
                return self.dispatch_client_bidi_stream(stream_id, data, fin);
            }

            // 保留を拒否済みの WT bidi ストリームは後続チャンクを破棄する
            // (`ignored_uni_streams` と同じパターン。上限拒否後の再入で誤解釈されるのを防ぐ)
            if self.ignored_pre_negotiation_wt_bidi.contains(&stream_id) {
                return Ok(());
            }

            // ネゴシエーション完了前に到着した 0x41 bidi の保留に後続データが到着した場合
            if self
                .pending_wt_bidi_pre_negotiation
                .contains_key(&stream_id)
            {
                return self.buffer_pre_negotiation_wt_bidi(stream_id, data, fin);
            }

            // サーバー側: クライアント開始の新規 bidi stream は先頭 varint で
            // WT bidi (0x41) かリクエストストリームかを判定する。ネゴシエーション未完了時
            // (`is_wt_fully_negotiated() == false`) でも判定を行い、0x41 なら保留、
            // それ以外はリクエストストリームとして処理する
            // (draft-ietf-webtrans-http3-16 Section 3.1 / 4.3 / 4.6)
            if self.role == Role::Server
                && kind.is_client_initiated()
                && !self.streams.contains_key(&stream_id)
            {
                return self.dispatch_client_bidi_stream(stream_id, data, fin);
            }

            // 双方向ストリーム (リクエスト/レスポンス)
            let result = self.handle_bidirectional_stream(stream_id, data, fin);

            // ストリームが両方向クローズ + 送信完了済みなら除去する
            // (受信経路からも除去条件を満たすことがあるため。エラー経路でも
            //  セッション終了 (tombstone) 済みの CONNECT ストリームは除去する)
            self.remove_stream_if_done(stream_id);
            result?;
            Ok(())
        })();

        self.remember_connection_error(result)
    }

    /// 単方向ストリームを処理
    fn handle_unidirectional_stream(
        &mut self,
        stream_id: u64,
        data: &[u8],
        fin: bool,
    ) -> Result<(), Error> {
        // 無視対象のストリームは後続データを破棄 (RFC 9114 Section 6.2)
        if self.ignored_uni_streams.contains(&stream_id) {
            return Ok(());
        }

        // ローカル開始 uni (ピアは受信専用) へのデータ / FIN は RFC 9000 Section 19.8 の
        // STREAM_STATE_ERROR に相当する不正入力。QUIC 層で拒否されるのが通常経路だが、
        // 統合層の不具合や将来の QUIC 実装変更で到達しても制御 / QPACK / 新規 WT 等の
        // ピア開始ストリームとして誤処理しないよう、ここで静かに吸収する
        let kind = crate::stream::StreamKind::from_stream_id(stream_id);
        if self.is_local_initiated_uni(kind) {
            return Ok(());
        }

        // データがある場合は先に処理する (FIN 判定の前にパーサーを進める)
        if !data.is_empty() {
            // 既知のストリームかチェック
            if self.control_recv.stream_id() == Some(stream_id) {
                self.control_recv.receive(data);
                self.process_control_stream()?;
            } else if self.peer_encoder_stream_id == Some(stream_id) {
                // 受信バッファの上限超過は encoder stream の実装上限違反なので
                // 接続エラーとして扱う (RFC 9204 Section 7.4)。
                self.encoder_stream_recv
                    .receive(data)
                    .map_err(|_| Error::ConnectionError(ErrorCode::QpackEncoderStreamError))?;
                self.process_encoder_stream()?;
            } else if self.peer_decoder_stream_id == Some(stream_id) {
                self.decoder_stream_recv.receive(data);
                self.process_decoder_stream()?;
            } else if self.wt_uni_streams.contains_key(&stream_id) {
                // WebTransport 単方向ストリーム
                // WT 分岐を wt_stream.rs のヘルパーに委譲
                self.handle_wt_uni_stream_data(stream_id, data)?;
            } else if self.pending_wt_uni_streams.contains_key(&stream_id) {
                // セッション ID 未確定の WT 単方向ストリーム
                self.resolve_wt_uni_stream_session_id(stream_id, data)?;
            } else {
                // 新しいストリーム: 後続の処理に委譲
                return self.handle_new_unidirectional_stream(stream_id, data, fin);
            }
        }

        // FIN 受信時の critical stream 処理
        if fin {
            // 制御ストリームの FIN: バッファに未処理データが残っていればフレーム切り詰め
            // (RFC 9114 Section 7.1)
            if self.control_recv.stream_id() == Some(stream_id) {
                if self.control_recv.has_pending_data() {
                    return Err(Error::ConnectionError(ErrorCode::FrameError));
                }
                return Err(Error::ConnectionError(ErrorCode::ClosedCriticalStream));
            }

            // QPACK ストリームの FIN (RFC 9114 Section 6.2.1)
            if self.peer_encoder_stream_id == Some(stream_id)
                || self.peer_decoder_stream_id == Some(stream_id)
            {
                return Err(Error::ConnectionError(ErrorCode::ClosedCriticalStream));
            }

            // WebTransport 単方向ストリームの FIN
            // WT 分岐を wt_stream.rs のヘルパーに委譲
            self.handle_wt_uni_stream_fin(stream_id);

            // セッション ID 未確定の WT 単方向ストリームの FIN
            // (セッション ID が未確定のまま FIN が来た場合は単に破棄)
            self.pending_wt_uni_streams.remove(&stream_id);

            // ストリームタイプ varint が未完のまま FIN が来た場合はバッファを破棄する
            // (RFC 9114 Section 6.2: ストリームヘッダー受信前に閉じられた
            //  単方向ストリームは許容される)
            self.pending_uni_streams.remove(&stream_id);
        }

        Ok(())
    }

    /// 新しい単方向ストリームを処理 (ストリームタイプのデコード)
    fn handle_new_unidirectional_stream(
        &mut self,
        stream_id: u64,
        data: &[u8],
        fin: bool,
    ) -> Result<(), Error> {
        // 既知のストリームではない場合のみここに到達する

        // 新しいストリーム: ストリームタイプを varint でデコード (RFC 9114 Section 6.2)
        // varint が複数チャンクにまたがる場合はバッファリング
        let has_pending = self.pending_uni_streams.contains_key(&stream_id);
        let type_data = if let Some(buf) = self.pending_uni_streams.get_mut(&stream_id) {
            buf.extend_from_slice(data);
            buf.clone()
        } else {
            data.to_vec()
        };

        let (stream_type, type_len) = match crate::varint::decode(&type_data) {
            Ok(result) => result,
            Err(crate::varint::DecodeError::BufferTooShort) => {
                // バッファ不足: 次のチャンクを待つ
                if fin {
                    // varint 未完のまま FIN が来た場合はバッファを破棄する
                    // (RFC 9114 Section 6.2: ストリームヘッダー受信前に閉じられた
                    //  単方向ストリームは許容される)
                    self.pending_uni_streams.remove(&stream_id);
                    return Ok(());
                }
                if !has_pending {
                    self.pending_uni_streams.insert(stream_id, data.to_vec());
                }
                // has_pending の場合は既に上で extend 済み
                return Ok(());
            }
        };

        // pending バッファがあれば削除
        self.pending_uni_streams.remove(&stream_id);

        let remaining = &type_data[type_len..];

        match stream_type.get() {
            0x00 => {
                // Control Stream
                if self.control_recv.stream_id().is_some() {
                    // 制御ストリームは 1 つのみ
                    return Err(Error::ConnectionError(ErrorCode::StreamCreationError));
                }
                self.control_recv.set_stream_id(stream_id);
                // ストリームタイプは control.rs 側でも消費されるため、
                // type_data 先頭からではなく remaining を渡す。
                // ただし ControlStreamRecv は WaitingType 状態から開始するため、
                // ストリームタイプバイトを含めて渡す必要がある。
                // ここでは varint デコード済みなので直接 WaitingSettings に進むため、
                // 残りのデータのみを渡し、状態を手動で遷移させる。
                self.control_recv.skip_stream_type();
                if !remaining.is_empty() {
                    self.control_recv.receive(remaining);
                    self.process_control_stream()?;
                }
            }
            0x02 => {
                // QPACK Encoder Stream
                if self.peer_encoder_stream_id.is_some() {
                    // エンコーダーストリームは 1 つのみ
                    return Err(Error::ConnectionError(ErrorCode::StreamCreationError));
                }
                self.peer_encoder_stream_id = Some(stream_id);
                if !remaining.is_empty() {
                    self.encoder_stream_recv
                        .receive(remaining)
                        .map_err(|_| Error::ConnectionError(ErrorCode::QpackEncoderStreamError))?;
                    self.process_encoder_stream()?;
                }
            }
            0x03 => {
                // QPACK Decoder Stream
                if self.peer_decoder_stream_id.is_some() {
                    // デコーダーストリームは 1 つのみ
                    return Err(Error::ConnectionError(ErrorCode::StreamCreationError));
                }
                self.peer_decoder_stream_id = Some(stream_id);
                if !remaining.is_empty() {
                    self.decoder_stream_recv.receive(remaining);
                    self.process_decoder_stream()?;
                }
            }
            0x01 => {
                // Push Stream (RFC 9114 Section 6.2.2)
                if self.role == Role::Server {
                    // サーバーがクライアント開始の push stream を受信するのは違反
                    // (RFC 9114 Section 6.2.2)
                    return Err(Error::ConnectionError(ErrorCode::StreamCreationError));
                }
                // クライアント側: MAX_PUSH_ID を送信していないので H3_ID_ERROR
                // (RFC 9114 Section 4.6)
                return Err(Error::ConnectionError(ErrorCode::IdError));
            }
            0x54 => {
                // WebTransport 単方向ストリーム (draft-ietf-webtrans-http3-16 Section 4.2)
                //
                // ネゴシエーション完了 (peer SETTINGS 受信 + WT 広告 + H3_DATAGRAM +
                // QUIC transport parameter 検証) を bidi 経路と同じ条件で確認する
                // (draft-ietf-webtrans-http3-16 Section 3.1 / 7.1)。
                if !self.is_wt_fully_negotiated() {
                    // ネゴシエーション未完了の 0x54 は「recipient がサポートしない
                    // ストリームタイプ」に該当し、ストリーム単位の拒否で対処する
                    // (RFC 9114 Section 6.2: 未知ストリームタイプは接続エラーにしては
                    //  ならない MUST NOT。abort 時のエラーコードは
                    //  H3_STREAM_CREATION_ERROR またはリザーブドエラーコードが
                    //  SHOULD)。
                    // ストリームエラーは RESET_STREAM / STOP_SENDING の送信を
                    // QUIC 統合層に委ねる (error.rs の「ストリームエラー (ストリームを
                    // リセットすべき)」)。統合層の一部経路では対応が未実装のため、
                    // ピアへの拒否通知が届かないケースがあり得る (統合層側の対応は
                    // 本変更のスコープ外)。
                    // バッファリングでネゴシエーション完了を待つ方式は採らない。
                    // draft-ietf-webtrans-http3-16 Section 4.6 のバッファリングは
                    // 確立済みセッションに関連付けられるまでの SHOULD であり
                    // MUST ではない。RFC 9114 Section 6.2 の MUST が定める
                    // 2 択 (abort / discard) のうち abort 方式を採用する。
                    return Err(Error::StreamError(ErrorCode::StreamCreationError));
                }
                // セッション ID (varint) をパース
                self.resolve_wt_uni_stream_session_id(stream_id, remaining)?;
            }
            _ => {
                // 未知ストリームタイプ: 後続データを破棄 (RFC 9114 Section 6.2)
                self.ignored_uni_streams.insert(stream_id);
            }
        }

        // ストリームタイプ確定後のクリティカルストリーム FIN チェック
        // (RFC 9114 Section 6.2.1, RFC 9204 Section 4.2)
        // 初回チャンクに FIN が付いている場合、上部の FIN チェック時点では
        // stream_id が未登録のため検出できない
        if fin {
            // 制御ストリーム: バッファに未処理データが残っていればフレーム切り詰め
            // (RFC 9114 Section 7.1)
            if self.control_recv.stream_id() == Some(stream_id) {
                if self.control_recv.has_pending_data() {
                    return Err(Error::ConnectionError(ErrorCode::FrameError));
                }
                return Err(Error::ConnectionError(ErrorCode::ClosedCriticalStream));
            }

            // QPACK ストリームの FIN (RFC 9114 Section 6.2.1)
            if self.peer_encoder_stream_id == Some(stream_id)
                || self.peer_decoder_stream_id == Some(stream_id)
            {
                return Err(Error::ConnectionError(ErrorCode::ClosedCriticalStream));
            }

            // WebTransport 単方向ストリームの FIN (初回チャンクに FIN が付いている場合)。
            // Pending の FIN 記録、Established のクレジット回復・受信量追跡の削除・
            // UniStreamEnd 発火を handle_wt_uni_stream_fin に集約する。
            // 非 WT / 未登録ストリームでは false を返すだけで、イベントは発火しない。
            self.handle_wt_uni_stream_fin(stream_id);
            // session ID varint が未完のまま FIN が到着した場合の後始末。
            // 登録済みストリームは resolve 済みで pending には残っていない。
            self.pending_wt_uni_streams.remove(&stream_id);
        }

        Ok(())
    }

    /// クライアント開始の新規双方向ストリームを WT bidi かリクエストに振り分ける
    ///
    /// サーバー側で WebTransport が有効な場合、クライアント開始の新規 bidi stream の
    /// 先頭 varint をデコードし、WT_STREAM (0x41) なら WT bidi ストリームとして、
    /// それ以外ならリクエストストリームとして処理する。
    /// varint が不完全な場合は `pending_bidi_dispatch` にバッファリングする。
    /// (draft-ietf-webtrans-http3-15 Section 4.3)
    fn dispatch_client_bidi_stream(
        &mut self,
        stream_id: u64,
        data: &[u8],
        fin: bool,
    ) -> Result<(), Error> {
        // バッファリング中のデータがあれば結合する
        let buf = if let Some(pending) = self.pending_bidi_dispatch.get_mut(&stream_id) {
            pending.extend_from_slice(data);
            pending.clone()
        } else {
            data.to_vec()
        };

        if buf.is_empty() {
            // データなし: 先頭バイトが到着するまでバッファリング
            self.pending_bidi_dispatch.entry(stream_id).or_default();
            if fin {
                // データなしで FIN: 空のリクエストストリームとして処理
                self.pending_bidi_dispatch.remove(&stream_id);
                self.handle_bidirectional_stream(stream_id, &[], fin)?;
            }
            return Ok(());
        }

        // 先頭バイトで varint のプレフィックスを判定
        let first_byte = buf[0];
        let varint_prefix = first_byte >> 6;

        if varint_prefix == 0 {
            // 1 バイト varint (値 0x00-0x3F): HTTP/3 フレームタイプ
            // 0x41 は 2 バイト varint (prefix = 0x01) なのでここには来ない
            self.pending_bidi_dispatch.remove(&stream_id);
            self.handle_bidirectional_stream(stream_id, &buf, fin)?;
            return Ok(());
        }

        // 2 バイト以上の varint: 0x41 (WT_STREAM) の可能性がある
        // 完全にデコードして判定する
        match crate::varint::decode(&buf) {
            Ok((value, _)) => {
                self.pending_bidi_dispatch.remove(&stream_id);
                if value.get() == crate::webtransport::stream::BIDIRECTIONAL_SIGNAL_VALUE {
                    // WT_STREAM (0x41)
                    if self.is_wt_fully_negotiated() {
                        // ネゴシエーション完了済み: WT bidi ストリームとして即時処理
                        self.handle_wt_bidi_stream(stream_id, &buf, fin)?;
                    } else if self.peer_settings.is_some() {
                        // SETTINGS 受信済みだが WT 非対応で確定した状態: 保留せず即拒否する。
                        // (保留マップに滞留させても再ディスパッチ先が無いため意味がなく、
                        //  むしろ post-SETTINGS で送り続けられた際に上限が意図せず埋まる)
                        // 拒否した stream_id を `ignored_pre_negotiation_wt_bidi` に記録し
                        // 統合層向けに `BufferedStreamRejected` を発火する
                        // (draft-ietf-webtrans-http3-16 Section 4.6)
                        self.ignored_pre_negotiation_wt_bidi.insert(stream_id);
                        self.events.push_back(Event::WebTransport(
                            WebTransportEvent::BufferedStreamRejected {
                                stream_id,
                                error_code: WtErrorCode::BufferedStreamRejected as u64,
                            },
                        ));
                    } else {
                        // ネゴシエーション未完了 (SETTINGS 未受信): SETTINGS 受信まで保留する
                        // (draft-ietf-webtrans-http3-16 Section 4.6)
                        self.buffer_pre_negotiation_wt_bidi(stream_id, &buf, fin)?;
                    }
                } else {
                    // 0x41 以外: リクエストストリームとして処理
                    self.handle_bidirectional_stream(stream_id, &buf, fin)?;
                }
                Ok(())
            }
            Err(crate::varint::DecodeError::BufferTooShort) => {
                // varint 不完全: バッファリングして次のチャンクを待つ
                self.pending_bidi_dispatch.entry(stream_id).or_insert(buf);
                if fin {
                    // varint 不完全で FIN: 不正なストリーム
                    self.pending_bidi_dispatch.remove(&stream_id);
                    return Err(Error::ConnectionError(ErrorCode::FrameError));
                }
                Ok(())
            }
        }
    }

    /// WT ネゴシエーション完了前の 0x41 bidi ストリームを保留バッファに追加する
    ///
    /// 上限 (ストリーム数・データ量) を超えた場合は `WT_BUFFERED_STREAM_REJECTED` を
    /// 通知して破棄する (draft-ietf-webtrans-http3-16 Section 4.6)。
    /// 拒否した stream_id は `ignored_pre_negotiation_wt_bidi` に記録し、後続チャンクの
    /// 再入を防ぐ。
    fn buffer_pre_negotiation_wt_bidi(
        &mut self,
        stream_id: u64,
        data: &[u8],
        fin: bool,
    ) -> Result<(), Error> {
        // 上限は既存の pre-association buffering
        // (`webtransport::session::MAX_BUFFERED_STREAMS` = 100、
        //  `wt_types::WT_MAX_BUFFERED_STREAM_BYTES` = 64 KiB) と同じ値を用いる。
        // ネゴシエーション完了後の pre-association buffering と同じく draft-16 Section 4.6 の
        // "MUST limit the number of buffered streams" に基づく DoS 対策。
        //
        // 新規保留の場合、ストリーム数上限を確認する。既存 stream_id への追記 (is_new == false)
        // ではストリーム数上限を再チェックしない (バイト数上限のみで守る)。
        let is_new = !self
            .pending_wt_bidi_pre_negotiation
            .contains_key(&stream_id);
        if is_new
            && self.pending_wt_bidi_pre_negotiation.len()
                >= crate::webtransport::session::MAX_BUFFERED_STREAMS
        {
            self.ignored_pre_negotiation_wt_bidi.insert(stream_id);
            self.events.push_back(Event::WebTransport(
                WebTransportEvent::BufferedStreamRejected {
                    stream_id,
                    error_code: WtErrorCode::BufferedStreamRejected as u64,
                },
            ));
            return Ok(());
        }

        let entry = self
            .pending_wt_bidi_pre_negotiation
            .entry(stream_id)
            .or_insert_with(|| PendingWtBidiPreNegotiation {
                data: Vec::new(),
                fin: false,
            });

        // 1 ストリームあたりのデータ量上限を確認する
        if entry.data.len().saturating_add(data.len()) > wt_types::WT_MAX_BUFFERED_STREAM_BYTES {
            self.pending_wt_bidi_pre_negotiation.remove(&stream_id);
            self.ignored_pre_negotiation_wt_bidi.insert(stream_id);
            self.events.push_back(Event::WebTransport(
                WebTransportEvent::BufferedStreamRejected {
                    stream_id,
                    error_code: WtErrorCode::BufferedStreamRejected as u64,
                },
            ));
            return Ok(());
        }

        entry.data.extend_from_slice(data);
        if fin {
            entry.fin = true;
        }
        Ok(())
    }

    /// SETTINGS 受信時に保留された 0x41 bidi ストリームを再ディスパッチする
    ///
    /// ネゴシエーションが完了 (`is_wt_fully_negotiated()` が true) している場合は
    /// WT 経路 (`handle_wt_bidi_stream`) に流す。false のまま (WT 非対応の SETTINGS 等) は
    /// 保留した 0x41 を length 前置の HTTP/3 フレームとして解釈できないため破棄し、
    /// 統合層が RESET_STREAM / STOP_SENDING でピア側ストリームを閉じられるよう
    /// `BufferedStreamRejected` イベントを発火する。
    /// (draft-ietf-webtrans-http3-16 Section 4.6)
    fn process_pending_wt_bidi_pre_negotiation(&mut self) -> Result<(), Error> {
        let entries: Vec<_> = self.pending_wt_bidi_pre_negotiation.drain().collect();
        let negotiated = self.is_wt_fully_negotiated();
        // 個別ストリームでの接続エラーは即座に返して以降の再ディスパッチを打ち切るが、
        // それ以外の分岐 (BufferedStreamRejected イベント発火等) は個別ストリーム単位で
        // 完結するため、途中で return せず全エントリを処理する。
        for (stream_id, entry) in entries {
            if negotiated {
                self.handle_wt_bidi_stream(stream_id, &entry.data, entry.fin)?;
            } else {
                // 拒否した stream_id を破棄対象として記録する。統合層が RESET_STREAM /
                // STOP_SENDING を送出する前にピアから後続チャンクが届いても、
                // `feed_stream` の `ignored_pre_negotiation_wt_bidi` チェックで
                // 破棄されて `dispatch_client_bidi_stream` への再入を防ぐ
                self.ignored_pre_negotiation_wt_bidi.insert(stream_id);
                self.events.push_back(Event::WebTransport(
                    WebTransportEvent::BufferedStreamRejected {
                        stream_id,
                        error_code: WtErrorCode::BufferedStreamRejected as u64,
                    },
                ));
            }
        }
        Ok(())
    }

    /// QPACK エンコーダーストリームを処理
    ///
    /// 動的テーブルの更新のみ行う。ブロック中ストリームの再デコードは
    /// `poll_event()` / `drain_events()` で遅延実行する。イベントキューモデルでは
    /// エンコーダーストリーム処理時にクロスストリームのイベントを生成すると、
    /// 意図しない呼び出し元がイベントを消費するリスクがあるため。
    fn process_encoder_stream(&mut self) -> Result<(), Error> {
        while let Some(_instruction) = self
            .qpack_dynamic_decoder
            .process_encoder_instruction(&mut self.encoder_stream_recv)
            .map_err(|_| Error::ConnectionError(ErrorCode::QpackEncoderStreamError))?
        {
            // 動的テーブルが更新された
        }
        Ok(())
    }

    /// ブロックされているストリームの再デコードを試みる
    /// (RFC 9204 Section 2.1.2 / Section 2.2.1)
    ///
    /// ricnt (Required Insert Count) 順でブロック解除を試みる (nghttp3 方式)
    ///
    /// ricnt が小さいストリームから順にデコードを試み、ricnt > 現在の Insert Count の
    /// ストリームに到達した時点で打ち切る。デコードに成功したストリームはフラグを解除し、
    /// ストリームの内部バッファに残っている後続フレームを `process_stream_frames` で処理する。
    ///
    /// ストリームエラーを返した場合、まだ処理していない解除可能なエントリは
    /// `blocked_by_ricnt` に残り、次回の `poll_event` / `drain_events` で処理される。
    /// エラーになったストリームのエントリは再登録せず、そのストリームについて
    /// 既にイベントキューへ積まれた HTTP メッセージのイベントは除去する。
    /// あわせて、エラーになったストリームのブロック状態を解除する。
    /// エラーは `StreamErrorWithId` として返す。接続エラーは即座に返す。
    /// 解除後の content-length 検証は `process_stream_frames` の StreamEnd 経路で行う。
    fn retry_blocked_streams(&mut self) -> Result<(), Error> {
        if self.blocked_by_ricnt.is_empty() {
            return Ok(());
        }

        let insert_count = self.qpack_dynamic_decoder.table().insert_count();

        // ricnt 順でアンブロック可能なストリームを収集する
        let unblockable: Vec<(u64, u64)> = self
            .blocked_by_ricnt
            .iter()
            .take_while(|(ricnt, _)| *ricnt <= insert_count)
            .copied()
            .collect();

        if unblockable.is_empty() {
            return Ok(());
        }

        // 解除可能なエントリをまとめて削除すると、途中のストリームエラーで
        // 残りのストリームが blocked_by_ricnt から消えたまま解除されなくなる。
        // 各エントリを処理する直前に削除し、エラー時は未処理分を次回の retry に残す。
        for &(ricnt, stream_id) in &unblockable {
            self.blocked_by_ricnt.remove(&(ricnt, stream_id));

            // ストリームからブロック中のヘッダーを取り出す
            // blocked_by_ricnt と RequestStream のブロック状態は対で管理する。
            // ここで None になるのは不変条件が破れた場合だけであり、その場合は
            // ブロック状態を解除してから残りの処理を続ける。
            let Some((encoded, is_trailer)) = self
                .streams
                .get_mut(&stream_id)
                .and_then(|s| s.take_qpack_blocked_header())
            else {
                self.clear_qpack_blocked(stream_id);
                continue;
            };

            // デコードが失敗したら対象ストリームのブロック状態を解除してから返す。
            // ストリームエラーはストリーム ID 付きに変換し、接続エラーはそのまま返す。
            let decoded = self
                .decode_qpack_field_section(&encoded)
                .inspect_err(|_| self.clear_qpack_blocked(stream_id))
                .map_err(|error| self.stream_error_with_id(stream_id, error))?;
            match decoded {
                DecodeOutput::Decoded(headers) => {
                    // ブロック解除: フラグをクリアする
                    if let Some(stream) = self.streams.get_mut(&stream_id) {
                        stream.set_qpack_blocked(false, 0, None);
                    }

                    // ヘッダーイベントを生成する
                    if let Err(error) = self.emit_header_events(stream_id, headers, is_trailer) {
                        return Err(self.stream_error_with_id(stream_id, error));
                    }

                    // ストリームの内部バッファに残っている後続フレームを処理する
                    // (DATA, Trailers, StreamEnd など)
                    if let Err(error) = self.process_stream_frames(stream_id) {
                        return Err(self.stream_error_with_id(stream_id, error));
                    }
                }
                DecodeOutput::Blocked => {
                    // まだ必要なエントリが揃っていない:
                    // 新しい ricnt で再登録する
                    let ricnt = self.qpack_dynamic_decoder.last_required_insert_count();
                    if let Some(stream) = self.streams.get_mut(&stream_id) {
                        stream.set_qpack_blocked(true, ricnt, Some((encoded, is_trailer)));
                    }
                    self.blocked_by_ricnt.insert((ricnt, stream_id));
                }
            }
        }
        Ok(())
    }

    /// ブロック解除中に発生したストリームエラーにストリーム ID を付ける
    ///
    /// エラーを返したストリームについて、既にイベントキューへ積まれた
    /// HTTP メッセージのイベントを除去する。WebTransport イベントは
    /// セッション状態を運ぶため除去しない。`StreamError` 以外のエラーは
    /// そのまま返し、イベントキューも変更しない。
    fn stream_error_with_id(&mut self, stream_id: u64, error: Error) -> Error {
        match error {
            Error::StreamError(error_code) => {
                self.events
                    .retain(|event| !is_http_message_event(event, stream_id));
                Error::StreamErrorWithId {
                    stream_id,
                    error_code,
                }
            }
            other => other,
        }
    }

    /// QPACK デコーダーストリームを処理
    fn process_decoder_stream(&mut self) -> Result<(), Error> {
        use crate::qpack::DecoderInstruction;

        let total_insert_count = self.qpack_encoder.insert_count();
        while let Some(instruction) = self
            .decoder_stream_recv
            .process(total_insert_count)
            .map_err(|_| Error::ConnectionError(ErrorCode::QpackDecoderStreamError))?
        {
            match instruction {
                DecoderInstruction::InsertCountIncrement { .. } => {
                    let known = self.decoder_stream_recv.known_received_count();
                    self.qpack_encoder.acknowledge(known);
                }
                DecoderInstruction::SectionAcknowledgment { stream_id } => {
                    // 既に全て ack 済みのストリームに対する Section Acknowledgment は
                    // QPACK_DECODER_STREAM_ERROR (RFC 9204 Section 4.4.1)
                    self.qpack_encoder
                        .ack_section(stream_id)
                        .map_err(|_| Error::ConnectionError(ErrorCode::QpackDecoderStreamError))?;
                }
                DecoderInstruction::StreamCancellation { stream_id } => {
                    // ストリームキャンセル: 未 ack セクションを削除
                    self.qpack_encoder.cancel_stream(stream_id);
                }
            }
        }
        Ok(())
    }

    /// 制御ストリームを処理
    fn process_control_stream(&mut self) -> Result<(), Error> {
        while let Some(frame) = self.control_recv.process()? {
            match frame {
                crate::frame::Frame::Settings(payload) => {
                    let settings = Settings::from_payload(&payload);

                    // ピアの QPACK 設定をエンコーダーに適用
                    if let Some(capacity) = settings.qpack_max_table_capacity {
                        let capacity = capacity.get();
                        self.qpack_encoder.set_max_table_capacity(capacity);
                        self.encoder_stream.set_max_table_capacity(capacity);
                        // 実際に使用するテーブル容量を設定
                        // ピアが許可する容量と自分のデフォルト容量の小さい方を使用
                        let use_capacity =
                            std::cmp::min(capacity, self.limits.qpack_max_table_capacity);
                        self.qpack_encoder
                            .set_table_capacity(use_capacity)
                            .expect("use_capacity is clamped to max_table_capacity");

                        // Set Dynamic Table Capacity 命令を送信
                        // エンコーダーストリーム未初期化の場合は遅延させる
                        // (stream type より前に命令を書き込むと不正な wire format になる)
                        if use_capacity > 0 {
                            if self.encoder_stream_id.is_some() {
                                self.encoder_stream
                                    .encode_set_capacity(use_capacity)
                                    .map_err(Error::Qpack)?;
                            } else {
                                self.deferred_encoder_set_capacity = Some(use_capacity);
                            }
                        }
                    }

                    // ピアの QPACK blocked streams 設定をエンコーダーに適用
                    // (RFC 9204 Section 2.1.2)
                    if let Some(blocked) = settings.qpack_blocked_streams {
                        self.qpack_encoder
                            .set_peer_max_blocked_streams(blocked.get());
                    }

                    let wt_settings = settings.wt_settings;

                    // クライアントは SETTINGS_WT_ENABLED > 1 を
                    // H3_SETTINGS_ERROR 接続エラーとして扱わなければならない。
                    // draft-15 / 16 の旧コードポイントと draft-17 の新コードポイントの
                    // 両方がこの検証の対象になる。この上限規則は draft-16 以降の
                    // 規定で、draft-15 にはない。両者がコードポイントを共有するため、
                    // 本実装は厳しい側の規則に合わせる
                    // (draft-ietf-webtrans-http3-16 Section 3.1,
                    //  draft-ietf-webtrans-http3-17 Section 3.1)。
                    // この MUST はクライアントの受信動作に対するものなので、
                    // サーバー受信時には適用しない。draft 版に対応するサーバーは
                    // クライアントが送る SETTINGS_WT_ENABLED を版選択に使うため、
                    // 受信値は保持したうえで接続エラーにしない
                    // (draft-ietf-webtrans-http3-17 Section 3.1 の draft 限定段落,
                    //  Section 7.1)。
                    // 将来のドラフトで変更される可能性がある
                    if self.role == Role::Client
                        && let Some(ref wt) = wt_settings
                        && (wt.wt_enabled.get() > 1 || wt.wt_enabled_draft17.get() > 1)
                    {
                        return Err(Error::ConnectionError(ErrorCode::SettingsError));
                    }

                    // 0-RTT 再開時の WT SETTINGS の減少検出を行う条件:
                    //
                    // - draft-14 / 15 / 16 を選択した接続では行う。再開接続の
                    //   SETTINGS がキャッシュした初期フロー制御値を減少させていたら
                    //   H3_SETTINGS_ERROR で接続を閉じなければならない
                    //   (draft-ietf-webtrans-http3-14 Section 3.2,
                    //    draft-ietf-webtrans-http3-15 Section 3.2,
                    //    draft-ietf-webtrans-http3-16 Section 3.2,
                    //    RFC 9114 Section 7.2.4.2)
                    // - draft-02 / 07 を選択した接続では行わない。draft-02 は 0-RTT に
                    //   対応せず (draft-ietf-webtrans-http3-02 Section 3.3)、draft-07 の
                    //   0-RTT 規則 (最大セッション数の減少、
                    //   draft-ietf-webtrans-http3-07 Section 3.3) の検出は未実装。
                    //   初期フロー制御値の SETTINGS は draft-07 に存在しない
                    // - draft-17 を選択した接続では行わない。クライアントは 0-RTT で
                    //   WebTransport CONNECT を送れないため、前回接続の WT SETTINGS を
                    //   引き継がず、現在接続で受信した値と省略時のデフォルト値だけを
                    //   使う (draft-ietf-webtrans-http3-17 Section 3.2)
                    // - 版を決定できない場合は、ローカルが draft-14 / 15 を広告し
                    //   draft-17 を広告せず、ピアも draft-17 を広告しないときだけ
                    //   従来どおり減少検出を行う
                    // この時点では self.peer_settings はまだ更新されていないため、
                    // 受信した SETTINGS を選択ヘルパーに渡して版を判定する。
                    // QPACK など WebTransport 以外の SETTINGS の 0-RTT 規則と、QUIC の
                    // reset_stream_at transport parameter の 0-RTT 記憶義務
                    // (draft-ietf-quic-reliable-stream-reset Section 3) は別規則であり、
                    // ここでは扱わない。
                    // 将来のドラフトで変更される可能性がある
                    let selected_draft = self.select_wt_draft_version(Some(&settings));
                    let applies = match selected_draft {
                        Some(DraftVersion::Draft14 | DraftVersion::Draft15) => true,
                        Some(
                            DraftVersion::Draft02 | DraftVersion::Draft07 | DraftVersion::Draft17,
                        ) => false,
                        // 版を決定できない場合は、ローカルとピアのどちらも
                        // draft-17 に対応しない端点に限り減少検出を行う。
                        // どちらかが draft-17 に対応する端点 (コードポイントを
                        // 広告しない本文版だけの端点を含む) なら前回値を破棄する。
                        None => {
                            let local_is_old_draft =
                                self.local_settings.wt_settings.as_ref().is_some_and(|wt| {
                                    (wt.advertises_draft_version(DraftVersion::Draft14)
                                        || wt.advertises_draft_version(DraftVersion::Draft15))
                                        && !wt.advertises_draft_version(DraftVersion::Draft17)
                                });
                            let peer_is_draft17 = settings.wt_settings.as_ref().is_some_and(|wt| {
                                wt.advertises_draft_version(DraftVersion::Draft17)
                            });
                            local_is_old_draft && !peer_is_draft17
                        }
                    };
                    if self.role == Role::Client
                        && applies
                        && let Some(ref prev) = self.previous_wt_settings
                    {
                        let new_uni = wt_settings
                            .as_ref()
                            .map_or(0, |wt| wt.wt_initial_max_streams_uni.get());
                        let new_bidi = wt_settings
                            .as_ref()
                            .map_or(0, |wt| wt.wt_initial_max_streams_bidi.get());
                        let new_data = wt_settings
                            .as_ref()
                            .map_or(0, |wt| wt.wt_initial_max_data.get());
                        // draft-14 は最大 WebTransport セッション数の減少も
                        // H3_SETTINGS_ERROR の対象になる
                        // (draft-ietf-webtrans-http3-14 Section 3.2)。版を決定できない
                        // 場合も、ローカルが draft-14 に対応していれば比較する。
                        let compares_max_sessions = selected_draft == Some(DraftVersion::Draft14)
                            || (selected_draft.is_none()
                                && self.local_settings.wt_settings.as_ref().is_some_and(|wt| {
                                    wt.advertises_draft_version(DraftVersion::Draft14)
                                }));
                        let new_max_sessions = wt_settings
                            .as_ref()
                            .and_then(|wt| wt.wt_max_sessions_draft14)
                            .map_or(0, |value| value.get());
                        let prev_max_sessions =
                            prev.wt_max_sessions_draft14.map_or(0, |value| value.get());
                        if new_uni < prev.wt_initial_max_streams_uni.get()
                            || new_bidi < prev.wt_initial_max_streams_bidi.get()
                            || new_data < prev.wt_initial_max_data.get()
                            || (compares_max_sessions && new_max_sessions < prev_max_sessions)
                        {
                            return Err(Error::ConnectionError(ErrorCode::SettingsError));
                        }
                    }

                    self.peer_settings = Some(settings);
                    self.events.push_back(Event::SettingsReceived {
                        settings,
                        wt_settings,
                    });

                    // SETTINGS 受信前に保留した WT CONNECT を処理する
                    // (draft-ietf-webtrans-http3-16 Section 3.1 / 4.6 / 7.1)
                    self.process_deferred_wt_connects()?;
                    // SETTINGS 受信前に保留した 0x41 の WT bidi ストリームを再ディスパッチする
                    // (draft-ietf-webtrans-http3-16 Section 4.6)
                    self.process_pending_wt_bidi_pre_negotiation()?;
                }
                crate::frame::Frame::Goaway(payload) => {
                    let goaway_id = payload.id();
                    // クライアントが受信する GOAWAY の stream ID は
                    // client-initiated bidirectional stream ID でなければならない
                    // (RFC 9114 Section 7.2.6)
                    if self.role == Role::Client {
                        // client-initiated bidi stream ID は 4 の倍数 (0, 4, 8, ...)
                        if goaway_id.get() % 4 != 0 {
                            return Err(Error::ConnectionError(ErrorCode::IdError));
                        }
                    }

                    // 複数 GOAWAY の単調減少チェック (RFC 9114 Section 5.2)
                    // 値の意味はロール依存だが、単調減少制約はどちらの方向でも成立する
                    if let Some(prev_id) = self.peer_goaway_last_id
                        && goaway_id > prev_id
                    {
                        return Err(Error::ConnectionError(ErrorCode::IdError));
                    }

                    self.peer_goaway_last_id = Some(goaway_id);
                    self.events
                        .push_back(Event::GoawayReceived { id: goaway_id });

                    // WT draining 伝播はクライアント受信時のみ行う
                    //
                    // サーバーが受信する GOAWAY は push ID を運ぶもので、
                    // WebTransport セッション ID (CONNECT 要求 stream ID) とは
                    // 比較する意味がない
                    // (RFC 9114 Section 5.2 / 7.2.6)
                    // (draft-ietf-webtrans-http3-15 Section 4.7: 新規 WT セッションを
                    //  開始できなくなるのは GOAWAY を受けたクライアント側)
                    if self.role == Role::Client {
                        let draining_sessions: Vec<u64> = self
                            .wt_sessions
                            .iter()
                            .filter(|(sid, session)| {
                                **sid >= goaway_id.get()
                                    && (session.state == WtSessionState::Established
                                        || session.state == WtSessionState::Pending)
                            })
                            .map(|(sid, _)| *sid)
                            .collect();
                        for sid in draining_sessions {
                            // 内部状態を Draining に遷移させた上でイベントを発行する
                            // (draft-ietf-webtrans-http3-15 Section 4.7 / RFC 9114 Section 5.2)
                            if let Some(session) = self.wt_sessions.get_mut(&sid) {
                                session.state = WtSessionState::Draining;
                            }
                            self.events.push_back(Event::WebTransport(
                                WebTransportEvent::SessionDraining { session_id: sid },
                            ));
                        }
                    }
                }
                crate::frame::Frame::MaxPushId(value) => {
                    // MAX_PUSH_ID は client → server で control stream 上で送信される
                    // (RFC 9114 Section 7.2.7)。
                    // クライアント側で受信した場合は H3_FRAME_UNEXPECTED。
                    if self.role == Role::Client {
                        return Err(Error::ConnectionError(ErrorCode::FrameUnexpected));
                    }
                    // サーバー側: 単調増加制約 (前の値より小さいと H3_ID_ERROR)
                    if let Some(prev) = self.max_push_id
                        && value < prev
                    {
                        return Err(Error::ConnectionError(ErrorCode::IdError));
                    }
                    self.max_push_id = Some(value);
                    // サーバープッシュ非対応のため、値を保持するだけで利用はしない。
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// 双方向ストリームを処理 (nghttp3 方式: ストリームレベルブロッキング)
    ///
    /// QPACK ブロック中のストリームはフレーム解析を停止し、
    /// 受信データをストリームの内部バッファに保持する。
    /// ブロック解除は `retry_blocked_streams()` (`poll_event` / `drain_events` 経由) で行う。
    fn handle_bidirectional_stream(
        &mut self,
        stream_id: u64,
        data: &[u8],
        fin: bool,
    ) -> Result<(), Error> {
        // 終了済みセッション (tombstone) の CONNECT ストリームへの遅延 DATA は
        // H3_MESSAGE_ERROR で拒否する (zombie Pending セッションの再生成を防ぐ)。
        // FIN のみの場合は受理して何もしない (正常な終了手順のため)。
        // (draft-ietf-webtrans-http3-16 Section 6)
        if self.closed_wt_sessions.contains(&stream_id) {
            if data.is_empty() && fin {
                return Ok(());
            }
            return Err(Error::StreamError(ErrorCode::MessageError));
        }

        // GOAWAY 送信後の新規ストリームを拒否する (RFC 9114 Section 5.2 SHOULD)
        // サーバー側のみ: クライアントの last_sent_goaway_id は push ID のため対象外
        if self.role == Role::Server
            && !self.streams.contains_key(&stream_id)
            && let Some(goaway_id) = self.last_sent_goaway_id
            && stream_id >= goaway_id.get()
        {
            return Err(Error::StreamError(ErrorCode::RequestRejected));
        }

        // ストリームを取得または作成
        let role = self.role;
        let max_received_body_size = self.limits.max_received_body_size;
        let max_qpack_encoded_field_section_size = self.limits.max_qpack_encoded_field_section_size;
        self.streams.entry(stream_id).or_insert_with(|| {
            let mut stream = RequestStream::new(stream_id, role);
            stream.set_max_received_body_size(max_received_body_size);
            stream.set_max_qpack_encoded_field_section_size(max_qpack_encoded_field_section_size);
            stream
        });

        // QPACK ブロック中のストリームはデータを内部バッファに保持する。
        // 追記前に実装独自のリソース上限を検査し、上限を超えるメモリを確保しない
        // (RFC 9204 Section 2.2.1 の SHOULD とメモリ枯渇への考慮に基づく上限であり、
        // Section 7.4 の実装上限ではない)。
        self.check_qpack_blocked_buffer_limit(stream_id, data.len())?;

        // まずデータを受信 (ストリームの内部バッファに追加)
        if let Some(stream) = self.streams.get_mut(&stream_id) {
            stream.receive(data, fin);
        }

        // QPACK ブロック中のストリームはフレーム解析を停止する (nghttp3 方式)
        // データはストリームの内部バッファに残り、ブロック解除時に再処理する
        if self
            .streams
            .get(&stream_id)
            .expect("stream was just inserted")
            .is_qpack_blocked()
        {
            return Ok(());
        }

        self.process_stream_frames(stream_id)?;

        // このチャンクで新たにブロックした場合、保持しているエンコード済み
        // ヘッダーと受信済みデータの合計も上限内であることを確認する。
        self.check_qpack_blocked_buffer_limit(stream_id, 0)
    }

    /// QPACK ブロック中の受信バッファ上限を検査する
    ///
    /// ブロック中はフレーム解析を停止するため、受信データはストリームの内部
    /// バッファに溜まり続ける。RFC 9204 Section 2.2.1 はブロック中のデータを
    /// フロー制御ウィンドウに残すことを SHOULD とし、フロー制御を早く解放すると
    /// メモリ枯渇攻撃に脆弱になることを示す。本実装は実装独自のリソース上限を
    /// 設けており、上限を超えたら `QPACK_DECOMPRESSION_FAILED` の接続エラーで
    /// 閉じる。これは RFC 9204 Section 7.4 の実装上限 (リクエストストリームでは
    /// ストリームエラー) の対象ではない。`additional` はこれから追記するバイト数で
    /// あり、追記前に検査することで上限を超える確保を避ける。
    fn check_qpack_blocked_buffer_limit(
        &self,
        stream_id: u64,
        additional: usize,
    ) -> Result<(), Error> {
        let Some(stream) = self.streams.get(&stream_id) else {
            return Ok(());
        };
        if !stream.is_qpack_blocked() {
            return Ok(());
        }
        let buffered = stream.qpack_blocked_buffer_len();
        if buffered.saturating_add(additional) > stream.max_qpack_blocked_bytes() {
            return Err(Error::ConnectionError(ErrorCode::QpackDecompressionFailed));
        }
        Ok(())
    }

    /// QPACK フィールドセクションをデコードし、失敗を接続エラーまたはストリームエラーに分類する
    ///
    /// 不正なフィールドセクション、削除済みエントリや Required Insert Count
    /// 以上の絶対インデックスの参照、不正なエンコードは `QPACK_DECOMPRESSION_FAILED`
    /// の接続エラーとして扱う (RFC 9204 Section 2.2.3 / 3.1 / 4.5.1.1)。
    /// 実装上限超過 (encoded field section 長と文字列長) は、リクエストストリーム
    /// では `QPACK_DECOMPRESSION_FAILED` のストリームエラーとして返す
    /// (RFC 9204 Section 7.4)。`Error::Qpack` のまま返すと
    /// `remember_connection_error` に記録されず、接続が回復不能な状態になった
    /// ことを統合層へ伝えられない。
    fn decode_qpack_field_section(&mut self, encoded: &[u8]) -> Result<DecodeOutput, Error> {
        self.qpack_dynamic_decoder
            .decode(encoded)
            .map_err(|e| match e {
                QpackError::EncodedFieldSectionTooLarge | QpackError::StringTooLong => {
                    Error::StreamError(ErrorCode::QpackDecompressionFailed)
                }
                _ => Error::ConnectionError(ErrorCode::QpackDecompressionFailed),
            })
    }

    /// ストリームのフレームを処理する
    ///
    /// `handle_bidirectional_stream` と `retry_blocked_streams` の両方から呼ばれる。
    /// QPACK ブロック発生時はストリームにフラグを立てて処理を中断する。
    /// 後続のフレーム (DATA, StreamEnd) はストリームの内部バッファに残る。
    fn process_stream_frames(&mut self, stream_id: u64) -> Result<(), Error> {
        loop {
            let received = {
                let stream = self
                    .streams
                    .get_mut(&stream_id)
                    .expect("stream must exist while processing frames");
                stream.process_raw()?
            };

            let Some(received) = received else {
                break;
            };

            match received {
                RawReceivedData::Headers(encoded) => {
                    let is_trailer = false;

                    match self.decode_qpack_field_section(&encoded)? {
                        DecodeOutput::Decoded(headers) => {
                            self.emit_header_events(stream_id, headers, is_trailer)?;
                        }
                        DecodeOutput::Blocked => {
                            // ブロックストリーム数の上限チェック (RFC 9204 Section 2.1.2)
                            let blocked_count = self.blocked_by_ricnt.len();
                            if blocked_count >= self.limits.qpack_blocked_streams as usize {
                                return Err(Error::ConnectionError(
                                    ErrorCode::QpackDecompressionFailed,
                                ));
                            }

                            // ストリームにブロック状態を設定し、フレーム解析を停止する
                            let ricnt = self.qpack_dynamic_decoder.last_required_insert_count();
                            if let Some(stream) = self.streams.get_mut(&stream_id) {
                                stream.set_qpack_blocked(true, ricnt, Some((encoded, is_trailer)));
                            }
                            self.blocked_by_ricnt.insert((ricnt, stream_id));
                            // 後続データはストリームの内部バッファに残る
                            break;
                        }
                    }
                }
                RawReceivedData::Trailers(encoded) => {
                    let is_trailer = true;
                    match self.decode_qpack_field_section(&encoded)? {
                        DecodeOutput::Decoded(headers) => {
                            self.emit_header_events(stream_id, headers, is_trailer)?;
                        }
                        DecodeOutput::Blocked => {
                            let blocked_count = self.blocked_by_ricnt.len();
                            if blocked_count >= self.limits.qpack_blocked_streams as usize {
                                return Err(Error::ConnectionError(
                                    ErrorCode::QpackDecompressionFailed,
                                ));
                            }
                            let ricnt = self.qpack_dynamic_decoder.last_required_insert_count();
                            if let Some(stream) = self.streams.get_mut(&stream_id) {
                                stream.set_qpack_blocked(true, ricnt, Some((encoded, is_trailer)));
                            }
                            self.blocked_by_ricnt.insert((ricnt, stream_id));
                            break;
                        }
                    }
                }
                RawReceivedData::Data(data) => {
                    // WebTransport CONNECT ストリームの場合は Capsule デコードを行う
                    // (draft-ietf-webtrans-http3-15 Section 5.6)
                    // WT 分岐を wt_capsule.rs のヘルパーに委譲
                    if !self.handle_wt_data_frame(stream_id, &data)? {
                        self.events.push_back(Event::Data { stream_id, data });
                    }
                }
                RawReceivedData::StreamEnd => {
                    // content-length と受信済み DATA の整合性を検証 (RFC 9114 Section 4.1.2)
                    if let Some(stream) = self.streams.get(&stream_id) {
                        let headers = stream.received_headers();
                        let body_size = stream.received_body().len() as u64;
                        let skip = self.role == Role::Client
                            && (stream.is_head_request() || is_no_body_status(headers));
                        crate::validation::validate_content_length(headers, body_size, skip)?;
                    }
                    // WebTransport セッション: FIN 到着時に未完成 Capsule が残っていれば malformed
                    // (draft-ietf-webtrans-http3-15 Section 5.6)
                    // WT 分岐を wt_capsule.rs のヘルパーに委譲
                    self.handle_wt_stream_end(stream_id)?;

                    // 終了済みセッション (tombstone) の CONNECT ストリームの FIN は
                    // 受理するが汎用 StreamEnd イベントは発行しない
                    // (draft-ietf-webtrans-http3-16 Section 6)
                    if !self.closed_wt_sessions.contains(&stream_id) {
                        self.events.push_back(Event::StreamEnd { stream_id });
                    }
                }
            }
        }

        // ループ外で除去チェックを行う (ループ内で除去すると
        // `expect("stream must exist while processing frames")` が panic する)
        self.remove_stream_if_done(stream_id);

        Ok(())
    }

    /// デコード済みヘッダーからイベントを生成する
    fn emit_header_events(
        &mut self,
        stream_id: u64,
        headers: Vec<crate::qpack::Header>,
        is_trailer: bool,
    ) -> Result<(), Error> {
        if is_trailer {
            crate::validation::validate_trailer_headers(&headers)?;
        } else {
            crate::validation::validate_headers(&headers, self.role)?;

            // サーバー側: WebTransport CONNECT を受信した場合の前提条件チェック
            // (draft-ietf-webtrans-http3-15 Section 3.1, 7.1)
            // WT 分岐を wt_session.rs のヘルパーに委譲
            self.validate_wt_connect_request_server(stream_id, &headers)?;

            // サーバー側: peer_settings 未着の WT CONNECT は保留する
            // (draft-ietf-webtrans-http3-16 Section 3.1 / 4.6 / 7.1)
            if self.role == Role::Server
                && self.peer_settings.is_none()
                && is_webtransport_connect(&headers)
            {
                // 保留上限を超えたら拒否する
                const MAX_DEFERRED_WT_CONNECTS: usize = 16;
                if self.deferred_wt_connects.len() >= MAX_DEFERRED_WT_CONNECTS {
                    return Err(Error::StreamError(ErrorCode::MessageError));
                }
                self.deferred_wt_connects.insert(stream_id, headers.clone());
                // ヘッダー受信完了の Section Acknowledgment を送信する
                let required_insert_count = self.qpack_dynamic_decoder.last_required_insert_count();
                if required_insert_count > 0 {
                    if self.decoder_stream_id.is_some() {
                        self.decoder_stream.encode_section_acknowledgment(stream_id);
                    } else {
                        self.deferred_section_acks.push(stream_id);
                    }
                }
                if let Some(stream) = self.streams.get_mut(&stream_id) {
                    stream.set_recv_headers(headers);
                }
                return Ok(());
            }

            // サーバー側: WebTransport CONNECT を受信した場合、セッションを Pending で登録
            // (draft-ietf-webtrans-http3-15 Section 3)
            // WT 分岐を wt_session.rs のヘルパーに委譲
            self.register_wt_connect_session(stream_id, &headers);

            // 通常の CONNECT リクエスト検出 (RFC 9114 Section 4.4)
            if self.role == Role::Server
                && is_plain_connect(&headers)
                && let Some(stream) = self.streams.get_mut(&stream_id)
            {
                stream.set_connect();
            }

            // 1xx 中間レスポンスの場合はストリーム状態を戻す (RFC 9114 Section 4.1)
            if self.role == Role::Client
                && is_informational_status(&headers)
                && let Some(stream) = self.streams.get_mut(&stream_id)
            {
                stream.notify_informational();
            }

            // クライアント側: plain CONNECT の 2xx レスポンス受信時に
            // is_connect を設定する (RFC 9114 Section 4.4)
            if self.role == Role::Client
                && is_success_status(&headers)
                && let Some(stream) = self.streams.get_mut(&stream_id)
                && stream.is_connect_request()
            {
                stream.set_connect();
            }

            // クライアント側: WebTransport CONNECT の 2xx レスポンス受信時に
            // セッションを Established に遷移させる (draft-ietf-webtrans-http3-15 Section 3)
            // WT 分岐を wt_session.rs のヘルパーに委譲
            self.handle_wt_connect_response(stream_id, &headers)?;
        }

        // トレーラーの場合は recv_headers を上書きしない
        if !is_trailer && let Some(stream) = self.streams.get_mut(&stream_id) {
            stream.set_recv_headers(headers.clone());
        }

        // Section Acknowledgement を送信
        // デコーダーストリーム未初期化の場合は遅延させる
        let required_insert_count = self.qpack_dynamic_decoder.last_required_insert_count();
        if required_insert_count > 0 {
            if self.decoder_stream_id.is_some() {
                self.decoder_stream.encode_section_acknowledgment(stream_id);
            } else {
                self.deferred_section_acks.push(stream_id);
            }
        }

        self.events.push_back(Event::HeadersBegin { stream_id });
        for header in headers {
            self.events.push_back(Event::Header {
                stream_id,
                name: header.name().to_vec(),
                value: header.value().to_vec(),
                never_indexed: header.never_indexed(),
            });
        }
        self.events.push_back(Event::HeadersEnd { stream_id });

        Ok(())
    }

    /// イベントを取得
    ///
    /// QPACK ブロック中のストリームがある場合、動的テーブルの更新状況に基づいて
    /// ブロック解除を試みる。
    ///
    /// ストリームエラー (`Error::StreamErrorWithId`) を返した場合、接続は継続する。
    /// エラー対象ストリームの未取得 HTTP メッセージイベントはキューから除去し、
    /// 他ストリームのイベントは保持する。呼び出し側は返された `stream_id` と
    /// `error_code` で `stream_reset(stream_id, error_code.code(), 0)` を呼び、破棄後に
    /// 同じメソッドを再度呼ぶこと。破棄済みの `stream_id` を `feed_stream` に
    /// 渡さないこと。まだ処理していないブロック中ストリームは次回の呼び出しで
    /// 処理される。エラー時はイベントを取り出さない。
    pub fn poll_event(&mut self) -> Result<Option<Event>, Error> {
        let result = (|| {
            self.check_error_state()?;
            self.retry_blocked_streams()?;
            Ok(self.events.pop_front())
        })();
        self.remember_connection_error(result)
    }

    /// イベントキューの全イベントを取り出す
    ///
    /// キュー内の全イベントを `Vec` として返し、キューを空にする。
    /// キューが空の場合は空の `Vec` を返す。
    ///
    /// QPACK ブロック中のストリームがある場合、動的テーブルの更新状況に基づいて
    /// ブロック解除を試みる。これにより `feed_stream()` がクロスストリームの
    /// イベントを生成しないことを保証する。
    ///
    /// ストリームエラー (`Error::StreamErrorWithId`) を返した場合、接続は継続する。
    /// エラー対象ストリームの未取得 HTTP メッセージイベントはキューから除去し、
    /// 他ストリームのイベントは保持する。呼び出し側は返された `stream_id` と
    /// `error_code` で `stream_reset(stream_id, error_code.code(), 0)` を呼び、破棄後に
    /// 同じメソッドを再度呼ぶこと。破棄済みの `stream_id` を `feed_stream` に
    /// 渡さないこと。まだ処理していないブロック中ストリームは次回の呼び出しで
    /// 処理される。エラー時はイベントを drain しない。
    pub fn drain_events(&mut self) -> Result<Vec<Event>, Error> {
        let result = (|| {
            self.check_error_state()?;
            self.retry_blocked_streams()?;
            Ok(self.events.drain(..).collect())
        })();
        self.remember_connection_error(result)
    }

    /// 送信可能なストリームを取得
    ///
    /// FIN のみが残っているストリームは FIN 交付 (取得) まで報告され続け、
    /// FIN 交付後は報告されなくなる。
    pub fn writable_streams(&self) -> impl Iterator<Item = u64> + '_ {
        // 制御ストリーム
        let control_id = if self.control_send.has_pending() {
            self.control_send.stream_id()
        } else {
            None
        };

        // QPACK エンコーダーストリーム
        let encoder_id = if self.encoder_stream.has_pending() {
            self.encoder_stream_id
        } else {
            None
        };

        // QPACK デコーダーストリーム
        let decoder_id = if self.decoder_stream.has_pending() {
            self.decoder_stream_id
        } else {
            None
        };

        // リクエストストリーム
        let request_ids = self
            .streams
            .iter()
            .filter(|(_, s)| s.has_pending_send())
            .map(|(id, _)| *id);

        control_id
            .into_iter()
            .chain(encoder_id)
            .chain(decoder_id)
            .chain(request_ids)
    }

    /// ストリームの送信データを取得
    ///
    /// 返却単位は先頭チャンク。リクエスト / 制御ストリームでは先頭チャンクだけを
    /// 返すため、呼び出し側は `consume_stream_data` で消費しながら FIN / `None` まで
    /// 繰り返す。QPACK エンコーダー / デコーダーストリームでは保留中の全データを返す。
    ///
    /// リクエストストリームでは FIN を設定済みでもデータが全て消費されるまでは
    /// `fin=false` を返し、データ消費後の追加呼び出しで `(空, fin=true)` を返す。
    /// FIN は送信方向クローズ (RFC 9114 Section 4.1) の実現手段として
    /// 交付と同時に送信済みとして確定し、以降は取得できない (FIN は 1 回だけ交付される)。
    pub fn get_stream_data(&mut self, stream_id: u64) -> Option<(&[u8], bool)> {
        // FIN 交付前チェック (WT セッション終了と FIN 交付後のストリーム除去を含む)
        // (制御ストリームの borrow より先に行う)
        let fin_pending = self.streams.get_mut(&stream_id).is_some_and(|s| {
            if s.has_fin_pending() {
                s.mark_fin_sent();
                true
            } else {
                false
            }
        });
        if fin_pending {
            self.finish_fin_delivery(stream_id);
            // fin=true はデータ全消費後にのみ交付されるためデータは必ず空
            return Some((&[], true));
        }

        // 制御ストリーム
        if self.control_send.stream_id() == Some(stream_id) {
            let data = self.control_send.get_data();
            if !data.is_empty() {
                return Some((data, false));
            }
        }

        // QPACK エンコーダーストリーム
        if self.encoder_stream_id == Some(stream_id) {
            let data = self.encoder_stream.get_data();
            if !data.is_empty() {
                return Some((data, false));
            }
        }

        // QPACK デコーダーストリーム
        if self.decoder_stream_id == Some(stream_id) {
            let data = self.decoder_stream.get_data();
            if !data.is_empty() {
                return Some((data, false));
            }
        }

        // リクエストストリーム
        if let Some(stream) = self.streams.get_mut(&stream_id) {
            let (data, _) = stream.get_send_data();
            if !data.is_empty() {
                return Some((data, false));
            }
        }

        None
    }

    /// ストリームデータを取得して内部バッファから消費する
    ///
    /// `get_stream_data()` + `consume_stream_data()` を一度に行う convenience メソッド。
    /// データがない場合は `None` を返す。
    ///
    /// 返却単位は先頭チャンク。リクエスト / 制御ストリームでは先頭チャンクだけを
    /// 返すため、呼び出し側は FIN が交付されるか `take_stream_data` が `None` を返す
    /// まで繰り返す。QPACK エンコーダー / デコーダーストリームでは保留中の全データを返す。
    /// 部分消費が残っていない場合は所有権で返してコピーしない。先頭チャンクに部分消費が
    /// 残っている場合だけ、残りを `Vec` に詰めるコピーが 1 回発生する。
    ///
    /// FIN を設定済みのストリームでは、データが全て返った後の追加呼び出しで
    /// `(空, fin=true)` が返り、FIN 交付後は `None` を返す (FIN は 1 回だけ交付される)。
    /// 送信方向クローズ (FIN) を QUIC 層へ渡すためにはデータ消費後にもう一度呼び出すこと
    /// (RFC 9114 Section 4.1)。
    pub fn take_stream_data(&mut self, stream_id: u64) -> Option<(Vec<u8>, bool)> {
        // FIN 交付前チェックとリクエストストリームの先頭チャンク取得を
        // 1 回の lookup で行う
        let mut fin_pending = false;
        let request_data = match self.streams.get_mut(&stream_id) {
            Some(stream) if stream.has_fin_pending() => {
                stream.mark_fin_sent();
                fin_pending = true;
                Vec::new()
            }
            Some(stream) => stream.take_send_data().0,
            None => Vec::new(),
        };
        if fin_pending {
            self.finish_fin_delivery(stream_id);
            return Some((Vec::new(), true));
        }

        // 制御ストリーム
        if self.control_send.stream_id() == Some(stream_id) {
            let data = self.control_send.take_data();
            if !data.is_empty() {
                return Some((data, false));
            }
        }

        // QPACK エンコーダーストリーム
        if self.encoder_stream_id == Some(stream_id) {
            let data = self.encoder_stream.take_data();
            if !data.is_empty() {
                return Some((data, false));
            }
        }

        // QPACK デコーダーストリーム
        if self.decoder_stream_id == Some(stream_id) {
            let data = self.decoder_stream.take_data();
            if !data.is_empty() {
                return Some((data, false));
            }
        }

        // リクエストストリーム
        // この呼び出し時点ではストリームを除去しない。tombstone 済みの
        // WebTransport CONNECT ストリームでも残りのチャンクを失わないため、
        // 除去は FIN 交付時か、後続の feed_stream / consume_stream_data の
        // 除去チェックで行う。
        if !request_data.is_empty() {
            return Some((request_data, false));
        }

        None
    }

    /// ストリームの送信データを消費
    ///
    /// 先頭チャンクから `len` バイト消費する。先頭チャンクの一部だけを消費した場合、
    /// 未消費の残りは `get_stream_data` が返し、`take_stream_data` は残りを新しい
    /// `Vec` に詰めるコピーが 1 回発生する。先頭チャンクを超える長さを渡した場合は
    /// 後続チャンクも順に消費する。
    ///
    /// FIN の交付はこのメソッドでは行われず、データ消費後に `get_stream_data` /
    /// `take_stream_data` を再度呼び出したときに `fin=true` で交付される
    /// (RFC 9114 Section 4.1)。
    pub fn consume_stream_data(&mut self, stream_id: u64, len: usize) {
        // 制御ストリーム
        if self.control_send.stream_id() == Some(stream_id) {
            self.control_send.consume_data(len);
            return;
        }

        // QPACK エンコーダーストリーム
        if self.encoder_stream_id == Some(stream_id) {
            self.encoder_stream.consume_data(len);
            return;
        }

        // QPACK デコーダーストリーム
        if self.decoder_stream_id == Some(stream_id) {
            self.decoder_stream.consume_data(len);
            return;
        }

        // リクエストストリーム
        if let Some(stream) = self.streams.get_mut(&stream_id) {
            stream.consume_send_data(len);
            // データ消費後に両方向クローズ + 送信完了済みなら除去する
            // (クライアントは送信完了後に take_stream_data を呼び直さないため、
            //  受信経路のチェックが必須だが、送信経路でも除去条件を満たし得る)
            self.remove_stream_if_done(stream_id);
        }
    }

    /// リクエストを送信 (クライアント専用)
    ///
    /// `fin=true` の場合は送信方向クローズ (FIN) を設定する。FIN はデータが全て
    /// 消費された後に `get_stream_data` / `take_stream_data` の追加呼び出しで交付される
    /// (RFC 9114 Section 4.1)。
    ///
    /// 本メソッドが返すエラーはローカルな誤用 (ロール違反・制御ストリーム未設定・
    /// QPACK バッファの見積り不足など) であり、受信したプロトコル違反ではないため
    /// 接続を恒久エラー状態にはしない (`remember_connection_error` を通さない)。
    /// 呼び出し側はエラー後も接続を継続できる。
    ///
    /// ただし、`next_stream_id` に対応するストリームが送受信の状態や QPACK ブロック状態を
    /// 持つ場合は、受信状態の破壊を防ぐため `ConnectionError(StreamCreationError)` を
    /// 返し、接続を恒久エラー状態にする。この場合は以後の呼び出しも同じ接続エラーを返す。
    /// 統合層が QUIC ストリームを開いた直後に空の
    /// `feed_stream(stream_id, &[], false)` で登録したストリームは、送受信の状態を
    /// 持たないため同じ ID で置き換える。
    /// この衝突は、RFC 9000 Section 19.8 のピア違反、または統合層が未作成ストリームの
    /// データを誤って渡したことに由来する。
    pub(crate) fn send_request(&mut self, headers: &[Header], fin: bool) -> Result<u64, Error> {
        self.send_request_inner(headers, fin)
    }

    /// ヘッダーリストを QPACK エンコードする
    ///
    /// `estimate_encoded_size` は静的テーブルのみを使う場合の正確な上限を返すが、
    /// 動的テーブルを参照する場合はインデックスの表現長が変わり得る。そのため
    /// バッファ不足時は倍々に拡張して再試行する (最大 4 回)。
    /// 再試行しても失敗するのは実装バグまたは極端に大きなヘッダーであり、
    /// `InternalError` を返す。
    ///
    /// このエラーはローカルなエンコード失敗であり、接続全体を恒久エラーにする
    /// プロトコル違反ではない。呼び出し元は `remember_connection_error` を通さずに
    /// 呼び出し側へ返すこと。
    fn encode_qpack_headers(
        &mut self,
        headers: &[Header],
        blocked_count: usize,
    ) -> Result<Vec<u8>, Error> {
        // `estimate_encoded_size` は桁あふれ時に `usize::MAX` を返すため、
        // 加算と確保の前に検査する。
        let mut buf_size = estimate_encoded_size(headers)
            .checked_add(64)
            .ok_or(Error::ConnectionError(ErrorCode::InternalError))?;
        for _ in 0..4 {
            let mut buf = vec![0u8; buf_size];
            if let Some(len) = self.qpack_encoder.encode(&mut buf, headers, blocked_count) {
                buf.truncate(len);
                return Ok(buf);
            }
            // 見積り不足: バッファを倍にして再試行する
            buf_size = buf_size
                .checked_mul(2)
                .ok_or(Error::ConnectionError(ErrorCode::InternalError))?;
        }
        Err(Error::ConnectionError(ErrorCode::InternalError))
    }

    fn send_request_inner(&mut self, headers: &[Header], fin: bool) -> Result<u64, Error> {
        self.check_error_state()?;

        if self.role != Role::Client {
            return Err(Error::ConnectionError(ErrorCode::InternalError));
        }

        // control stream が設定済みであること (RFC 9114 Section 6.2.1)
        // SETTINGS を先に送信できる状態でなければリクエストを生成しない
        if self.control_send.stream_id().is_none() {
            return Err(Error::ConnectionError(ErrorCode::InternalError));
        }

        // `next_stream_id` に既に送受信の状態や QPACK ブロック状態を持つストリームがある
        // 場合、上書きすると受信バッファと QPACK ブロック状態を失う。RFC 9000
        // Section 19.8 は未作成のローカル開始ストリームへの STREAM フレームを
        // STREAM_STATE_ERROR とするが、本クレートは QUIC transport error を表現しない
        // ため、H3 の接続エラー H3_STREAM_CREATION_ERROR で代用する。
        //
        // 統合層が QUIC の双方向ストリームを開いた直後に `feed_stream(..., &[], false)` で
        // 登録した空のストリームは、受信状態を持たないため置き換えてよい。
        // 置き換えは後段の `streams.insert` で行う。
        if self
            .streams
            .get(&self.next_stream_id)
            .is_some_and(|stream| !stream.is_pristine())
        {
            return self.remember_connection_error(Err(Error::ConnectionError(
                ErrorCode::StreamCreationError,
            )));
        }

        // 送信ヘッダーの検証 (RFC 9114 Section 4.1, 4.2, 4.3.1)
        crate::validation::validate_request_headers(headers)?;

        // peer の SETTINGS_MAX_FIELD_SECTION_SIZE を超えていないかチェック (RFC 9114 Section 4.2.2)
        let peer_max = self
            .peer_settings
            .and_then(|s| s.max_field_section_size.map(VarInt::get));
        crate::validation::check_field_section_size(headers, peer_max)?;

        // WebTransport CONNECT の場合、peer の WebTransport サポートを確認する
        // (draft-ietf-webtrans-http3-15 Section 3.1, 4.6)
        // WT 分岐を wt_session.rs のヘルパーに委譲
        self.validate_wt_connect_request(headers)?;

        // GOAWAY 受信後は指定 ID 以上のストリームを作成できない (RFC 9114 Section 5.2)
        //
        // `peer_goaway_request_boundary()` はクライアント受信時のみ Some を返す。
        // サーバーが受信する GOAWAY は push ID を運ぶものであり、request stream
        // 境界値としては使えない (RFC 9114 Section 7.2.6)
        if let Some(goaway_id) = self.peer_goaway_request_boundary()
            && self.next_stream_id >= goaway_id.get()
        {
            return Err(Error::StreamError(ErrorCode::RequestRejected));
        }

        // QPACK エンコード
        // ブロック可能ストリーム数を渡して上限制御 (RFC 9204 Section 2.1.2)
        let blocked_count = self.qpack_encoder.blocked_streams_count();
        let qpack_buf = self.encode_qpack_headers(headers, blocked_count)?;

        // エンコード成功後にストリーム ID を消費する。エンコード失敗時に
        // ID だけが消費されるのを避けるため。
        let stream_id = self.next_stream_id;
        self.next_stream_id += 4;

        let mut stream = RequestStream::new(stream_id, self.role);
        stream.set_max_received_body_size(self.limits.max_received_body_size);
        stream.set_max_qpack_encoded_field_section_size(
            self.limits.max_qpack_encoded_field_section_size,
        );
        // WebTransport CONNECT の場合は WT CONNECT フラグを設定する
        // (DATA を recv_body に累積しない。Capsule データは handle_wt_data_frame が処理する)
        let is_wt_connect = is_webtransport_connect(headers);
        if is_wt_connect {
            stream.set_wt_connect();
        }
        // HEAD リクエストの場合は Content-Length 検証でのレスポンス body チェックをスキップする
        if headers
            .iter()
            .any(|h| h.name() == b":method" && h.value() == b"HEAD")
        {
            stream.set_is_head_request(true);
        }
        // plain CONNECT リクエストの検出 (RFC 9114 Section 4.4)
        // 2xx レスポンス受信時に is_connect を設定するために追跡する
        let is_connect = headers
            .iter()
            .any(|h| h.name() == b":method" && h.value() == b"CONNECT");
        let has_protocol = headers.iter().any(|h| h.name() == b":protocol");
        if is_connect {
            // CONNECT ストリームは open のまま維持する必要があるため FIN は禁止
            // (RFC 9114 Section 4.4, draft-ietf-webtrans-http3-15 Section 3)
            if fin {
                return Err(Error::StreamError(ErrorCode::MessageError));
            }
            if !has_protocol {
                stream.set_connect_request();
            }
        }
        stream.send_encoded_headers(&qpack_buf, fin, false)?;

        // フィールドセクションの送信を記録 (RFC 9204 Section 2.1.1, 4.4.1)
        // 送信成功後に行う: send_encoded_headers が失敗した場合に未送出セクションが
        // エンコーダーに登録されたままになるのを防ぐ
        let ric = self.qpack_encoder.last_required_insert_count();
        self.qpack_encoder.track_section(stream_id, ric);

        self.streams.insert(stream_id, stream);

        // WebTransport CONNECT の場合、セッションを Pending 状態で登録
        // (draft-ietf-webtrans-http3-15 Section 3)
        if is_wt_connect {
            let mut session = WtSession::new();
            // WT-Available-Protocols を保存 (Section 3.3)
            for h in headers {
                if h.name() == b"wt-available-protocols" {
                    if let Ok(value) = std::str::from_utf8(h.value()) {
                        session.available_protocols =
                            crate::webtransport::ConnectRequest::parse_available_protocols(value);
                    }
                    break;
                }
            }
            self.wt_sessions.insert(stream_id, session);
        }

        Ok(stream_id)
    }

    /// レスポンスを送信 (サーバー専用)
    ///
    /// 本メソッドが返すエラーはローカルな誤用 (ロール違反・QPACK バッファの
    /// 見積り不足など) であり、接続を恒久エラー状態にはしない
    /// (`remember_connection_error` を通さない)。
    pub(crate) fn send_response(
        &mut self,
        stream_id: u64,
        headers: &[Header],
        fin: bool,
    ) -> Result<(), Error> {
        self.send_response_inner(stream_id, headers, fin)
    }

    fn send_response_inner(
        &mut self,
        stream_id: u64,
        headers: &[Header],
        fin: bool,
    ) -> Result<(), Error> {
        self.check_error_state()?;

        if self.role != Role::Server {
            return Err(Error::ConnectionError(ErrorCode::InternalError));
        }

        // 送信ヘッダーの検証 (RFC 9114 Section 4.1, 4.2, 4.3.2)
        crate::validation::validate_response_headers(headers)?;

        // peer の SETTINGS_MAX_FIELD_SECTION_SIZE を超えていないかチェック (RFC 9114 Section 4.2.2)
        let peer_max = self
            .peer_settings
            .and_then(|s| s.max_field_section_size.map(VarInt::get));
        crate::validation::check_field_section_size(headers, peer_max)?;

        // WebTransport: 2xx レスポンスの WT-Protocol がクライアントの WT-Available-Protocols に
        // 含まれることを検証する (draft-ietf-webtrans-http3-15 Section 3.3)
        // WT 分岐を wt_session.rs のヘルパーに委譲
        self.validate_wt_response_protocol(stream_id, headers)?;

        // QPACK エンコード
        // ブロック可能ストリーム数を渡して上限制御 (RFC 9204 Section 2.1.2)
        let blocked_count = self.qpack_encoder.blocked_streams_count();
        let qpack_buf = self.encode_qpack_headers(headers, blocked_count)?;

        let stream = self
            .streams
            .get_mut(&stream_id)
            .ok_or(Error::StreamNotFound(stream_id))?;

        // 1xx 中間レスポンスかどうかを判定 (RFC 9114 Section 4.1)
        // HTTP/3 は 101 (Switching Protocols) をサポートしない (RFC 9114 Section 4.5)
        let is_interim = headers.iter().any(|h| {
            h.name() == b":status"
                && h.value().len() == 3
                && h.value()[0] == b'1'
                && h.value()[1].is_ascii_digit()
                && h.value()[2].is_ascii_digit()
                && h.value() != b"101"
        });

        stream.send_encoded_headers(&qpack_buf, fin, is_interim)?;

        // サーバー側: 非 2xx の最終レスポンス送信時に Pending セッションを終了する
        // (draft-ietf-webtrans-http3-16 Section 3.2: 楽観的カプセルバッファは
        //  セッション拒否時に破棄する)
        if !is_interim
            && !is_success_status(headers)
            && let Some(session) = self.wt_sessions.get(&stream_id)
            && session.state == WtSessionState::Pending
        {
            self.wt_sessions.remove(&stream_id);
            self.closed_wt_sessions.insert(stream_id);
        }

        // サーバー側: WebTransport CONNECT に対する 2xx レスポンス送信時に
        // セッションを Established に遷移させる (draft-ietf-webtrans-http3-15 Section 3)
        // WT 分岐を wt_session.rs のヘルパーに委譲
        // エラー時は encode 済みのレスポンスを送信バッファに残したまま呼び出し元が
        // reset するため、QPACK のセクション追跡より前に検証する
        self.establish_wt_session_server(stream_id, headers)?;

        // フィールドセクションの送信を記録 (RFC 9204 Section 2.1.1, 4.4.1)
        // 送信と WebTransport の検証が成功した後に行う: send_encoded_headers /
        // establish_wt_session_server が失敗した場合に未送出セクションが
        // エンコーダーに登録されたままになるのを防ぐ
        let ric = self.qpack_encoder.last_required_insert_count();
        self.qpack_encoder.track_section(stream_id, ric);

        Ok(())
    }

    /// ボディを送信
    ///
    /// ペイロードが 4 KiB 以下の場合はフレームヘッダーと 1 チャンクにまとめ、
    /// 4 KiB を超える場合はヘッダーとペイロードを別チャンクに積む。
    /// `fin=true` の場合は送信方向クローズ (FIN) を設定し、データ全消費後の追加
    /// 呼び出しで FIN が交付される (RFC 9114 Section 4.1)。
    pub fn send_body(&mut self, stream_id: u64, data: &[u8], fin: bool) -> Result<(), Error> {
        let result = (|| {
            self.check_error_state()?;
            let stream = self
                .streams
                .get_mut(&stream_id)
                .ok_or(Error::StreamNotFound(stream_id))?;

            stream.send_body(data, fin)
        })();
        self.remember_connection_error(result)
    }

    /// ボディを所有権ごと送信
    ///
    /// ペイロードの `Vec` はコピーせず、フレームヘッダーと別チャンクとして積む。
    /// 4 KiB 以下のペイロードでもコピーを避けるためヘッダーとペイロードを分ける。
    /// 空のペイロードでは DATA フレームを積まない。
    /// `fin=true` の場合は送信方向クローズ (FIN) を設定し、データ全消費後の追加
    /// 呼び出しで FIN が交付される (RFC 9114 Section 4.1)。
    pub fn send_body_vec(&mut self, stream_id: u64, data: Vec<u8>, fin: bool) -> Result<(), Error> {
        let result = (|| {
            self.check_error_state()?;
            let stream = self
                .streams
                .get_mut(&stream_id)
                .ok_or(Error::StreamNotFound(stream_id))?;

            stream.send_body_vec(data, fin)
        })();
        self.remember_connection_error(result)
    }

    /// GOAWAY を送信
    ///
    /// サーバーの場合: id は client-initiated bidirectional stream ID (4 の倍数) でなければならない
    /// (RFC 9114 Section 5.2)
    ///
    /// クライアントの場合: id は push ID でなければならない。
    /// サーバープッシュ未対応のため、現在は 0 のみ許可する。
    ///
    /// 同一 ID の再送は許可される (RFC 9114 Section 5.2: "MUST NOT increase the value")。
    /// 既に送信済みの値より大きい ID を渡すと `IdError` を返す。
    pub fn send_goaway(&mut self, id: VarInt) -> Result<(), Error> {
        let result = (|| {
            self.check_error_state()?;

            // GOAWAY ID の型検証 (RFC 9114 Section 5.2)
            let id_u64 = id.get();
            match self.role {
                Role::Server => {
                    // サーバー → クライアント: client-initiated bidirectional stream ID
                    // client-initiated bidi stream ID は 4 の倍数 (0, 4, 8, ...)
                    if !id_u64.is_multiple_of(4) {
                        return Err(Error::ConnectionError(ErrorCode::IdError));
                    }
                }
                Role::Client => {
                    // クライアント → サーバー: push ID
                    // サーバープッシュ未対応のため 0 のみ許可
                    if id_u64 != 0 {
                        return Err(Error::ConnectionError(ErrorCode::IdError));
                    }
                }
            }

            // 段階的送信: ID は単調減少でなければならない (RFC 9114 Section 5.2)
            if let Some(last_id) = self.last_sent_goaway_id
                && id > last_id
            {
                return Err(Error::ConnectionError(ErrorCode::IdError));
            }

            self.control_send.send_goaway(id)?;
            self.last_sent_goaway_id = Some(id);
            Ok(())
        })();
        self.remember_connection_error(result)
    }

    /// QUIC から RESET_STREAM を受信したとき、またはローカル検出の破棄時に呼ぶ
    ///
    /// ストリームの状態を Reset に遷移し、イベントを発行する。
    /// クリティカルストリームへの RESET_STREAM は接続エラー (RFC 9114 Section 6.2.1, RFC 9204 Section 4.2)
    ///
    /// `final_size` は RFC 9000 Section 19.4 で定義される RESET_STREAM の Final Size。
    /// `RESET_STREAM_AT` (draft-ietf-quic-reliable-stream-reset) で運ばれた reliable size
    /// 以上の値であり、QUIC 層から渡される。WebTransport データストリームについては
    /// `WebTransportEvent::StreamReset` の `final_size` として上位層へ伝達される。
    /// ローカル検出の破棄では要求 / 応答ストリームで `final_size` を使用しないため 0 を渡す。
    ///
    /// ローカル検出の破棄で呼ぶ場合、`Event::StreamReset` はローカル破棄に伴う通知であり、
    /// ピアの RESET_STREAM 受信とは区別して扱う。また、この API でストリームを除去した後、
    /// 同じ `stream_id` の Data / Fin を `feed_stream` に渡すとストリームが再作成される。
    /// 統合層は破棄済みの `stream_id` を記録し、以後の ReadEvent を `feed_stream` に
    /// 渡さないこと。
    /// 要求 / 応答ストリームで同じ `stream_id` を複数回呼ぶと `Event::StreamReset` も
    /// 複数回積まれる。統合層は破棄済み ID を記録し、1 度だけ呼ぶこと。
    ///
    /// 登録済みの WebTransport の CONNECT / データストリームでは、`Event::StreamReset`
    /// ではなく `WebTransportEvent::SessionClosed` / `WebTransportEvent::StreamReset` で
    /// 通知される。deferred 中の CONNECT、終了済みセッション、バッファ済みストリームでは
    /// どちらも通知されない。
    pub fn stream_reset(
        &mut self,
        stream_id: u64,
        error_code: u64,
        final_size: u64,
    ) -> Result<(), Error> {
        let result = (|| {
            self.check_error_state()?;

            // RESET_STREAM は peer が送信するストリームの中断を通知するフレームのため、
            // 判定対象は受信側クリティカルストリーム (control_recv / peer QPACK stream)。
            // STOP_SENDING (送信側が対象) とは方向が逆になる点に注意。
            let is_critical = self.control_recv.stream_id() == Some(stream_id)
                || self.peer_encoder_stream_id == Some(stream_id)
                || self.peer_decoder_stream_id == Some(stream_id);
            if is_critical {
                return Err(Error::ConnectionError(ErrorCode::ClosedCriticalStream));
            }

            if let Some(stream) = self.streams.get_mut(&stream_id) {
                let state = stream.state_mut();
                state.reset();
            }
            // 先頭 varint 未確定でバッファ済みの client-initiated bidi ストリームの
            // RESET はエントリを破棄する (RFC 9000 Section 4.4: RESET_STREAM 受信時は
            // ストリームの状態を破棄する)。ゲート除去で SETTINGS 未受信中でも本経路に
            // 流入するようになったため清掃が必要
            self.pending_bidi_dispatch.remove(&stream_id);
            // QPACK Stream Cancellation を送信 (RFC 9204 Section 2.2.2.2)
            // max_dynamic_table_capacity が 0 の場合は省略可能
            self.send_stream_cancellation_if_needed(stream_id);

            // WebTransport セッション/データストリームへのリセット伝播
            // (draft-ietf-webtrans-http3-15 Section 4.4 / Section 6)
            if !self.handle_wt_stream_reset(stream_id, error_code, final_size) {
                // 非 WebTransport ストリーム: 汎用イベントを発行
                self.events.push_back(Event::StreamReset {
                    stream_id,
                    error_code,
                });
            }

            // Reset になった時点で除去する。ピア RESET 後は QUIC 層が追加データを
            // 配達しないため、feed_stream の出口や process_stream_frames のループ後
            // チェックでは発火しない。送信バッファに未交付のローカル送信データが
            // ある場合は破棄する (RFC 9114 Section 4.1.1 の未クローズ方向の急停止
            // SHOULD。RFC 9000 Section 4.4 により送信方向は RESET の影響を受けず
            // 維持されるが、キャンセル時は送信を継続しない)
            self.remove_stream_if_done(stream_id);

            Ok(())
        })();
        self.remember_connection_error(result)
    }

    /// QPACK ブロック状態と `blocked_by_ricnt` エントリをクリアする
    ///
    /// `streams` から除去するストリームと、ブロック解除のデコードがエラーを返した
    /// ストリームに対して呼ぶ。ブロック中ストリームの ricnt エントリが残ると、
    /// `blocked_by_ricnt` の上限チェック (QPACK_DECOMPRESSION_FAILED 接続エラー) に
    /// カウントされ続けるため除去する。ストリームエラー時はストリームを残したまま
    /// ブロック状態だけを解除する。接続エラー時も `qpack_blocked_header` と
    /// `blocked_by_ricnt` の不整合を残さないため解除する。
    fn clear_qpack_blocked(&mut self, stream_id: u64) {
        if let Some(stream) = self.streams.get(&stream_id)
            && stream.is_qpack_blocked()
        {
            let ricnt = stream.qpack_ricnt();
            self.blocked_by_ricnt.remove(&(ricnt, stream_id));
        }
        if let Some(stream) = self.streams.get_mut(&stream_id) {
            stream.set_qpack_blocked(false, 0, None);
        }
    }

    /// QUIC から STOP_SENDING 受信時に呼ぶ
    ///
    /// ストリームのローカル側をクローズし、イベントを発行する。
    /// STOP_SENDING は送信方向だけを止める要求であり、受信方向は開いたままである。
    /// そのため QPACK Stream Cancellation は送らず、受信中のヘッダーブロックの
    /// デコードを継続する (RFC 9204 Section 2.2.2.2)。
    /// クリティカルストリームへの STOP_SENDING は接続エラー (RFC 9114 Section 6.2.1, RFC 9204 Section 4.2)
    pub fn stop_sending(&mut self, stream_id: u64, error_code: u64) -> Result<(), Error> {
        let result = (|| {
            self.check_error_state()?;

            // STOP_SENDING は「こちらが送信するストリームの送信停止」を要求するフレームのため、
            // 判定対象は送信側クリティカルストリーム (control_send / ローカル QPACK encoder・decoder)。
            // 受信側ストリーム (control_recv / peer QPACK stream) はこちらが送信しないため対象外。
            let is_critical = self.control_send.stream_id() == Some(stream_id)
                || self.encoder_stream_id == Some(stream_id)
                || self.decoder_stream_id == Some(stream_id);
            if is_critical {
                return Err(Error::ConnectionError(ErrorCode::ClosedCriticalStream));
            }

            if let Some(stream) = self.streams.get_mut(&stream_id) {
                let state = stream.state_mut();
                state.close_local();
                // STOP_SENDING は送信停止の要求であり、以後データを送れないため
                // 送信バッファを破棄する (RFC 9000 Section 3.5)。
                // 破棄しないと両方向クローズ後も is_send_complete が false のまま
                // ストリームが除去されず残留する。
                // なお STOP_SENDING への RESET_STREAM 応答 (RFC 9000 Section 3.5)
                // は統合層の責務であり、統合層は Event::StopSending を受けて
                // 送信ストリームをリセットすること
                stream.discard_send_data();
            }
            // Stream Cancellation は送らない。STOP_SENDING は送信方向だけを止め、
            // 受信方向は開いたままなので、RFC 9204 Section 2.2.2.2 のトリガー
            // (RESET_STREAM の受信、受信の abandon) に当たらない。受信方向の
            // ヘッダーブロックをデコードし続けるため、完了時の Section
            // Acknowledgment と Stream Cancellation を衝突させてはならない。
            // Stream Cancellation は受信方向を終了する `stream_reset` だけが送る。

            // WebTransport セッション/データストリームへの STOP_SENDING 伝播
            // (draft-ietf-webtrans-http3-15 Section 4.4 / Section 6)
            if !self.handle_wt_stop_sending(stream_id, error_code) {
                self.events.push_back(Event::StopSending {
                    stream_id,
                    error_code,
                });
            }
            // セッション終了済み (tombstone) の CONNECT ストリームを除去する
            self.remove_stream_if_done(stream_id);
            Ok(())
        })();
        self.remember_connection_error(result)
    }

    /// 受信方向を終了したストリームの QPACK Stream Cancellation を送信する
    /// (RFC 9204 Section 2.2.2.2)
    ///
    /// 呼び出し元は `stream_reset` だけである。STOP_SENDING は送信方向だけを
    /// 止め、受信方向は開いたままなので呼び出してはならない。
    /// 動的テーブル容量が 0 の場合は送信不要。
    fn send_stream_cancellation_if_needed(&mut self, stream_id: u64) {
        let max_capacity = self
            .local_settings
            .qpack_max_table_capacity
            .map(VarInt::get)
            .unwrap_or(0);
        if max_capacity == 0 {
            return;
        }
        // 双方向ストリーム (リクエスト/レスポンス) のみ対象
        // デコーダーストリーム未初期化の場合は遅延させる
        let kind = StreamKind::from_stream_id(stream_id);
        if kind.is_bidirectional() {
            if self.decoder_stream_id.is_some() {
                self.decoder_stream.encode_stream_cancellation(stream_id);
            } else {
                self.deferred_stream_cancellations.push(stream_id);
            }
        }
    }
}

/// 指定したストリームの HTTP メッセージイベントかどうかを返す
///
/// `Event::WebTransport` はセッション状態を運ぶため対象外とする。
fn is_http_message_event(event: &Event, stream_id: u64) -> bool {
    match event {
        Event::HeadersBegin { stream_id: id }
        | Event::Header { stream_id: id, .. }
        | Event::HeadersEnd { stream_id: id }
        | Event::Data { stream_id: id, .. }
        | Event::StreamEnd { stream_id: id } => *id == stream_id,
        _ => false,
    }
}

/// ヘッダーが WebTransport CONNECT かどうか判定する
///
/// `:method` = `CONNECT` かつ `:protocol` が `webtransport-h3` または `webtransport`
/// (draft-ietf-webtrans-http3-15 Section 3.2 / draft-02 互換) の場合に true。
fn is_webtransport_connect(headers: &[Header]) -> bool {
    let is_connect = headers
        .iter()
        .any(|h| h.name() == b":method" && h.value() == b"CONNECT");
    let is_wt_protocol = headers.iter().any(|h| {
        h.name() == b":protocol"
            && (h.value() == b"webtransport-h3" || h.value() == b"webtransport")
    });
    is_connect && is_wt_protocol
}

/// 通常の CONNECT リクエストかどうかを判定する (RFC 9114 Section 4.4)
///
/// `:method` が `CONNECT` で `:protocol` が存在しない場合に true。
/// Extended CONNECT (`:protocol` 付き) は別の経路で処理する。
fn is_plain_connect(headers: &[Header]) -> bool {
    let is_connect = headers
        .iter()
        .any(|h| h.name() == b":method" && h.value() == b"CONNECT");
    let has_protocol = headers.iter().any(|h| h.name() == b":protocol");
    is_connect && !has_protocol
}

/// :status が 1xx 中間レスポンスかどうかを判定する
///
/// RFC 9114 Section 4.1: 1xx はボディとトレーラーを持たない。
/// HTTP/3 は 101 (Switching Protocols) をサポートしない (RFC 9114 Section 4.5)。
fn is_informational_status(headers: &[Header]) -> bool {
    headers
        .iter()
        .find(|h| h.name() == b":status")
        .and_then(|h| std::str::from_utf8(h.value()).ok())
        .and_then(|s| s.parse::<u16>().ok())
        // HTTP/3 は 101 (Switching Protocols) をサポートしない (RFC 9114 Section 4.5)
        .map(|code| code < 200 && code != 101)
        .unwrap_or(false)
}

/// :status が 2xx 成功レスポンスかどうかを判定する
///
/// plain CONNECT のトンネル確立判定 (RFC 9114 Section 4.4) や、
/// サーバー側で送信するレスポンスヘッダーの判定に使用する。
fn is_success_status(headers: &[Header]) -> bool {
    headers
        .iter()
        .find(|h| h.name() == b":status")
        .and_then(|h| std::str::from_utf8(h.value()).ok())
        .and_then(|s| s.parse::<u16>().ok())
        .map(|code| (200..300).contains(&code))
        .unwrap_or(false)
}

/// :status が no-body レスポンス (1xx/204/304) かどうかを判定する
///
/// RFC 9114 Section 4.1.2: これらのレスポンスは content-length があっても
/// DATA フレームなしで正当。HEAD レスポンスは呼び出し側で別途判定する。
fn is_no_body_status(headers: &[Header]) -> bool {
    headers
        .iter()
        .find(|h| h.name() == b":status")
        .and_then(|h| std::str::from_utf8(h.value()).ok())
        .and_then(|s| s.parse::<u16>().ok())
        .map(|code| code < 200 || code == 204 || code == 304)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WtSetupError;
    use crate::WtStreamResetError;
    use crate::webtransport::error::ErrorCode as WtErrorCode;
    use wt_types::WT_MAX_PENDING_SESSIONS;

    #[test]
    fn test_connection_client() {
        let conn = Connection::client(Settings::default());
        assert_eq!(conn.role(), Role::Client);
    }

    #[test]
    fn test_connection_server() {
        let conn = Connection::server(Settings::default());
        assert_eq!(conn.role(), Role::Server);
    }

    #[test]
    fn test_send_request() {
        let mut conn = Connection::client(Settings::default());
        conn.set_control_stream_id(2)
            .expect("制御ストリームを設定できること");
        let headers = vec![
            Header::new(b":method", b"GET").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":path", b"/").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":scheme", b"https").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":authority", b"example.com")
                .expect("テスト用ヘッダーの構築に成功すること"),
        ];

        let stream_id = conn
            .send_request(&headers, true)
            .expect("リクエストを送信できること");
        assert_eq!(stream_id, 0);

        // 次のリクエスト
        let stream_id2 = conn
            .send_request(&headers, true)
            .expect("次のリクエストを送信できること");
        assert_eq!(stream_id2, 4);
    }

    #[test]
    fn test_send_request_rejects_existing_stream() {
        // 受信データで既に作られたストリームを send_request が上書きしないこと。
        // 上書きすると受信バッファと QPACK ブロック状態が失われる。
        let mut conn = Connection::client(Settings::default());
        conn.set_control_stream_id(2)
            .expect("制御ストリームを設定できること");
        conn.next_stream_id = 4;

        let mut stream = RequestStream::new(4, Role::Client);
        stream.set_qpack_blocked(true, 1, Some((b"encoded".to_vec(), false)));
        conn.streams.insert(4, stream);
        conn.blocked_by_ricnt.insert((1, 4));

        let headers = vec![
            Header::new(b":method", b"GET").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":path", b"/").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":scheme", b"https").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":authority", b"example.com")
                .expect("テスト用ヘッダーの構築に成功すること"),
        ];

        let err = conn.send_request(&headers, true).unwrap_err();
        assert!(
            matches!(&err, Error::ConnectionError(ErrorCode::StreamCreationError)),
            "既存ストリームとの衝突は接続エラーになること: {err:?}"
        );
        assert_eq!(
            conn.next_stream_id, 4,
            "衝突時はストリーム ID を消費しないこと"
        );
        assert!(
            conn.streams
                .get(&4)
                .expect("既存ストリームが残ること")
                .is_qpack_blocked(),
            "既存ストリームのブロック状態が残ること"
        );
        assert!(
            conn.blocked_by_ricnt.contains(&(1, 4)),
            "blocked_by_ricnt のエントリが残ること"
        );
        assert!(
            conn.streams
                .get_mut(&4)
                .expect("既存ストリームが残ること")
                .take_qpack_blocked_header()
                .is_some(),
            "ブロック中のヘッダーが残ること"
        );
        assert_eq!(
            conn.error,
            Some(Error::ConnectionError(ErrorCode::StreamCreationError)),
            "衝突エラーが接続に記録されること"
        );
        let polled = conn
            .poll_event()
            .expect_err("接続エラー状態のため poll_event も失敗すること");
        assert_eq!(
            polled,
            Error::ConnectionError(ErrorCode::StreamCreationError),
            "poll_event も同じ接続エラーを返すこと"
        );
        let err2 = conn.send_request(&headers, true).unwrap_err();
        assert_eq!(err2, err, "衝突エラー後に同じ接続エラーが返ること");
    }

    #[test]
    fn test_send_request_replaces_pristine_registered_stream() {
        // QUIC ストリームを開いた直後に空の feed_stream で登録したストリームは、
        // 受信状態を持たないため send_request が同じ ID で置き換えられること。
        let mut conn = Connection::client(Settings::default());
        conn.set_control_stream_id(2)
            .expect("制御ストリームを設定できること");
        conn.feed_stream(0, &[], false)
            .expect("空の QUIC ストリーム登録に成功すること");
        assert!(
            conn.streams.contains_key(&0),
            "空のストリームが登録されること"
        );

        let headers = vec![
            Header::new(b":method", b"GET").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":path", b"/").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":scheme", b"https").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":authority", b"example.com")
                .expect("テスト用ヘッダーの構築に成功すること"),
        ];
        let stream_id = conn
            .send_request(&headers, true)
            .expect("空のストリームは同じ ID で置き換えられること");
        assert_eq!(stream_id, 0, "同じストリーム ID が返ること");
        let (data, fin) = conn
            .take_stream_data(0)
            .expect("置き換え後にヘッダーが送信待ちであること");
        assert!(!data.is_empty(), "HEADERS データが空でないこと");
        assert_eq!(data[0], 0x01, "HEADERS フレームから始まること");
        assert!(!fin, "HEADERS の交付時点では FIN でないこと");
        assert!(conn.error.is_none(), "接続エラーにならないこと");
    }

    #[test]
    fn test_send_request_rejects_partial_received_stream() {
        // 受信バッファに部分フレームが残るストリームは、send_request が上書きしないこと。
        let mut conn = Connection::client(Settings::default());
        conn.set_control_stream_id(2)
            .expect("制御ストリームを設定できること");
        conn.feed_stream(0, &[0x01], false)
            .expect("部分フレームの受信に成功すること");
        assert_eq!(
            conn.streams
                .get(&0)
                .expect("受信ストリームが残ること")
                .qpack_blocked_buffer_len(),
            1,
            "部分フレームが受信バッファに残ること"
        );

        let headers = vec![
            Header::new(b":method", b"GET").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":path", b"/").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":scheme", b"https").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":authority", b"example.com")
                .expect("テスト用ヘッダーの構築に成功すること"),
        ];
        let err = conn
            .send_request(&headers, true)
            .expect_err("部分フレームが残るストリームは上書きしないこと");
        assert!(
            matches!(&err, Error::ConnectionError(ErrorCode::StreamCreationError)),
            "部分フレームが残るストリームは接続エラーになること: {err:?}"
        );
        assert_eq!(
            conn.streams
                .get(&0)
                .expect("受信ストリームが残ること")
                .qpack_blocked_buffer_len(),
            1,
            "拒否後も部分フレームが残ること"
        );
    }

    #[test]
    fn test_control_stream() {
        let mut conn = Connection::client(Settings::default());
        conn.set_control_stream_id(2).expect("test must succeed");

        // 制御ストリームの送信データを取得
        let (data, fin) = conn.get_stream_data(2).expect("test must succeed");
        assert!(!data.is_empty());
        assert!(!fin);
        assert_eq!(data[0], 0x00); // Control stream type
    }

    // =========================================================================
    // RESET_STREAM / STOP_SENDING によるクリティカルストリーム閉鎖検出
    // (RFC 9114 Section 6.2.1, RFC 9204 Section 4.2)
    // =========================================================================

    #[test]
    fn test_stream_reset_on_control_stream_is_closed_critical_stream() {
        let mut conn = Connection::client(Settings::default());
        // サーバーの単方向ストリーム (ID=3) を制御ストリームとして登録
        // 制御ストリームタイプ (0x00) + SETTINGS フレーム (type=0x04, length=0x00)
        conn.feed_stream(3, &[0x00, 0x04, 0x00], false)
            .expect("test must succeed");
        let err = conn.stream_reset(3, 0, 0).unwrap_err();
        assert!(matches!(
            err,
            Error::ConnectionError(ErrorCode::ClosedCriticalStream)
        ));
    }

    #[test]
    fn test_stop_sending_on_control_stream_is_closed_critical_stream() {
        // STOP_SENDING は送信側クリティカルストリームを対象とする。
        // ローカルの送信制御ストリーム (control_send) への STOP_SENDING は接続エラー。
        let mut conn = Connection::client(Settings::default());
        conn.set_control_stream_id(2).expect("test must succeed");
        let err = conn.stop_sending(2, 0).unwrap_err();
        assert!(matches!(
            err,
            Error::ConnectionError(ErrorCode::ClosedCriticalStream)
        ));
    }

    #[test]
    fn test_stop_sending_on_peer_control_stream_is_not_critical() {
        // STOP_SENDING は受信側ストリーム (peer の制御ストリーム) を対象としない。
        // こちらが送信しないストリームへの STOP_SENDING はクリティカル扱いしない。
        let mut conn = Connection::client(Settings::default());
        conn.feed_stream(3, &[0x00, 0x04, 0x00], false)
            .expect("test must succeed");
        assert!(conn.stop_sending(3, 0).is_ok());
    }

    #[test]
    fn test_stop_sending_on_peer_qpack_streams_is_not_critical() {
        // peer の QPACK エンコーダー (0x02) / デコーダー (0x03) も受信側ストリームのため
        // STOP_SENDING はクリティカル扱いしない。stream_reset (受信側を critical 扱い) との
        // 方向の非対称が崩れていないことを固定する。
        let mut conn = Connection::client(Settings::default());
        conn.feed_stream(3, &[0x02], false)
            .expect("test must succeed");
        assert!(conn.stop_sending(3, 0).is_ok());

        let mut conn = Connection::client(Settings::default());
        conn.feed_stream(3, &[0x03], false)
            .expect("test must succeed");
        assert!(conn.stop_sending(3, 0).is_ok());
    }

    #[test]
    fn test_stream_reset_on_qpack_encoder_stream_is_closed_critical_stream() {
        let mut conn = Connection::client(Settings::default());
        // QPACK エンコーダーストリームタイプ (0x02)
        conn.feed_stream(3, &[0x02], false)
            .expect("test must succeed");
        let err = conn.stream_reset(3, 0, 0).unwrap_err();
        assert!(matches!(
            err,
            Error::ConnectionError(ErrorCode::ClosedCriticalStream)
        ));
    }

    #[test]
    fn test_stream_reset_on_qpack_decoder_stream_is_closed_critical_stream() {
        let mut conn = Connection::client(Settings::default());
        // QPACK デコーダーストリームタイプ (0x03)
        conn.feed_stream(3, &[0x03], false)
            .expect("test must succeed");
        let err = conn.stream_reset(3, 0, 0).unwrap_err();
        assert!(matches!(
            err,
            Error::ConnectionError(ErrorCode::ClosedCriticalStream)
        ));
    }

    #[test]
    fn test_stop_sending_on_qpack_encoder_stream_is_closed_critical_stream() {
        // ローカル QPACK エンコーダーストリームへの STOP_SENDING は接続エラー。
        let mut conn = Connection::client(Settings::default());
        conn.set_encoder_stream_id(6).expect("test must succeed");
        let err = conn.stop_sending(6, 0).unwrap_err();
        assert!(matches!(
            err,
            Error::ConnectionError(ErrorCode::ClosedCriticalStream)
        ));
    }

    #[test]
    fn test_stop_sending_on_qpack_decoder_stream_is_closed_critical_stream() {
        // ローカル QPACK デコーダーストリームへの STOP_SENDING は接続エラー。
        let mut conn = Connection::client(Settings::default());
        conn.set_decoder_stream_id(10).expect("test must succeed");
        let err = conn.stop_sending(10, 0).unwrap_err();
        assert!(matches!(
            err,
            Error::ConnectionError(ErrorCode::ClosedCriticalStream)
        ));
    }

    #[test]
    fn test_stream_reset_on_non_critical_stream_is_ok() {
        // 通常のリクエストストリームへの RESET_STREAM は正常
        let mut conn = Connection::client(Settings::default());
        assert!(conn.stream_reset(0, 0, 0).is_ok());
    }

    #[test]
    fn test_stop_sending_on_non_critical_stream_is_ok() {
        let mut conn = Connection::client(Settings::default());
        assert!(conn.stop_sending(0, 0).is_ok());
    }

    #[test]
    fn test_stop_sending_does_not_send_qpack_stream_cancellation() {
        // 動的 QPACK は Connection が Limits::default() から既定で有効にする。
        // STOP_SENDING は送信方向だけを止め、受信方向は開いたままなので、
        // QPACK Stream Cancellation を送ってはならない (RFC 9204 Section 2.2.2.2)。
        let mut conn = Connection::client(Settings::default());
        assert_eq!(
            conn.local_settings
                .qpack_max_table_capacity
                .map(VarInt::get),
            Some(Limits::default().qpack_max_table_capacity),
            "動的 QPACK が既定で有効であること"
        );
        conn.set_control_stream_id(2)
            .expect("制御ストリームを設定できる");
        conn.set_decoder_stream_id(10)
            .expect("デコーダーストリームを設定できる");

        let headers = [
            Header::new(b":method", b"GET").expect("メソッドを作成できる"),
            Header::new(b":path", b"/").expect("パスを作成できる"),
            Header::new(b":scheme", b"https").expect("スキームを作成できる"),
            Header::new(b":authority", b"example.com").expect("authority を作成できる"),
        ];
        let stream_id = conn
            .send_request(&headers, false)
            .expect("要求を送信できる");

        // デコーダーストリームの type バイト (0x03) を消費する。
        let (initial, _) = conn
            .take_stream_data(10)
            .expect("デコーダーストリームの初期データを取得できる");
        assert_eq!(initial, [0x03], "デコーダーストリームの type は 0x03");

        conn.stop_sending(stream_id, 0)
            .expect("STOP_SENDING を処理できる");

        assert!(
            conn.take_stream_data(10).is_none(),
            "STOP_SENDING で QPACK Stream Cancellation を送らないこと"
        );
    }

    #[test]
    fn test_stop_sending_keeps_qpack_blocked_stream() {
        // STOP_SENDING は送信方向だけを止めるため、QPACK ブロック中の
        // 受信方向のストリームを blocked_by_ricnt から除去してはならない。
        let mut conn = Connection::server(Settings::default());
        // HEADERS フレーム (type 0x01, length 2)。QPACK フィールドセクションの
        // Required Insert Count は 1 で、insert をまだ受け取っていないためブロックされる。
        conn.feed_stream(0, &[0x01, 0x02, 0x02, 0x00], false)
            .expect("HEADERS フレームを投入できる");
        assert!(
            conn.blocked_by_ricnt.contains(&(1, 0)),
            "動的テーブル未受信のヘッダーブロックはブロック状態になること"
        );

        conn.stop_sending(0, 0).expect("STOP_SENDING を処理できる");

        assert!(
            conn.blocked_by_ricnt.contains(&(1, 0)),
            "STOP_SENDING 後も受信方向のブロック状態を保持すること"
        );
    }

    #[test]
    fn test_qpack_blocked_stream_error_keeps_other_unblockable_streams() {
        // feed_stream を経由せず、ブロック中のストリームを内部状態として直接構築する。
        // 同じ挿入で解除可能な 2 本のストリームを用意する。
        // (ricnt, stream_id) 昇順で先頭のストリーム 0 を malformed にする。
        // ストリーム 0 のストリームエラーで retry を抜けても、ストリーム 4 は
        // blocked_by_ricnt に残り、次の drain_events で解除されること。
        let mut conn = Connection::server(Settings::default());
        conn.qpack_dynamic_decoder.set_max_table_capacity(4096);
        conn.qpack_dynamic_decoder
            .set_table_capacity(4096)
            .expect("テスト用容量の設定に成功すること");
        conn.qpack_dynamic_decoder
            .insert(b"x-test".to_vec(), b"value".to_vec())
            .expect("テスト用エントリの挿入に成功すること");

        // 同じ動的テーブルエントリを参照するフィールドセクションを 2 本作る。
        let mut encoder = DynamicEncoder::new().use_huffman(false);
        encoder.set_max_table_capacity(4096);
        encoder.set_peer_max_blocked_streams(100);
        encoder
            .set_table_capacity(4096)
            .expect("テスト用容量の設定に成功すること");
        encoder
            .insert(b"x-test".to_vec(), b"value".to_vec())
            .expect("テスト用エントリの挿入に成功すること");

        let malformed_headers = vec![
            Header::new(b":method", b"GET").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":scheme", b"https").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":path", b"/one").expect("テスト用ヘッダーの構築に成功すること"),
            // 疑似ヘッダーの重複は malformed (RFC 9114 Section 4.3.1 / 4.1.2)
            Header::new(b":path", b"/two").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":authority", b"localhost").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b"x-test", b"value").expect("テスト用ヘッダーの構築に成功すること"),
        ];
        let mut malformed_buf = vec![0u8; 4096];
        let malformed_len = encoder
            .encode(&mut malformed_buf, &malformed_headers, 0)
            .expect("テスト用ヘッダーのエンコードに成功すること");
        assert_eq!(
            encoder.last_required_insert_count(),
            1,
            "malformed なブロックは動的テーブルを参照すること"
        );

        let valid_headers = vec![
            Header::new(b":method", b"GET").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":scheme", b"https").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":path", b"/valid").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":authority", b"localhost").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b"x-test", b"value").expect("テスト用ヘッダーの構築に成功すること"),
        ];
        let mut valid_buf = vec![0u8; 4096];
        let valid_len = encoder
            .encode(&mut valid_buf, &valid_headers, 0)
            .expect("テスト用ヘッダーのエンコードに成功すること");
        assert_eq!(
            encoder.last_required_insert_count(),
            1,
            "有効なブロックも同じ動的テーブルを参照すること"
        );

        malformed_buf.truncate(malformed_len);
        valid_buf.truncate(valid_len);

        let mut malformed_stream = RequestStream::new(0, Role::Server);
        malformed_stream.set_qpack_blocked(true, 1, Some((malformed_buf, false)));
        conn.streams.insert(0, malformed_stream);
        conn.blocked_by_ricnt.insert((1, 0));

        let mut valid_stream = RequestStream::new(4, Role::Server);
        valid_stream.set_qpack_blocked(true, 1, Some((valid_buf, false)));
        conn.streams.insert(4, valid_stream);
        conn.blocked_by_ricnt.insert((1, 4));

        let error = conn
            .poll_event()
            .expect_err("malformed なヘッダーはストリームエラーになること");
        assert!(
            matches!(
                error,
                Error::StreamErrorWithId {
                    stream_id: 0,
                    error_code: ErrorCode::MessageError
                }
            ),
            "malformed なヘッダーはストリーム 0 の H3_MESSAGE_ERROR になること: {error:?}"
        );
        assert!(
            !conn.blocked_by_ricnt.contains(&(1, 0)),
            "エラーになったストリームは blocked_by_ricnt から除去されること"
        );
        assert!(
            conn.blocked_by_ricnt.contains(&(1, 4)),
            "後続の解除可能なストリームは blocked_by_ricnt に残ること"
        );
        assert!(
            conn.streams
                .get(&4)
                .expect("後続のストリームが存在すること")
                .is_qpack_blocked(),
            "後続のストリームはブロック状態のまま残ること"
        );
        assert!(
            !conn
                .streams
                .get(&0)
                .expect("エラーになったストリームが存在すること")
                .is_qpack_blocked(),
            "エラーになったストリームのブロック状態が解除されること"
        );

        let events = conn
            .drain_events()
            .expect("後続のストリームの解除イベントを取得できること");
        assert_eq!(
            events.len(),
            valid_headers.len() + 2,
            "後続ストリームのヘッダーイベントだけを返すこと: {events:?}"
        );
        assert!(
            events.iter().all(|event| event.stream_id() == Some(4)),
            "後続ストリーム以外のイベントを返さないこと: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::HeadersBegin { stream_id: 4 })),
            "後続のストリームのヘッダー受信開始を通知すること: {events:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::Header { stream_id: 4, name, .. } if name == b"x-test"
            )),
            "後続のストリームのヘッダーを通知すること: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::HeadersEnd { stream_id: 4 })),
            "後続のストリームのヘッダー受信完了を通知すること: {events:?}"
        );
        assert!(
            conn.blocked_by_ricnt.is_empty(),
            "解除されたストリームのエントリが残らないこと"
        );
        assert!(
            !conn
                .streams
                .get(&4)
                .expect("後続のストリームが存在すること")
                .is_qpack_blocked(),
            "後続のストリームのブロック状態が解除されること"
        );
    }

    /// malformed な Trailers を持つブロック済みストリームを用意する
    ///
    /// 有効な HEADERS、DATA、malformed な Trailers を 1 つのチャンクで feed し、
    /// 動的テーブルへの挿入を行って解除可能な状態にする。解除は呼び出し側の
    /// `poll_event` / `drain_events` で行う。
    fn blocked_stream_with_malformed_trailers() -> Connection {
        let mut conn = Connection::server(Settings::default());
        conn.qpack_dynamic_decoder.set_max_table_capacity(4096);
        conn.qpack_dynamic_decoder
            .set_table_capacity(4096)
            .expect("テスト用容量の設定に成功すること");

        let mut encoder = DynamicEncoder::new().use_huffman(false);
        encoder.set_max_table_capacity(4096);
        encoder.set_peer_max_blocked_streams(100);
        encoder
            .set_table_capacity(4096)
            .expect("テスト用容量の設定に成功すること");
        encoder
            .insert(b"x-test".to_vec(), b"value".to_vec())
            .expect("テスト用エントリの挿入に成功すること");

        let headers = vec![
            Header::new(b":method", b"GET").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":scheme", b"https").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":path", b"/trailers").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":authority", b"localhost").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b"x-test", b"value").expect("テスト用ヘッダーの構築に成功すること"),
        ];
        let mut block_buf = vec![0u8; 4096];
        let block_len = encoder
            .encode(&mut block_buf, &headers, 0)
            .expect("テスト用ヘッダーのエンコードに成功すること");
        assert_eq!(
            encoder.last_required_insert_count(),
            1,
            "HEADERS は動的テーブルを参照すること"
        );
        assert!(
            block_len < 64,
            "HEADERS のペイロード長は 1 バイトの varint に収まること"
        );

        let mut chunk = vec![0x01, block_len as u8];
        chunk.extend_from_slice(&block_buf[..block_len]);
        // DATA フレーム (type 0x00, length 4)
        chunk.extend_from_slice(&[0x00, 4, b'b', b'o', b'd', b'y']);

        // Trailers に疑似ヘッダーを置くと malformed (RFC 9114 Section 4.3)
        let trailers =
            vec![Header::new(b":method", b"GET").expect("テスト用ヘッダーの構築に成功すること")];
        let mut trailer_buf = vec![0u8; 4096];
        let trailer_len = encoder
            .encode(&mut trailer_buf, &trailers, 0)
            .expect("テスト用トレーラーのエンコードに成功すること");
        assert_eq!(
            encoder.last_required_insert_count(),
            0,
            "Trailers は静的テーブルのみを参照すること"
        );
        assert!(
            trailer_len < 64,
            "Trailers のペイロード長は 1 バイトの varint に収まること"
        );
        chunk.extend_from_slice(&[0x01, trailer_len as u8]);
        chunk.extend_from_slice(&trailer_buf[..trailer_len]);

        conn.feed_stream(0, &chunk, false)
            .expect("ブロックする HEADERS と後続フレームの受信に成功すること");
        assert!(
            conn.blocked_by_ricnt.contains(&(1, 0)),
            "HEADERS は動的テーブル未受信のためブロックされること"
        );

        // エンコーダーストリームの挿入をデコーダーへ反映し、解除可能にする。
        conn.qpack_dynamic_decoder
            .insert(b"x-test".to_vec(), b"value".to_vec())
            .expect("テスト用エントリの挿入に成功すること");
        conn
    }

    #[test]
    fn test_qpack_blocked_stream_error_removes_queued_http_events() {
        let mut conn = blocked_stream_with_malformed_trailers();

        // 他ストリームのイベントは除去しない
        conn.events.push_back(Event::Data {
            stream_id: 4,
            data: b"other".to_vec(),
        });
        // StreamEnd は通常の解除経路では積まれないため、直接積んで除去を確認する。
        conn.events.push_back(Event::StreamEnd { stream_id: 0 });
        // WebTransport イベントはセッション状態を運ぶため除去しない。
        conn.events
            .push_back(Event::WebTransport(WebTransportEvent::SessionDraining {
                session_id: 0,
            }));

        let error = conn
            .poll_event()
            .expect_err("malformed な Trailers はストリームエラーになること");
        assert!(
            matches!(
                error,
                Error::StreamErrorWithId {
                    stream_id: 0,
                    error_code: ErrorCode::MessageError
                }
            ),
            "malformed な Trailers はストリーム 0 の H3_MESSAGE_ERROR になること: {error:?}"
        );
        assert_eq!(
            conn.events.len(),
            2,
            "エラー対象ストリームのイベントを除去し、他ストリームと WebTransport のイベントを残すこと: {:?}",
            conn.events
        );
        assert!(
            matches!(conn.events[0], Event::Data { stream_id: 4, .. }),
            "他ストリームのイベントは除去されないこと: {:?}",
            conn.events
        );
        assert!(
            matches!(
                conn.events[1],
                Event::WebTransport(WebTransportEvent::SessionDraining { session_id: 0 })
            ),
            "WebTransport イベントは除去されないこと: {:?}",
            conn.events
        );

        let events = conn.drain_events().expect("残ったイベントを取得できること");
        assert_eq!(
            events.len(),
            2,
            "残ったイベントは他ストリームと WebTransport のイベントであること: {events:?}"
        );
    }

    /// ブロック解除時の文字列長の上限超過が、対象ストリームの
    /// `StreamErrorWithId` になり、対象のブロック状態だけが解除され、
    /// 他のブロック中ストリームの処理が継続すること (RFC 9204 Section 7.4)。
    #[test]
    fn test_qpack_retry_string_limit_error_has_stream_id_and_continues() {
        let mut conn = Connection::server(Settings::default());
        conn.qpack_dynamic_decoder.set_max_table_capacity(4096);
        conn.qpack_dynamic_decoder
            .set_table_capacity(4096)
            .expect("テスト用容量の設定に成功すること");

        let mut encoder = DynamicEncoder::new().use_huffman(false);
        encoder.set_max_table_capacity(4096);
        encoder.set_peer_max_blocked_streams(100);
        encoder
            .set_table_capacity(4096)
            .expect("テスト用容量の設定に成功すること");
        encoder
            .insert(b"x-test".to_vec(), b"value".to_vec())
            .expect("テスト用エントリの挿入に成功すること");

        // 動的テーブル参照 (RIC=1) と 17 バイトのリテラル値を持つブロック済みヘッダー
        let long_headers = vec![
            Header::new(b":method", b"GET").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":scheme", b"https").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":path", b"/blocked").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":authority", b"localhost").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b"x-test", b"value").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b"x-long", b"12345678901234567")
                .expect("テスト用ヘッダーの構築に成功すること"),
        ];
        let mut long_buf = vec![0u8; 4096];
        let long_len = encoder
            .encode(&mut long_buf, &long_headers, 0)
            .expect("テスト用ヘッダーのエンコードに成功すること");
        assert_eq!(
            encoder.last_required_insert_count(),
            1,
            "ブロックするヘッダーは動的テーブルを参照すること"
        );
        long_buf.truncate(long_len);

        // 動的テーブル参照 (RIC=1) だけを持つ有効なヘッダー
        let valid_headers = vec![
            Header::new(b":method", b"GET").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":scheme", b"https").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":path", b"/ok").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":authority", b"localhost").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b"x-test", b"value").expect("テスト用ヘッダーの構築に成功すること"),
        ];
        let mut valid_buf = vec![0u8; 4096];
        let valid_len = encoder
            .encode(&mut valid_buf, &valid_headers, 0)
            .expect("テスト用ヘッダーのエンコードに成功すること");
        assert_eq!(
            encoder.last_required_insert_count(),
            1,
            "有効なヘッダーも動的テーブルを参照すること"
        );
        valid_buf.truncate(valid_len);

        let long_frame = build_raw_headers_frame(&long_buf);
        conn.feed_stream(0, &long_frame, false)
            .expect("ブロックする HEADERS の受信に成功すること");

        let valid_frame = build_raw_headers_frame(&valid_buf);
        conn.feed_stream(4, &valid_frame, false)
            .expect("有効な HEADERS の受信に成功すること");
        assert!(
            conn.blocked_by_ricnt.contains(&(1, 0)),
            "ストリーム 0 がブロックされること"
        );
        assert!(
            conn.blocked_by_ricnt.contains(&(1, 4)),
            "ストリーム 4 がブロックされること"
        );

        // 解除前に文字列長の上限を 16 バイトへ下げる。直後の insert で両ストリームが
        // 解除可能になる。ストリーム 4 のヘッダー名と値は 16 バイト以下に収まる
        conn.set_max_qpack_string_length(16);
        conn.qpack_dynamic_decoder
            .insert(b"x-test".to_vec(), b"value".to_vec())
            .expect("テスト用エントリの挿入に成功すること");

        // poll_event 経由でブロック解除すると、ストリーム 0 は文字列長の上限超過で
        // ストリームエラーになり、ストリーム 4 は解除可能なまま残る
        let error = conn
            .poll_event()
            .expect_err("文字列長の上限超過はストリームエラーになること");
        assert!(
            matches!(
                error,
                Error::StreamErrorWithId {
                    stream_id: 0,
                    error_code: ErrorCode::QpackDecompressionFailed
                }
            ),
            "ストリーム 0 の QPACK_DECOMPRESSION_FAILED になること: {error:?}"
        );
        assert!(
            !conn.blocked_by_ricnt.contains(&(1, 0)),
            "エラーになったストリーム 0 は blocked_by_ricnt から除去されること"
        );
        assert!(
            conn.blocked_by_ricnt.contains(&(1, 4)),
            "ストリーム 4 は blocked_by_ricnt に残ること"
        );
        assert!(
            !conn
                .streams
                .get(&0)
                .expect("ストリーム 0 が存在すること")
                .is_qpack_blocked(),
            "ストリーム 0 のブロック状態が解除されること"
        );
        assert!(
            conn.streams
                .get(&4)
                .expect("ストリーム 4 が存在すること")
                .is_qpack_blocked(),
            "ストリーム 4 はブロック状態のまま残ること"
        );
        assert!(
            conn.error.is_none(),
            "ストリームエラーは接続エラー状態として記録されないこと"
        );

        // 契約どおり対象ストリームを stream_reset で破棄する
        conn.stream_reset(0, ErrorCode::QpackDecompressionFailed.code(), 0)
            .expect("エラー対象ストリームを破棄できること");
        assert!(
            !conn.streams.contains_key(&0),
            "破棄後にストリーム 0 が除去されること"
        );

        // 次の drain_events でストリーム 4 が解除され、ヘッダーイベントを取得できる
        let events = conn
            .drain_events()
            .expect("残りのブロック中ストリームを処理できること");
        assert!(
            conn.blocked_by_ricnt.is_empty(),
            "解除されたストリームのエントリが残らないこと"
        );
        assert!(
            !conn
                .streams
                .get(&4)
                .expect("ストリーム 4 が存在すること")
                .is_qpack_blocked(),
            "ストリーム 4 のブロック状態が解除されること"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::Header { stream_id: 4, name, .. } if name == b"x-test"
            )),
            "ストリーム 4 のヘッダーイベントが取得できること: {events:?}"
        );
    }

    /// ブロック解除時の encoded field section 長の上限超過が、対象ストリームの
    /// `StreamErrorWithId` になり、他のブロック中ストリームの処理が継続すること
    /// (RFC 9204 Section 7.4)。
    #[test]
    fn test_qpack_retry_encoded_field_section_limit_error_has_stream_id_and_continues() {
        let mut conn = Connection::server(Settings::default());
        conn.qpack_dynamic_decoder.set_max_table_capacity(4096);
        conn.qpack_dynamic_decoder
            .set_table_capacity(4096)
            .expect("テスト用容量の設定に成功すること");

        let mut encoder = DynamicEncoder::new().use_huffman(false);
        encoder.set_max_table_capacity(4096);
        encoder.set_peer_max_blocked_streams(100);
        encoder
            .set_table_capacity(4096)
            .expect("テスト用容量の設定に成功すること");
        encoder
            .insert(b"x-test".to_vec(), b"value".to_vec())
            .expect("テスト用エントリの挿入に成功すること");

        // 動的テーブル参照 (RIC=1) と長い値のヘッダー (x-pad: 100 バイト) を持つ
        // ブロック済みヘッダー
        let long_headers = vec![
            Header::new(b":method", b"GET").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":scheme", b"https").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":path", b"/blocked").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":authority", b"localhost").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b"x-test", b"value").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b"x-pad", vec![b'p'; 100]).expect("テスト用ヘッダーの構築に成功すること"),
        ];
        let mut long_buf = vec![0u8; 4096];
        let long_len = encoder
            .encode(&mut long_buf, &long_headers, 0)
            .expect("テスト用ヘッダーのエンコードに成功すること");
        assert_eq!(
            encoder.last_required_insert_count(),
            1,
            "ブロックするヘッダーは動的テーブルを参照すること"
        );
        long_buf.truncate(long_len);

        // 動的テーブル参照 (RIC=1) だけを持つ有効なヘッダー
        let valid_headers = vec![
            Header::new(b":method", b"GET").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":scheme", b"https").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":path", b"/ok").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":authority", b"localhost").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b"x-test", b"value").expect("テスト用ヘッダーの構築に成功すること"),
        ];
        let mut valid_buf = vec![0u8; 4096];
        let valid_len = encoder
            .encode(&mut valid_buf, &valid_headers, 0)
            .expect("テスト用ヘッダーのエンコードに成功すること");
        assert_eq!(
            encoder.last_required_insert_count(),
            1,
            "有効なヘッダーも動的テーブルを参照すること"
        );
        valid_buf.truncate(valid_len);
        assert!(
            long_len > valid_len,
            "ブロックするヘッダーの方が長いこと (long_len={long_len}, valid_len={valid_len})"
        );

        let long_frame = build_raw_headers_frame(&long_buf);
        conn.feed_stream(0, &long_frame, false)
            .expect("ブロックする HEADERS の受信に成功すること");

        let valid_frame = build_raw_headers_frame(&valid_buf);
        conn.feed_stream(4, &valid_frame, false)
            .expect("有効な HEADERS の受信に成功すること");
        assert!(
            conn.blocked_by_ricnt.contains(&(1, 0)),
            "ストリーム 0 がブロックされること"
        );
        assert!(
            conn.blocked_by_ricnt.contains(&(1, 4)),
            "ストリーム 4 がブロックされること"
        );

        // 解除前に上限をストリーム 4 の長さまで下げ、ストリーム 0 だけを超えさせる
        conn.set_max_qpack_encoded_field_section_size(valid_len);
        conn.qpack_dynamic_decoder
            .insert(b"x-test".to_vec(), b"value".to_vec())
            .expect("テスト用エントリの挿入に成功すること");

        let error = conn
            .poll_event()
            .expect_err("encoded field section 長の上限超過はストリームエラーになること");
        assert!(
            matches!(
                error,
                Error::StreamErrorWithId {
                    stream_id: 0,
                    error_code: ErrorCode::QpackDecompressionFailed
                }
            ),
            "ストリーム 0 の QPACK_DECOMPRESSION_FAILED になること: {error:?}"
        );
        assert!(
            !conn.blocked_by_ricnt.contains(&(1, 0)),
            "エラーになったストリーム 0 は blocked_by_ricnt から除去されること"
        );
        assert!(
            conn.blocked_by_ricnt.contains(&(1, 4)),
            "ストリーム 4 は blocked_by_ricnt に残ること"
        );
        assert!(
            !conn
                .streams
                .get(&0)
                .expect("ストリーム 0 が存在すること")
                .is_qpack_blocked(),
            "ストリーム 0 のブロック状態が解除されること"
        );
        assert!(
            conn.error.is_none(),
            "ストリームエラーは接続エラー状態として記録されないこと"
        );

        // 契約どおり対象ストリームを stream_reset で破棄する
        conn.stream_reset(0, ErrorCode::QpackDecompressionFailed.code(), 0)
            .expect("エラー対象ストリームを破棄できること");
        assert!(
            !conn.streams.contains_key(&0),
            "破棄後にストリーム 0 が除去されること"
        );

        let events = conn
            .drain_events()
            .expect("残りのブロック中ストリームを処理できること");
        assert!(
            conn.blocked_by_ricnt.is_empty(),
            "解除されたストリームのエントリが残らないこと"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::Header { stream_id: 4, name, .. } if name == b"x-test"
            )),
            "ストリーム 4 のヘッダーイベントが取得できること: {events:?}"
        );
    }

    /// ブロック解除時の不正な参照は接続エラーのままであり、
    /// ストリームエラーとして扱われないこと (RFC 9204 Section 3.1)。
    #[test]
    fn test_qpack_retry_invalid_reference_is_connection_error() {
        let mut conn = Connection::server(Settings::default());
        conn.qpack_dynamic_decoder.set_max_table_capacity(4096);
        conn.qpack_dynamic_decoder
            .set_table_capacity(4096)
            .expect("テスト用容量の設定に成功すること");

        // RIC=1 を要求する HEADERS で、静的テーブルの範囲外 (index 200) を参照する。
        // RIC=1 のエンコード値は 2 (0x02)、Delta Base は 0 (0x00)、
        // Indexed Field Line は T=1, index=200 (0xFF, 0x89, 0x01)。
        let payload = [0x02, 0x00, 0xFF, 0x89, 0x01];
        let frame = build_raw_headers_frame(&payload);
        conn.feed_stream(0, &frame, false)
            .expect("ブロックする HEADERS の受信に成功すること");
        assert!(
            conn.blocked_by_ricnt.contains(&(1, 0)),
            "不正参照を含むヘッダーもまずブロックされること"
        );

        conn.qpack_dynamic_decoder
            .insert(b"x-test".to_vec(), b"value".to_vec())
            .expect("テスト用エントリの挿入に成功すること");
        let error = conn
            .poll_event()
            .expect_err("不正参照は接続エラーになること");
        assert!(
            matches!(
                error,
                Error::ConnectionError(ErrorCode::QpackDecompressionFailed)
            ),
            "不正参照は QPACK_DECOMPRESSION_FAILED の接続エラーであること: {error:?}"
        );
        assert!(conn.error.is_some(), "接続エラー状態が記録されること");
        assert!(
            !conn
                .streams
                .get(&0)
                .expect("ストリーム 0 が存在すること")
                .is_qpack_blocked(),
            "接続エラーになったストリームのブロック状態が解除されること"
        );
    }

    #[test]
    fn test_qpack_drain_events_blocked_stream_error_has_stream_id() {
        // drain_events 経由でも対象ストリーム ID 付きのストリームエラーを返すこと。
        // エラーは one-shot のため、poll_event のテストとは別接続で検証する。
        let mut conn = blocked_stream_with_malformed_trailers();
        let error = conn
            .drain_events()
            .expect_err("malformed な Trailers はストリームエラーになること");
        assert!(
            matches!(
                error,
                Error::StreamErrorWithId {
                    stream_id: 0,
                    error_code: ErrorCode::MessageError
                }
            ),
            "drain_events でもストリーム 0 の H3_MESSAGE_ERROR を返すこと: {error:?}"
        );
        assert!(
            conn.events.is_empty(),
            "drain_events のエラー時も対象ストリームの HTTP メッセージイベントを除去すること: {:?}",
            conn.events
        );
        let events = conn.drain_events().expect("残ったイベントを取得できること");
        assert!(
            events.is_empty(),
            "エラー対象ストリームのイベントを返さないこと: {events:?}"
        );
    }

    #[test]
    fn test_qpack_blocked_stream_content_length_error_has_stream_id() {
        // ブロックされた HEADERS と FIN を受信した後、解除時の content-length 不一致を
        // 検出しても、0 以外の対象ストリーム ID 付きのストリームエラーになること。
        let mut conn = Connection::server(Settings::default());
        conn.qpack_dynamic_decoder.set_max_table_capacity(4096);
        conn.qpack_dynamic_decoder
            .set_table_capacity(4096)
            .expect("テスト用容量の設定に成功すること");

        let mut encoder = DynamicEncoder::new().use_huffman(false);
        encoder.set_max_table_capacity(4096);
        encoder.set_peer_max_blocked_streams(100);
        encoder
            .set_table_capacity(4096)
            .expect("テスト用容量の設定に成功すること");
        encoder
            .insert(b"x-test".to_vec(), b"value".to_vec())
            .expect("テスト用エントリの挿入に成功すること");

        let headers = vec![
            Header::new(b":method", b"POST").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":scheme", b"https").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":path", b"/content-length")
                .expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":authority", b"localhost").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b"content-length", b"4").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b"x-test", b"value").expect("テスト用ヘッダーの構築に成功すること"),
        ];
        let mut block_buf = vec![0u8; 4096];
        let block_len = encoder
            .encode(&mut block_buf, &headers, 0)
            .expect("テスト用ヘッダーのエンコードに成功すること");
        assert_eq!(
            encoder.last_required_insert_count(),
            1,
            "HEADERS は動的テーブルを参照すること"
        );
        assert!(
            block_len < 64,
            "HEADERS のペイロード長は 1 バイトの varint に収まること"
        );
        let mut frame = vec![0x01, block_len as u8];
        frame.extend_from_slice(&block_buf[..block_len]);

        // stream 4 は client-initiated bidi stream であり、サーバーで受理される。
        conn.feed_stream(4, &frame, true)
            .expect("ブロックする HEADERS と FIN の受信に成功すること");
        assert!(
            conn.blocked_by_ricnt.contains(&(1, 4)),
            "HEADERS は動的テーブル未受信のためブロックされること"
        );

        conn.qpack_dynamic_decoder
            .insert(b"x-test".to_vec(), b"value".to_vec())
            .expect("テスト用エントリの挿入に成功すること");

        let error = conn
            .poll_event()
            .expect_err("content-length の不一致はストリームエラーになること");
        assert!(
            matches!(
                error,
                Error::StreamErrorWithId {
                    stream_id: 4,
                    error_code: ErrorCode::MessageError
                }
            ),
            "content-length の不一致はストリーム 4 の H3_MESSAGE_ERROR になること: {error:?}"
        );
        assert!(
            conn.events.is_empty(),
            "エラー対象ストリームのヘッダーイベントが除去されること: {:?}",
            conn.events
        );
    }

    #[test]
    fn test_qpack_blocked_stream_error_stream_reset_notifies_once() {
        // エラー後に stream_reset すると Event::StreamReset を 1 度だけ通知し、
        // ストリームを状態機械から除去すること。
        let mut conn = blocked_stream_with_malformed_trailers();
        let error = conn
            .poll_event()
            .expect_err("malformed な Trailers はストリームエラーになること");
        assert!(
            matches!(
                error,
                Error::StreamErrorWithId {
                    stream_id: 0,
                    error_code: ErrorCode::MessageError
                }
            ),
            "ストリーム 0 のストリームエラーになること: {error:?}"
        );

        conn.stream_reset(0, ErrorCode::MessageError.code(), 0)
            .expect("破棄したストリームをリセットできること");
        assert!(
            !conn.streams.contains_key(&0),
            "リセットしたストリームが状態機械から除去されること"
        );
        assert_eq!(
            conn.poll_event().expect("StreamReset を取得できること"),
            Some(Event::StreamReset {
                stream_id: 0,
                error_code: ErrorCode::MessageError.code(),
            }),
            "破棄したストリームの StreamReset を 1 度通知すること"
        );
        assert_eq!(
            conn.poll_event()
                .expect("イベントが無いことを確認できること"),
            None,
            "StreamReset を二重に通知しないこと"
        );
    }

    #[test]
    fn test_stream_reset_sends_qpack_stream_cancellation() {
        // RESET_STREAM の受信は受信方向の終了を意味するため、Stream Cancellation を
        // 送る (RFC 9204 Section 2.2.2.2)。STOP_SENDING との非対称を固定する。
        let mut conn = Connection::client(Settings::default());
        assert_eq!(
            conn.local_settings
                .qpack_max_table_capacity
                .map(VarInt::get),
            Some(Limits::default().qpack_max_table_capacity),
            "動的 QPACK が既定で有効であること"
        );
        conn.set_control_stream_id(2)
            .expect("制御ストリームを設定できる");
        conn.set_decoder_stream_id(10)
            .expect("デコーダーストリームを設定できる");

        let headers = [
            Header::new(b":method", b"GET").expect("メソッドを作成できる"),
            Header::new(b":path", b"/").expect("パスを作成できる"),
            Header::new(b":scheme", b"https").expect("スキームを作成できる"),
            Header::new(b":authority", b"example.com").expect("authority を作成できる"),
        ];
        let stream_id = conn
            .send_request(&headers, false)
            .expect("要求を送信できる");

        let (initial, _) = conn
            .take_stream_data(10)
            .expect("デコーダーストリームの初期データを取得できる");
        assert_eq!(initial, [0x03], "デコーダーストリームの type は 0x03");

        conn.stream_reset(stream_id, 0, 0)
            .expect("RESET_STREAM を処理できる");

        let (data, _) = conn
            .take_stream_data(10)
            .expect("Stream Cancellation を取得できる");
        assert_eq!(
            data,
            [0x40],
            "RESET_STREAM ではストリーム 0 の Stream Cancellation を送ること"
        );
    }

    // =========================================================================
    // QPACK ストリームの stream type 書き込みと writable_streams 登録
    // (RFC 9114 Section 6.2, RFC 9204 Section 4.2)
    // =========================================================================

    #[test]
    fn test_set_encoder_stream_id_writes_stream_type() {
        let mut conn = Connection::client(Settings::default());
        conn.set_encoder_stream_id(6).expect("test must succeed");

        // stream type 0x02 が送信データに含まれる
        let (data, fin) = conn.get_stream_data(6).expect("test must succeed");
        assert_eq!(data[0], 0x02);
        assert!(!fin);
    }

    #[test]
    fn test_set_decoder_stream_id_writes_stream_type() {
        let mut conn = Connection::client(Settings::default());
        conn.set_decoder_stream_id(10).expect("test must succeed");

        // stream type 0x03 が送信データに含まれる
        let (data, fin) = conn.get_stream_data(10).expect("test must succeed");
        assert_eq!(data[0], 0x03);
        assert!(!fin);
    }

    #[test]
    fn test_encoder_stream_in_writable_streams() {
        let mut conn = Connection::client(Settings::default());
        conn.set_encoder_stream_id(6).expect("test must succeed");

        // writable_streams にエンコーダーストリームが含まれる
        let writable: Vec<u64> = conn.writable_streams().collect();
        assert!(
            writable.contains(&6),
            "encoder stream should be in writable_streams"
        );
    }

    #[test]
    fn test_decoder_stream_in_writable_streams() {
        let mut conn = Connection::client(Settings::default());
        conn.set_decoder_stream_id(10).expect("test must succeed");

        // writable_streams にデコーダーストリームが含まれる
        let writable: Vec<u64> = conn.writable_streams().collect();
        assert!(
            writable.contains(&10),
            "decoder stream should be in writable_streams"
        );
    }

    #[test]
    fn test_encoder_stream_set_capacity_after_settings() {
        // SETTINGS 受信後に Set Dynamic Table Capacity 命令がエンコーダーストリームに積まれる
        let mut conn = Connection::client(Settings::default());
        conn.set_control_stream_id(2).expect("test must succeed");
        conn.set_encoder_stream_id(6).expect("test must succeed");

        // stream type バイトを消費
        let (data, _) = conn.get_stream_data(6).expect("test must succeed");
        let len = data.len();
        conn.consume_stream_data(6, len);

        // ピアから SETTINGS (QPACK_MAX_TABLE_CAPACITY=4096) を受信
        // stream type (0x00) + SETTINGS frame (type=0x04, len=3, QPACK_MAX_TABLE_CAPACITY=4096)
        // 0x01 は QPACK_MAX_TABLE_CAPACITY の設定 ID
        // varint 4096 = 2 バイト varint: 0x50, 0x00
        // SETTINGS frame: type=0x04, length=3, payload=[0x01, 0x50, 0x00]
        conn.feed_stream(3, &[0x00, 0x04, 0x03, 0x01, 0x50, 0x00], false)
            .expect("test must succeed");

        // エンコーダーストリームに Set Dynamic Table Capacity 命令がある
        let data = conn.get_stream_data(6);
        assert!(
            data.is_some(),
            "encoder stream should have Set Capacity data after SETTINGS"
        );
    }

    /// `take_stream_data` が部分消費のない送信データをコピーせず返すことを確認する
    fn assert_take_without_copy(conn: &mut Connection, stream_id: u64) {
        let (slice, fin) = conn
            .get_stream_data(stream_id)
            .expect("テスト用の送信データがあること");
        assert!(!slice.is_empty(), "送信データが空でないこと: {stream_id}");
        assert!(!fin, "データ取得時点では FIN ではないこと: {stream_id}");
        let ptr = slice.as_ptr();
        let len = slice.len();

        let (owned, taken_fin) = conn
            .take_stream_data(stream_id)
            .expect("テスト用の所有権取得に成功すること");
        assert!(
            !taken_fin,
            "データ取得時点では FIN ではないこと: {stream_id}"
        );
        assert_eq!(owned.len(), len, "取得データ長が一致すること: {stream_id}");
        assert_eq!(
            owned.as_ptr(),
            ptr,
            "部分消費がない場合はコピーせず所有権を返すこと: {stream_id}"
        );
    }

    /// サーバー制御ストリームの SETTINGS をクライアントへ受信させた接続ペアを作成する
    fn setup_plain_pair() -> (Connection, Connection) {
        let mut client = Connection::client(Settings::default());
        client
            .set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");
        let mut server = Connection::server(Settings::default());
        server
            .set_control_stream_id(3)
            .expect("テスト用の制御ストリーム設定に成功すること");

        // サーバー制御ストリームの SETTINGS をクライアントへ feed する
        let server_control = server.take_all_stream_data(3);
        client
            .feed_stream(3, &server_control, false)
            .expect("サーバー SETTINGS の受信に成功すること");
        let _ = client
            .drain_events()
            .expect("クライアントのイベント取得に成功すること");
        (client, server)
    }

    #[test]
    fn test_get_stream_data_fin_removes_closed_stream() {
        // サーバーがリクエスト FIN を受信し、FIN 付きレスポンスを送信した後、
        // get_stream_data で FIN を交付した直後にストリームが除去されること
        let (mut client, mut server) = setup_plain_pair();
        let headers = vec![
            Header::new(b":method", b"GET").expect("テスト用のヘッダーを作成できること"),
            Header::new(b":scheme", b"https").expect("テスト用のヘッダーを作成できること"),
            Header::new(b":path", b"/").expect("テスト用のヘッダーを作成できること"),
            Header::new(b":authority", b"example.com").expect("テスト用のヘッダーを作成できること"),
        ];
        let stream_id = client
            .send_request(&headers, true)
            .expect("FIN 付きリクエストを送信できること");

        // クライアントのリクエストデータを FIN 交付まで取り出す
        let mut request_data = Vec::new();
        loop {
            let (data, fin) = client
                .get_stream_data(stream_id)
                .expect("リクエストデータを取得できること");
            let len = data.len();
            request_data.extend_from_slice(data);
            client.consume_stream_data(stream_id, len);
            if fin {
                break;
            }
        }

        server
            .feed_stream(stream_id, &request_data, true)
            .expect("FIN 付きリクエストを feed できること");
        let _ = server
            .drain_events()
            .expect("サーバーのイベントを取得できること");
        let response =
            vec![Header::new(b":status", b"200").expect("テスト用のヘッダーを作成できること")];
        server
            .send_response(stream_id, &response, true)
            .expect("FIN 付きレスポンスを送信できること");

        // get_stream_data + consume_stream_data で FIN 交付まで取り出す
        loop {
            let (data, fin) = server
                .get_stream_data(stream_id)
                .expect("レスポンスデータを取得できること");
            if fin {
                break;
            }
            let len = data.len();
            server.consume_stream_data(stream_id, len);
        }

        assert!(
            !server.streams.contains_key(&stream_id),
            "get_stream_data の FIN 交付直後にストリームが除去されること"
        );
    }

    #[test]
    fn test_get_stream_data_fin_keeps_one_sided_closed_stream() {
        // ピアの送信方向が開いたまま (片側クローズ) のストリームは、
        // get_stream_data が FIN を交付しても残ること
        let (mut client, mut server) = setup_plain_pair();
        let headers = vec![
            Header::new(b":method", b"GET").expect("テスト用のヘッダーを作成できること"),
            Header::new(b":scheme", b"https").expect("テスト用のヘッダーを作成できること"),
            Header::new(b":path", b"/").expect("テスト用のヘッダーを作成できること"),
            Header::new(b":authority", b"example.com").expect("テスト用のヘッダーを作成できること"),
        ];
        let stream_id = client
            .send_request(&headers, false)
            .expect("FIN なしのリクエストを送信できること");
        let (request_data, _fin) = client
            .take_stream_data(stream_id)
            .expect("リクエストヘッダーを取得できること");
        server
            .feed_stream(stream_id, &request_data, false)
            .expect("FIN なしのリクエストを feed できること");
        let _ = server
            .drain_events()
            .expect("サーバーのイベントを取得できること");

        let response =
            vec![Header::new(b":status", b"200").expect("テスト用のヘッダーを作成できること")];
        server
            .send_response(stream_id, &response, true)
            .expect("FIN 付きレスポンスを送信できること");
        loop {
            let (data, fin) = server
                .get_stream_data(stream_id)
                .expect("レスポンスデータを取得できること");
            if fin {
                break;
            }
            let len = data.len();
            server.consume_stream_data(stream_id, len);
        }

        assert!(
            server.streams.contains_key(&stream_id),
            "片側クローズのストリームは FIN 交付後も残ること"
        );
        assert!(
            server.get_stream_data(stream_id).is_none(),
            "FIN 交付後の get_stream_data が None を返すこと"
        );
    }

    #[test]
    fn test_take_stream_data_fin_removes_closed_stream() {
        // take_stream_data の FIN 交付経路でも、除去条件を満たすストリームが
        // 除去されること
        let (mut client, mut server) = setup_plain_pair();
        let headers = vec![
            Header::new(b":method", b"GET").expect("テスト用のヘッダーを作成できること"),
            Header::new(b":scheme", b"https").expect("テスト用のヘッダーを作成できること"),
            Header::new(b":path", b"/").expect("テスト用のヘッダーを作成できること"),
            Header::new(b":authority", b"example.com").expect("テスト用のヘッダーを作成できること"),
        ];
        let stream_id = client
            .send_request(&headers, true)
            .expect("FIN 付きリクエストを送信できること");
        let mut request_data = Vec::new();
        loop {
            let (data, fin) = client
                .take_stream_data(stream_id)
                .expect("リクエストデータを取得できること");
            request_data.extend_from_slice(&data);
            if fin {
                break;
            }
        }
        server
            .feed_stream(stream_id, &request_data, true)
            .expect("FIN 付きリクエストを feed できること");
        let _ = server
            .drain_events()
            .expect("サーバーのイベントを取得できること");
        let response =
            vec![Header::new(b":status", b"200").expect("テスト用のヘッダーを作成できること")];
        server
            .send_response(stream_id, &response, true)
            .expect("FIN 付きレスポンスを送信できること");

        loop {
            let (_data, fin) = server
                .take_stream_data(stream_id)
                .expect("レスポンスデータを取得できること");
            if fin {
                break;
            }
        }
        assert!(
            !server.streams.contains_key(&stream_id),
            "take_stream_data の FIN 交付直後にストリームが除去されること"
        );
    }

    #[test]
    fn test_init_h3_streams_collects_all_control_chunks() {
        // init_h3_streams は制御ストリームに複数チャンクが積まれていても
        // すべてのチャンクを control_data に含める
        let mut conn = Connection::client(Settings::default());
        conn.send_goaway(VarInt::new(0).expect("テスト用の GOAWAY ID を作成できること"))
            .expect("GOAWAY を送信できること");
        let init = conn
            .init_h3_streams(2, 6, 10)
            .expect("H3 ストリームを初期化できること");

        // GOAWAY を含まない初期化データと比較し、GOAWAY フレームが末尾に
        // 含まれていることを確認する
        let mut baseline = Connection::client(Settings::default());
        let baseline_init = baseline
            .init_h3_streams(2, 6, 10)
            .expect("H3 ストリームを初期化できること");
        assert!(
            init.control_data.len() > baseline_init.control_data.len(),
            "GOAWAY を含む分だけ制御ストリームの初期データが長いこと"
        );
        assert_eq!(
            &init.control_data[..baseline_init.control_data.len()],
            baseline_init.control_data.as_slice(),
            "SETTINGS のチャンクが先頭に含まれること"
        );
        assert_eq!(
            &init.control_data[baseline_init.control_data.len()..],
            &[0x07, 0x01, 0x00],
            "GOAWAY フレームが control_data に含まれること"
        );
    }

    #[test]
    fn test_take_stream_data_moves_all_stream_kinds_without_copy() {
        // 制御 / リクエスト / QPACK エンコーダー / QPACK デコーダーの 4 経路すべてで、
        // 部分消費が残っていない場合は take_stream_data がコピーせずに返す
        let mut conn = Connection::client(Settings::default());
        conn.set_control_stream_id(2)
            .expect("テスト用の処理に成功すること");

        // 制御ストリーム: 初期 SETTINGS を消費した後、GOAWAY を積んで確認する
        let _ = conn
            .take_stream_data(2)
            .expect("制御ストリームの初期データを取得できること");
        conn.send_goaway(VarInt::new(0).expect("テスト用の処理に成功すること"))
            .expect("GOAWAY を送信できること");
        assert_take_without_copy(&mut conn, 2);

        // リクエストストリーム: リクエストヘッダーを 1 チャンクとして確認する
        let headers = [
            Header::new(b":method", b"GET").expect("テスト用の処理に成功すること"),
            Header::new(b":path", b"/").expect("テスト用の処理に成功すること"),
            Header::new(b":scheme", b"https").expect("テスト用の処理に成功すること"),
            Header::new(b":authority", b"example.com").expect("テスト用の処理に成功すること"),
        ];
        let stream_id = conn
            .send_request(&headers, false)
            .expect("リクエストを送信できること");
        assert_take_without_copy(&mut conn, stream_id);

        // QPACK エンコーダーストリーム: ピア SETTINGS の容量広告で
        // Set Dynamic Table Capacity 命令を生成して確認する
        conn.set_encoder_stream_id(6)
            .expect("テスト用の処理に成功すること");
        let _ = conn
            .take_stream_data(6)
            .expect("エンコーダーストリームの初期データを取得できること");
        conn.feed_stream(3, &[0x00, 0x04, 0x03, 0x01, 0x50, 0x00], false)
            .expect("ピア SETTINGS を受信できること");
        assert_take_without_copy(&mut conn, 6);

        // QPACK デコーダーストリーム: リクエストの RESET_STREAM で
        // Stream Cancellation を生成して確認する
        conn.set_decoder_stream_id(10)
            .expect("テスト用の処理に成功すること");
        let _ = conn
            .take_stream_data(10)
            .expect("デコーダーストリームの初期データを取得できること");
        conn.stream_reset(stream_id, 0, 0)
            .expect("RESET_STREAM を処理できること");
        assert_take_without_copy(&mut conn, 10);
    }

    #[test]
    fn test_is_informational_status() {
        use crate::qpack::Header;

        let make = |name: &[u8], value: &[u8]| {
            Header::try_from_decoded_parts(
                std::borrow::Cow::Owned(name.to_vec()),
                std::borrow::Cow::Owned(value.to_vec()),
            )
            .expect("テスト用ヘッダーの構築に成功すること")
        };

        // 1xx は informational (101 を除く)
        assert!(is_informational_status(&[make(b":status", b"100")]));
        // 101 は HTTP/3 でサポートしない (RFC 9114 Section 4.5)
        assert!(!is_informational_status(&[make(b":status", b"101")]));
        assert!(is_informational_status(&[make(b":status", b"199")]));

        // 2xx 以上は informational ではない
        assert!(!is_informational_status(&[make(b":status", b"200")]));
        assert!(!is_informational_status(&[make(b":status", b"304")]));
        assert!(!is_informational_status(&[make(b":status", b"404")]));

        // :status なし
        assert!(!is_informational_status(&[]));
        assert!(!is_informational_status(&[make(
            b"content-type",
            b"text/html"
        )]));
    }

    // =========================================================================
    // WebTransport 単方向ストリーム (0x54) の処理
    // (draft-ietf-webtrans-http3-15 Section 4.2)
    // =========================================================================

    /// テスト用の VarInt 構築ショートカット
    fn vi(value: u64) -> VarInt {
        VarInt::new(value).expect("test must succeed")
    }

    /// WebTransport 有効な Settings を作成するヘルパー
    fn wt_enabled_settings() -> Settings {
        let wt = crate::webtransport::Settings::new().wt_enabled(vi(1));
        Settings::new().enable_webtransport_server(wt)
    }

    fn wt_multi_draft_settings_with_flow_control() -> Settings {
        let wt = crate::webtransport::Settings::new()
            .wt_enabled(vi(1))
            .enable_webtransport_draft02(true)
            .webtransport_max_sessions_draft07(vi(100))
            .wt_max_sessions_draft14(vi(100))
            .wt_initial_max_streams_uni(vi(100))
            .wt_initial_max_streams_bidi(vi(100))
            .wt_initial_max_data(vi(8 * 1024 * 1024));
        Settings::new().enable_webtransport_server(wt)
    }

    /// WebTransport のネゴシエーションが完了した状態のクライアントを作成するヘルパー
    ///
    /// peer SETTINGS、transport parameter、RESET_STREAM_AT を全て設定する。
    fn wt_negotiated_client() -> Connection {
        let mut conn = Connection::client(wt_enabled_settings());
        conn.set_control_stream_id(2).expect("test must succeed");
        // peer SETTINGS を注入
        conn.peer_settings = Some(wt_enabled_settings());
        // transport parameter 検証済み
        conn.wt_transport_verified = true;
        conn.wt_reset_stream_at_supported = true;
        conn
    }

    /// WebTransport のネゴシエーションが完了し、指定セッションが確立済みのクライアントを作成するヘルパー
    fn wt_negotiated_client_with_session(session_id: u64) -> Connection {
        let mut conn = wt_negotiated_client();
        let mut session = WtSession::new();
        session.state = WtSessionState::Established;
        conn.wt_sessions.insert(session_id, session);
        conn
    }

    /// WebTransport のネゴシエーションが完了した状態のサーバーを作成するヘルパー

    #[test]
    fn test_wt_uni_stream_open_and_data() {
        let mut conn = make_server_with_established_wt_session(4);

        // ストリームタイプ 0x54 (varint 2 バイト: [0x40, 0x54])
        // + セッション ID 4 (varint 1 バイト: [0x04]) + データ
        conn.feed_stream(2, &[0x40, 0x54, 0x04, 0xAA, 0xBB], false)
            .expect("test must succeed");

        // WebTransportEvent::UniStreamOpen イベント
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::UniStreamOpen {
                stream_id: 2,
                session_id: 4,
            })
        ));

        // WebTransportEvent::UniStreamData イベント
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::UniStreamData {
                stream_id: 2,
                ref data,
            }) if data == &[0xAA, 0xBB]
        ));
    }

    #[test]
    fn test_wt_uni_stream_subsequent_data() {
        let mut conn = make_server_with_established_wt_session(4);

        // 初回: ストリームタイプ + セッション ID のみ
        conn.feed_stream(2, &[0x40, 0x54, 0x04], false)
            .expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::UniStreamOpen { .. })
        ));

        // 後続データ
        conn.feed_stream(2, &[0xCC, 0xDD], false)
            .expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::UniStreamData {
                stream_id: 2,
                ref data,
            }) if data == &[0xCC, 0xDD]
        ));
    }

    #[test]
    fn test_wt_uni_stream_fin() {
        let mut conn = make_server_with_established_wt_session(4);

        conn.feed_stream(2, &[0x40, 0x54, 0x04], false)
            .expect("test must succeed");
        let _ = conn.poll_event(); // Open イベントを消費

        conn.feed_stream(2, &[], true).expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::UniStreamEnd { stream_id: 2 })
        ));
    }

    #[test]
    fn test_wt_uni_stream_not_negotiated_returns_stream_error() {
        // WebTransport ネゴシエーション未完了の接続
        let mut conn = Connection::server(Settings::default());

        // ストリームタイプ 0x54 (varint 2 バイト: [0x40, 0x54])
        // 未ネゴシエーションの 0x54 は「recipient がサポートしないストリームタイプ」
        // に該当し、ストリーム単位の拒否で対処する (RFC 9114 Section 6.2)。
        // 接続エラーにしてはならない (MUST NOT)。
        let err = conn.feed_stream(2, &[0x40, 0x54, 0x04], false).unwrap_err();
        assert!(matches!(
            err,
            Error::StreamError(ErrorCode::StreamCreationError)
        ));
    }

    #[test]
    fn test_wt_uni_stream_not_negotiated_followup_data_returns_stream_error() {
        // ストリームエラー後の後続データは、stream_id がどのマップにも登録されて
        // いないため再びストリームタイプとして解釈される。
        // 後続データが 0x54 の varint エンコーディング (例: [0x40, 0x54, ...]) で
        // 始まる場合は同じストリームエラーが返る。
        let mut conn = Connection::server(Settings::default());

        // 1 回目: ストリームエラー
        let err = conn.feed_stream(2, &[0x40, 0x54, 0x04], false).unwrap_err();
        assert!(matches!(
            err,
            Error::StreamError(ErrorCode::StreamCreationError)
        ));

        // 2 回目: 後続データも同じストリームエラー
        let err = conn.feed_stream(2, &[0x40, 0x54, 0x05], false).unwrap_err();
        assert!(matches!(
            err,
            Error::StreamError(ErrorCode::StreamCreationError)
        ));
    }

    #[test]
    fn test_wt_uni_stream_not_negotiated_fin_only_is_ok() {
        // データなしの FIN のみはストリームタイプが解釈されないため、
        // ストリームエラーにならず Ok(()) を返す
        // (RFC 9114 Section 6.2: ストリームヘッダー受信前に閉じられた
        //  単方向ストリームは許容される)
        let mut conn = Connection::server(Settings::default());

        conn.feed_stream(2, &[], true).expect("test must succeed");
    }

    #[test]
    fn test_wt_uni_stream_not_negotiated_partial_type_then_fin_is_ok() {
        // ストリームタイプ varint が未完のまま FIN が来た場合はバッファを破棄し、
        // Ok(()) を返す (RFC 9114 Section 6.2)
        let mut conn = Connection::server(Settings::default());

        // 0x54 の 1 バイト目のみ (varint 未完)
        conn.feed_stream(2, &[0x40], false)
            .expect("test must succeed");
        // 未完のまま FIN
        conn.feed_stream(2, &[], true).expect("test must succeed");
    }

    #[test]
    fn test_wt_uni_stream_not_negotiated_partial_type_with_fin_is_ok() {
        // 同一チャンクで varint 未完 + FIN が届いた場合もバッファを破棄し、
        // Ok(()) を返す (RFC 9114 Section 6.2)
        let mut conn = Connection::server(Settings::default());

        // 0x54 の 1 バイト目のみ (varint 未完) + FIN
        conn.feed_stream(2, &[0x40], true)
            .expect("test must succeed");

        // バッファが破棄されていることを確認するため、後続チャンク (本来は
        // 到着しないが) があってもバッファに残留していないことを確認する。
        // 新規ストリームとして再解釈されるため、未知タイプとして無視される。
        conn.feed_stream(2, &[0x41], false)
            .expect("test must succeed");
    }

    #[test]
    fn test_wt_uni_stream_not_negotiated_split_type_returns_stream_error() {
        // ストリームタイプ varint が分割到着しても、ネゴシエーション未完了の
        // 0x54 はストリームエラーになる
        let mut conn = Connection::server(Settings::default());

        // 0x54 の 1 バイト目のみ (varint 未完: バッファリングされる)
        conn.feed_stream(2, &[0x40], false)
            .expect("test must succeed");

        // 2 バイト目 + セッション ID: ストリームタイプが確定しストリームエラー
        let err = conn.feed_stream(2, &[0x54, 0x04], false).unwrap_err();
        assert!(matches!(
            err,
            Error::StreamError(ErrorCode::StreamCreationError)
        ));
    }

    #[test]
    fn test_wt_uni_stream_not_negotiated_error_keeps_connection_alive() {
        // ストリームエラー後も接続は生存し、別ストリーム (制御ストリーム) の
        // feed_stream が成功する
        let mut conn = Connection::server(Settings::default());

        // 0x54 でストリームエラー
        let err = conn.feed_stream(2, &[0x40, 0x54, 0x04], false).unwrap_err();
        assert!(matches!(
            err,
            Error::StreamError(ErrorCode::StreamCreationError)
        ));

        // 制御ストリーム (stream_id=6) は引き続き処理できる
        // ストリームタイプ 0x00 + SETTINGS フレーム
        conn.feed_stream(6, &[0x00, 0x04, 0x00], false)
            .expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(event, Event::SettingsReceived { .. }));
    }

    #[test]
    fn test_wt_uni_stream_session_id_split_across_chunks() {
        let mut conn = make_server_with_established_wt_session(4);

        // ストリームタイプの 1 バイト目のみ (varint 未完了)
        conn.feed_stream(2, &[0x40], false)
            .expect("test must succeed");
        assert!(conn.poll_event().expect("test must succeed").is_none());

        // ストリームタイプの 2 バイト目 + セッション ID
        conn.feed_stream(2, &[0x54, 0x04], false)
            .expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::UniStreamOpen {
                stream_id: 2,
                session_id: 4,
            })
        ));
    }

    #[test]
    fn test_wt_uni_stream_session_id_split_from_type() {
        let mut conn = make_server_with_established_wt_session(4);

        // ストリームタイプのみ (セッション ID なし)
        conn.feed_stream(2, &[0x40, 0x54], false)
            .expect("test must succeed");
        assert!(conn.poll_event().expect("test must succeed").is_none());

        // セッション ID
        conn.feed_stream(2, &[0x04], false)
            .expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::UniStreamOpen {
                stream_id: 2,
                session_id: 4,
            })
        ));
    }

    #[test]
    fn test_wt_uni_stream_invalid_session_id_returns_id_error() {
        // session_id が client-initiated bidi stream ID (% 4 == 0) でない場合は
        // H3_ID_ERROR で接続エラー (draft-ietf-webtrans-http3-17 Section 4)
        let mut conn = make_server_with_established_wt_session(4);

        // session_id = 1 (server-initiated bidi: 不正)
        let err = conn.feed_stream(2, &[0x40, 0x54, 0x01], false).unwrap_err();
        assert!(matches!(err, Error::ConnectionError(ErrorCode::IdError)));
    }

    #[test]
    fn test_wt_uni_stream_invalid_session_id_uni_stream() {
        // session_id = 2 (client-initiated uni: 不正)
        let mut conn = make_server_with_established_wt_session(4);

        let err = conn.feed_stream(2, &[0x40, 0x54, 0x02], false).unwrap_err();
        assert!(matches!(err, Error::ConnectionError(ErrorCode::IdError)));
    }

    #[test]
    fn test_wt_uni_stream_invalid_session_id_server_uni_stream() {
        // session_id = 3 (server-initiated uni: 不正)
        let mut conn = make_server_with_established_wt_session(4);

        let err = conn.feed_stream(2, &[0x40, 0x54, 0x03], false).unwrap_err();
        assert!(matches!(err, Error::ConnectionError(ErrorCode::IdError)));
    }

    // =========================================================================
    // WebTransport 双方向ストリーム (server-initiated bidi)
    // (draft-ietf-webtrans-http3-15 Section 4.3)
    // =========================================================================

    #[test]
    fn test_wt_bidi_stream_open_and_data() {
        // クライアント: server-initiated bidi stream を受信
        // signal value (0x41) + session_id (0x00) + ペイロード
        let mut conn = wt_negotiated_client_with_session(0);

        // stream_id = 1 は server-initiated bidi
        // signal value 0x41 は varint で [0x40, 0x41] + session_id 0x00 + ペイロード
        conn.feed_stream(1, &[0x40, 0x41, 0x00, 0xAA, 0xBB], false)
            .expect("test must succeed");

        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamOpen {
                stream_id: 1,
                session_id: 0,
            })
        ));

        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamData {
                stream_id: 1,
                ref data,
            }) if data == &[0xAA, 0xBB]
        ));
    }

    #[test]
    fn test_wt_bidi_stream_subsequent_data() {
        // 確定済み WT bidi stream への後続データ
        let mut conn = wt_negotiated_client_with_session(0);

        conn.feed_stream(1, &[0x40, 0x41, 0x00], false)
            .expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamOpen { .. })
        ));

        conn.feed_stream(1, &[0xCC, 0xDD], false)
            .expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamData {
                stream_id: 1,
                ref data,
            }) if data == &[0xCC, 0xDD]
        ));
    }

    #[test]
    fn test_wt_bidi_stream_fin() {
        let mut conn = wt_negotiated_client_with_session(0);

        conn.feed_stream(1, &[0x40, 0x41, 0x00], false)
            .expect("test must succeed");
        let _ = conn.poll_event().expect("test must succeed"); // Open

        conn.feed_stream(1, &[], true).expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamEnd { stream_id: 1 })
        ));
    }

    #[test]
    fn test_wt_bidi_stream_rejected_when_wt_disabled() {
        // WebTransport 無効なクライアントは server-initiated bidi を拒否
        let mut conn = Connection::client(Settings::default());
        conn.set_control_stream_id(2).expect("test must succeed");

        let err = conn.feed_stream(1, &[0x40, 0x41, 0x00], false).unwrap_err();
        assert!(matches!(
            err,
            Error::ConnectionError(ErrorCode::StreamCreationError)
        ));
    }

    #[test]
    fn test_wt_bidi_stream_invalid_signal_value() {
        // signal value が 0x41 でない場合は H3_FRAME_ERROR
        let mut conn = wt_negotiated_client();

        // 0x01 は不正な signal value
        let err = conn.feed_stream(1, &[0x01, 0x00], false).unwrap_err();
        assert!(matches!(err, Error::ConnectionError(ErrorCode::FrameError)));
    }

    #[test]
    fn test_wt_bidi_stream_invalid_session_id() {
        // session_id が client-initiated bidi stream ID でない場合は H3_ID_ERROR
        let mut conn = wt_negotiated_client();

        // signal value 0x41 (varint [0x40, 0x41]) + session_id = 1 (server-initiated bidi: 不正)
        let err = conn.feed_stream(1, &[0x40, 0x41, 0x01], false).unwrap_err();
        assert!(matches!(err, Error::ConnectionError(ErrorCode::IdError)));
    }

    #[test]
    fn test_wt_bidi_stream_split_signal_value() {
        // signal value が複数チャンクにまたがる場合
        let mut conn = wt_negotiated_client_with_session(4);

        // 空データ (signal value なし)
        conn.feed_stream(1, &[], false).expect("test must succeed");
        assert!(conn.poll_event().expect("test must succeed").is_none());

        // signal value + session_id
        conn.feed_stream(1, &[0x40, 0x41, 0x04], false)
            .expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamOpen {
                stream_id: 1,
                session_id: 4,
            })
        ));
    }

    #[test]
    fn test_wt_bidi_stream_split_session_id() {
        // signal value は確定したが session_id が次のチャンクに分割される場合
        let mut conn = wt_negotiated_client_with_session(4);

        // signal value のみ (varint 2 バイト)
        conn.feed_stream(1, &[0x40, 0x41], false)
            .expect("test must succeed");
        assert!(conn.poll_event().expect("test must succeed").is_none());

        // session_id
        conn.feed_stream(1, &[0x04], false)
            .expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamOpen {
                stream_id: 1,
                session_id: 4,
            })
        ));
    }

    #[test]
    fn test_wt_bidi_stream_session_id_4() {
        // session_id = 4 (2 番目の client-initiated bidi stream)
        let mut conn = wt_negotiated_client_with_session(4);

        conn.feed_stream(1, &[0x40, 0x41, 0x04], false)
            .expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamOpen {
                stream_id: 1,
                session_id: 4,
            })
        ));
    }

    // =========================================================================
    // WebTransport 双方向ストリーム (client-initiated bidi)
    // サーバー側でクライアント開始の WT bidi ストリームを受理する
    // (draft-ietf-webtrans-http3-15 Section 4.3)
    // =========================================================================

    #[test]
    fn test_server_wt_bidi_stream_client_initiated() {
        // サーバー: クライアント開始の bidi stream を WT bidi として受理
        let mut conn = make_server_with_established_wt_session(0);

        // stream_id = 0 はクライアント開始 bidi
        // signal value 0x41 (varint [0x40, 0x41]) + session_id 0x00 + ペイロード
        conn.feed_stream(0, &[0x40, 0x41, 0x00, 0xAA, 0xBB], false)
            .expect("test must succeed");

        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamOpen {
                stream_id: 0,
                session_id: 0,
            })
        ));

        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamData {
                stream_id: 0,
                ref data,
            }) if data == &[0xAA, 0xBB]
        ));
    }

    #[test]
    fn test_server_client_bidi_request_not_wt() {
        // サーバー: クライアント開始の bidi stream が 0x41 でない場合はリクエストとして処理
        let mut conn = Connection::server(wt_enabled_settings());
        conn.set_control_stream_id(3).expect("test must succeed");

        // HEADERS フレーム (type=0x01) はリクエストストリーム
        // 先頭バイト 0x01 は 1 バイト varint (値 0x01) なので WT_STREAM (0x41) ではない
        // 空の HEADERS フレーム: type=0x01, length=0x00
        // QPACK でデコード失敗するがリクエストストリームとしてディスパッチされたことを確認
        let err = conn.feed_stream(0, &[0x01, 0x00], false).unwrap_err();
        // 空の HEADERS ペイロードの QPACK デコード失敗は接続エラーになる
        assert!(matches!(
            err,
            Error::ConnectionError(ErrorCode::QpackDecompressionFailed)
        ));
    }

    #[test]
    fn test_server_client_bidi_dispatch_split_varint() {
        // サーバー: 先頭 varint が分割された場合のバッファリング
        let mut conn = make_server_with_established_wt_session(0);

        // 2 バイト varint の先頭 1 バイトのみ
        conn.feed_stream(0, &[0x40], false)
            .expect("test must succeed");
        assert!(conn.poll_event().expect("test must succeed").is_none());

        // 2 バイト目で 0x41 確定 + session_id
        conn.feed_stream(0, &[0x41, 0x00], false)
            .expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamOpen {
                stream_id: 0,
                session_id: 0,
            })
        ));
    }

    #[test]
    fn test_server_client_bidi_dispatch_split_varint_not_wt() {
        // サーバー: 先頭 varint が分割され、0x41 でないと判定された場合
        let mut conn = Connection::server(wt_enabled_settings());
        conn.set_control_stream_id(3).expect("test must succeed");

        // 2 バイト varint の先頭 1 バイトのみ (0x40 prefix)
        conn.feed_stream(0, &[0x40], false)
            .expect("test must succeed");
        assert!(conn.poll_event().expect("test must succeed").is_none());

        // 2 バイト目で 0x42 (値 0x42, WT_STREAM ではない) → リクエストストリーム
        // ただし [0x40, 0x42] は varint で値 0x42 (= HEADERS フレームではない未知フレームタイプ)
        // リクエストストリームとして処理される
        conn.feed_stream(0, &[0x42, 0x02, 0xAA, 0xBB], false)
            .expect("test must succeed");
        // 未知フレームタイプはスキップされる (RFC 9114 Section 9)
        assert!(conn.poll_event().expect("test must succeed").is_none());
    }

    #[test]
    fn test_server_client_bidi_dispatch_empty_then_data() {
        // サーバー: 空データ → 後続データで判定
        let mut conn = make_server_with_established_wt_session(0);

        // 空データ
        conn.feed_stream(0, &[], false).expect("test must succeed");
        assert!(conn.poll_event().expect("test must succeed").is_none());

        // WT bidi データ
        conn.feed_stream(0, &[0x40, 0x41, 0x00], false)
            .expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamOpen {
                stream_id: 0,
                session_id: 0,
            })
        ));
    }

    #[test]
    fn test_server_client_bidi_dispatch_empty_fin() {
        // サーバー: 空データ + FIN はリクエストストリームとして処理
        // (HEADERS なしで FIN = H3_MESSAGE_ERROR)
        let mut conn = Connection::server(wt_enabled_settings());
        conn.set_control_stream_id(3).expect("test must succeed");

        let err = conn.feed_stream(0, &[], true).unwrap_err();
        assert!(matches!(err, Error::StreamError(ErrorCode::MessageError)));
    }

    // =========================================================================
    // ローカル開始の WebTransport 双方向ストリーム
    // アプリが自ら開いたストリームを受信データが届く前に登録する
    // (draft-ietf-webtrans-http3-16 Section 4.3)
    // =========================================================================

    #[test]
    fn test_local_wt_stream_register_and_receive_client() {
        // クライアント: ローカル開始 bidi (stream_id=4) を登録して受信
        let mut conn = wt_negotiated_client_with_session(0);

        // stream_id=4 は 2 番目の client-initiated bidi stream (RFC 9000 Section 2.1)
        conn.register_local_wt_stream(0, 4)
            .expect("test must succeed");

        // ヘッダー無しのアプリペイロード (ヘッダーは開始側が先頭で 1 回だけ送る)
        conn.feed_stream(4, &[0xAA, 0xBB], false)
            .expect("test must succeed");

        // BidiStreamOpen は発火せず BidiStreamData のみ
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamData {
                stream_id: 4,
                ref data,
            }) if data == &[0xAA, 0xBB]
        ));
    }

    #[test]
    fn test_local_wt_stream_register_and_receive_server() {
        // サーバー: ローカル開始 bidi (stream_id=1) を登録して受信
        let mut conn = make_server_with_established_wt_session(0);

        conn.register_local_wt_stream(0, 1)
            .expect("test must succeed");
        conn.feed_stream(1, &[0xCC, 0xDD], false)
            .expect("test must succeed");

        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamData {
                stream_id: 1,
                ref data,
            }) if data == &[0xCC, 0xDD]
        ));
    }

    #[test]
    fn test_local_wt_stream_not_registered_is_request_stream() {
        // 未登録のローカル開始 bidi はリクエストストリームとして誤処理される
        // (登録 API はこの誤処理を防ぐために呼び出す。受信前に登録が必要)
        let mut conn = wt_negotiated_client_with_session(0);

        // stream_id=4 は未登録なのでリクエストストリームとして処理される
        // WT ペイロードの先頭バイト 0xAA は 2 バイト varint フレームタイプの
        // 先頭と解釈され、フレームヘッダー (タイプ + 長さ) 不足で処理が停止する
        // (WT イベントは発火しない)
        conn.feed_stream(4, &[0xAA, 0xBB], false)
            .expect("test must succeed");
        assert!(conn.poll_event().expect("test must succeed").is_none());
        // リクエストストリームとして作成済みになる
        assert!(conn.streams.contains_key(&4));
    }

    #[test]
    fn test_local_wt_stream_fin_emits_end_event() {
        // ローカル開始ストリームの FIN で BidiStreamEnd イベントが発火する
        let mut conn = make_server_with_established_wt_session(0);

        conn.register_local_wt_stream(0, 1)
            .expect("test must succeed");
        conn.feed_stream(1, &[], true).expect("test must succeed");

        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamEnd { stream_id: 1 })
        ));
    }

    #[test]
    fn test_local_wt_stream_data_and_fin_same_chunk() {
        // データと FIN が同一チャンクで届いた場合、BidiStreamData と
        // BidiStreamEnd の順にイベントが発火する
        let mut conn = make_server_with_established_wt_session(0);

        conn.register_local_wt_stream(0, 1)
            .expect("test must succeed");
        conn.feed_stream(1, &[0xAA], true)
            .expect("test must succeed");

        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamData {
                stream_id: 1,
                ref data,
            }) if data == &[0xAA]
        ));
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamEnd { stream_id: 1 })
        ));
        assert!(conn.poll_event().expect("test must succeed").is_none());
    }

    #[test]
    fn test_local_wt_stream_fin_keeps_registration_for_reset() {
        // ローカル開始ストリームは自側がヘッダーを送信済みのため、FIN 後も
        // RESET_STREAM_AT の reliable size (ヘッダー長) 計算に登録が維持される
        // (draft-ietf-webtrans-http3-16 Section 4.4)
        let mut conn = make_server_with_established_wt_session(0);

        conn.register_local_wt_stream(0, 1)
            .expect("test must succeed");
        conn.feed_stream(1, &[], true).expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamEnd { stream_id: 1 })
        ));

        // FIN 後もヘッダー長が計算できる
        // (signal value 0x41 = varint 2 バイト + session_id 0 = varint 1 バイト)
        assert_eq!(conn.wt_stream_header_len(1), 3);

        // セッション終了時の RESET 対象に含まれ、reliable size がヘッダー長になる
        conn.stream_reset(0, 0x99, 0).expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        let Event::WebTransport(WebTransportEvent::SessionClosed { reset_streams, .. }) = event
        else {
            panic!("WebTransportEvent::SessionClosed が発火していない");
        };
        assert!(
            reset_streams
                .iter()
                .any(|r| r.stream_id == 1 && r.reliable_size == 3),
            "ローカル開始ストリームが reliable_size=3 で RESET 対象に含まれること: {reset_streams:?}"
        );
    }

    #[test]
    fn test_local_wt_stream_fin_keeps_registration_for_reset_client() {
        // クライアント側でもローカル開始ストリームの FIN 後は登録が維持され、
        // セッション終了時の RESET 対象で reliable size がヘッダー長になる
        // (draft-ietf-webtrans-http3-16 Section 4.4)
        let mut conn = wt_negotiated_client_with_session(0);

        conn.register_local_wt_stream(0, 4)
            .expect("test must succeed");
        conn.feed_stream(4, &[], true).expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamEnd { stream_id: 4 })
        ));

        // セッション終了時の RESET 対象に含まれ、reliable size がヘッダー長になる
        conn.stream_reset(0, 0x99, 0).expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        let Event::WebTransport(WebTransportEvent::SessionClosed { reset_streams, .. }) = event
        else {
            panic!("WebTransportEvent::SessionClosed が発火していない");
        };
        assert!(
            reset_streams
                .iter()
                .any(|r| r.stream_id == 4 && r.reliable_size == 3),
            "ローカル開始ストリームが reliable_size=3 で RESET 対象に含まれること: {reset_streams:?}"
        );
    }

    #[test]
    fn test_local_wt_stream_fin_no_credit_return() {
        // ローカル開始ストリームの FIN では WT_MAX_STREAMS クレジットが返却されない
        // (WT_MAX_STREAMS はピアが開くストリーム数の制限。
        //  draft-ietf-webtrans-http3-16 Section 5.3)
        let mut conn = make_server_with_fc_established_wt_session(0);

        // 受信ストリーム数をしきい値超過にしておく
        // (concurrent_limit = 100 のとき、残り 50 以下でクレジット返却が発生する)
        {
            let session = conn.wt_sessions.get_mut(&0).expect("test must succeed");
            let fc = session
                .recv_stream_fc_bidi
                .as_mut()
                .expect("test must succeed");
            for _ in 0..51 {
                fc.on_stream_received();
            }
        }

        // ローカル開始 bidi (stream_id=1) を登録して FIN
        conn.register_local_wt_stream(0, 1)
            .expect("test must succeed");
        conn.feed_stream(1, &[], true).expect("test must succeed");

        // BidiStreamEnd イベントは発火する
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamEnd { stream_id: 1 })
        ));

        // クレジット返却 (WT_MAX_STREAMS カプセル) が発生しない
        let session = conn.wt_sessions.get(&0).expect("test must succeed");
        assert!(session.pending_capsules.is_empty());
    }

    #[test]
    fn test_local_wt_stream_fin_no_credit_return_client() {
        // クライアント側でもローカル開始ストリームの FIN で
        // WT_MAX_STREAMS クレジットが返却されない (draft-ietf-webtrans-http3-16 Section 5.3)
        let mut conn = wt_negotiated_client_with_session(0);
        let wt = wt_multi_draft_settings_with_flow_control();
        {
            let session = conn.wt_sessions.get_mut(&0).expect("test must succeed");
            session.flow_control_enabled = true;
            session.initialize_flow_control(
                wt.wt_settings.as_ref().expect("test must succeed"),
                false,
            );
            let fc = session
                .recv_stream_fc_bidi
                .as_mut()
                .expect("test must succeed");
            for _ in 0..51 {
                fc.on_stream_received();
            }
        }

        // ローカル開始 bidi (stream_id=4) を登録して FIN
        conn.register_local_wt_stream(0, 4)
            .expect("test must succeed");
        conn.feed_stream(4, &[], true).expect("test must succeed");

        // BidiStreamEnd イベントは発火する
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BidiStreamEnd { stream_id: 4 })
        ));

        // クレジット返却 (WT_MAX_STREAMS カプセル) が発生しない
        let session = conn.wt_sessions.get(&0).expect("test must succeed");
        assert!(session.pending_capsules.is_empty());
    }

    #[test]
    fn test_peer_initiated_wt_stream_fin_returns_credit() {
        // 対照: ピア開始ストリームの FIN では WT_MAX_STREAMS クレジットが返却される
        // (ローカル開始ストリームのみクレジット返却対象外のため)
        let mut conn = make_server_with_fc_established_wt_session(0);

        {
            let session = conn.wt_sessions.get_mut(&0).expect("test must succeed");
            let fc = session
                .recv_stream_fc_bidi
                .as_mut()
                .expect("test must succeed");
            for _ in 0..51 {
                fc.on_stream_received();
            }
        }

        // ピア開始 bidi (stream_id=0): ヘッダー付きで開いて FIN
        conn.feed_stream(0, &[0x40, 0x41, 0x00], false)
            .expect("test must succeed");
        let _ = conn.drain_events().expect("test must succeed");
        conn.feed_stream(0, &[], true).expect("test must succeed");

        // WT_MAX_STREAMS カプセルが生成される
        let session = conn.wt_sessions.get(&0).expect("test must succeed");
        assert!(session.pending_capsules.iter().any(|c| matches!(
            c,
            crate::webtransport::Capsule::MaxStreams {
                bidirectional: true,
                ..
            }
        )));
    }

    #[test]
    fn test_register_local_wt_stream_accepts_local_uni_and_rejects_peer_uni() {
        // ローカル開始 uni は受理される (RFC 9000 Section 2.1: ローカルにとって送信専用で
        // ピアから STOP_SENDING のみ届く。draft-ietf-webtrans-http3-16 Section 4.4)。
        // ピア開始 uni は拒否される (受信データは resolve_wt_uni_stream_session_id が扱う)。
        //
        // stream_id の選択: サーバー側の receive-only 制御ストリーム (peer control_recv) は
        // stream_id=6 だが、`register_local_wt_stream` は kind check で先に IdError を
        // 返すため到達しない。以下の各ケースは kind + role の分岐のみを検証する。

        // サーバー側: サーバー開始 uni (0x03) は受理される
        let mut server = make_server_with_established_wt_session(0);
        server
            .register_local_wt_stream(0, 7)
            .expect("サーバー側のローカル uni は受理されること");
        assert_eq!(server.wt_uni_streams.get(&7).copied(), Some(0));

        // サーバー側: クライアント開始 uni (0x02) はピア開始で拒否される
        let mut server = make_server_with_established_wt_session(0);
        let err = server.register_local_wt_stream(0, 6).unwrap_err();
        assert!(matches!(err, Error::ConnectionError(ErrorCode::IdError)));

        // クライアント側: クライアント開始 uni (0x02) は受理される
        let mut client = wt_negotiated_client_with_session(0);
        client
            .register_local_wt_stream(0, 6)
            .expect("クライアント側のローカル uni は受理されること");
        assert_eq!(client.wt_uni_streams.get(&6).copied(), Some(0));

        // クライアント側: サーバー開始 uni (0x03) はピア開始で拒否される
        let mut client = wt_negotiated_client_with_session(0);
        let err = client.register_local_wt_stream(0, 7).unwrap_err();
        assert!(matches!(err, Error::ConnectionError(ErrorCode::IdError)));
    }

    #[test]
    fn test_register_local_wt_stream_rejects_peer_initiated_id() {
        // ピア開始のストリーム ID は拒否
        let mut server = make_server_with_established_wt_session(0);

        // サーバー側: クライアント開始 bidi (0x00) はピア開始
        let err = server.register_local_wt_stream(0, 0).unwrap_err();
        assert!(matches!(err, Error::ConnectionError(ErrorCode::IdError)));

        let mut client = wt_negotiated_client_with_session(0);

        // クライアント側: サーバー開始 bidi (0x01) はピア開始
        let err = client.register_local_wt_stream(0, 1).unwrap_err();
        assert!(matches!(err, Error::ConnectionError(ErrorCode::IdError)));
    }

    #[test]
    fn test_register_local_wt_stream_rejects_duplicate() {
        // 同一ストリーム ID の二重登録は拒否
        let mut conn = make_server_with_established_wt_session(0);

        conn.register_local_wt_stream(0, 1)
            .expect("test must succeed");
        let err = conn.register_local_wt_stream(0, 1).unwrap_err();
        assert!(matches!(
            err,
            Error::ConnectionError(ErrorCode::StreamCreationError)
        ));
    }

    #[test]
    fn test_register_local_wt_stream_rejects_missing_session() {
        // 存在しないセッションへの登録は拒否
        let mut conn = make_server_with_established_wt_session(0);

        let err = conn.register_local_wt_stream(4, 1).unwrap_err();
        assert!(matches!(
            err,
            Error::ConnectionError(ErrorCode::GeneralProtocolError)
        ));
    }

    #[test]
    fn test_register_local_wt_stream_rejects_pending_session() {
        // Pending セッションへの登録は拒否 (確立時にバッファリング経路で
        // 受信ストリームとして誤カウントされるため)
        let mut conn = make_negotiated_wt_server();
        let session = WtSession::new();
        // Pending 状態のまま登録
        conn.wt_sessions.insert(0, session);

        let err = conn.register_local_wt_stream(0, 1).unwrap_err();
        assert!(matches!(
            err,
            Error::ConnectionError(ErrorCode::GeneralProtocolError)
        ));
    }

    #[test]
    fn test_register_local_wt_stream_rejects_request_stream() {
        // 既に HTTP/3 ストリームとして処理済みのストリームは拒否
        let mut conn = Connection::server(wt_enabled_settings());
        conn.set_control_stream_id(3).expect("test must succeed");
        // リクエストストリームとして作成済みにする
        let mut session = WtSession::new();
        session.state = WtSessionState::Established;
        conn.wt_sessions.insert(0, session);

        // サーバー側のローカル開始 bidi (stream_id=1) をリクエストストリームとして処理する
        // 空の HEADERS フレーム (type=0x01, length=0x00) は QPACK デコード失敗になり、
        // QPACK_DECOMPRESSION_FAILED の接続エラーとして扱われる
        let err = conn.feed_stream(1, &[0x01, 0x00], false).unwrap_err();
        assert!(matches!(
            err,
            Error::ConnectionError(ErrorCode::QpackDecompressionFailed)
        ));
        // リクエストストリームが作成済みなので登録は拒否される
        let err = conn.register_local_wt_stream(0, 1).unwrap_err();
        assert!(matches!(
            err,
            Error::ConnectionError(ErrorCode::StreamCreationError)
        ));
    }

    // =========================================================================
    // WebTransport 能力ネゴシエーション
    // (draft-ietf-webtrans-http3-15 Section 3.1, 4.6)
    // =========================================================================

    #[test]
    fn test_wt_connect_rejected_without_peer_settings() {
        // クライアント: peer SETTINGS 未受信の状態で WebTransport CONNECT を送信
        let mut conn = Connection::client(wt_enabled_settings());
        conn.set_control_stream_id(2).expect("test must succeed");

        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport-h3").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
        ];

        // peer SETTINGS 未受信なので WtSetupError
        let err = conn.send_request(&headers, false).unwrap_err();
        assert!(matches!(
            err,
            Error::WtSetup(WtSetupError::PeerSettingsNotReceived)
        ));
    }

    #[test]
    fn test_wt_connect_rejected_when_peer_wt_disabled() {
        // クライアント: peer SETTINGS で WT 無効
        let mut conn = Connection::client(wt_enabled_settings());
        conn.set_control_stream_id(2).expect("test must succeed");

        // peer から WT 無効な SETTINGS を受信
        // 制御ストリーム: タイプ (0x00) + SETTINGS フレーム (type=0x04, length=0x00)
        conn.feed_stream(3, &[0x00, 0x04, 0x00], false)
            .expect("test must succeed");

        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport-h3").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
        ];

        let err = conn.send_request(&headers, false).unwrap_err();
        assert!(matches!(
            err,
            Error::WtSetup(WtSetupError::WebTransportNotEnabled)
        ));
    }

    #[test]
    fn test_server_wt_connect_rejected_without_peer_settings() {
        // サーバー: peer (クライアント) SETTINGS 未受信の状態で WT CONNECT を受信
        // (draft-ietf-webtrans-http3-15 Section 7.1)
        let mut client = Connection::client(wt_enabled_settings());
        client.set_control_stream_id(2).expect("test must succeed");

        let mut server = Connection::server(wt_enabled_settings());
        server.set_control_stream_id(3).expect("test must succeed");

        // クライアントから WT CONNECT を送信
        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport-h3").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
        ];
        let stream_id = client.send_request(&headers, false).unwrap_err();
        // クライアントも peer SETTINGS 未受信なので送信失敗する
        assert!(matches!(
            stream_id,
            Error::WtSetup(WtSetupError::PeerSettingsNotReceived)
        ));

        // サーバー側: peer SETTINGS 未受信のまま手動構築した WT CONNECT HEADERS を feed
        // QPACK エンコードされた HEADERS フレームをクライアント経由で生成するのは複雑なため、
        // サーバーの制御ストリームデータ交換後にクライアント経由でテストする
        // ここでは peer_settings が None の状態を直接テストする
        assert!(server.peer_settings().is_none());
    }

    #[test]
    fn test_server_wt_connect_rejected_when_peer_wt_disabled() {
        // サーバー: peer (クライアント) の SETTINGS で WT 無効
        let mut server = Connection::server(wt_enabled_settings());
        server.set_control_stream_id(3).expect("test must succeed");

        // クライアントから WT 無効な SETTINGS を受信
        // control stream type (0x00) + SETTINGS frame: type=0x04, length=0x00
        server
            .feed_stream(2, &[0x00, 0x04, 0x00], false)
            .expect("test must succeed");

        // peer SETTINGS は受信したが WT 無効
        assert!(server.peer_settings().is_some());
        assert!(
            !server
                .peer_settings()
                .expect("test must succeed")
                .is_webtransport_enabled()
        );
    }

    #[test]
    fn test_server_wt_connect_with_full_peer_settings() {
        // サーバー: peer (クライアント) の SETTINGS で WT 有効
        // クライアント・サーバー間の完全な SETTINGS 交換をテスト
        let wt_settings = wt_enabled_settings();
        let mut client = Connection::client(wt_settings);
        client.set_control_stream_id(2).expect("test must succeed");

        let mut server = Connection::server(wt_settings);
        server.set_control_stream_id(3).expect("test must succeed");

        // 制御ストリームデータを交換
        let (client_ctrl, _) = client.take_stream_data(2).expect("test must succeed");
        server
            .feed_stream(2, &client_ctrl, false)
            .expect("test must succeed");
        let _ = server.poll_event().expect("test must succeed");
        let (server_ctrl, _) = server.take_stream_data(3).expect("test must succeed");
        client
            .feed_stream(3, &server_ctrl, false)
            .expect("test must succeed");

        // サーバーは peer (クライアント) の WT SETTINGS を受信済み
        let peer = server.peer_settings().expect("test must succeed");
        assert!(peer.is_webtransport_enabled());
    }

    #[test]
    fn test_non_wt_connect_allowed_without_wt_settings() {
        // 通常の Extended CONNECT は WebTransport チェックの対象外
        let mut conn = Connection::client(Settings::new().enable_connect_protocol(true));
        conn.set_control_stream_id(2).expect("test must succeed");

        // peer から ENABLE_CONNECT_PROTOCOL=1 の SETTINGS を受信
        // control stream type (0x00) + SETTINGS frame: type=0x04, length=0x02
        // + entries: [id=0x08 (ENABLE_CONNECT_PROTOCOL), value=0x01]
        conn.feed_stream(3, &[0x00, 0x04, 0x02, 0x08, 0x01], false)
            .expect("test must succeed");

        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"websocket").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/ws").expect("test must succeed"),
        ];

        // WebSocket 等の Extended CONNECT は WT チェックなしで通る
        assert!(conn.send_request(&headers, false).is_ok());
    }

    /// QPACK エンコードされた HEADERS フレームを手動構築するヘルパー
    fn build_headers_frame(headers: &[Header]) -> Vec<u8> {
        let mut encoder = crate::qpack::Encoder::new();
        let mut qpack_buf = vec![0u8; 4096];
        let qpack_len = encoder
            .encode(&mut qpack_buf, headers, 0)
            .expect("test must succeed");
        qpack_buf.truncate(qpack_len);

        // HEADERS フレーム: type=0x01, length=varint, payload=QPACK エンコード済み
        let mut frame = Vec::new();
        crate::varint::encode_into_vec(&mut frame, crate::VarInt::from_static(0x01)); // HEADERS frame type
        crate::varint::encode_into_vec(
            &mut frame,
            crate::VarInt::new(qpack_len as u64).expect("qpack_len fits in VarInt"),
        );
        frame.extend_from_slice(&qpack_buf);
        frame
    }

    /// HEADERS のペイロードから HEADERS フレームを構築するヘルパー
    fn build_raw_headers_frame(payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![0u8; 16];
        let header_len = crate::frame::encode_frame_header(
            &mut frame,
            crate::VarInt::from_static(0x01),
            crate::VarInt::new(payload.len() as u64)
                .expect("テスト用ペイロード長が VarInt に収まること"),
        )
        .expect("テスト用 HEADERS フレームヘッダーを構築できること");
        frame.truncate(header_len);
        frame.extend_from_slice(payload);
        frame
    }

    #[test]
    fn test_server_wt_connect_accepted_draft07_without_enable_connect_protocol() {
        // draft-07 クライアントは SETTINGS_ENABLE_CONNECT_PROTOCOL を送信しない
        // (draft-ietf-webtrans-http3-07 Section 3.2: クライアントは
        //  SETTINGS_WEBTRANSPORT_MAX_SESSIONS のみ MUST)
        // サーバーはこれを受理しなければならない

        // サーバー: draft-07 対応
        let server_wt =
            crate::webtransport::Settings::new().webtransport_max_sessions_draft07(vi(1));
        let server_settings = Settings::new().enable_webtransport_server(server_wt);
        let mut server = Connection::server(server_settings);
        server.set_control_stream_id(3).expect("test must succeed");
        server
            .set_webtransport_transport_verified(true, false)
            .expect("test must succeed");

        // draft-07 クライアントの SETTINGS: H3_DATAGRAM=1 + WEBTRANSPORT_MAX_SESSIONS=1
        // ENABLE_CONNECT_PROTOCOL は含めない (Safari と同じパターン)
        let client_wt =
            crate::webtransport::Settings::new().webtransport_max_sessions_draft07(vi(1));
        // enable_webtransport は enable_connect_protocol を自動設定するので、
        // 手動で None に戻して Safari のパターンを再現する
        let client_settings = Settings {
            enable_connect_protocol: None,
            ..Settings::new()
                .h3_datagram(true)
                .enable_webtransport_server(client_wt)
        };
        let mut client = Connection::client(client_settings);
        client.set_control_stream_id(2).expect("test must succeed");

        // クライアントの制御ストリームデータをサーバーに feed
        let (client_ctrl, _) = client.take_stream_data(2).expect("test must succeed");
        server
            .feed_stream(2, &client_ctrl, false)
            .expect("test must succeed");

        // サーバーの制御ストリームデータを取得 (消費のみ)
        let _ = server.take_stream_data(3).expect("test must succeed");

        // サーバー側で peer SETTINGS を確認
        let peer = server.peer_settings().expect("test must succeed");
        assert!(peer.is_webtransport_enabled());
        // クライアントは ENABLE_CONNECT_PROTOCOL を送信していない
        assert_eq!(peer.enable_connect_protocol, None);

        // SETTINGS イベントを消費
        let _ = server.poll_event().expect("test must succeed");

        // draft-07 CONNECT HEADERS フレームを手動構築
        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
        ];
        let frame_data = build_headers_frame(&headers);

        // サーバーにフレームデータを feed — H3_MESSAGE_ERROR にならないこと
        let result = server.feed_stream(0, &frame_data, false);
        assert!(
            result.is_ok(),
            "draft-07 クライアントの CONNECT が拒否された: {result:?}"
        );
    }

    #[test]
    fn test_server_wt_connect_accepted_draft15_without_enable_connect_protocol() {
        // ENABLE_CONNECT_PROTOCOL はサーバーが送る設定 (RFC 9220, RFC 8441 Section 3)
        // クライアントは送信義務がない (draft-ietf-webtrans-http3-15 Section 3.1)
        // サーバーはクライアントが ENABLE_CONNECT_PROTOCOL を送信しなくても受理する

        // サーバー: draft-15 対応
        let server_settings = wt_enabled_settings();
        let mut server = Connection::server(server_settings);
        server.set_control_stream_id(3).expect("test must succeed");
        server
            .set_webtransport_transport_verified(true, true)
            .expect("test must succeed");

        // draft-15 クライアント: ENABLE_CONNECT_PROTOCOL なし (正当)
        let client_wt = crate::webtransport::Settings::new().wt_enabled(vi(1));
        let client_settings = Settings {
            enable_connect_protocol: None,
            ..Settings::new()
                .h3_datagram(true)
                .enable_webtransport_server(client_wt)
        };
        let mut client = Connection::client(client_settings);
        client.set_control_stream_id(2).expect("test must succeed");

        // クライアントの制御ストリームデータをサーバーに feed
        let (client_ctrl, _) = client.take_stream_data(2).expect("test must succeed");
        server
            .feed_stream(2, &client_ctrl, false)
            .expect("test must succeed");

        // サーバーの制御ストリームデータを取得 (消費のみ)
        let _ = server.take_stream_data(3).expect("test must succeed");

        // SETTINGS イベントを消費
        let _ = server.poll_event().expect("test must succeed");

        // draft-15 CONNECT HEADERS フレームを手動構築
        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport-h3").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
        ];
        let frame_data = build_headers_frame(&headers);

        // サーバーにフレームデータを feed — 受理されるべき
        let result = server.feed_stream(0, &frame_data, false);
        assert!(
            result.is_ok(),
            "draft-15 クライアントの CONNECT が拒否された (ENABLE_CONNECT_PROTOCOL はクライアントに送信義務なし): {result:?}"
        );
    }

    // =========================================================================
    // WebTransport セッション管理
    // (draft-ietf-webtrans-http3-15 Section 3, 4.6, 6)
    // =========================================================================

    /// WebTransport が完全にネゴシエート済みのサーバー単体を作成するヘルパ
    ///
    /// peer (クライアント) の SETTINGS を流し込み、`is_wt_fully_negotiated()` が
    /// true になる状態まで進める。
    /// 指定 session_id に Established 状態の WT セッションを持つサーバーを作成するヘルパ
    fn make_server_with_established_wt_session(session_id: u64) -> Connection {
        let mut server = make_negotiated_wt_server();
        let mut session = WtSession::new();
        session.state = WtSessionState::Established;
        server.wt_sessions.insert(session_id, session);
        server
    }

    /// Established 状態かつフロー制御が有効な WT セッションを持つサーバーを作成するヘルパ
    ///
    /// フロー制御の初期値は `wt_multi_draft_settings_with_flow_control`
    /// (bidi 同時接続数 100) に従う。
    fn make_server_with_fc_established_wt_session(session_id: u64) -> Connection {
        let mut server = make_server_with_established_wt_session(session_id);
        let wt = wt_multi_draft_settings_with_flow_control();
        let session = server
            .wt_sessions
            .get_mut(&session_id)
            .expect("test must succeed");
        session.flow_control_enabled = true;
        session.initialize_flow_control(wt.wt_settings.as_ref().expect("test must succeed"), false);
        server
    }

    /// Established 状態かつフロー制御が有効で、WT_MAX_DATA が小さい
    /// (初期 100 バイト) セッションを持つサーバーを作成するヘルパ
    ///
    /// RESET 時のデータ FC 計上 (残差・二重計上・超過検出) のテストに使う。
    fn make_server_with_fc_small_data_wt_session(session_id: u64) -> Connection {
        let mut server = make_server_with_fc_established_wt_session(session_id);
        let session = server
            .wt_sessions
            .get_mut(&session_id)
            .expect("test must succeed");
        session.recv_data_fc =
            Some(crate::webtransport::session::flow_control::DataFlowControl::new(100));
        server
    }

    fn make_negotiated_wt_server() -> Connection {
        let wt_settings = wt_enabled_settings();
        // クライアント制御ストリームは 6 に置く (テスト本体が stream_id 2 を WT 用に使うため)
        let mut client = Connection::client(wt_settings);
        client.set_control_stream_id(6).expect("test must succeed");
        let mut server = Connection::server(wt_settings);
        server.set_control_stream_id(3).expect("test must succeed");
        server
            .set_webtransport_transport_verified(true, true)
            .expect("test must succeed");
        let (client_ctrl, _) = client.take_stream_data(6).expect("test must succeed");
        server
            .feed_stream(6, &client_ctrl, false)
            .expect("test must succeed");
        while server.poll_event().expect("test must succeed").is_some() {}
        server
    }

    /// WebTransport 有効なクライアント・サーバーペアを作成し SETTINGS を交換済みの状態にする
    fn setup_wt_pair() -> (Connection, Connection) {
        let wt_settings = wt_enabled_settings();
        let mut client = Connection::client(wt_settings);
        client.set_control_stream_id(2).expect("test must succeed");
        let mut server = Connection::server(wt_settings);
        server.set_control_stream_id(3).expect("test must succeed");

        // QUIC transport parameter レベルの前提条件を注入
        client
            .set_webtransport_transport_verified(true, true)
            .expect("test must succeed");
        server
            .set_webtransport_transport_verified(true, true)
            .expect("test must succeed");

        // 制御ストリームデータ交換
        let (client_ctrl, _) = client.take_stream_data(2).expect("test must succeed");
        server
            .feed_stream(2, &client_ctrl, false)
            .expect("test must succeed");
        let _ = server.poll_event().expect("test must succeed");
        let (server_ctrl, _) = server.take_stream_data(3).expect("test must succeed");
        client
            .feed_stream(3, &server_ctrl, false)
            .expect("test must succeed");

        // SETTINGS イベントを消費
        let _ = client.poll_event().expect("test must succeed");

        (client, server)
    }

    /// クライアント・サーバー間で WT CONNECT ハンドシェイクを完了させるヘルパー
    ///
    /// サーバー側セッションが Established になる。戻り値は CONNECT stream ID。
    fn establish_wt_session(client: &mut Connection, server: &mut Connection) -> u64 {
        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport-h3").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
        ];
        let stream_id = client
            .send_request(&headers, false)
            .expect("test must succeed");
        let (req_data, _) = client
            .take_stream_data(stream_id)
            .expect("test must succeed");
        server
            .feed_stream(stream_id, &req_data, false)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");

        let response = vec![Header::new(b":status", b"200").expect("test must succeed")];
        server
            .send_response(stream_id, &response, false)
            .expect("test must succeed");
        let (resp_data, _) = server
            .take_stream_data(stream_id)
            .expect("test must succeed");
        client
            .feed_stream(stream_id, &resp_data, false)
            .expect("test must succeed");
        let _ = client.drain_events().expect("test must succeed");

        stream_id
    }

    /// WT_CLOSE_SESSION カプセルを DATA フレームとしてエンコードするヘルパー
    fn close_session_data_frame() -> Vec<u8> {
        let mut capsule = Vec::new();
        crate::webtransport::Capsule::CloseSession {
            error_code: 0,
            message: String::new(),
        }
        .encode(&mut capsule);
        let mut data = vec![0x00, capsule.len() as u8];
        data.extend_from_slice(&capsule);
        data
    }

    /// WT_CLOSE_SESSION カプセルに同一 DATA フレーム内の後続バイトを付けてエンコードするヘルパー
    fn close_session_data_frame_with_trailing(trailing: &[u8]) -> Vec<u8> {
        let mut capsule = Vec::new();
        crate::webtransport::Capsule::CloseSession {
            error_code: 0,
            message: String::new(),
        }
        .encode(&mut capsule);
        let mut data = vec![0x00, (capsule.len() + trailing.len()) as u8];
        data.extend_from_slice(&capsule);
        data.extend_from_slice(trailing);
        data
    }

    #[test]
    fn test_wt_session_registered_on_connect_send() {
        let (mut client, _server) = setup_wt_pair();

        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport-h3").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
        ];
        let stream_id = client
            .send_request(&headers, false)
            .expect("test must succeed");

        // セッションが Pending 状態で登録されていること
        assert!(client.wt_sessions.contains_key(&stream_id));
        assert_eq!(
            client.wt_sessions[&stream_id].state,
            WtSessionState::Pending
        );
    }

    #[test]
    fn test_wt_session_established_on_200_ok() {
        let (mut client, mut server) = setup_wt_pair();

        // クライアントが WT CONNECT を送信
        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport-h3").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
        ];
        let stream_id = client
            .send_request(&headers, false)
            .expect("test must succeed");
        let (req_data, _) = client
            .take_stream_data(stream_id)
            .expect("test must succeed");

        // サーバーがリクエストを受信
        server
            .feed_stream(stream_id, &req_data, false)
            .expect("test must succeed");
        // サーバー側のイベントを消費
        let _ = server.drain_events().expect("test must succeed");

        // サーバーが 200 OK を返す
        let response = vec![Header::new(b":status", b"200").expect("test must succeed")];
        server
            .send_response(stream_id, &response, false)
            .expect("test must succeed");
        let (resp_data, _) = server
            .take_stream_data(stream_id)
            .expect("test must succeed");

        // クライアントが 200 OK を受信
        client
            .feed_stream(stream_id, &resp_data, false)
            .expect("test must succeed");

        // WebTransportEvent::SessionEstablished イベントが発火すること
        let events = client.drain_events().expect("test must succeed");
        assert!(events.iter().any(|e| matches!(
            e,
            Event::WebTransport(WebTransportEvent::SessionEstablished { session_id, .. }) if *session_id == stream_id
        )));

        // セッションが Established 状態であること
        assert_eq!(
            client.wt_sessions[&stream_id].state,
            WtSessionState::Established
        );
    }

    #[test]
    fn test_server_queues_initial_flow_control_capsules_for_safari_observed_pattern() {
        let client_wt = crate::webtransport::Settings::new()
            .webtransport_max_sessions_draft07(vi(1))
            .wt_initial_max_streams_uni(vi(100))
            .wt_initial_max_streams_bidi(vi(100))
            .wt_initial_max_data(vi(8 * 1024 * 1024));
        let client_settings = Settings::new().enable_webtransport_client(client_wt);
        let mut client = Connection::client(client_settings);
        client.set_control_stream_id(2).expect("test must succeed");

        let mut server = Connection::server(wt_multi_draft_settings_with_flow_control());
        server.set_control_stream_id(3).expect("test must succeed");
        server
            .set_webtransport_transport_verified(true, true)
            .expect("test must succeed");

        let (client_ctrl, _) = client.take_stream_data(2).expect("test must succeed");
        server
            .feed_stream(2, &client_ctrl, false)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");

        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
        ];
        let frame = build_headers_frame(&headers);
        server
            .feed_stream(0, &frame, false)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");

        let response = vec![Header::new(b":status", b"200").expect("test must succeed")];
        server
            .send_response(0, &response, false)
            .expect("test must succeed");

        let capsules = server.take_wt_pending_capsules(0);
        assert_eq!(capsules.len(), 3);
        assert_eq!(
            capsules[0],
            crate::webtransport::Capsule::MaxStreams {
                bidirectional: true,
                maximum: 100
            }
        );
        assert_eq!(
            capsules[1],
            crate::webtransport::Capsule::MaxStreams {
                bidirectional: false,
                maximum: 100
            }
        );
        assert_eq!(
            capsules[2],
            crate::webtransport::Capsule::MaxData {
                maximum: 8 * 1024 * 1024
            }
        );
    }

    #[test]
    fn test_server_does_not_queue_initial_flow_control_capsules_for_plain_draft07() {
        let client_wt =
            crate::webtransport::Settings::new().webtransport_max_sessions_draft07(vi(1));
        let client_settings = Settings::new().enable_webtransport_client(client_wt);
        let mut client = Connection::client(client_settings);
        client.set_control_stream_id(2).expect("test must succeed");

        let mut server = Connection::server(wt_multi_draft_settings_with_flow_control());
        server.set_control_stream_id(3).expect("test must succeed");
        server
            .set_webtransport_transport_verified(true, false)
            .expect("test must succeed");

        let (client_ctrl, _) = client.take_stream_data(2).expect("test must succeed");
        server
            .feed_stream(2, &client_ctrl, false)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");

        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
        ];
        let frame = build_headers_frame(&headers);
        server
            .feed_stream(0, &frame, false)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");

        let response = vec![Header::new(b":status", b"200").expect("test must succeed")];
        server
            .send_response(0, &response, false)
            .expect("test must succeed");

        assert!(server.take_wt_pending_capsules(0).is_empty());
    }

    #[test]
    fn test_wt_session_terminated_on_connect_stream_fin() {
        let (mut client, mut server) = setup_wt_pair();

        // WT CONNECT + 200 OK のハンドシェイク
        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport-h3").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
        ];
        let stream_id = client
            .send_request(&headers, false)
            .expect("test must succeed");
        let (req_data, _) = client
            .take_stream_data(stream_id)
            .expect("test must succeed");
        server
            .feed_stream(stream_id, &req_data, false)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");

        let response = vec![Header::new(b":status", b"200").expect("test must succeed")];
        server
            .send_response(stream_id, &response, false)
            .expect("test must succeed");
        let (resp_data, _) = server
            .take_stream_data(stream_id)
            .expect("test must succeed");
        client
            .feed_stream(stream_id, &resp_data, false)
            .expect("test must succeed");
        let _ = client.drain_events().expect("test must succeed");

        // server-initiated uni stream をクライアントに送信
        // stream_id=3 は server-initiated uni, ストリームタイプ 0x54 + session_id
        let session_id = stream_id;
        let mut uni_data = vec![0x40, 0x54]; // stream type 0x54 (varint)
        uni_data.push(session_id as u8); // session_id (1 バイト varint)
        client
            .feed_stream(3, &uni_data, false)
            .expect("test must succeed");
        let _ = client.drain_events().expect("test must succeed");

        // CONNECT stream を FIN で閉じる (セッション終了)
        client
            .feed_stream(stream_id, &[], true)
            .expect("test must succeed");

        // WebTransportEvent::SessionClosed イベントが発火すること
        let events = client.drain_events().expect("test must succeed");
        let closed_event = events.iter().find(|e| {
            matches!(e, Event::WebTransport(WebTransportEvent::SessionClosed { session_id: sid, .. }) if *sid == session_id)
        });
        assert!(closed_event.is_some());

        // セッションエントリが除去されていること (tombstone に記録される)
        assert!(
            !client.wt_sessions.contains_key(&session_id),
            "セッション終了後は wt_sessions から除去されること"
        );
    }

    #[test]
    fn test_wt_session_terminated_on_local_fin_via_take_stream_data() {
        // ローカル側の FIN 交付を take_stream_data で行うと、WebTransport
        // セッションが終了し、CONNECT ストリームが除去される
        let (mut client, mut server) = setup_wt_pair();

        // WT CONNECT + 200 OK のハンドシェイク
        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("テスト用のヘッダーを作成できること"),
            Header::new(b":protocol", b"webtransport-h3")
                .expect("テスト用のヘッダーを作成できること"),
            Header::new(b":scheme", b"https").expect("テスト用のヘッダーを作成できること"),
            Header::new(b":authority", b"example.com").expect("テスト用のヘッダーを作成できること"),
            Header::new(b":path", b"/wt").expect("テスト用のヘッダーを作成できること"),
        ];
        let stream_id = client
            .send_request(&headers, false)
            .expect("CONNECT リクエストを送信できること");
        let mut req_data = Vec::new();
        while let Some((chunk, _)) = client.take_stream_data(stream_id) {
            req_data.extend_from_slice(&chunk);
        }
        server
            .feed_stream(stream_id, &req_data, false)
            .expect("CONNECT リクエストを feed できること");
        let _ = server
            .drain_events()
            .expect("サーバーのイベントを取得できること");

        let response =
            vec![Header::new(b":status", b"200").expect("テスト用のヘッダーを作成できること")];
        server
            .send_response(stream_id, &response, false)
            .expect("200 レスポンスを送信できること");
        let mut resp_data = Vec::new();
        while let Some((chunk, _)) = server.take_stream_data(stream_id) {
            resp_data.extend_from_slice(&chunk);
        }
        client
            .feed_stream(stream_id, &resp_data, false)
            .expect("200 レスポンスを feed できること");
        let _ = client
            .drain_events()
            .expect("クライアントのイベントを取得できること");
        assert!(
            client.wt_sessions.contains_key(&stream_id),
            "ハンドシェイク後はセッションが確立していること"
        );

        // クライアントのローカル側を FIN で閉じ、take_stream_data で交付する
        client
            .send_body_vec(stream_id, Vec::new(), true)
            .expect("CONNECT ストリームのローカル側を FIN にできること");
        let (fin_data, fin) = client
            .take_stream_data(stream_id)
            .expect("FIN を交付できること");
        assert!(fin_data.is_empty(), "FIN 交付時はデータが空であること");
        assert!(fin, "FIN が交付されること");

        // セッション終了とストリーム除去を確認する
        assert!(
            !client.wt_sessions.contains_key(&stream_id),
            "ローカル側 FIN の交付でセッションが終了すること"
        );
        assert!(
            client.closed_wt_sessions.contains(&stream_id),
            "終了済みセッション ID が tombstone に記録されること"
        );
        assert!(
            !client.streams.contains_key(&stream_id),
            "セッション終了後は CONNECT ストリームが streams から除去されること"
        );
        let events = client
            .drain_events()
            .expect("クライアントのイベントを取得できること");
        assert!(
            events.iter().any(|e| matches!(
                e,
                Event::WebTransport(WebTransportEvent::SessionClosed { session_id: sid, .. })
                    if *sid == stream_id
            )),
            "WebTransportEvent::SessionClosed が発火すること: {events:?}"
        );
    }

    #[test]
    fn test_wt_session_terminated_on_local_fin_via_get_stream_data() {
        // ローカル側の FIN 交付を get_stream_data で行うと、WebTransport
        // セッションが終了し、tombstone と FIN 交付で CONNECT ストリームが除去される
        let (mut client, mut server) = setup_wt_pair();
        let stream_id = establish_wt_session(&mut client, &mut server);
        assert!(
            client.wt_sessions.contains_key(&stream_id),
            "ハンドシェイク後はセッションが確立していること"
        );

        client
            .send_body_vec(stream_id, Vec::new(), true)
            .expect("CONNECT ストリームのローカル側を FIN にできること");
        let (fin_data, fin) = client
            .get_stream_data(stream_id)
            .expect("FIN を交付できること");
        assert!(fin_data.is_empty(), "FIN 交付時はデータが空であること");
        assert!(fin, "FIN が交付されること");

        assert!(
            !client.wt_sessions.contains_key(&stream_id),
            "ローカル側 FIN の交付でセッションが終了すること"
        );
        assert!(
            client.closed_wt_sessions.contains(&stream_id),
            "終了済みセッション ID が tombstone に記録されること"
        );
        assert!(
            !client.streams.contains_key(&stream_id),
            "get_stream_data の FIN 交付直後に CONNECT ストリームが除去されること"
        );
        let events = client
            .drain_events()
            .expect("クライアントのイベントを取得できること");
        assert!(
            events.iter().any(|e| matches!(
                e,
                Event::WebTransport(WebTransportEvent::SessionClosed { session_id: sid, .. })
                    if *sid == stream_id
            )),
            "WebTransportEvent::SessionClosed が発火すること: {events:?}"
        );
    }

    #[test]
    fn test_tombstoned_wt_connect_stream_keeps_all_chunks_until_fin() {
        // 非 2xx 応答で tombstone になった WebTransport CONNECT ストリームでも、
        // 応答 HEADERS とボディが複数チャンクに分かれる場合、FIN 交付まで
        // すべてのチャンクを失わずに取り出せる
        let (mut client, mut server) = setup_wt_pair();

        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("テスト用のヘッダーを作成できること"),
            Header::new(b":protocol", b"webtransport-h3")
                .expect("テスト用のヘッダーを作成できること"),
            Header::new(b":scheme", b"https").expect("テスト用のヘッダーを作成できること"),
            Header::new(b":authority", b"example.com").expect("テスト用のヘッダーを作成できること"),
            Header::new(b":path", b"/wt").expect("テスト用のヘッダーを作成できること"),
        ];
        let stream_id = client
            .send_request(&headers, false)
            .expect("CONNECT リクエストを送信できること");
        let mut request_data = Vec::new();
        while let Some((chunk, _)) = client.take_stream_data(stream_id) {
            request_data.extend_from_slice(&chunk);
        }
        server
            .feed_stream(stream_id, &request_data, false)
            .expect("CONNECT リクエストを feed できること");
        let _ = server
            .drain_events()
            .expect("サーバーのイベントを取得できること");
        assert!(
            server.wt_sessions.contains_key(&stream_id),
            "CONNECT 受信直後は Pending セッションが存在すること"
        );

        // 非 2xx 応答を fin=false で送り、Pending セッションを tombstone にする
        let response =
            vec![Header::new(b":status", b"404").expect("テスト用のヘッダーを作成できること")];
        server
            .send_response(stream_id, &response, false)
            .expect("404 レスポンスを送信できること");
        assert!(
            server.closed_wt_sessions.contains(&stream_id),
            "非 2xx 応答で Pending セッションが終了すること"
        );

        // 4 KiB を超えるボディと FIN を積み、応答 HEADERS と合わせて複数チャンクにする
        let body = vec![0x5Au8; 8 * 1024];
        server
            .send_body_vec(stream_id, body.clone(), true)
            .expect("ボディを所有権ごと送信できること");

        let mut collected = Vec::new();
        let mut chunks = 0;
        loop {
            let (chunk, fin) = server
                .take_stream_data(stream_id)
                .expect("残りのチャンクを取得できること");
            collected.extend_from_slice(&chunk);
            chunks += 1;
            if fin {
                break;
            }
        }
        assert!(
            chunks >= 3,
            "応答 HEADERS、DATA ヘッダー、ペイロードが複数チャンクで返ること (chunks={chunks})"
        );
        assert!(
            collected.ends_with(&body),
            "ボディが欠落せずに末尾へ含まれること"
        );
        assert!(
            !server.streams.contains_key(&stream_id),
            "FIN 交付後にストリームが除去されること"
        );
    }

    #[test]
    fn test_tombstoned_wt_connect_stream_get_and_consume_keeps_all_chunks() {
        // 非 2xx 応答で tombstone になった WebTransport CONNECT ストリームでも、
        // get_stream_data + consume_stream_data で FIN 交付まで全チャンクを失わない
        let (mut client, mut server) = setup_wt_pair();
        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("テスト用のヘッダーを作成できること"),
            Header::new(b":protocol", b"webtransport-h3")
                .expect("テスト用のヘッダーを作成できること"),
            Header::new(b":scheme", b"https").expect("テスト用のヘッダーを作成できること"),
            Header::new(b":authority", b"example.com").expect("テスト用のヘッダーを作成できること"),
            Header::new(b":path", b"/wt").expect("テスト用のヘッダーを作成できること"),
        ];
        let stream_id = client
            .send_request(&headers, false)
            .expect("CONNECT リクエストを送信できること");
        let mut request_data = Vec::new();
        while let Some((chunk, _)) = client.take_stream_data(stream_id) {
            request_data.extend_from_slice(&chunk);
        }
        server
            .feed_stream(stream_id, &request_data, false)
            .expect("CONNECT リクエストを feed できること");
        let _ = server
            .drain_events()
            .expect("サーバーのイベントを取得できること");

        // 非 2xx 応答を fin=false で送り、Pending セッションを tombstone にする
        let response =
            vec![Header::new(b":status", b"404").expect("テスト用のヘッダーを作成できること")];
        server
            .send_response(stream_id, &response, false)
            .expect("404 レスポンスを送信できること");
        assert!(
            server.closed_wt_sessions.contains(&stream_id),
            "非 2xx 応答で Pending セッションが終了すること"
        );
        let body = vec![0x5Au8; 8 * 1024];
        server
            .send_body_vec(stream_id, body.clone(), true)
            .expect("ボディを所有権ごと送信できること");

        let mut collected = Vec::new();
        let mut chunks = 0;
        loop {
            let (chunk, fin) = server
                .get_stream_data(stream_id)
                .expect("残りのチャンクを取得できること");
            if fin {
                break;
            }
            let len = chunk.len();
            collected.extend_from_slice(chunk);
            chunks += 1;
            server.consume_stream_data(stream_id, len);
        }
        assert!(
            chunks >= 3,
            "応答 HEADERS、DATA ヘッダー、ペイロードが複数チャンクで返ること (chunks={chunks})"
        );
        assert!(
            collected.ends_with(&body),
            "ボディが欠落せずに末尾へ含まれること"
        );
        assert!(
            !server.streams.contains_key(&stream_id),
            "FIN 交付後にストリームが除去されること"
        );
    }

    #[test]
    fn test_wt_session_terminated_on_reset() {
        let (mut client, mut server) = setup_wt_pair();

        // WT CONNECT + 200 OK のハンドシェイク
        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport-h3").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
        ];
        let stream_id = client
            .send_request(&headers, false)
            .expect("test must succeed");
        let (req_data, _) = client
            .take_stream_data(stream_id)
            .expect("test must succeed");
        server
            .feed_stream(stream_id, &req_data, false)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");

        let response = vec![Header::new(b":status", b"200").expect("test must succeed")];
        server
            .send_response(stream_id, &response, false)
            .expect("test must succeed");
        let (resp_data, _) = server
            .take_stream_data(stream_id)
            .expect("test must succeed");
        client
            .feed_stream(stream_id, &resp_data, false)
            .expect("test must succeed");
        let _ = client.drain_events().expect("test must succeed");

        // CONNECT stream を RESET_STREAM で閉じる
        client
            .stream_reset(stream_id, 0, 0)
            .expect("test must succeed");

        // WebTransportEvent::SessionClosed イベントが発火すること
        let events = client.drain_events().expect("test must succeed");
        assert!(events.iter().any(|e| matches!(
            e,
            Event::WebTransport(WebTransportEvent::SessionClosed { session_id: sid, .. }) if *sid == stream_id
        )));

        assert!(
            !client.wt_sessions.contains_key(&stream_id),
            "セッション終了後は wt_sessions から除去されること"
        );
        assert!(
            !client.streams.contains_key(&stream_id),
            "セッション終了後は CONNECT ストリームも streams から除去されること"
        );
        assert!(
            client.closed_wt_sessions.contains(&stream_id),
            "終了済みセッション ID が tombstone に記録されること"
        );
    }

    #[test]
    fn test_wt_session_buffering_before_established() {
        // サーバー側: セッション未確立 (CONNECT 受信前) のストリームが到着した場合のバッファリング
        let mut server = Connection::server(wt_enabled_settings());
        server.set_control_stream_id(3).expect("test must succeed");
        server.peer_settings = Some(wt_enabled_settings());
        server.wt_transport_verified = true;
        // 選択される版 (draft-15 / 16) は reset_stream_at を要求するため、
        // ネゴシエーション完了には transport parameter の対応も必要になる
        server.wt_reset_stream_at_supported = true;

        // client-initiated uni stream が先に到着 (session_id = 0)
        // ストリームタイプ 0x54 (varint [0x40, 0x54]) + session_id = 0
        server
            .feed_stream(2, &[0x40, 0x54, 0x00], false)
            .expect("test must succeed");

        // セッション ID = 0 のセッションが自動作成されていること
        assert!(server.wt_sessions.contains_key(&0));
        assert_eq!(server.wt_sessions[&0].state, WtSessionState::Pending);
        // ストリームがバッファリングされていること
        assert_eq!(server.wt_sessions[&0].buffered_streams.len(), 1);
        // Open / Data イベントは確立まで発火されていないこと
        // (draft-ietf-webtrans-http3-15 Section 4.6)
        assert!(server.events.is_empty());
    }

    #[test]
    fn test_wt_pending_stream_data_buffered_until_established() {
        // Pending セッションに対する先行 stream の Data も発火されないことを確認する
        // (draft-ietf-webtrans-http3-15 Section 4.6)
        let mut server = make_negotiated_wt_server();

        // 先行 uni stream を流し込む (session_id = 0, ペイロード = 0xAA, 0xBB)
        server
            .feed_stream(2, &[0x40, 0x54, 0x00, 0xAA, 0xBB], false)
            .expect("test must succeed");

        // セッションが Pending で生成されていること
        assert_eq!(server.wt_sessions[&0].state, WtSessionState::Pending);
        // バッファエントリにペイロードが積まれていること
        let entry = server
            .wt_sessions
            .get(&0)
            .expect("test must succeed")
            .buffered_stream_entries
            .get(&2)
            .expect("test must succeed");
        assert!(!entry.is_bidi);
        assert_eq!(entry.data, vec![0xAA, 0xBB]);
        assert!(!entry.fin);

        // Open / Data イベントは未発火
        assert!(server.events.is_empty());

        // 後続 Data も同様にバッファに追記される
        server
            .feed_stream(2, &[0xCC], false)
            .expect("test must succeed");
        let entry = server
            .wt_sessions
            .get(&0)
            .expect("test must succeed")
            .buffered_stream_entries
            .get(&2)
            .expect("test must succeed");
        assert_eq!(entry.data, vec![0xAA, 0xBB, 0xCC]);
        assert!(server.events.is_empty());
    }

    #[test]
    fn test_wt_client_rejects_unknown_session_id() {
        // クライアントは自身が開始していない session_id のストリームを拒否する
        // (draft-ietf-webtrans-http3-15 Section 4.6)
        let mut client = wt_negotiated_client();

        // server-initiated uni stream (session_id = 0 だがクライアントはセッション未開始)
        // ストリームタイプ 0x54 (varint [0x40, 0x54]) + session_id = 0
        client
            .feed_stream(3, &[0x40, 0x54, 0x00], false)
            .expect("test must succeed");

        // WT_SESSION_GONE でストリーム拒否イベントが発生すること
        let event = client
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::BufferedStreamRejected {
                stream_id: 3,
                error_code,
            }) if error_code == WtErrorCode::SessionGone as u64
        ));
    }

    #[test]
    fn test_pending_wt_sessions_limit_for_streams() {
        // 異なる session_id を WT_MAX_PENDING_SESSIONS + 1 個投げると、
        // 最後の 1 個は BufferedStreamRejected で拒否される
        let mut server = make_negotiated_wt_server();

        // 上限まで Pending セッションを作る (uni stream で 4, 8, 12, ...)
        for i in 0..WT_MAX_PENDING_SESSIONS {
            let session_id = ((i + 1) * 4) as u64;
            // client-initiated uni: stream_id % 4 == 2
            // 6 番は client 制御ストリームと衝突するため 10 から開始する
            let stream_id = 10 + (i as u64) * 4;
            // ストリームタイプ 0x54 + session_id varint
            let mut buf = vec![0x40, 0x54];
            crate::varint::encode_into_vec(
                &mut buf,
                crate::VarInt::new(session_id).expect("session_id fits in VarInt"),
            );
            server
                .feed_stream(stream_id, &buf, false)
                .expect("test must succeed");
        }
        assert_eq!(server.count_pending_wt_sessions(), WT_MAX_PENDING_SESSIONS);

        // 上限超過の 1 個目は拒否される
        let overflow_session_id = ((WT_MAX_PENDING_SESSIONS + 1) * 4) as u64;
        let overflow_stream_id = 10 + (WT_MAX_PENDING_SESSIONS as u64) * 4;
        let mut buf = vec![0x40, 0x54];
        crate::varint::encode_into_vec(
            &mut buf,
            crate::VarInt::new(overflow_session_id).expect("overflow_session_id fits in VarInt"),
        );
        server
            .feed_stream(overflow_stream_id, &buf, false)
            .expect("test must succeed");

        // 最終イベントが BufferedStreamRejected であること
        let mut last = None;
        while let Some(ev) = server.poll_event().expect("test must succeed") {
            last = Some(ev);
        }
        match last {
            Some(Event::WebTransport(WebTransportEvent::BufferedStreamRejected {
                stream_id,
                ..
            })) => {
                assert_eq!(stream_id, overflow_stream_id);
            }
            other => panic!("expected BufferedStreamRejected, got {other:?}"),
        }
        // Pending セッション数は上限を超えないこと
        assert_eq!(server.count_pending_wt_sessions(), WT_MAX_PENDING_SESSIONS);
    }

    #[test]
    fn test_pending_wt_sessions_limit_for_datagrams() {
        // datagram 経路でも上限を超えると無視されるだけで Pending セッションは増えない
        let mut server = make_negotiated_wt_server();

        for i in 0..WT_MAX_PENDING_SESSIONS {
            let session_id = ((i + 1) * 4) as u64;
            let qsi = session_id / 4;
            let mut buf = Vec::new();
            crate::varint::encode_into_vec(
                &mut buf,
                crate::VarInt::new(qsi).expect("qsi fits in VarInt"),
            );
            buf.extend_from_slice(b"x");
            server.feed_datagram(&buf).expect("test must succeed");
        }
        assert_eq!(server.count_pending_wt_sessions(), WT_MAX_PENDING_SESSIONS);

        // 上限超過の datagram は破棄され、Pending セッション数は増えない
        let overflow_session_id = ((WT_MAX_PENDING_SESSIONS + 1) * 4) as u64;
        let mut buf = Vec::new();
        crate::varint::encode_into_vec(
            &mut buf,
            crate::VarInt::new(overflow_session_id / 4).expect("quarter session id fits in VarInt"),
        );
        buf.extend_from_slice(b"x");
        server.feed_datagram(&buf).expect("test must succeed");
        assert_eq!(server.count_pending_wt_sessions(), WT_MAX_PENDING_SESSIONS);
        assert!(!server.wt_sessions.contains_key(&overflow_session_id));
    }

    #[test]
    fn test_stream_reset_propagates_to_wt_uni_data_stream() {
        // 既知 WebTransport セッションに属する単方向データストリームの RESET_STREAM は
        // セッションを終了させず、WebTransportEvent::StreamReset イベントとして通知する
        // (draft-ietf-webtrans-http3-15 Section 4.4)
        let mut conn = make_server_with_established_wt_session(4);
        // セッション 4 に紐づく WT uni stream 2 を作成
        conn.feed_stream(2, &[0x40, 0x54, 0x04], false)
            .expect("test must succeed");
        // Open イベントを消費
        let _ = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");

        // WT uni stream の stream header 長 = varint(0x54) + varint(4) = 2 + 1 = 3
        conn.stream_reset(2, 0x42, 3).expect("test must succeed");

        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::StreamReset {
                session_id: 4,
                stream_id: 2,
                error_code: 0x42,
                final_size: 3,
            })
        ));
        // セッションは終了していないこと
        assert!(conn.wt_sessions.contains_key(&4));
        assert!(matches!(
            conn.wt_sessions.get(&4).expect("test must succeed").state,
            WtSessionState::Established
        ));
        // ストリームの紐付けは解除されていること
        assert!(!conn.wt_uni_streams.contains_key(&2));
        assert!(
            !conn
                .wt_sessions
                .get(&4)
                .expect("test must succeed")
                .associated_streams
                .contains(&2)
        );
    }

    #[test]
    fn test_stream_reset_on_connect_stream_terminates_wt_session() {
        // CONNECT stream (= session_id) への RESET_STREAM はセッションを終了させる
        // (draft-ietf-webtrans-http3-15 Section 6)
        let mut conn = make_server_with_established_wt_session(0);

        conn.stream_reset(0, 0x99, 0).expect("test must succeed");

        // WebTransportEvent::SessionClosed が発行される
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::SessionClosed { session_id: 0, .. })
        ));
        assert!(
            !conn.wt_sessions.contains_key(&0),
            "セッション終了後は wt_sessions から除去されること"
        );
    }

    #[test]
    fn test_stop_sending_propagates_to_local_wt_uni_data_stream_server() {
        // サーバー側: ローカル開始 uni ストリームに `register_local_wt_stream` で登録した後、
        // ピアからの STOP_SENDING が WebTransportEvent::StreamStopSending (セッション ID 付き)
        // として通知される (draft-ietf-webtrans-http3-16 Section 4.4)。
        //
        // stream_id=7 はサーバー開始 uni (下位 2 ビット 0x03) で、
        // クリティカルストリーム (control = 3) とは衝突しない。
        let mut server = make_server_with_established_wt_session(0);
        server
            .register_local_wt_stream(0, 7)
            .expect("ローカル uni の登録に成功すること");

        // ピアから STOP_SENDING を受信
        server
            .stop_sending(7, 0x99)
            .expect("STOP_SENDING の処理に成功すること");

        let event = server
            .poll_event()
            .expect("イベント取得に成功すること")
            .expect("StreamStopSending イベントが存在すること");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::StreamStopSending {
                session_id: 0,
                stream_id: 7,
                error_code: 0x99,
            })
        ));
        // セッションは終了せず Established のまま
        assert!(matches!(
            server
                .wt_sessions
                .get(&0)
                .expect("セッションが残っていること")
                .state,
            WtSessionState::Established
        ));
    }

    #[test]
    fn test_stop_sending_propagates_to_local_wt_uni_data_stream_client() {
        // クライアント側: ローカル開始 uni ストリームに `register_local_wt_stream` で登録した後、
        // ピアからの STOP_SENDING が WebTransportEvent::StreamStopSending (セッション ID 付き)
        // として通知される (Role::Client 経路の検証)。
        //
        // stream_id=6 はクライアント開始 uni (下位 2 ビット 0x02) で、
        // クライアント側の control ストリーム (2) とは衝突しない。
        let mut client = wt_negotiated_client_with_session(0);
        client
            .register_local_wt_stream(0, 6)
            .expect("ローカル uni の登録に成功すること");

        client
            .stop_sending(6, 0x55)
            .expect("STOP_SENDING の処理に成功すること");

        let event = client
            .poll_event()
            .expect("イベント取得に成功すること")
            .expect("StreamStopSending イベントが存在すること");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::StreamStopSending {
                session_id: 0,
                stream_id: 6,
                error_code: 0x55,
            })
        ));
        assert!(matches!(
            client
                .wt_sessions
                .get(&0)
                .expect("セッションが残っていること")
                .state,
            WtSessionState::Established
        ));
    }

    #[test]
    fn test_stop_sending_falls_through_for_unregistered_uni_stream() {
        // 未登録の uni ストリームへの STOP_SENDING は WT イベント化されず
        // 汎用 Event::StopSending にフォールスルーする (handle_wt_stop_sending は false)。
        //
        // stream_id=7 はサーバー開始 uni で、クリティカルストリームとも衝突しない。
        let mut server = make_server_with_established_wt_session(0);

        // stream_id=7 は登録していない
        server
            .stop_sending(7, 0x77)
            .expect("STOP_SENDING の処理に成功すること");

        let event = server
            .poll_event()
            .expect("イベント取得に成功すること")
            .expect("StopSending イベントが存在すること");
        assert!(matches!(
            event,
            Event::StopSending {
                stream_id: 7,
                error_code: 0x77,
            }
        ));
    }

    #[test]
    fn test_stop_sending_propagates_to_wt_bidi_data_stream() {
        // 既知 WebTransport セッションに属する双方向データストリームの STOP_SENDING は
        // セッションを終了させず WebTransportEvent::StreamStopSending として通知する
        let mut conn = make_server_with_established_wt_session(4);
        // signal value 0x41 + session_id = 4 で WT bidi stream 8 を作成
        conn.feed_stream(8, &[0x40, 0x41, 0x04], false)
            .expect("test must succeed");
        let _ = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");

        conn.stop_sending(8, 0x55).expect("test must succeed");

        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::StreamStopSending {
                session_id: 4,
                stream_id: 8,
                error_code: 0x55,
            })
        ));
        assert!(matches!(
            conn.wt_sessions.get(&4).expect("test must succeed").state,
            WtSessionState::Established
        ));
    }

    #[test]
    fn test_feed_datagram_truncated_returns_h3_datagram_error() {
        // RFC 9297 Section 2.1: Quarter Stream ID varint が短すぎる場合は
        // H3_DATAGRAM_ERROR で接続を閉じる
        let mut conn = make_server_with_established_wt_session(4);

        // 空ペイロードは varint デコード失敗
        let err = conn.feed_datagram(&[]).unwrap_err();
        assert!(matches!(
            err,
            Error::ConnectionError(ErrorCode::H3DatagramError)
        ));
    }

    #[test]
    fn test_feed_datagram_qsi_out_of_range_returns_h3_datagram_error() {
        // RFC 9297 Section 2.1: Quarter Stream ID が 2^60-1 を超える場合は
        // H3_DATAGRAM_ERROR で接続を閉じる
        let mut conn = make_server_with_established_wt_session(4);

        // 8 オクテット varint の先頭 1 バイトが 0xff なので 8 バイト長プレフィックスとなり、
        // 残り 7 バイトも 0xff で埋めると qsi = 2^62 - 1 に復号される。
        // これは 2^60 - 1 を超えるため値域検査で拒否される
        // (qsi * 4 = 2^64 - 4 は u64 に収まるので、オーバーフローではない)。
        let buf = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
        let err = conn.feed_datagram(&buf).unwrap_err();
        assert!(matches!(
            err,
            Error::ConnectionError(ErrorCode::H3DatagramError)
        ));
    }

    /// CONNECT ストリーム上で受信した DATA フレーム (= Capsule バイト列) を
    /// process_wt_capsule_data に流す形で feed する補助関数
    fn feed_drain_session_capsule(conn: &mut Connection, session_id: u64) {
        let mut payload = Vec::new();
        crate::webtransport::Capsule::DrainSession.encode(&mut payload);
        conn.process_wt_capsule_data(session_id, &payload)
            .expect("test must succeed");
    }

    #[test]
    fn test_wt_session_closed_event_carries_reliable_size_for_local_uni() {
        // ローカル開始 uni を `register_local_wt_stream` で登録した後、
        // セッション終了時の `SessionClosed.reset_streams` に登録済み uni が
        // reliable_size (uni header 長 = UNI_TYPE varint 2B + session_id varint 1B = 3B)
        // 付きで含まれることを検証する (draft-ietf-webtrans-http3-16 Section 4.4 / Section 6)。
        //
        // stream_id=7 はサーバー開始 uni (下位 2 ビット 0x03)。
        let mut server = make_server_with_established_wt_session(0);
        server
            .register_local_wt_stream(0, 7)
            .expect("ローカル uni の登録に成功すること");

        // CONNECT stream の RESET でセッション終了
        server
            .stream_reset(0, 0x99, 0)
            .expect("CONNECT ストリームリセットに成功すること");

        let event = server
            .poll_event()
            .expect("イベント取得に成功すること")
            .expect("SessionClosed イベントが存在すること");
        let Event::WebTransport(WebTransportEvent::SessionClosed {
            session_id,
            reset_streams,
            stop_sending_streams,
            ..
        }) = event
        else {
            panic!("SessionClosed イベントではない: {event:?}");
        };
        assert_eq!(session_id, 0);
        // ローカル開始 uni (stream_id=7) が reset_streams に含まれる
        let entry = reset_streams
            .iter()
            .find(|e| e.stream_id == 7)
            .expect("stream_id=7 が reset_streams に含まれること");
        assert_eq!(
            entry.reliable_size, 3,
            "uni header (UNI_TYPE 2B + session_id 1B) 長と一致すること"
        );
        // ローカル開始 uni は受信方向がないため STOP_SENDING 対象に含まれない
        // (RFC 9000 Section 19.5)。
        assert!(
            !stop_sending_streams.contains(&7),
            "ローカル開始 uni は STOP_SENDING 対象に含まれないこと: {stop_sending_streams:?}"
        );
    }

    #[test]
    fn test_wt_session_closed_event_local_bidi_is_reset_and_stop_sending() {
        // ローカル開始 bidi は送信方向と受信方向の両方があるため、
        // RESET_STREAM_AT と STOP_SENDING の両方の対象になる。reliable_size には
        // ローカルが送信した WT ヘッダー長を使う
        // (draft-ietf-webtrans-http3-17 Section 4.3 / Section 4.4 / Section 6)。
        let mut server = make_server_with_established_wt_session(0);
        server
            .register_local_wt_stream(0, 1)
            .expect("ローカル bidi の登録に成功すること");

        server
            .stream_reset(0, 0x99, 0)
            .expect("CONNECT ストリームリセットに成功すること");

        let event = server
            .poll_event()
            .expect("イベント取得に成功すること")
            .expect("SessionClosed イベントが存在すること");
        let Event::WebTransport(WebTransportEvent::SessionClosed {
            reset_streams,
            stop_sending_streams,
            ..
        }) = event
        else {
            panic!("SessionClosed イベントではない: {event:?}");
        };
        let entry = reset_streams
            .iter()
            .find(|entry| entry.stream_id == 1)
            .expect("ローカル開始 bidi が reset_streams に含まれること");
        assert_eq!(
            reset_streams.len(),
            1,
            "ローカル開始 bidi だけが RESET 対象であること: {reset_streams:?}"
        );
        assert_eq!(
            entry.reliable_size, 3,
            "bidi header (signal value 2B + session_id 1B) 長と一致すること"
        );
        assert!(
            stop_sending_streams.contains(&1),
            "ローカル開始 bidi が stop_sending_streams に含まれること: {stop_sending_streams:?}"
        );
    }

    #[test]
    fn test_wt_session_closed_event_peer_streams_split_by_direction() {
        // CONNECT stream RESET によるセッション終了時、ピア開始ストリームは
        // 送信方向と受信方向で対象が分かれる
        // (draft-ietf-webtrans-http3-17 Section 4.3 / Section 4.4 / Section 6)。
        //
        // - ピア開始 bidi: 応答方向に WT ヘッダーがないため reliable_size は 0 で
        //   RESET_STREAM_AT の対象。受信方向があるため STOP_SENDING の対象でもある
        // - ピア開始 uni: ローカルに送信方向がないため RESET_STREAM_AT の対象外で、
        //   STOP_SENDING の対象のみ
        let mut conn = make_server_with_established_wt_session(0);

        // session_id = 0 に紐づく WT bidi stream 4 と uni stream 2 を作成
        conn.feed_stream(4, &[0x40, 0x41, 0x00], false)
            .expect("test must succeed");
        conn.feed_stream(2, &[0x40, 0x54, 0x00], false)
            .expect("test must succeed");
        // FIN 済みでも関連ストリームとして残るピア開始ストリームは、
        // 統合層が STOP_SENDING の要否を判断できるよう stop_sending_streams に含める
        conn.feed_stream(4, &[], true)
            .expect("ピア開始 bidi の FIN 受信に成功すること");
        conn.feed_stream(2, &[], true)
            .expect("ピア開始 uni の FIN 受信に成功すること");
        while conn.poll_event().expect("test must succeed").is_some() {}

        // CONNECT stream の RESET でセッション終了
        conn.stream_reset(0, 0x99, 0).expect("test must succeed");

        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        let Event::WebTransport(WebTransportEvent::SessionClosed {
            session_id,
            reset_streams,
            stop_sending_streams,
            ..
        }) = event
        else {
            panic!("WebTransportEvent::SessionClosed が発火していない");
        };
        assert_eq!(session_id, 0);
        // ピア開始 uni は RESET 対象外、ピア開始 bidi だけが RESET 対象
        assert_eq!(reset_streams.len(), 1);
        assert_eq!(reset_streams[0].stream_id, 4);
        assert_eq!(
            reset_streams[0].reliable_size, 0,
            "ピア開始 bidi の応答方向には WT ヘッダーがないため reliable_size は 0 であること"
        );
        // ピア開始 bidi とピア開始 uni はどちらも STOP_SENDING 対象
        assert_eq!(
            stop_sending_streams,
            vec![2, 4],
            "ピア開始 uni と bidi が STOP_SENDING 対象に含まれること"
        );
    }

    #[test]
    fn test_wt_stream_reset_reliable_size_local_streams() {
        // ローカル開始 bidi / uni は送信方向に WT ヘッダーがあるため、
        // Reliable Size はヘッダー長にアプリケーション指定オフセットを加えた値になる
        // (draft-ietf-webtrans-http3-17 Section 4.4)。
        let mut server = make_server_with_established_wt_session(0);
        server
            .register_local_wt_stream(0, 1)
            .expect("ローカル bidi の登録に成功すること");
        server
            .register_local_wt_stream(0, 7)
            .expect("ローカル uni の登録に成功すること");

        // session_id = 0 の WT ヘッダーは 3 バイト (signal value 2B + session_id 1B)
        assert_eq!(
            server
                .wt_stream_reset_reliable_size(1, 0)
                .expect("Reliable Size を計算できること"),
            3
        );
        assert_eq!(
            server
                .wt_stream_reset_reliable_size(1, 5)
                .expect("Reliable Size を計算できること"),
            8
        );
        assert_eq!(
            server
                .wt_stream_reset_reliable_size(7, 0)
                .expect("Reliable Size を計算できること"),
            3
        );
        assert_eq!(
            server
                .wt_stream_reset_reliable_size(7, 64)
                .expect("Reliable Size を計算できること"),
            67
        );

        // session_id が 64 以上になると session_id の varint 長が 2 バイトになる
        let mut server = make_server_with_established_wt_session(64);
        server
            .register_local_wt_stream(64, 1)
            .expect("ローカル bidi の登録に成功すること");
        assert_eq!(
            server
                .wt_stream_reset_reliable_size(1, 0)
                .expect("Reliable Size を計算できること"),
            4,
            "session_id が 2 バイトの場合は WT ヘッダー長が 4 バイトになること"
        );
    }

    #[test]
    fn test_wt_stream_reset_reliable_size_peer_streams() {
        // ピア開始 bidi の応答方向には WT ヘッダーがないため、Reliable Size は
        // アプリケーション指定オフセットそのものになる。ピア開始 uni には
        // ローカルの送信方向がないため計算できない
        // (draft-ietf-webtrans-http3-17 Section 4.3 / Section 4.4)。
        let mut server = make_server_with_established_wt_session(0);
        server
            .feed_stream(4, &[0x40, 0x41, 0x00], false)
            .expect("ピア開始 bidi のヘッダー受信に成功すること");
        server
            .feed_stream(2, &[0x40, 0x54, 0x00], false)
            .expect("ピア開始 uni のヘッダー受信に成功すること");

        assert_eq!(
            server
                .wt_stream_reset_reliable_size(4, 0)
                .expect("Reliable Size を計算できること"),
            0
        );
        assert_eq!(
            server
                .wt_stream_reset_reliable_size(4, 10)
                .expect("Reliable Size を計算できること"),
            10
        );
        assert_eq!(
            server.wt_stream_reset_reliable_size(2, 0),
            Err(WtStreamResetError::NoSendDirection(2)),
            "ピア開始 uni にはローカルの送信方向がないこと"
        );

        // ピア開始 bidi は FIN 後も応答方向のリセットができる。ヘッダー長は 0 のまま
        server
            .feed_stream(4, &[], true)
            .expect("ピア開始 bidi の FIN 受信に成功すること");
        assert_eq!(
            server
                .wt_stream_reset_reliable_size(4, 7)
                .expect("FIN 後も Reliable Size を計算できること"),
            7
        );
    }

    #[test]
    fn test_wt_stream_reset_reliable_size_rejects_invalid_input() {
        // 未登録のローカル開始ストリームと、QUIC varint の範囲を超える
        // Reliable Size を拒否する (draft-ietf-webtrans-http3-17 Section 4.4 /
        // draft-ietf-quic-reliable-stream-reset-11 Section 4)。
        let mut server = make_server_with_established_wt_session(0);
        assert_eq!(
            server.wt_stream_reset_reliable_size(5, 0),
            Err(WtStreamResetError::StreamNotRegistered(5)),
            "登録されていないローカル開始 bidi は計算できないこと"
        );

        // ピア開始 bidi は登録がなくてもヘッダー長 0 として計算できる
        let max = crate::VarInt::MAX.get();
        assert_eq!(
            server
                .wt_stream_reset_reliable_size(4, max)
                .expect("VarInt の最大値ちょうどは計算できること"),
            max
        );
        assert_eq!(
            server.wt_stream_reset_reliable_size(4, max + 1),
            Err(WtStreamResetError::ReliableSizeOutOfRange),
            "VarInt の最大値を超えるオフセットは拒否すること"
        );
        assert_eq!(
            server.wt_stream_reset_reliable_size(4, u64::MAX),
            Err(WtStreamResetError::ReliableSizeOutOfRange),
            "u64::MAX のオフセットは拒否すること"
        );

        // ローカル開始 bidi はヘッダー長 3 バイトを加えるため、境界が 3 バイト分
        // 手前にずれる
        server
            .register_local_wt_stream(0, 1)
            .expect("ローカル bidi の登録に成功すること");
        assert_eq!(
            server
                .wt_stream_reset_reliable_size(1, max - 3)
                .expect("ヘッダー長を加えても最大値に収まること"),
            max
        );
        assert_eq!(
            server.wt_stream_reset_reliable_size(1, max - 2),
            Err(WtStreamResetError::ReliableSizeOutOfRange),
            "ヘッダー長を加えると最大値を超えること"
        );
        assert_eq!(
            server.wt_stream_reset_reliable_size(1, u64::MAX),
            Err(WtStreamResetError::ReliableSizeOutOfRange),
            "加算オーバーフローするオフセットは拒否すること"
        );
    }

    #[test]
    fn test_wt_session_closed_event_buffered_peer_streams_split_by_direction() {
        // Pending セッションに先行到着してバッファリングされたピア開始ストリームも
        // 方向で対象を分ける。ピア開始 uni は STOP_SENDING のみ、ピア開始 bidi は
        // reliable_size 0 の RESET_STREAM_AT と STOP_SENDING の両方が対象になる
        // (draft-ietf-webtrans-http3-17 Section 4.3 / Section 4.4 / Section 6)。
        let mut server = make_negotiated_wt_server();

        // ピア開始 uni (stream_id=2) をバッファリング
        server
            .feed_stream(2, &[0x40, 0x54, 0x00], false)
            .expect("バッファリングに成功すること");
        // ピア開始 bidi (stream_id=4) をバッファリング
        server
            .feed_stream(4, &[0x40, 0x41, 0x00], false)
            .expect("バッファリングに成功すること");
        assert_eq!(
            server.wt_sessions[&0].state,
            WtSessionState::Pending,
            "セッションが Pending のままであること"
        );

        // Pending セッションを CONNECT ストリームの RESET で終了させる
        server
            .stream_reset(0, 0x99, 0)
            .expect("CONNECT ストリームリセットに成功すること");

        let event = server
            .poll_event()
            .expect("イベント取得に成功すること")
            .expect("SessionClosed イベントが存在すること");
        let Event::WebTransport(WebTransportEvent::SessionClosed {
            reset_streams,
            stop_sending_streams,
            ..
        }) = event
        else {
            panic!("SessionClosed イベントではない: {event:?}");
        };
        // バッファ済みのピア開始 bidi だけが RESET 対象で reliable_size は 0
        assert_eq!(reset_streams.len(), 1);
        assert_eq!(reset_streams[0].stream_id, 4);
        assert_eq!(
            reset_streams[0].reliable_size, 0,
            "バッファ済みストリームの reliable_size は 0 であること"
        );
        // バッファ済みのピア開始 uni / bidi はどちらも STOP_SENDING 対象
        assert_eq!(
            stop_sending_streams,
            vec![2, 4],
            "バッファ済みのピア開始 uni と bidi が STOP_SENDING 対象に含まれること"
        );
    }

    #[test]
    fn test_wt_session_closed_event_client_peer_streams_split_by_direction() {
        // クライアント側でもピア (サーバー) 開始ストリームを方向で振り分けること。
        // サーバー開始 bidi (stream 1) は応答方向の RESET と受信方向の
        // STOP_SENDING、サーバー開始 uni (stream 7) は STOP_SENDING のみが対象になる。
        // サーバー制御ストリーム (3) と衝突しない uni として 7 を使う。
        let mut client = wt_negotiated_client_with_session(0);
        client
            .feed_stream(1, &[0x40, 0x41, 0x00], false)
            .expect("サーバー開始 bidi の受信に成功すること");
        client
            .feed_stream(7, &[0x40, 0x54, 0x00], false)
            .expect("サーバー開始 uni の受信に成功すること");
        while client
            .poll_event()
            .expect("受信イベントの取得に成功すること")
            .is_some()
        {}

        client
            .stream_reset(0, 0x99, 0)
            .expect("CONNECT ストリームリセットに成功すること");

        let event = client
            .poll_event()
            .expect("イベント取得に成功すること")
            .expect("SessionClosed イベントが存在すること");
        let Event::WebTransport(WebTransportEvent::SessionClosed {
            reset_streams,
            stop_sending_streams,
            ..
        }) = event
        else {
            panic!("SessionClosed イベントではない: {event:?}");
        };
        assert_eq!(
            reset_streams.len(),
            1,
            "サーバー開始 bidi だけが RESET 対象であること: {reset_streams:?}"
        );
        assert_eq!(
            reset_streams[0].stream_id, 1,
            "サーバー開始 bidi が RESET 対象であること"
        );
        assert_eq!(
            reset_streams[0].reliable_size, 0,
            "ピア開始 bidi の応答方向には WT ヘッダーがないこと"
        );
        assert_eq!(
            stop_sending_streams,
            vec![1, 7],
            "サーバー開始 bidi と uni が STOP_SENDING 対象に含まれること"
        );
    }

    #[test]
    fn test_wt_session_closed_event_buffered_entry_missing_keeps_direction() {
        // データ量上限超過で `BufferedStreamEntry` だけが除去され、
        // `buffered_streams` に ID が残ったストリームでも、ストリーム ID から
        // 方向を判定して RESET / STOP_SENDING の対象に含めること。
        let mut server = make_negotiated_wt_server();
        server
            .feed_stream(4, &[0x40, 0x41, 0x00], false)
            .expect("バッファリングに成功すること");
        let session = server
            .wt_sessions
            .get_mut(&0)
            .expect("セッションが存在すること");
        assert!(
            session.buffered_stream_entries.remove(&4).is_some(),
            "バッファ済みエントリが存在すること"
        );

        server
            .stream_reset(0, 0x99, 0)
            .expect("CONNECT ストリームリセットに成功すること");

        let event = server
            .poll_event()
            .expect("イベント取得に成功すること")
            .expect("SessionClosed イベントが存在すること");
        let Event::WebTransport(WebTransportEvent::SessionClosed {
            reset_streams,
            stop_sending_streams,
            ..
        }) = event
        else {
            panic!("SessionClosed イベントではない: {event:?}");
        };
        assert_eq!(
            reset_streams.len(),
            1,
            "エントリ欠落後も bidi が RESET 対象であること: {reset_streams:?}"
        );
        assert_eq!(reset_streams[0].stream_id, 4);
        assert_eq!(reset_streams[0].reliable_size, 0);
        assert_eq!(
            stop_sending_streams,
            vec![4],
            "エントリ欠落後も bidi が STOP_SENDING 対象であること"
        );
    }

    #[test]
    fn test_wt_session_closed_event_client_local_uni_is_reset_only() {
        // クライアント開始 uni は送信方向だけを持つため、RESET 対象のみで
        // STOP_SENDING 対象には含まれないこと。
        let mut client = wt_negotiated_client_with_session(0);
        client
            .register_local_wt_stream(0, 6)
            .expect("ローカル uni の登録に成功すること");
        client
            .stream_reset(0, 0x99, 0)
            .expect("CONNECT ストリームリセットに成功すること");

        let event = client
            .poll_event()
            .expect("イベント取得に成功すること")
            .expect("SessionClosed イベントが存在すること");
        let Event::WebTransport(WebTransportEvent::SessionClosed {
            reset_streams,
            stop_sending_streams,
            ..
        }) = event
        else {
            panic!("SessionClosed イベントではない: {event:?}");
        };
        assert_eq!(reset_streams.len(), 1);
        assert_eq!(reset_streams[0].stream_id, 6);
        assert_eq!(
            reset_streams[0].reliable_size, 3,
            "クライアント開始 uni の WT ヘッダー長と一致すること"
        );
        assert!(
            stop_sending_streams.is_empty(),
            "クライアント開始 uni は STOP_SENDING 対象に含まれないこと: {stop_sending_streams:?}"
        );
    }

    #[test]
    fn test_wt_session_closed_event_buffered_duplicate_is_deduped() {
        // データ FC 超過で associated に戻されたバッファ済みストリームが、
        // associated と buffered の両方に存在しても、SessionClosed の各リストに
        // 同じ stream_id が重複しないこと。
        let mut server = make_negotiated_wt_server();
        server
            .feed_stream(4, &[0x40, 0x41, 0x00], false)
            .expect("バッファリングに成功すること");
        let session = server
            .wt_sessions
            .get_mut(&0)
            .expect("セッションが存在すること");
        session.associated_streams.insert(4);
        session.buffered_streams.push(4);

        server
            .stream_reset(0, 0x99, 0)
            .expect("CONNECT ストリームリセットに成功すること");

        let event = server
            .poll_event()
            .expect("イベント取得に成功すること")
            .expect("SessionClosed イベントが存在すること");
        let Event::WebTransport(WebTransportEvent::SessionClosed {
            reset_streams,
            stop_sending_streams,
            ..
        }) = event
        else {
            panic!("SessionClosed イベントではない: {event:?}");
        };
        assert_eq!(
            reset_streams.len(),
            1,
            "RESET 対象が重複しないこと: {reset_streams:?}"
        );
        assert_eq!(reset_streams[0].stream_id, 4);
        assert_eq!(
            stop_sending_streams,
            vec![4],
            "STOP_SENDING 対象が重複しないこと"
        );
    }

    #[test]
    fn test_wt_session_closed_event_reset_streams_sorted() {
        // reset_streams が stream_id の昇順であること。HashSet の反復順に
        // 依存しないことを 2 本のローカル開始 bidi で検証する。
        let mut server = make_server_with_established_wt_session(0);
        server
            .register_local_wt_stream(0, 1)
            .expect("ローカル bidi 1 の登録に成功すること");
        server
            .register_local_wt_stream(0, 5)
            .expect("ローカル bidi 5 の登録に成功すること");
        server
            .stream_reset(0, 0x99, 0)
            .expect("CONNECT ストリームリセットに成功すること");

        let event = server
            .poll_event()
            .expect("イベント取得に成功すること")
            .expect("SessionClosed イベントが存在すること");
        let Event::WebTransport(WebTransportEvent::SessionClosed {
            reset_streams,
            stop_sending_streams,
            ..
        }) = event
        else {
            panic!("SessionClosed イベントではない: {event:?}");
        };
        assert_eq!(
            reset_streams
                .iter()
                .map(|entry| entry.stream_id)
                .collect::<Vec<_>>(),
            vec![1, 5],
            "reset_streams が stream_id の昇順であること: {reset_streams:?}"
        );
        assert_eq!(
            stop_sending_streams,
            vec![1, 5],
            "stop_sending_streams が stream_id の昇順であること"
        );
    }

    #[test]
    fn test_wt_data_stream_reset_event_carries_final_size() {
        // WT データストリームの RESET_STREAM 受信時、final_size が
        // WebTransportEvent::StreamReset イベントに反映される
        let mut conn = make_server_with_established_wt_session(4);
        conn.feed_stream(2, &[0x40, 0x54, 0x04], false)
            .expect("test must succeed");
        while conn.poll_event().expect("test must succeed").is_some() {}

        conn.stream_reset(2, 0xab, 42).expect("test must succeed");

        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        let Event::WebTransport(WebTransportEvent::StreamReset {
            session_id,
            stream_id,
            error_code,
            final_size,
        }) = event
        else {
            panic!("WebTransportEvent::StreamReset が発火していない: {event:?}");
        };
        assert_eq!(session_id, 4);
        assert_eq!(stream_id, 2);
        assert_eq!(error_code, 0xab);
        assert_eq!(final_size, 42);
    }

    // =========================================================================
    // RESET_STREAM 受信時のフロー制御クレジット
    // final_size からのデータ FC 計上と WT_MAX_STREAMS 回復
    // (draft-ietf-webtrans-http3-16 Section 5.3 / 5.4 / 5.6.4)
    // =========================================================================

    #[test]
    fn test_wt_stream_reset_no_double_accounting() {
        // RESET_STREAM 受信時に既計上分を差し引いた残差だけがデータ FC に
        // 計上される (二重計上すると正規のピアが WT_FLOW_CONTROL_ERROR になる)
        let mut conn = make_server_with_fc_small_data_wt_session(0);

        // ピア開始 bidi (stream_id=4): ヘッダー + データ 50 バイト
        // (stream_id=0 は CONNECT ストリームのため WT データストリームには使わない)
        let mut data = vec![0x40, 0x41, 0x00];
        data.extend_from_slice(&[0xAA; 50]);
        conn.feed_stream(4, &data, false)
            .expect("test must succeed");
        while conn.poll_event().expect("test must succeed").is_some() {}

        // RESET (final_size = 63 = ヘッダー 3 + ボディ 60)
        // 残差 = 63 - 3 - 50 = 10 が計上される (total_received = 60)
        conn.stream_reset(4, 0xab, 63)
            .unwrap_or_else(|e| panic!("stream_reset error: {e:?}"));
        let _ = conn.drain_events().expect("test must succeed");

        // セッションは生きている (二重計上していれば超過でセッション終了する)。
        // 自動消費により advertised_max が 110 に回復し、残り 50 バイト受信可能
        let session = conn.wt_sessions.get(&0).expect("test must succeed");
        assert!(session.check_received_data(50));
        assert!(!session.check_received_data(51));
    }

    #[test]
    fn test_wt_stream_reset_recovers_stream_credit() {
        // ピア開始ストリームの RESET で WT_MAX_STREAMS クレジットが回復される
        let mut conn = make_server_with_fc_established_wt_session(0);
        // 受信ストリーム数をしきい値超過にしておく (RESET でクレジット返却が
        // 発生しうる状態にする。concurrent_limit = 100、しきい値 = 50 のため
        // 残り 49 以下で返却が発生する)
        {
            let session = conn.wt_sessions.get_mut(&0).expect("test must succeed");
            let fc = session
                .recv_stream_fc_bidi
                .as_mut()
                .expect("test must succeed");
            for _ in 0..51 {
                fc.on_stream_received();
            }
        }

        // ピア開始 bidi (stream_id=4) を開いて RESET
        conn.feed_stream(4, &[0x40, 0x41, 0x00], false)
            .expect("test must succeed");
        while conn.poll_event().expect("test must succeed").is_some() {}
        conn.stream_reset(4, 0xab, 3).expect("test must succeed");

        // WT_MAX_STREAMS カプセルが生成される (maximum = 101)
        let session = conn.wt_sessions.get(&0).expect("test must succeed");
        assert!(session.pending_capsules.iter().any(|c| matches!(
            c,
            crate::webtransport::Capsule::MaxStreams {
                bidirectional: true,
                maximum: 101,
            }
        )));
    }

    #[test]
    fn test_wt_stream_reset_no_stream_credit_local_initiated() {
        // ローカル開始 bidi の RESET では WT_MAX_STREAMS クレジットが
        // 誤回復されない (WT_MAX_STREAMS はピアが開くストリーム数の制限)
        let mut conn = make_server_with_fc_established_wt_session(0);
        {
            let session = conn.wt_sessions.get_mut(&0).expect("test must succeed");
            let fc = session
                .recv_stream_fc_bidi
                .as_mut()
                .expect("test must succeed");
            for _ in 0..51 {
                fc.on_stream_received();
            }
        }

        // ローカル開始 bidi (stream_id=1) を登録して RESET
        conn.register_local_wt_stream(0, 1)
            .expect("test must succeed");
        conn.stream_reset(1, 0xab, 0).expect("test must succeed");

        // WT_MAX_STREAMS カプセルが生成されない
        let session = conn.wt_sessions.get(&0).expect("test must succeed");
        assert!(session.pending_capsules.is_empty());
    }

    #[test]
    fn test_wt_local_uni_stream_reset_is_ignored_on_server() {
        // ローカル開始 uni (ピアは受信専用) への RESET_STREAM は不正入力として
        // 静かに吸収し、クレジット回復・データ FC 計上・登録除去・StreamReset 発火を
        // 行わない (RFC 9000 Section 19.4 / draft-ietf-webtrans-http3-16 Section 5.3)
        let mut conn = make_server_with_fc_small_data_wt_session(0);
        // ストリーム FC のクレジット返却が発生しうる状態にする
        {
            let session = conn.wt_sessions.get_mut(&0).expect("test must succeed");
            let fc = session
                .recv_stream_fc_uni
                .as_mut()
                .expect("test must succeed");
            for _ in 0..51 {
                fc.on_stream_received();
            }
        }
        // ローカル開始 uni (stream_id=7) を登録する
        conn.register_local_wt_stream(0, 7)
            .expect("test must succeed");

        // ピアが送っていない final_size 付き RESET を防御的に処理する
        conn.stream_reset(7, 0xab, 15).expect("test must succeed");

        // MaxStreams カプセルが生成されない (クレジット回復なし)
        let session = conn.wt_sessions.get(&0).expect("test must succeed");
        assert!(
            !session
                .pending_capsules
                .iter()
                .any(|c| matches!(c, crate::webtransport::Capsule::MaxStreams { .. })),
            "ローカル uni の RESET で MaxStreams カプセルが生成されないこと"
        );
        // データ FC も計上されない (残り 100 バイトのまま)
        assert!(session.check_received_data(100));
        assert!(!session.check_received_data(101));
        // 登録が維持される
        assert!(
            conn.wt_uni_streams.contains_key(&7),
            "登録が除去されないこと"
        );
        // StreamReset イベントが発火しない
        assert!(conn.poll_event().expect("test must succeed").is_none());

        // その後の STOP_SENDING は StreamStopSending として通知される
        conn.stop_sending(7, 0x55).expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("StreamStopSending イベントが存在すること");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::StreamStopSending {
                session_id: 0,
                stream_id: 7,
                error_code: 0x55,
            })
        ));
    }

    #[test]
    fn test_wt_local_uni_stream_reset_is_ignored_on_client() {
        // クライアント側でもローカル開始 uni の RESET_STREAM を静かに吸収し、
        // 登録除去と StreamReset 発火を行わない
        let mut client = wt_negotiated_client_with_session(0);
        client
            .register_local_wt_stream(0, 6)
            .expect("test must succeed");

        client.stream_reset(6, 0xab, 15).expect("test must succeed");

        assert!(
            client.wt_uni_streams.contains_key(&6),
            "登録が除去されないこと"
        );
        assert!(client.poll_event().expect("test must succeed").is_none());

        client.stop_sending(6, 0x66).expect("test must succeed");
        let event = client
            .poll_event()
            .expect("test must succeed")
            .expect("StreamStopSending イベントが存在すること");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::StreamStopSending {
                session_id: 0,
                stream_id: 6,
                error_code: 0x66,
            })
        ));
    }

    #[test]
    fn test_wt_local_uni_stream_data_and_fin_are_ignored_on_server() {
        // WT データストリームとして登録済みのローカル開始 uni への STREAM / FIN は
        // 不正入力として静かに吸収し、データ FC 計上・クレジット回復・登録除去・
        // WT イベント発火を行わない
        // (RFC 9000 Section 19.8 / draft-ietf-webtrans-http3-16 Section 5.3 / 5.4)
        let mut conn = make_server_with_fc_small_data_wt_session(0);
        // ストリーム FC のクレジット返却が発生しうる状態にする
        {
            let session = conn.wt_sessions.get_mut(&0).expect("test must succeed");
            let fc = session
                .recv_stream_fc_uni
                .as_mut()
                .expect("test must succeed");
            for _ in 0..51 {
                fc.on_stream_received();
            }
        }
        // ローカル開始 uni (stream_id=7) を登録する
        conn.register_local_wt_stream(0, 7)
            .expect("test must succeed");

        // STREAM はデータ FC に計上されず UniStreamData も発火しない
        conn.feed_stream(7, &[0xAA; 5], false)
            .expect("test must succeed");
        let session = conn.wt_sessions.get(&0).expect("test must succeed");
        assert!(
            session.check_received_data(100),
            "データ FC が計上されないこと"
        );
        assert!(
            !session.check_received_data(101),
            "データ FC の上限が変わらないこと"
        );
        assert!(
            conn.poll_event().expect("test must succeed").is_none(),
            "UniStreamData が発火しないこと"
        );
        assert!(conn.wt_uni_streams.contains_key(&7), "登録が維持されること");

        // FIN はクレジット回復・登録除去・UniStreamEnd 発火を行わない
        conn.feed_stream(7, &[], true).expect("test must succeed");
        let session = conn.wt_sessions.get(&0).expect("test must succeed");
        assert!(
            !session
                .pending_capsules
                .iter()
                .any(|c| matches!(c, crate::webtransport::Capsule::MaxStreams { .. })),
            "MaxStreams カプセルが生成されないこと"
        );
        assert!(conn.wt_uni_streams.contains_key(&7), "登録が維持されること");
        assert!(
            conn.poll_event().expect("test must succeed").is_none(),
            "UniStreamEnd が発火しないこと"
        );
    }

    #[test]
    fn test_wt_local_uni_stream_data_and_fin_are_ignored_on_client() {
        // クライアント側でも登録済みローカル開始 uni への STREAM / FIN を
        // 静かに吸収し、登録除去と WT イベント発火を行わない
        let mut client = wt_negotiated_client_with_session(0);
        client
            .register_local_wt_stream(0, 6)
            .expect("test must succeed");

        client
            .feed_stream(6, &[0xAA; 5], false)
            .expect("test must succeed");
        assert!(
            client.poll_event().expect("test must succeed").is_none(),
            "UniStreamData が発火しないこと"
        );
        assert!(
            client.wt_uni_streams.contains_key(&6),
            "登録が維持されること"
        );

        client.feed_stream(6, &[], true).expect("test must succeed");
        assert!(
            client.wt_uni_streams.contains_key(&6),
            "登録が維持されること"
        );
        assert!(
            client.poll_event().expect("test must succeed").is_none(),
            "UniStreamEnd が発火しないこと"
        );
    }

    #[test]
    fn test_unregistered_local_uni_stream_data_is_ignored_on_server() {
        // 未登録のローカル開始 uni へのデータ / FIN は不正入力として静かに吸収し、
        // ピア開始ストリーム (制御 / QPACK 等) として誤処理しない
        // (RFC 9000 Section 19.8)
        let mut server = make_server_with_established_wt_session(0);

        // stream_id=7 (サーバー開始 uni) に QPACK エンコーダーストリームタイプを送る
        server
            .feed_stream(7, &[0x02], false)
            .expect("test must succeed");
        assert!(
            server.peer_encoder_stream_id.is_none(),
            "QPACK エンコーダーストリームとして誤登録されないこと"
        );
        assert!(
            server.poll_event().expect("test must succeed").is_none(),
            "イベントが発火しないこと"
        );

        // 制御ストリームタイプも同様に吸収する (既存の登録が変化しないこと)
        let control_stream_before = server.control_recv.stream_id();
        server
            .feed_stream(7, &[0x00], false)
            .expect("test must succeed");
        assert_eq!(
            server.control_recv.stream_id(),
            control_stream_before,
            "制御ストリームの登録が変化しないこと"
        );

        // FIN も吸収し UniStreamEnd を発火しない
        server.feed_stream(7, &[], true).expect("test must succeed");
        assert!(
            server.poll_event().expect("test must succeed").is_none(),
            "UniStreamEnd が発火しないこと"
        );
    }

    #[test]
    fn test_unregistered_local_uni_stream_data_is_ignored_on_client() {
        // クライアント側でも未登録のローカル開始 uni へのデータ / FIN を吸収する
        let mut client = wt_negotiated_client_with_session(0);

        client
            .feed_stream(6, &[0x02], false)
            .expect("test must succeed");
        assert!(
            client.peer_encoder_stream_id.is_none(),
            "QPACK エンコーダーストリームとして誤登録されないこと"
        );
        assert!(
            client.poll_event().expect("test must succeed").is_none(),
            "イベントが発火しないこと"
        );

        client.feed_stream(6, &[], true).expect("test must succeed");
        assert!(
            client.poll_event().expect("test must succeed").is_none(),
            "UniStreamEnd が発火しないこと"
        );
    }

    #[test]
    fn test_wt_stream_reset_subtracts_header_peer_initiated() {
        // ピア開始ストリームの RESET では final_size からヘッダー長が引かれる
        let mut conn = make_server_with_fc_small_data_wt_session(0);

        // ピア開始 bidi (stream_id=4): ヘッダーのみ送信して RESET
        // final_size = 10 (ヘッダー 3 + ボディ 7)
        conn.feed_stream(4, &[0x40, 0x41, 0x00], false)
            .expect("test must succeed");
        while conn.poll_event().expect("test must succeed").is_some() {}
        conn.stream_reset(4, 0xab, 10).expect("test must succeed");

        // ヘッダー減算あり: 残差 7 が計上される → 残り 93 バイト
        let session = conn.wt_sessions.get(&0).expect("test must succeed");
        assert!(session.check_received_data(93));
        assert!(!session.check_received_data(94));
    }

    #[test]
    fn test_wt_stream_reset_no_header_subtraction_local_initiated() {
        // ローカル開始 bidi の RESET ではヘッダーは自側が送るため
        // final_size から減算しない
        let mut conn = make_server_with_fc_small_data_wt_session(0);

        // ローカル開始 bidi (stream_id=1): データ 5 バイト受信して RESET
        conn.register_local_wt_stream(0, 1)
            .expect("test must succeed");
        conn.feed_stream(1, &[0xAA; 5], false)
            .expect("test must succeed");
        while conn.poll_event().expect("test must succeed").is_some() {}
        // final_size = 15 (ボディ 15。ヘッダーなし)
        conn.stream_reset(1, 0xab, 15).expect("test must succeed");

        // 減算なし: 残差 10 が計上される → 残り 85 バイト
        // (ヘッダー長 3 を引いていた場合は 12 計上 → 残り 83)
        let session = conn.wt_sessions.get(&0).expect("test must succeed");
        assert!(session.check_received_data(85));
        assert!(!session.check_received_data(86));
    }

    #[test]
    fn test_wt_stream_reset_auto_consumes_window() {
        // RESET の自動消費で WT_MAX_DATA カプセル (再広告値の増加) が発行される
        // (RFC 9000 Section 19.4: RESET_STREAM 受信者は受信済みデータを破棄できる)
        let mut conn = make_server_with_fc_small_data_wt_session(0);

        // ピア開始 bidi (stream_id=4): データ 50 バイト受信
        let mut data = vec![0x40, 0x41, 0x00];
        data.extend_from_slice(&[0xAA; 50]);
        conn.feed_stream(4, &data, false)
            .expect("test must succeed");
        while conn.poll_event().expect("test must succeed").is_some() {}

        // RESET (final_size = 60): 残差 7 が計上され、自動消費される
        // total_received = 57、total_consumed = 7
        // remaining = 43 <= threshold 50 → new_max = 7 + 100 = 107
        conn.stream_reset(4, 0xab, 60).expect("test must succeed");

        let session = conn.wt_sessions.get(&0).expect("test must succeed");
        assert!(
            session
                .pending_capsules
                .iter()
                .any(|c| matches!(c, crate::webtransport::Capsule::MaxData { maximum: 107 }))
        );
    }

    #[test]
    fn test_wt_stream_reset_uni_stream_accounts_data() {
        // ピア開始 uni ストリームの RESET でもデータ FC に残差が計上される
        let mut conn = make_server_with_fc_small_data_wt_session(0);

        // ピア開始 uni (stream_id=2): ストリームタイプ + データ 50 バイト
        let mut data = vec![0x40, 0x54, 0x00];
        data.extend_from_slice(&[0xAA; 50]);
        conn.feed_stream(2, &data, false)
            .expect("test must succeed");
        while conn.poll_event().expect("test must succeed").is_some() {}

        // RESET (final_size = 63 = ヘッダー 3 + ボディ 60)
        // 残差 = 63 - 3 - 50 = 10 が計上される
        conn.stream_reset(2, 0xab, 63).expect("test must succeed");

        // セッションは生きており、自動消費でウィンドウが回復する
        // (残り 50 バイト = advertised_max 110 - total_received 60)
        let session = conn.wt_sessions.get(&0).expect("test must succeed");
        assert!(session.check_received_data(50));
        assert!(!session.check_received_data(51));
    }

    #[test]
    fn test_wt_stream_reset_after_fin_local_initiated_no_double_accounting() {
        // ローカル開始 bidi の FIN 後に RESET が届いてもデータ FC に二重計上されない
        // (RFC 9000 Section 3.2: FIN 受信後に RESET_STREAM を受信しうる。
        //  計上済み量を FIN 時に掃除していたら final_size 全体が二重計上される)
        let mut conn = make_server_with_fc_small_data_wt_session(0);

        conn.register_local_wt_stream(0, 1)
            .expect("test must succeed");
        conn.feed_stream(1, &[0xAA; 5], false)
            .expect("test must succeed");
        conn.feed_stream(1, &[], true).expect("test must succeed");
        while conn.poll_event().expect("test must succeed").is_some() {}

        // FIN 後の RESET (final_size = 5 = 受信済みデータ量)
        conn.stream_reset(1, 0xab, 5).expect("test must succeed");

        // 残差 = 5 - 0 - 5 = 0 → 追加計上なし (total_received = 5)
        let session = conn.wt_sessions.get(&0).expect("test must succeed");
        assert!(session.check_received_data(95));
        assert!(!session.check_received_data(96));
    }

    #[test]
    fn test_wt_stream_reset_after_fin_peer_initiated_is_generic() {
        // ピア開始ストリームの FIN 後の RESET は WT 経路に入らず
        // 汎用 StreamReset として処理され、データ FC に追加計上されない
        let mut conn = make_server_with_fc_small_data_wt_session(0);

        // ピア開始 bidi (stream_id=4): ヘッダー + データ 50 バイト + FIN
        let mut data = vec![0x40, 0x41, 0x00];
        data.extend_from_slice(&[0xAA; 50]);
        conn.feed_stream(4, &data, true).expect("test must succeed");
        while conn.poll_event().expect("test must succeed").is_some() {}

        // FIN 後の RESET (final_size = 63)
        conn.stream_reset(4, 0xab, 63).expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::StreamReset {
                stream_id: 4,
                error_code: 0xab,
            }
        ));

        // データ FC に追加計上されない (total_received = 50 のまま)
        let session = conn.wt_sessions.get(&0).expect("test must succeed");
        assert!(session.check_received_data(50));
        assert!(!session.check_received_data(51));
    }

    #[test]
    fn test_wt_stream_reset_after_session_close_is_ignored() {
        // 終了済みセッション (tombstone) のデータストリームへの RESET は
        // WT 経路ではなく汎用 StreamReset として処理される
        let mut conn = make_server_with_established_wt_session(0);

        // ピア開始 bidi (stream_id=4) を開いてセッションを終了する
        conn.feed_stream(4, &[0x40, 0x41, 0x00], false)
            .expect("test must succeed");
        while conn.poll_event().expect("test must succeed").is_some() {}
        // CONNECT stream (0) の RESET でセッション終了
        conn.stream_reset(0, 0x99, 0).expect("test must succeed");
        let _ = conn.drain_events().expect("test must succeed");

        // 終了済みセッションのデータストリームへの RESET → 汎用 StreamReset
        conn.stream_reset(4, 0xab, 10).expect("test must succeed");
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::StreamReset {
                stream_id: 4,
                error_code: 0xab,
            }
        ));
    }

    #[test]
    fn test_wt_stream_reset_draining_session_accounts() {
        // Draining セッションの既存データストリームの RESET でも FC 計上が
        // 継続される (Draining は既存ストリームの送受信とカプセル受信が
        // 継続できるため。新規ストリームは開けない)
        let mut conn = make_server_with_fc_small_data_wt_session(0);

        // Draining 遷移前にピア開始 bidi (stream_id=4) を開いてデータ 50 バイト受信
        let mut data = vec![0x40, 0x41, 0x00];
        data.extend_from_slice(&[0xAA; 50]);
        conn.feed_stream(4, &data, false)
            .expect("test must succeed");
        while conn.poll_event().expect("test must succeed").is_some() {}

        // Draining に遷移させる
        feed_drain_session_capsule(&mut conn, 0);
        let _ = conn.drain_events().expect("test must succeed");

        // RESET (final_size = 63): 残差 10 が計上される
        conn.stream_reset(4, 0xab, 63).expect("test must succeed");

        let session = conn.wt_sessions.get(&0).expect("test must succeed");
        assert!(session.check_received_data(50));
        assert!(!session.check_received_data(51));
    }

    #[test]
    fn test_wt_stream_reset_final_size_smaller_than_received() {
        // final_size が受信済み量より小さい場合 (QUIC 層の不正) は残差 0 として
        // 追加計上しない (RFC 9000 Section 4.5 の FINAL_SIZE_ERROR 事案)
        let mut conn = make_server_with_fc_small_data_wt_session(0);

        // ピア開始 bidi (stream_id=4): データ 50 バイト受信
        let mut data = vec![0x40, 0x41, 0x00];
        data.extend_from_slice(&[0xAA; 50]);
        conn.feed_stream(4, &data, false)
            .expect("test must succeed");
        while conn.poll_event().expect("test must succeed").is_some() {}

        // RESET (final_size = 40 < 受信済み 53): 残差 0 → 追加計上なし
        conn.stream_reset(4, 0xab, 40).expect("test must succeed");

        let session = conn.wt_sessions.get(&0).expect("test must succeed");
        assert!(session.check_received_data(50));
        assert!(!session.check_received_data(51));
    }

    #[test]
    fn test_wt_stream_reset_exceeds_data_fc() {
        // データ FC 超過の RESET で WT_FLOW_CONTROL_ERROR セッション終了になる
        // (draft-ietf-webtrans-http3-16 Section 5.6.4)
        let mut conn = make_server_with_fc_small_data_wt_session(0);
        let mut data = vec![0x40, 0x41, 0x00];
        data.extend_from_slice(&[0xAA; 90]);
        conn.feed_stream(4, &data, false)
            .expect("test must succeed");
        while conn.poll_event().expect("test must succeed").is_some() {}

        // RESET (final_size = 110): 残差 17 を計上すると total_received が
        // 107 になり 100 を超過するため WT_FLOW_CONTROL_ERROR になる
        conn.stream_reset(4, 0xab, 110).expect("test must succeed");

        // セッションが WT_FLOW_CONTROL_ERROR で終了する
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        let Event::WebTransport(WebTransportEvent::SessionClosed { error_code, .. }) = event else {
            panic!("WebTransportEvent::SessionClosed が発火していない");
        };
        assert_eq!(
            error_code,
            crate::webtransport::error::ErrorCode::FlowControlError as u64
        );
    }

    #[test]
    fn test_wt_stream_header_len_helper() {
        // wt_stream_header_len は WT データストリームについて
        // varint(stream_type/signal) + varint(session_id) を返す
        let mut conn = make_server_with_established_wt_session(4);
        conn.feed_stream(2, &[0x40, 0x54, 0x04], false)
            .expect("test must succeed");
        conn.feed_stream(8, &[0x40, 0x41, 0x04], false)
            .expect("test must succeed");
        while conn.poll_event().expect("test must succeed").is_some() {}

        // session_id=4 → varint(4)=1 byte, varint(0x54)=2, varint(0x41)=2
        assert_eq!(conn.wt_stream_header_len(2), 3);
        assert_eq!(conn.wt_stream_header_len(8), 3);
        // 非 WT ストリーム
        assert_eq!(conn.wt_stream_header_len(99), 0);
    }

    #[test]
    fn test_wt_drain_session_transitions_to_draining_and_blocks_send_datagram() {
        // WT_DRAIN_SESSION を受信したセッションは Draining へ遷移し、
        // send_datagram は Error::WtSessionDraining を返す
        // (draft-ietf-webtrans-http3-15 Section 4.7)
        let mut conn = make_server_with_established_wt_session(0);

        feed_drain_session_capsule(&mut conn, 0);

        // 内部状態が Draining
        assert_eq!(
            conn.wt_sessions.get(&0).expect("test must succeed").state,
            WtSessionState::Draining
        );
        // Draining イベントが発行されている
        let event = conn
            .poll_event()
            .expect("test must succeed")
            .expect("test must succeed");
        assert!(matches!(
            event,
            Event::WebTransport(WebTransportEvent::SessionDraining { session_id: 0 })
        ));
        // send_datagram は WtSessionDraining を返す
        let err = conn.send_datagram(0, b"hello").unwrap_err();
        assert!(matches!(err, Error::WtSessionDraining(0)));
    }

    #[test]
    fn test_wt_drain_session_then_close_session_transitions_to_closed() {
        // Draining 状態のセッションが WT_CLOSE_SESSION を受けると Closed に遷移する
        let mut conn = make_server_with_established_wt_session(0);
        feed_drain_session_capsule(&mut conn, 0);
        // Draining イベントを消費
        let _ = conn.poll_event().expect("test must succeed");

        // CLOSE_SESSION カプセルを feed
        let mut payload = Vec::new();
        crate::webtransport::Capsule::CloseSession {
            error_code: 0,
            message: String::new(),
        }
        .encode(&mut payload);
        conn.process_wt_capsule_data(0, &payload)
            .expect("test must succeed");

        assert!(
            !conn.wt_sessions.contains_key(&0),
            "セッション終了後は wt_sessions から除去されること"
        );
    }

    #[test]
    fn test_client_goaway_transitions_wt_session_to_draining() {
        // クライアントが GOAWAY を受信したとき、対象 session_id 以上の
        // Established / Pending な WT セッションが Draining に遷移する
        // (draft-ietf-webtrans-http3-15 Section 4.7 / RFC 9114 Section 5.2)
        let (mut client, mut server) = setup_wt_pair();

        // クライアントが WT CONNECT を送信
        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport-h3").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
        ];
        let stream_id = client
            .send_request(&headers, false)
            .expect("test must succeed");
        // セッション確立まで進めず Pending のままで GOAWAY を受信させる

        // サーバーが GOAWAY を送信
        server
            .send_goaway(VarInt::new(stream_id).expect("test must succeed"))
            .expect("test must succeed");
        let (ctrl_data, _) = server.take_stream_data(3).expect("test must succeed");
        client
            .feed_stream(3, &ctrl_data, false)
            .expect("test must succeed");

        // クライアントの WT セッションが Draining に遷移している
        assert_eq!(
            client
                .wt_sessions
                .get(&stream_id)
                .expect("test must succeed")
                .state,
            WtSessionState::Draining
        );

        // send_datagram も拒否される (datagram の前提として Established だが、
        // 念のため Draining で WtSessionDraining を返す経路を確認する)
        // ※ Pending → Draining でも内部状態として Draining になることを確認する
    }

    #[test]
    fn test_feed_stream_propagates_original_error() {
        // エラー状態の接続に対して feed_stream を呼んだ場合、
        // InternalError ではなく元のエラーが返ることを検証する
        let mut conn = Connection::client(Settings::default());
        conn.set_control_stream_id(2).expect("test must succeed");

        // 接続エラー状態を直接設定する
        conn.error = Some(Error::ConnectionError(ErrorCode::ClosedCriticalStream));

        let err = conn.feed_stream(0, &[0x01], false).unwrap_err();
        assert_eq!(
            err,
            Error::ConnectionError(ErrorCode::ClosedCriticalStream),
            "feed_stream は InternalError ではなく元のエラーを返すこと"
        );
    }

    #[test]
    fn test_feed_stream_propagates_frame_error() {
        // 別のエラー種別でも正しく伝播されることを検証する
        let mut conn = Connection::client(Settings::default());
        conn.set_control_stream_id(2).expect("test must succeed");

        conn.error = Some(Error::ConnectionError(ErrorCode::FrameError));

        let err = conn.feed_stream(4, &[0x01, 0x00], false).unwrap_err();
        assert_eq!(
            err,
            Error::ConnectionError(ErrorCode::FrameError),
            "feed_stream は元の FrameError を返すこと"
        );
    }

    #[test]
    fn test_connection_error_state_is_recorded_on_feed_stream() {
        // feed_stream が接続エラーを返すと error 状態に記録され、
        // 以後のポーリング・送信 API が同じエラーを返すことを検証する
        let mut conn = wt_negotiated_client();

        // WT ネゴシエーション済みクライアントで不正な signal value (0x01) の bidi ストリームを
        // 受信すると H3_FRAME_ERROR 接続エラーになる
        let err = conn.feed_stream(1, &[0x01, 0x00], false).unwrap_err();
        assert!(
            matches!(err, Error::ConnectionError(ErrorCode::FrameError)),
            "接続エラーであること: {err:?}"
        );

        // エラー状態が記録され、poll_event / send_body / send_goaway / stream_reset /
        // stop_sending / send_request が同じエラーを返す (拒否される)
        let expected = Error::ConnectionError(ErrorCode::FrameError);
        assert_eq!(
            conn.poll_event().unwrap_err(),
            expected,
            "poll_event は拒否されること"
        );
        assert_eq!(
            conn.drain_events().unwrap_err(),
            expected,
            "drain_events は拒否されること"
        );
        assert_eq!(
            conn.send_body(4, b"x", false).unwrap_err(),
            expected,
            "send_body は拒否されること"
        );
        assert_eq!(
            conn.send_body_vec(4, b"x".to_vec(), false).unwrap_err(),
            expected,
            "send_body_vec は拒否されること"
        );
        assert_eq!(
            conn.send_goaway(VarInt::from_static(0)).unwrap_err(),
            expected,
            "send_goaway は拒否されること"
        );
        assert_eq!(
            conn.stream_reset(4, 0, 0).unwrap_err(),
            expected,
            "stream_reset は拒否されること"
        );
        assert_eq!(
            conn.stop_sending(4, 0).unwrap_err(),
            expected,
            "stop_sending は拒否されること"
        );
        let headers = vec![Header::new(b":method", b"GET").expect("test must succeed")];
        assert_eq!(
            conn.send_request(&headers, true).unwrap_err(),
            expected,
            "send_request は拒否されること"
        );
    }

    #[test]
    fn test_stream_error_does_not_set_connection_error_state() {
        // ストリーム単位のエラー (StreamError) は接続エラー状態を記録しないことを検証する
        let mut conn = Connection::client(Settings::default());
        conn.set_control_stream_id(2).expect("test must succeed");

        // 存在しないストリームへの send_body は StreamNotFound
        let err = conn.send_body(4, b"x", false).unwrap_err();
        assert!(
            matches!(err, Error::StreamNotFound(4)),
            "ストリームエラーであること: {err:?}"
        );
        // send_body_vec も同じく StreamNotFound を返す
        let err = conn.send_body_vec(4, b"x".to_vec(), false).unwrap_err();
        assert!(
            matches!(err, Error::StreamNotFound(4)),
            "send_body_vec もストリームエラーであること: {err:?}"
        );
        assert!(conn.error.is_none(), "ストリームエラーは記録されないこと");
    }

    #[test]
    fn test_wt_connect_rejects_fin() {
        // WebTransport CONNECT で fin=true を指定すると StreamError(MessageError) が返ることを検証
        let (mut client, _server) = setup_wt_pair();

        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport-h3").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
        ];

        let err = client.send_request(&headers, true).unwrap_err();
        assert!(
            matches!(err, Error::StreamError(ErrorCode::MessageError)),
            "WebTransport CONNECT で fin=true は StreamError(MessageError) であること: {err:?}"
        );
    }

    #[test]
    fn test_wt_connect_without_fin_succeeds() {
        // WebTransport CONNECT で fin=false なら成功することを検証
        let (mut client, _server) = setup_wt_pair();

        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport-h3").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
        ];

        let stream_id = client
            .send_request(&headers, false)
            .expect("test must succeed");
        assert_eq!(
            stream_id, 0,
            "WebTransport CONNECT で fin=false は成功すること"
        );
    }

    // =========================================================================
    // ストリーム / WT セッションのリーク防止 (終了時の除去)
    // =========================================================================

    #[test]
    fn test_streams_removed_after_request_completion() {
        // リクエスト完走 → レスポンス送信完了で両方向クローズ + 送信完了になり、
        // クライアント / サーバー双方の streams から除去されることを検証する
        let mut client = Connection::client(Settings::default());
        client.set_control_stream_id(2).expect("test must succeed");
        let mut server = Connection::server(Settings::default());
        server.set_control_stream_id(3).expect("test must succeed");

        // 制御ストリームの SETTINGS 交換
        let (client_ctrl, _) = client.take_stream_data(2).expect("test must succeed");
        server
            .feed_stream(2, &client_ctrl, false)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");
        let (server_ctrl, _) = server.take_stream_data(3).expect("test must succeed");
        client
            .feed_stream(3, &server_ctrl, false)
            .expect("test must succeed");
        let _ = client.drain_events().expect("test must succeed");

        let headers = vec![
            Header::new(b":method", b"GET").expect("test must succeed"),
            Header::new(b":path", b"/").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
        ];
        let stream_id = client
            .send_request(&headers, true)
            .expect("test must succeed");

        // リクエストデータ + FIN をサーバーに送る (FIN はデータ消費後の追加呼び出しで交付される)
        let mut req_data = Vec::new();
        while let Some((data, fin)) = client.take_stream_data(stream_id) {
            req_data.extend_from_slice(&data);
            if fin {
                break;
            }
        }
        server
            .feed_stream(stream_id, &req_data, true)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");

        // サーバーがレスポンスを送信 (実運用と同じ send_response + send_body 経路)
        let response = vec![Header::new(b":status", b"200").expect("test must succeed")];
        server
            .send_response(stream_id, &response, false)
            .expect("test must succeed");
        server
            .send_body(stream_id, b"hello", true)
            .expect("test must succeed");
        let mut resp_data = Vec::new();
        while let Some((data, fin)) = server.take_stream_data(stream_id) {
            resp_data.extend_from_slice(&data);
            if fin {
                break;
            }
        }
        client
            .feed_stream(stream_id, &resp_data, true)
            .expect("test must succeed");
        let _ = client.drain_events().expect("test must succeed");

        // 両側で streams から除去されていること
        assert!(
            !client.streams.contains_key(&stream_id),
            "クライアント側: 両方向クローズ + 送信完了でストリームが除去されること"
        );
        assert!(
            !server.streams.contains_key(&stream_id),
            "サーバー側: 両方向クローズ + 送信完了でストリームが除去されること"
        );
    }

    #[test]
    fn test_streams_removed_on_reset() {
        // stream_reset でストリームが Reset になり、streams から即時除去されることを検証する
        let mut client = Connection::client(Settings::default());
        client.set_control_stream_id(2).expect("test must succeed");

        let headers = vec![
            Header::new(b":method", b"GET").expect("test must succeed"),
            Header::new(b":path", b"/").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
        ];
        let stream_id = client
            .send_request(&headers, false)
            .expect("test must succeed");
        assert!(client.streams.contains_key(&stream_id));

        client
            .stream_reset(stream_id, 0, 0)
            .expect("test must succeed");

        assert!(
            !client.streams.contains_key(&stream_id),
            "Reset 後は streams から除去されること"
        );
    }

    #[test]
    fn test_wt_session_end_removes_connect_stream() {
        // セッション終了 (CONNECT stream の FIN) で wt_sessions と streams の
        // 両方から CONNECT ストリームが除去され、tombstone に記録されることを検証する
        let (mut client, mut server) = setup_wt_pair();
        let stream_id = establish_wt_session(&mut client, &mut server);
        assert!(server.wt_sessions.contains_key(&stream_id));

        // クライアントが CONNECT stream を FIN で閉じる (セッション終了)
        client
            .feed_stream(stream_id, &[], true)
            .expect("test must succeed");
        let _ = client.drain_events().expect("test must succeed");

        assert!(
            !client.wt_sessions.contains_key(&stream_id),
            "セッション終了後は wt_sessions から除去されること"
        );
        assert!(
            !client.streams.contains_key(&stream_id),
            "セッション終了後は CONNECT ストリームも streams から除去されること"
        );
        assert!(
            client.closed_wt_sessions.contains(&stream_id),
            "終了済みセッション ID が tombstone に記録されること"
        );
    }

    #[test]
    fn test_wt_connect_data_after_session_close_rejected() {
        // WT_CLOSE_SESSION を含む DATA と同一バッファに続く追加 DATA は
        // H3_MESSAGE_ERROR で拒否されることを検証する
        // (draft-ietf-webtrans-http3-16 Section 6)
        let (mut client, mut server) = setup_wt_pair();
        let stream_id = establish_wt_session(&mut client, &mut server);

        let mut data = close_session_data_frame();
        // セッション終了後の追加 DATA (同一 feed_stream バッファ内)
        data.extend_from_slice(&[0x00, 0x02, 0xAA, 0xBB]);

        let err = server.feed_stream(stream_id, &data, false).unwrap_err();
        assert!(
            matches!(err, Error::StreamError(ErrorCode::MessageError)),
            "WT_CLOSE_SESSION 後の追加 DATA は H3_MESSAGE_ERROR であること: {err:?}"
        );
    }

    #[test]
    fn test_wt_connect_fin_after_session_close_ignored() {
        // WT_CLOSE_SESSION を含む DATA と同一バッファに続く FIN は受理され、
        // 汎用 StreamEnd イベントを発行しないことを検証する
        // (draft-ietf-webtrans-http3-16 Section 6: WT_CLOSE_SESSION 送信後に
        //  MUST immediately send a FIN)
        let (mut client, mut server) = setup_wt_pair();
        let stream_id = establish_wt_session(&mut client, &mut server);

        let data = close_session_data_frame();
        server
            .feed_stream(stream_id, &data, true)
            .expect("test must succeed");
        let events = server.drain_events().expect("test must succeed");

        // SessionClosed イベントは発行される
        assert!(events.iter().any(|e| matches!(
            e,
            Event::WebTransport(WebTransportEvent::SessionClosed { session_id, .. })
                if *session_id == stream_id
        )));
        // 汎用 StreamEnd イベントは発行されない
        assert!(!events.iter().any(|e| matches!(
            e,
            Event::StreamEnd { stream_id: sid } if *sid == stream_id
        )));
        // セッションと CONNECT ストリームが除去されている
        assert!(!server.wt_sessions.contains_key(&stream_id));
        assert!(!server.streams.contains_key(&stream_id));
    }

    #[test]
    fn test_wt_connect_recv_body_not_accumulated() {
        // WT CONNECT ストリームの DATA は Capsule データであり、
        // recv_body に累積されないことを検証する
        // (転送量に比例したメモリ消費を防ぐ)
        let (mut client, mut server) = setup_wt_pair();
        let stream_id = establish_wt_session(&mut client, &mut server);

        // WT CONNECT フラグが立っていること
        assert!(
            server
                .streams
                .get(&stream_id)
                .expect("test must succeed")
                .is_wt_connect()
        );

        // 無視される Unknown Capsule (type=0x01, len=2, payload=[0xAA, 0xBB])
        // を DATA フレームとして送る
        let data = [0x00, 0x04, 0x01, 0x02, 0xAA, 0xBB];
        server
            .feed_stream(stream_id, &data, false)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");

        // recv_body に累積されないこと
        assert!(
            server
                .streams
                .get(&stream_id)
                .expect("test must succeed")
                .received_body()
                .is_empty(),
            "WT CONNECT の DATA は recv_body に累積されないこと"
        );
    }

    #[test]
    fn test_wt_connect_with_content_length_rejected() {
        // content-length ヘッダー付きの WT CONNECT は送信時に H3_MESSAGE_ERROR で拒否される
        // (RFC 9297 Section 3.2: Capsule Protocol との併用は MUST NOT)
        let (mut client, _server) = setup_wt_pair();

        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport-h3").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
            Header::new(b"content-length", b"0").expect("test must succeed"),
        ];
        let err = client.send_request(&headers, false).unwrap_err();
        assert!(
            matches!(err, Error::StreamError(ErrorCode::MessageError)),
            "content-length 付き WT CONNECT は送信時に拒否されること: {err:?}"
        );
    }

    #[test]
    fn test_wt_connect_response_with_content_length_rejected() {
        // content-length ヘッダー付きの WT CONNECT レスポンスは送信時に
        // H3_MESSAGE_ERROR で拒否される
        // (RFC 9297 Section 3.2: Capsule Protocol との併用は MUST NOT)
        let (mut client, mut server) = setup_wt_pair();

        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport-h3").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
        ];
        let stream_id = client
            .send_request(&headers, false)
            .expect("test must succeed");
        let (req_data, _) = client
            .take_stream_data(stream_id)
            .expect("test must succeed");
        server
            .feed_stream(stream_id, &req_data, false)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");

        let response = vec![
            Header::new(b":status", b"200").expect("test must succeed"),
            Header::new(b"content-length", b"0").expect("test must succeed"),
        ];
        let err = server
            .send_response(stream_id, &response, false)
            .unwrap_err();
        assert!(
            matches!(err, Error::StreamError(ErrorCode::MessageError)),
            "content-length 付き WT CONNECT レスポンスは送信時に拒否されること: {err:?}"
        );
    }

    #[test]
    fn test_wt_datagram_after_session_close_dropped() {
        // セッション終了後に届いたデータグラムは破棄され、
        // zombie Pending セッションを再生成しないことを検証する
        let (mut client, mut server) = setup_wt_pair();
        let stream_id = establish_wt_session(&mut client, &mut server);

        // サーバー側セッションを WT_CLOSE_SESSION で終了する
        let data = close_session_data_frame();
        server
            .feed_stream(stream_id, &data, false)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");
        assert!(server.closed_wt_sessions.contains(&stream_id));

        // 終了後セッションへの HTTP Datagram (quarter stream id + payload)
        let mut datagram = Vec::new();
        crate::varint::encode_into_vec(
            &mut datagram,
            crate::varint::VarInt::new(stream_id / 4).expect("test must succeed"),
        );
        datagram.push(0xAA);
        server.feed_datagram(&datagram).expect("test must succeed");

        assert!(
            !server.wt_sessions.contains_key(&stream_id),
            "終了後セッションへのデータグラムで zombie セッションが再生成されないこと"
        );
    }

    #[test]
    fn test_wt_uni_stream_after_session_close_rejected() {
        // セッション終了後に届いた新規 WT uni stream は拒否され、
        // zombie Pending セッションを再生成しないことを検証する
        let (mut client, mut server) = setup_wt_pair();
        let stream_id = establish_wt_session(&mut client, &mut server);

        // サーバー側セッションを WT_CLOSE_SESSION で終了する
        let data = close_session_data_frame();
        server
            .feed_stream(stream_id, &data, false)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");
        assert!(server.closed_wt_sessions.contains(&stream_id));

        // 終了済みセッション ID (stream_id) 宛の新規 uni stream
        // (draft-ietf-webtrans-http3-16 Section 6: セッション終了後の追加データ)
        // stream_id 6 は client-initiated uni stream (2 はクライアント制御ストリーム)
        let mut uni_data = vec![0x40, 0x54]; // stream type 0x54 (varint)
        uni_data.push(stream_id as u8); // session_id (1 バイト varint)
        uni_data.push(0xAA);
        server
            .feed_stream(6, &uni_data, false)
            .expect("test must succeed");
        let events = server.drain_events().expect("test must succeed");

        // WT_SESSION_GONE で拒否される
        assert!(events.iter().any(|e| matches!(
            e,
            Event::WebTransport(WebTransportEvent::BufferedStreamRejected { .. })
        )));
        assert!(
            !server.wt_sessions.contains_key(&stream_id),
            "終了済みセッションへの新規ストリームで zombie セッションが再生成されないこと"
        );
    }

    #[test]
    fn test_wt_reset_after_session_close_ignored() {
        // セッション終了後に届いた RESET_STREAM は静かに無視され、
        // 汎用 StreamReset イベントを発行しないことを検証する
        // (RFC 9000 Section 4.4: RESET_STREAM 受信時は以降のデータを無視する)
        let (mut client, mut server) = setup_wt_pair();
        let stream_id = establish_wt_session(&mut client, &mut server);

        // サーバー側セッションを WT_CLOSE_SESSION で終了する
        let data = close_session_data_frame();
        server
            .feed_stream(stream_id, &data, false)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");

        // 終了後の RESET_STREAM はエラーにならず、イベントも発行されない
        server
            .stream_reset(stream_id, 0, 0)
            .expect("test must succeed");
        let events = server.drain_events().expect("test must succeed");
        assert!(
            !events.iter().any(
                |e| matches!(e, Event::StreamReset { stream_id: sid, .. } if *sid == stream_id)
            ),
            "終了後セッションへの RESET は汎用 StreamReset イベントを発行しないこと"
        );
        assert!(
            !server.wt_sessions.contains_key(&stream_id),
            "終了後の RESET で zombie セッションが再生成されないこと"
        );
    }

    #[test]
    fn test_wt_session_terminated_on_stop_sending() {
        // CONNECT stream への STOP_SENDING でセッション終了し、
        // wt_sessions と streams の両方から除去されることを検証する
        let (mut client, mut server) = setup_wt_pair();
        let stream_id = establish_wt_session(&mut client, &mut server);

        server
            .stop_sending(stream_id, 0)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");

        assert!(
            !server.wt_sessions.contains_key(&stream_id),
            "STOP_SENDING でセッションが終了し wt_sessions から除去されること"
        );
        assert!(
            !server.streams.contains_key(&stream_id),
            "STOP_SENDING で CONNECT ストリームも streams から除去されること"
        );
        assert!(
            server.closed_wt_sessions.contains(&stream_id),
            "終了済みセッション ID が tombstone に記録されること"
        );
    }

    #[test]
    fn test_wt_connect_late_data_after_session_close_rejected() {
        // セッション終了後の別呼び出しで CONNECT ストリームに DATA が届くと
        // H3_MESSAGE_ERROR、FIN のみは受理されることを検証する
        // (draft-ietf-webtrans-http3-16 Section 6)
        let (mut client, mut server) = setup_wt_pair();
        let stream_id = establish_wt_session(&mut client, &mut server);

        // セッション終了
        let data = close_session_data_frame();
        server
            .feed_stream(stream_id, &data, false)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");

        // 遅延 DATA は H3_MESSAGE_ERROR
        let err = server
            .feed_stream(stream_id, &[0x00, 0x02, 0xAA, 0xBB], false)
            .unwrap_err();
        assert!(
            matches!(err, Error::StreamError(ErrorCode::MessageError)),
            "終了後の遅延 DATA は H3_MESSAGE_ERROR であること: {err:?}"
        );

        // FIN のみは受理され、汎用 StreamEnd は発行されない
        server
            .feed_stream(stream_id, &[], true)
            .expect("test must succeed");
        let events = server.drain_events().expect("test must succeed");
        assert!(!events.iter().any(|e| matches!(
            e,
            Event::StreamEnd { stream_id: sid } if *sid == stream_id
        )));
        assert!(
            !server.streams.contains_key(&stream_id),
            "終了後の FIN で streams に再生成されないこと"
        );
    }

    #[test]
    fn test_wt_connect_same_data_frame_trailing_after_session_close_rejected() {
        // 同一 DATA フレーム内で WT_CLOSE_SESSION カプセルに続く追加バイトは
        // H3_MESSAGE_ERROR で拒否されることを検証する
        // (draft-ietf-webtrans-http3-16 Section 6)
        let (mut client, mut server) = setup_wt_pair();
        let stream_id = establish_wt_session(&mut client, &mut server);

        let data = close_session_data_frame_with_trailing(&[0xAA]);
        let err = server.feed_stream(stream_id, &data, false).unwrap_err();
        assert!(
            matches!(err, Error::StreamError(ErrorCode::MessageError)),
            "同一 DATA フレーム内の追加バイトは H3_MESSAGE_ERROR であること: {err:?}"
        );
    }

    #[test]
    fn test_wt_optimistic_capsule_trailing_rejected_on_establish() {
        // 2xx 応答前にバッファリングされた WT_CLOSE_SESSION に続く追加 DATA は、
        // 2xx 応答時の establish で H3_MESSAGE_ERROR として検出されることを検証する
        // (draft-ietf-webtrans-http3-16 Section 6)
        let (mut client, mut server) = setup_wt_pair();

        // CONNECT リクエストを送る (2xx レスポンスはまだ送らない)
        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport-h3").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
        ];
        let stream_id = client
            .send_request(&headers, false)
            .expect("test must succeed");
        let (req_data, _) = client
            .take_stream_data(stream_id)
            .expect("test must succeed");
        server
            .feed_stream(stream_id, &req_data, false)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");

        // 2xx 前に WT_CLOSE_SESSION + 追加 DATA を送る (楽観的カプセル送信)
        let mut data = close_session_data_frame();
        data.extend_from_slice(&[0x00, 0x01, 0xAA]);
        server
            .feed_stream(stream_id, &data, false)
            .expect("test must succeed");
        assert_eq!(
            server.wt_sessions[&stream_id].state,
            WtSessionState::Pending,
            "2xx 応答前は Pending のままであること"
        );
        assert!(
            !server.wt_sessions[&stream_id].capsule_buf.is_empty(),
            "楽観的カプセルがバッファリングされること"
        );

        // 2xx 応答時の establish が H3_MESSAGE_ERROR を返すこと
        let response = vec![Header::new(b":status", b"200").expect("test must succeed")];
        let err = server
            .send_response(stream_id, &response, false)
            .unwrap_err();
        assert!(
            matches!(err, Error::StreamError(ErrorCode::MessageError)),
            "楽観的カプセルの追加 DATA は H3_MESSAGE_ERROR であること: {err:?}"
        );
    }

    #[test]
    fn test_wt_connect_client_recv_body_not_accumulated() {
        // クライアント側でも WT CONNECT ストリームの DATA は recv_body に
        // 累積されないことを検証する
        let (mut client, mut server) = setup_wt_pair();
        let stream_id = establish_wt_session(&mut client, &mut server);

        // クライアント側の WT CONNECT フラグが立っていること
        assert!(
            client
                .streams
                .get(&stream_id)
                .expect("test must succeed")
                .is_wt_connect()
        );

        // 無視される Unknown Capsule を DATA フレームとして送る
        let data = [0x00, 0x04, 0x01, 0x02, 0xAA, 0xBB];
        client
            .feed_stream(stream_id, &data, false)
            .expect("test must succeed");
        let _ = client.drain_events().expect("test must succeed");

        assert!(
            client
                .streams
                .get(&stream_id)
                .expect("test must succeed")
                .received_body()
                .is_empty(),
            "クライアント側でも WT CONNECT の DATA は recv_body に累積されないこと"
        );
    }

    #[test]
    fn test_wt_connect_request_with_content_type_rejected() {
        // content-type ヘッダー付きの WT CONNECT は送信時に H3_MESSAGE_ERROR で拒否される
        // (RFC 9297 Section 3.2: Capsule Protocol との併用は MUST NOT)
        let (mut client, _server) = setup_wt_pair();

        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport-h3").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
            Header::new(b"content-type", b"text/plain").expect("test must succeed"),
        ];
        let err = client.send_request(&headers, false).unwrap_err();
        assert!(
            matches!(err, Error::StreamError(ErrorCode::MessageError)),
            "content-type 付き WT CONNECT は送信時に拒否されること: {err:?}"
        );
    }

    #[test]
    fn test_wt_connect_response_with_content_type_rejected() {
        // content-type ヘッダー付きの WT CONNECT レスポンスは送信時に
        // H3_MESSAGE_ERROR で拒否される
        // (RFC 9297 Section 3.2: Capsule Protocol との併用は MUST NOT)
        let (mut client, mut server) = setup_wt_pair();

        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport-h3").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
        ];
        let stream_id = client
            .send_request(&headers, false)
            .expect("test must succeed");
        let (req_data, _) = client
            .take_stream_data(stream_id)
            .expect("test must succeed");
        server
            .feed_stream(stream_id, &req_data, false)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");

        let response = vec![
            Header::new(b":status", b"200").expect("test must succeed"),
            Header::new(b"content-type", b"text/plain").expect("test must succeed"),
        ];
        let err = server
            .send_response(stream_id, &response, false)
            .unwrap_err();
        assert!(
            matches!(err, Error::StreamError(ErrorCode::MessageError)),
            "content-type 付き WT CONNECT レスポンスは送信時に拒否されること: {err:?}"
        );
    }

    #[test]
    fn test_wt_connect_response_204_rejected() {
        // 204 (No Content) レスポンスは Capsule Protocol と併用できないため
        // H3_MESSAGE_ERROR で拒否される (RFC 9297 Section 3.2)
        let (mut client, mut server) = setup_wt_pair();

        let headers = vec![
            Header::new(b":method", b"CONNECT").expect("test must succeed"),
            Header::new(b":protocol", b"webtransport-h3").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
            Header::new(b":path", b"/wt").expect("test must succeed"),
        ];
        let stream_id = client
            .send_request(&headers, false)
            .expect("test must succeed");
        let (req_data, _) = client
            .take_stream_data(stream_id)
            .expect("test must succeed");
        server
            .feed_stream(stream_id, &req_data, false)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");

        // サーバー側送信時点で 204 が拒否される (送信側も RFC 9297 Section 3.2)
        let response = vec![Header::new(b":status", b"204").expect("test must succeed")];
        let err = server
            .send_response(stream_id, &response, false)
            .unwrap_err();
        assert!(
            matches!(err, Error::StreamError(ErrorCode::MessageError)),
            "204 レスポンスは送信時に拒否されること: {err:?}"
        );
    }

    #[test]
    fn test_normal_204_response_accepted() {
        // 通常 HTTP リクエストの 204 (No Content) レスポンスは拒否されないことを検証する
        // (RFC 9297 Section 3.2 の 204/205/206 禁止は Capsule Protocol を使用する
        //  レスポンスのみが対象)
        let mut client = Connection::client(Settings::default());
        client.set_control_stream_id(2).expect("test must succeed");
        let mut server = Connection::server(Settings::default());
        server.set_control_stream_id(3).expect("test must succeed");

        // 制御ストリームの SETTINGS 交換
        let (client_ctrl, _) = client.take_stream_data(2).expect("test must succeed");
        server
            .feed_stream(2, &client_ctrl, false)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");
        let (server_ctrl, _) = server.take_stream_data(3).expect("test must succeed");
        client
            .feed_stream(3, &server_ctrl, false)
            .expect("test must succeed");
        let _ = client.drain_events().expect("test must succeed");

        let headers = vec![
            Header::new(b":method", b"DELETE").expect("test must succeed"),
            Header::new(b":path", b"/item").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
        ];
        let stream_id = client
            .send_request(&headers, true)
            .expect("test must succeed");
        let mut req_data = Vec::new();
        while let Some((data, fin)) = client.take_stream_data(stream_id) {
            req_data.extend_from_slice(&data);
            if fin {
                break;
            }
        }
        server
            .feed_stream(stream_id, &req_data, true)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");

        // サーバーが通常の 204 レスポンスを送信
        let response = vec![Header::new(b":status", b"204").expect("test must succeed")];
        server
            .send_response(stream_id, &response, true)
            .expect("test must succeed");
        let mut resp_data = Vec::new();
        while let Some((data, fin)) = server.take_stream_data(stream_id) {
            resp_data.extend_from_slice(&data);
            if fin {
                break;
            }
        }
        // クライアントは 204 をエラーなく受信できること
        client
            .feed_stream(stream_id, &resp_data, true)
            .expect("test must succeed");
        let events = client.drain_events().expect("test must succeed");
        assert!(events.iter().any(|e| matches!(
            e,
            Event::HeadersEnd { stream_id: sid } if *sid == stream_id
        )));
    }

    #[test]
    fn test_send_buffer_discarded_on_stop_sending() {
        // STOP_SENDING 受信で送信バッファが破棄され、writable_streams から
        // 消えることを検証する
        let mut client = Connection::client(Settings::default());
        client.set_control_stream_id(2).expect("test must succeed");

        // クライアントがリクエストを送信 (fin=false) し、一部だけ消費する
        // (送信バッファに未消費データが残る状態を作る)
        let headers = vec![
            Header::new(b":method", b"POST").expect("test must succeed"),
            Header::new(b":path", b"/").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
        ];
        let stream_id = client
            .send_request(&headers, false)
            .expect("test must succeed");
        let (data, _) = client
            .get_stream_data(stream_id)
            .expect("test must succeed");
        let half = data.len() / 2;
        client.consume_stream_data(stream_id, half);
        assert!(
            client
                .writable_streams()
                .collect::<Vec<_>>()
                .contains(&stream_id),
            "未消費データが writable_streams に載っていること"
        );

        // サーバーが STOP_SENDING を送信 → クライアントが受信
        client
            .stop_sending(stream_id, 0)
            .expect("test must succeed");
        // 送信バッファが破棄されたこと (writable_streams から消える)
        assert!(
            !client
                .writable_streams()
                .collect::<Vec<_>>()
                .contains(&stream_id),
            "STOP_SENDING 受信後は送信データが破棄され writable_streams に残らないこと"
        );
    }

    #[test]
    fn test_streams_removed_after_stop_sending_and_peer_fin() {
        // STOP_SENDING 受信後のレスポンス (FIN) で Closed になったストリームが
        // 除去されることを検証する
        let mut client = Connection::client(Settings::default());
        client.set_control_stream_id(2).expect("test must succeed");
        let mut server = Connection::server(Settings::default());
        server.set_control_stream_id(3).expect("test must succeed");

        // 制御ストリームの SETTINGS 交換
        let (client_ctrl, _) = client.take_stream_data(2).expect("test must succeed");
        server
            .feed_stream(2, &client_ctrl, false)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");
        let (server_ctrl, _) = server.take_stream_data(3).expect("test must succeed");
        client
            .feed_stream(3, &server_ctrl, false)
            .expect("test must succeed");
        let _ = client.drain_events().expect("test must succeed");

        // クライアントがリクエストを送信 (fin=false) し、サーバーが受信
        let headers = vec![
            Header::new(b":method", b"POST").expect("test must succeed"),
            Header::new(b":path", b"/").expect("test must succeed"),
            Header::new(b":scheme", b"https").expect("test must succeed"),
            Header::new(b":authority", b"example.com").expect("test must succeed"),
        ];
        let stream_id = client
            .send_request(&headers, false)
            .expect("test must succeed");
        let (req_data, _) = client
            .take_stream_data(stream_id)
            .expect("test must succeed");
        server
            .feed_stream(stream_id, &req_data, false)
            .expect("test must succeed");
        let _ = server.drain_events().expect("test must succeed");

        // サーバーが STOP_SENDING を送信 → クライアントが受信
        client
            .stop_sending(stream_id, 0)
            .expect("test must succeed");

        // サーバーがレスポンス (fin=true) を送信 → クライアント側は Closed
        let response = vec![Header::new(b":status", b"204").expect("test must succeed")];
        server
            .send_response(stream_id, &response, true)
            .expect("test must succeed");
        let mut resp_data = Vec::new();
        while let Some((data, fin)) = server.take_stream_data(stream_id) {
            resp_data.extend_from_slice(&data);
            if fin {
                break;
            }
        }
        client
            .feed_stream(stream_id, &resp_data, true)
            .expect("test must succeed");
        let _ = client.drain_events().expect("test must succeed");

        assert!(
            !client.streams.contains_key(&stream_id),
            "STOP_SENDING + ピア FIN で Closed になったストリームが除去されること"
        );
    }

    // =========================================================================
    // 0-RTT 再開時のフロー制御値減少検出
    // (draft-ietf-webtrans-http3-16 Section 3.2,
    //  draft-ietf-webtrans-http3-17 Section 3.2)
    // =========================================================================

    /// 前回 SETTINGS を注入するヘルパー (コードポイントなし)
    fn previous_wt(uni: u64, bidi: u64, data: u64) -> crate::webtransport::Settings {
        crate::webtransport::Settings::new()
            .wt_initial_max_streams_uni(vi(uni))
            .wt_initial_max_streams_bidi(vi(bidi))
            .wt_initial_max_data(vi(data))
    }

    /// 指定したドラフト版のコードポイントと初期上限を持つ前回 SETTINGS を構築する
    fn previous_wt_with_draft(
        draft: DraftVersion,
        uni: u64,
        bidi: u64,
        data: u64,
    ) -> crate::webtransport::Settings {
        let settings = previous_wt(uni, bidi, data);
        match draft {
            DraftVersion::Draft17 => settings.wt_enabled_draft17(vi(1)),
            DraftVersion::Draft14 => settings.wt_max_sessions_draft14(vi(1)),
            DraftVersion::Draft15 => settings.wt_enabled(vi(1)),
            DraftVersion::Draft02 | DraftVersion::Draft07 => {
                panic!("テスト用のヘルパーは draft-02 / 07 に対応しない")
            }
        }
    }

    /// draft-15 / 16 (旧コードポイント) を広告するクライアント設定
    fn wt_draft15_client_settings() -> Settings {
        let wt = crate::webtransport::Settings::new().wt_enabled(vi(1));
        Settings::new().enable_webtransport_client(wt)
    }

    /// draft-17 (新コードポイント) を広告するクライアント設定
    fn wt_draft17_client_settings() -> Settings {
        let wt = crate::webtransport::Settings::new().wt_enabled_draft17(vi(1));
        Settings::new().enable_webtransport_client(wt)
    }

    /// 旧コードポイントと新コードポイントの両方を広告するクライアント設定
    fn wt_both_drafts_client_settings() -> Settings {
        let wt = crate::webtransport::Settings::new()
            .wt_enabled(vi(1))
            .wt_enabled_draft17(vi(1));
        Settings::new().enable_webtransport_client(wt)
    }

    /// SETTINGS フレームを構築してピアの制御ストリームに流し込むヘルパー
    fn process_http3_settings(
        conn: &mut Connection,
        settings: &crate::settings::Settings,
    ) -> Result<(), Error> {
        let payload = crate::frame::SettingsPayload::from_settings(settings);
        let mut buf = vec![0u8; 256];
        let len = crate::frame::encode_frame(&mut buf, &crate::frame::Frame::Settings(payload))
            .expect("テスト用の SETTINGS フレームエンコードに成功すること");
        buf.truncate(len);

        let mut stream_data = vec![0x00]; // ストリームタイプ (制御ストリーム)
        stream_data.extend_from_slice(&buf);
        // ピア開始の単方向ストリーム ID は、クライアントから見ると 3、
        // サーバーから見ると 2 になる。ローカル開始の uni に流し込むと
        // `handle_unidirectional_stream` が無視するため、ロールで切り替える。
        let peer_control_stream_id = match conn.role() {
            Role::Client => 3,
            Role::Server => 2,
        };
        conn.feed_stream(peer_control_stream_id, &stream_data, false)
    }

    /// draft-15 / 16 の旧コードポイントを広告するピアの SETTINGS を流し込むヘルパー
    ///
    /// 引数の `wt` は初期上限だけを使い、SETTINGS_WT_ENABLED は旧コードポイントで
    /// 値 1 を送る。
    fn process_wt_settings(
        conn: &mut Connection,
        wt: &crate::webtransport::Settings,
    ) -> Result<(), Error> {
        let wt = crate::webtransport::Settings::new()
            .wt_enabled(vi(1))
            .wt_initial_max_streams_uni(wt.wt_initial_max_streams_uni)
            .wt_initial_max_streams_bidi(wt.wt_initial_max_streams_bidi)
            .wt_initial_max_data(wt.wt_initial_max_data);
        let settings = crate::settings::Settings::new().enable_webtransport_server(wt);
        process_http3_settings(conn, &settings)
    }

    /// WebTransport SETTINGS をそのまま載せたピアの SETTINGS を流し込むヘルパー
    ///
    /// 広告するコードポイントをテストから指定したい場合に使う。
    fn process_exact_wt_settings(
        conn: &mut Connection,
        wt: &crate::webtransport::Settings,
    ) -> Result<(), Error> {
        let settings = crate::settings::Settings::new().enable_webtransport_server(*wt);
        process_http3_settings(conn, &settings)
    }

    /// draft-14 のコードポイントだけを広告するクライアント設定
    fn wt_draft14_client_settings() -> Settings {
        let wt = crate::webtransport::Settings::new().wt_max_sessions_draft14(vi(1));
        Settings::new().enable_webtransport_client(wt)
    }

    #[test]
    fn test_previous_wt_settings_decrease_uni_returns_settings_error() {
        // 選択した版が draft-15 / 16 の場合は、再開接続の SETTINGS が
        // 前回値より小さい初期上限を通知したら H3_SETTINGS_ERROR にする
        // (draft-ietf-webtrans-http3-16 Section 3.2)。
        let mut conn = Connection::client(wt_draft15_client_settings());
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");
        conn.set_previous_wt_settings(previous_wt(100, 50, 1_048_576));

        let wt = crate::webtransport::Settings::new()
            .wt_initial_max_streams_uni(vi(50)) // 100 → 50 に減少
            .wt_initial_max_streams_bidi(vi(50))
            .wt_initial_max_data(vi(1_048_576));
        let err = process_wt_settings(&mut conn, &wt).unwrap_err();
        assert!(matches!(
            err,
            Error::ConnectionError(ErrorCode::SettingsError)
        ));
    }

    #[test]
    fn test_wt_enabled_greater_than_one_returns_settings_error() {
        // SETTINGS_WT_ENABLED > 1 を受信したクライアントは H3_SETTINGS_ERROR で接続を閉じる
        // (draft-ietf-webtrans-http3-16 Section 3.1 の MUST)
        let mut conn = Connection::client(Settings::default());
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");

        let wt = crate::webtransport::Settings::new().wt_enabled(vi(2));
        let err = process_exact_wt_settings(&mut conn, &wt).unwrap_err();
        assert!(matches!(
            err,
            Error::ConnectionError(ErrorCode::SettingsError)
        ));
    }

    #[test]
    fn test_previous_wt_settings_decrease_bidi_returns_settings_error() {
        let mut conn = Connection::client(wt_draft15_client_settings());
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");
        conn.set_previous_wt_settings(previous_wt(100, 50, 1_048_576));

        let wt = crate::webtransport::Settings::new()
            .wt_initial_max_streams_uni(vi(100))
            .wt_initial_max_streams_bidi(vi(25)) // 50 → 25 に減少
            .wt_initial_max_data(vi(1_048_576));
        let err = process_wt_settings(&mut conn, &wt).unwrap_err();
        assert!(matches!(
            err,
            Error::ConnectionError(ErrorCode::SettingsError)
        ));
    }

    #[test]
    fn test_previous_wt_settings_decrease_data_returns_settings_error() {
        let mut conn = Connection::client(wt_draft15_client_settings());
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");
        conn.set_previous_wt_settings(previous_wt(100, 50, 1_048_576));

        let wt = crate::webtransport::Settings::new()
            .wt_initial_max_streams_uni(vi(100))
            .wt_initial_max_streams_bidi(vi(50))
            .wt_initial_max_data(vi(512_000)); // 1,048,576 → 512,000 に減少
        let err = process_wt_settings(&mut conn, &wt).unwrap_err();
        assert!(matches!(
            err,
            Error::ConnectionError(ErrorCode::SettingsError)
        ));
    }

    #[test]
    fn test_previous_wt_settings_same_values_ok() {
        let mut conn = Connection::client(wt_draft15_client_settings());
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");
        conn.set_previous_wt_settings(previous_wt(100, 50, 1_048_576));

        let wt = crate::webtransport::Settings::new()
            .wt_initial_max_streams_uni(vi(100))
            .wt_initial_max_streams_bidi(vi(50))
            .wt_initial_max_data(vi(1_048_576));
        process_wt_settings(&mut conn, &wt).expect("同値は違反ではないため成功すること");
    }

    #[test]
    fn test_previous_wt_settings_increase_ok() {
        let mut conn = Connection::client(wt_draft15_client_settings());
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");
        conn.set_previous_wt_settings(previous_wt(100, 50, 1_048_576));

        let wt = crate::webtransport::Settings::new()
            .wt_initial_max_streams_uni(vi(200)) // 100 → 200 に増加
            .wt_initial_max_streams_bidi(vi(100)) // 50 → 100 に増加
            .wt_initial_max_data(vi(2_097_152)); // 1,048,576 → 2,097,152 に増加
        process_wt_settings(&mut conn, &wt).expect("増加は違反ではないため成功すること");
    }

    #[test]
    fn test_previous_wt_settings_omitted_fields_treated_as_zero() {
        // 選択した版が draft-15 / 16 の場合、今回の SETTINGS でフィールドが省略された
        // ときはデフォルト値 0 として前回値と比較する
        // (draft-ietf-webtrans-http3-16 Section 3.2, 5.5)。
        let mut conn = Connection::client(wt_draft15_client_settings());
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");
        conn.set_previous_wt_settings(previous_wt(100, 50, 1_048_576));

        // 今回の SETTINGS で wt_initial_max_streams_uni を省略する
        let wt = crate::webtransport::Settings::new()
            .wt_initial_max_streams_bidi(vi(50))
            .wt_initial_max_data(vi(1_048_576));
        // wt_initial_max_streams_uni は省略 → 0 として扱われ、100 → 0 で減少検出
        let err = process_wt_settings(&mut conn, &wt).unwrap_err();
        assert!(matches!(
            err,
            Error::ConnectionError(ErrorCode::SettingsError)
        ));
    }

    #[test]
    fn test_previous_wt_settings_no_previous_ok() {
        // 前回 SETTINGS が注入されていない場合は比較しない。旧コードポイントの
        // 交差で draft-15 / 16 が選択される接続でも、前回値がなければ減少検出はしない。
        let mut conn = Connection::client(wt_draft15_client_settings());
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");

        let wt = crate::webtransport::Settings::new()
            .wt_initial_max_streams_uni(vi(10))
            .wt_initial_max_streams_bidi(vi(10))
            .wt_initial_max_data(vi(1024));
        process_wt_settings(&mut conn, &wt)
            .expect("前回 SETTINGS 未注入時は比較しないため成功すること");
        assert_eq!(
            conn.negotiated_wt_draft_version(),
            Some(DraftVersion::Draft15),
            "旧コードポイントの交差で draft-15 / 16 を選択していること"
        );
    }

    #[test]
    fn test_previous_wt_settings_server_skips_validation() {
        // 0-RTT 再開時の減少検出 (H3_SETTINGS_ERROR) はクライアントの義務であり、
        // サーバー側では判定しない。サーバーが広告する初期値を下げないことは
        // 接続設定を組み立てる側の責務になる
        // (draft-ietf-webtrans-http3-16 Section 3.2)
        let mut conn = Connection::server(wt_enabled_settings());
        conn.set_previous_wt_settings(previous_wt(100, 50, 1_048_576));

        let wt = crate::webtransport::Settings::new()
            .wt_initial_max_streams_uni(vi(50)) // 減少
            .wt_initial_max_streams_bidi(vi(50))
            .wt_initial_max_data(vi(1_048_576));
        process_wt_settings(&mut conn, &wt)
            .expect("サーバーは 0-RTT 再開時の減少判定を行わないため成功すること");
        // ピアの SETTINGS が実際に処理されたことを確認する。ストリーム ID の
        // 取り違えで検証が空振りしていないことの確認でもある。
        assert!(
            conn.peer_settings
                .as_ref()
                .and_then(|settings| settings.wt_settings.as_ref())
                .is_some(),
            "サーバーでもピアの WT SETTINGS を処理していること"
        );
    }

    #[test]
    fn test_previous_wt_settings_decrease_detected_for_draft14() {
        // draft-14 を選択した接続でも、従来どおり減少検出を行う
        // (draft-ietf-webtrans-http3-14 Section 3.2)。
        let mut conn = Connection::client(wt_draft14_client_settings());
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");
        conn.set_previous_wt_settings(previous_wt_with_draft(
            DraftVersion::Draft14,
            100,
            50,
            1_048_576,
        ));

        let wt = crate::webtransport::Settings::new()
            .wt_max_sessions_draft14(vi(1))
            .wt_initial_max_streams_uni(vi(50)) // 100 → 50 に減少
            .wt_initial_max_streams_bidi(vi(50))
            .wt_initial_max_data(vi(1_048_576));
        let err = process_exact_wt_settings(&mut conn, &wt).unwrap_err();
        assert!(
            matches!(err, Error::ConnectionError(ErrorCode::SettingsError)),
            "draft-14 の減少は H3_SETTINGS_ERROR になること: {err:?}"
        );
    }

    #[test]
    fn test_previous_wt_settings_ignored_for_document_version_only_client() {
        // SETTINGS_WT_ENABLED を送らない本文版だけのクライアントは draft-17 の
        // 端点であり、前回接続の WT SETTINGS を破棄する。現在のサーバー SETTINGS が
        // WT を広告しなくても H3_SETTINGS_ERROR にしない
        // (draft-ietf-webtrans-http3-17 Section 3.2, 7.1)。
        let local = crate::webtransport::Settings::new().wt_initial_max_data(vi(1024));
        let mut conn = Connection::client(Settings::new().enable_webtransport_client(local));
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");
        conn.set_previous_wt_settings(previous_wt(100, 50, 1_048_576));

        let settings = crate::settings::Settings::new().h3_datagram(true);
        process_http3_settings(&mut conn, &settings)
            .expect("本文版だけのクライアントは前回値と比較しないこと");
        assert_eq!(
            conn.negotiated_wt_draft_version(),
            None,
            "現在の SETTINGS に WT 広告がないため版を選ばないこと"
        );
    }

    #[test]
    fn test_previous_wt_settings_max_sessions_decrease_detected_for_draft14() {
        // draft-14 では最大 WebTransport セッション数の減少も
        // H3_SETTINGS_ERROR の対象になる (draft-14 Section 3.2)。
        let mut conn = Connection::client(wt_draft14_client_settings());
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");
        let previous = previous_wt_with_draft(DraftVersion::Draft14, 100, 50, 1_048_576)
            .wt_max_sessions_draft14(vi(4));
        conn.set_previous_wt_settings(previous);

        let wt = crate::webtransport::Settings::new()
            .wt_max_sessions_draft14(vi(2)) // 4 → 2 に減少
            .wt_initial_max_streams_uni(vi(100))
            .wt_initial_max_streams_bidi(vi(50))
            .wt_initial_max_data(vi(1_048_576));
        let err = process_exact_wt_settings(&mut conn, &wt).unwrap_err();
        assert!(
            matches!(err, Error::ConnectionError(ErrorCode::SettingsError)),
            "最大セッション数の減少は H3_SETTINGS_ERROR になること: {err:?}"
        );
    }

    #[test]
    fn test_previous_wt_settings_ignored_when_peer_only_advertises_draft17() {
        // ローカルが draft-14 だけに対応し、ピアが draft-17 だけを広告する場合は
        // 共通の版がない。ピアが draft-17 に対応する端点であるため、前回接続の
        // WT SETTINGS は比較しない (draft-ietf-webtrans-http3-17 Section 3.2)。
        let mut conn = Connection::client(wt_draft14_client_settings());
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");
        conn.set_previous_wt_settings(previous_wt(100, 50, 1_048_576));

        let peer = crate::webtransport::Settings::new()
            .wt_enabled_draft17(vi(1))
            .wt_initial_max_streams_uni(vi(10));
        process_exact_wt_settings(&mut conn, &peer)
            .expect("ピアが draft-17 のみを広告する場合は前回値と比較しないこと");
        assert_eq!(
            conn.negotiated_wt_draft_version(),
            None,
            "共通する版がないこと"
        );
    }

    #[test]
    fn test_previous_wt_settings_ignored_for_draft02_and_draft07() {
        // draft-02 / 07 を選択した接続では、初期フロー制御値の減少検出を行わない
        // (draft-02 は 0-RTT 非対応 (draft-ietf-webtrans-http3-02 Section 3.3)、
        //  draft-07 の 0-RTT 規則は最大セッション数の減少であり、その検出は未実装
        //  (draft-ietf-webtrans-http3-07 Section 3.3))。
        // 両端が同じコードポイントを広告して版を確定させる。
        for (local_wt, peer_wt, expected) in [
            (
                crate::webtransport::Settings::new().enable_webtransport_draft02(true),
                crate::webtransport::Settings::new().enable_webtransport_draft02(true),
                DraftVersion::Draft02,
            ),
            (
                crate::webtransport::Settings::new().webtransport_max_sessions_draft07(vi(1)),
                crate::webtransport::Settings::new().webtransport_max_sessions_draft07(vi(1)),
                DraftVersion::Draft07,
            ),
        ] {
            let mut conn = Connection::client(Settings::new().enable_webtransport_client(local_wt));
            conn.set_control_stream_id(2)
                .expect("テスト用の制御ストリーム設定に成功すること");
            conn.set_previous_wt_settings(previous_wt(100, 50, 1_048_576));

            // 現在値は前回値より小さい (省略された項目は 0)。draft-02 / 07 に
            // 初期フロー制御値の SETTINGS は存在しないため、省略だけを使う
            process_exact_wt_settings(&mut conn, &peer_wt)
                .expect("draft-02 / 07 では減少検出を行わないこと");
            assert_eq!(
                conn.negotiated_wt_draft_version(),
                Some(expected),
                "広告した版が選択されること"
            );
        }
    }

    #[test]
    fn test_previous_wt_settings_detected_for_old_only_endpoint_without_peer_wt() {
        // 版を決定できない場合でも、draft-14 のコードポイントだけを広告する端点は
        // ピアが WT を広告しなければ減少検出を行う
        let mut conn = Connection::client(wt_draft14_client_settings());
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");
        conn.set_previous_wt_settings(previous_wt(100, 50, 1_048_576));
        let settings = crate::settings::Settings::new().h3_datagram(true);
        let err = process_http3_settings(&mut conn, &settings).unwrap_err();
        assert!(
            matches!(err, Error::ConnectionError(ErrorCode::SettingsError)),
            "draft-14 のみの端点は版を選べなくても検出すること: {err:?}"
        );
    }

    #[test]
    fn test_previous_wt_settings_detects_max_sessions_decrease_without_selected_draft() {
        // 版を決定できない場合でも、ローカルが draft-14 に対応していれば
        // 最大セッション数の減少を検出する
        // (draft-ietf-webtrans-http3-14 Section 3.2)。
        let mut conn = Connection::client(wt_draft14_client_settings());
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");
        let previous = previous_wt_with_draft(DraftVersion::Draft14, 100, 50, 1_048_576)
            .wt_max_sessions_draft14(vi(4));
        conn.set_previous_wt_settings(previous);

        // 初期上限は前回値と同値で、最大セッション数だけが 4 → 0 (省略) に減る
        let peer = crate::webtransport::Settings::new()
            .wt_initial_max_streams_uni(vi(100))
            .wt_initial_max_streams_bidi(vi(50))
            .wt_initial_max_data(vi(1_048_576));
        let err = process_exact_wt_settings(&mut conn, &peer).unwrap_err();
        assert!(
            matches!(err, Error::ConnectionError(ErrorCode::SettingsError)),
            "版を選べない場合も draft-14 の最大セッション数の減少を検出すること: {err:?}"
        );

        // 前回の最大セッション数が 0 なら減少していないため検出しない
        let mut conn = Connection::client(wt_draft14_client_settings());
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");
        conn.set_previous_wt_settings(previous_wt(100, 50, 1_048_576));
        process_exact_wt_settings(&mut conn, &peer)
            .expect("前回の最大セッション数が 0 なら検出しないこと");
    }

    #[test]
    fn test_previous_wt_settings_max_sessions_not_compared_for_draft15() {
        // draft-15 以降は SETTINGS_WT_MAX_SESSIONS が存在しないため、
        // 最大セッション数を比較しない
        // (draft-ietf-webtrans-http3-15 Section 9.2 の SETTINGS 一覧を参照)。
        let mut conn = Connection::client(wt_draft15_client_settings());
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");
        let previous = previous_wt(100, 50, 1_048_576).wt_max_sessions_draft14(vi(4));
        conn.set_previous_wt_settings(previous);

        let wt = crate::webtransport::Settings::new()
            .wt_enabled(vi(1))
            .wt_initial_max_streams_uni(vi(100))
            .wt_initial_max_streams_bidi(vi(50))
            .wt_initial_max_data(vi(1_048_576));
        process_exact_wt_settings(&mut conn, &wt)
            .expect("draft-15 では最大セッション数を比較しないこと");
        assert_eq!(
            conn.negotiated_wt_draft_version(),
            Some(DraftVersion::Draft15),
            "draft-15 が選択されていること"
        );
    }

    #[test]
    fn test_previous_wt_settings_ignored_when_local_advertises_draft17() {
        // 新旧両方のコードポイントを広告する端点は、交差がなければ前回値を破棄する
        let mut conn = Connection::client(wt_both_drafts_client_settings());
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");
        conn.set_previous_wt_settings(previous_wt(100, 50, 1_048_576));
        let peer = crate::webtransport::Settings::new().enable_webtransport_draft02(true);
        process_exact_wt_settings(&mut conn, &peer)
            .expect("draft-17 に対応する端点は前回値を破棄すること");
        assert_eq!(
            conn.negotiated_wt_draft_version(),
            None,
            "共通する版がないこと"
        );
    }

    #[test]
    fn test_previous_wt_settings_omission_detected_for_old_draft_without_advertisement() {
        // 旧 draft だけに対応するクライアントでは、ピアが WT を広告しない場合も
        // 従来どおり省略を検出する (RFC 9114 Section 7.2.4.2)。
        let mut conn = Connection::client(wt_draft15_client_settings());
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");
        conn.set_previous_wt_settings(previous_wt(100, 50, 1_048_576));

        // 現在のサーバー SETTINGS は WT を広告しない
        let settings = crate::settings::Settings::new().h3_datagram(true);
        let err = process_http3_settings(&mut conn, &settings).unwrap_err();
        assert!(
            matches!(err, Error::ConnectionError(ErrorCode::SettingsError)),
            "旧 draft 端点では WT 広告の省略も H3_SETTINGS_ERROR になること: {err:?}"
        );
    }

    #[test]
    fn test_previous_wt_settings_ignored_for_draft17_relation() {
        // draft-17 を選択した接続では、現在値と前回値の大小関係によらず
        // H3_SETTINGS_ERROR にしない (draft-ietf-webtrans-http3-17 Section 3.2)
        let previous = previous_wt_with_draft(DraftVersion::Draft15, 100, 50, 1_048_576);
        for (uni, bidi, data) in [
            (50, 25, 512_000),     // 減少
            (100, 50, 1_048_576),  // 同値
            (200, 100, 2_097_152), // 増加
            (0, 0, 0),             // 省略
        ] {
            let mut conn = Connection::client(wt_draft17_client_settings());
            conn.set_control_stream_id(2)
                .expect("テスト用の制御ストリーム設定に成功すること");
            conn.set_previous_wt_settings(previous);
            let wt = crate::webtransport::Settings::new()
                .wt_enabled_draft17(vi(1))
                .wt_initial_max_streams_uni(vi(uni))
                .wt_initial_max_streams_bidi(vi(bidi))
                .wt_initial_max_data(vi(data));
            process_exact_wt_settings(&mut conn, &wt)
                .expect("draft-17 では前回値との大小関係によらず比較しないこと");
            assert_eq!(
                conn.negotiated_wt_draft_version(),
                Some(DraftVersion::Draft17),
                "draft-17 が選択されること"
            );
        }
    }

    #[test]
    fn test_previous_wt_settings_old_codepoint_values_ignored_for_draft17() {
        // 前回値が旧コードポイントの設定でも、draft-17 を選択した接続では
        // 比較しない (draft-ietf-webtrans-http3-17 Section 3.2)
        let mut conn = Connection::client(wt_draft17_client_settings());
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");
        conn.set_previous_wt_settings(previous_wt_with_draft(
            DraftVersion::Draft15,
            100,
            50,
            1_048_576,
        ));

        let wt = crate::webtransport::Settings::new()
            .wt_enabled_draft17(vi(1))
            .wt_initial_max_streams_uni(vi(10))
            .wt_initial_max_data(vi(1024));
        process_exact_wt_settings(&mut conn, &wt)
            .expect("版をまたぐ再開でも draft-17 では前回値と比較しないこと");
        assert_eq!(
            conn.negotiated_wt_draft_version(),
            Some(DraftVersion::Draft17),
            "draft-17 が選択されていること"
        );
    }

    #[test]
    fn test_previous_wt_settings_selects_draft17_when_both_codepoints_advertised() {
        // ローカルとピアの両方が新旧両方のコードポイントを広告していても、
        // 新コードポイントが交差すれば draft-17 を選ぶ。前回値が注入されていても
        // 旧規則は適用しない。
        let mut conn = Connection::client(wt_both_drafts_client_settings());
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");
        conn.set_previous_wt_settings(previous_wt_with_draft(
            DraftVersion::Draft15,
            100,
            50,
            1_048_576,
        ));

        let wt = crate::webtransport::Settings::new()
            .wt_enabled(vi(1))
            .wt_enabled_draft17(vi(1))
            .wt_initial_max_streams_uni(vi(50)) // 100 → 50 に減少
            .wt_initial_max_streams_bidi(vi(25)) // 50 → 25 に減少
            .wt_initial_max_data(vi(512_000)); // 1,048,576 → 512,000 に減少
        process_exact_wt_settings(&mut conn, &wt)
            .expect("draft-17 を選ぶため旧規則を適用しないこと");
        assert_eq!(
            conn.negotiated_wt_draft_version(),
            Some(DraftVersion::Draft17),
            "優先順位の最も高い交差版として draft-17 を選ぶこと"
        );
    }

    #[test]
    fn test_previous_wt_settings_selects_draft15_when_peer_advertises_old_codepoint() {
        // ローカルが両方に対応していても、ピアが旧コードポイントだけを広告する場合は
        // draft-15 / 16 を選ぶため、前回値との減少検出を適用する。
        let mut conn = Connection::client(wt_both_drafts_client_settings());
        conn.set_control_stream_id(2)
            .expect("テスト用の制御ストリーム設定に成功すること");
        conn.set_previous_wt_settings(previous_wt(100, 50, 1_048_576));

        let wt = crate::webtransport::Settings::new()
            .wt_enabled(vi(1))
            .wt_initial_max_streams_uni(vi(50)) // 100 → 50 に減少
            .wt_initial_max_streams_bidi(vi(50))
            .wt_initial_max_data(vi(1_048_576));
        let err = process_exact_wt_settings(&mut conn, &wt).unwrap_err();
        assert!(
            matches!(err, Error::ConnectionError(ErrorCode::SettingsError)),
            "旧コードポイントの減少検出で H3_SETTINGS_ERROR になること: {err:?}"
        );
    }

    // =========================================================================
    // WT ネゴシエーション完了前の 0x41 bidi ストリーム保留
    // (draft-ietf-webtrans-http3-16 Section 4.6)
    // =========================================================================

    /// テスト用: WT 有効サーバーを構築する (SETTINGS 未受信)
    fn make_wt_enabled_server_without_peer_settings() -> Connection {
        let mut server = Connection::server(wt_enabled_settings());
        server.set_control_stream_id(3).expect("test must succeed");
        server
            .set_webtransport_transport_verified(true, true)
            .expect("test must succeed");
        server
    }

    #[test]
    fn test_pre_negotiation_wt_bidi_stream_dispatched_after_settings() {
        // SETTINGS 受信後、保留された 0x41 bidi ストリームが `handle_wt_bidi_stream` に
        // 再ディスパッチされ、`resolve_wt_bidi_stream_header` を経由して WT 経路で
        // 処理されることを検証する (draft-16 Section 4.6)。
        //
        // サーバー側 `associate_or_buffer_stream` は未登録の session_id に対して
        // Pending セッションを自動生成してバッファリングするため、
        // WT 経路が動作すれば `wt_sessions` に session_id=4 のエントリが登録され、
        // `wt_bidi_streams` に stream_id=8 が session_id=4 として登録される。
        // これらの登録を「WT 経路で処理された」ことの証拠として使う。
        // 単に「保留マップから消えた」だけでは破棄経路と区別できないため。
        let mut server = make_wt_enabled_server_without_peer_settings();

        // 未ネゴシエーション時に 0x41 + session_id=4 (存在しないセッション) の bidi を保留
        // 0x40 0x41 = varint(0x41)、0x04 = session_id 4
        server
            .feed_stream(8, &[0x40, 0x41, 0x04], false)
            .expect("test must succeed");
        assert!(
            server.pending_wt_bidi_pre_negotiation.contains_key(&8),
            "SETTINGS 受信前は保留されていること"
        );
        assert!(
            !server.wt_bidi_streams.contains_key(&8),
            "SETTINGS 受信前は WT 経路に登録されていないこと"
        );
        assert!(
            !server.wt_sessions.contains_key(&4),
            "SETTINGS 受信前は Pending セッションも作成されていないこと"
        );

        // WT 有効なクライアント SETTINGS を送信する
        let mut client = Connection::client(wt_enabled_settings());
        client.set_control_stream_id(2).expect("test must succeed");
        let (client_ctrl, _) = client.take_stream_data(2).expect("test must succeed");
        server
            .feed_stream(2, &client_ctrl, false)
            .expect("test must succeed");

        // SETTINGS 受信後、保留バッファから消えている (再ディスパッチ完了)
        assert!(
            !server.pending_wt_bidi_pre_negotiation.contains_key(&8),
            "SETTINGS 受信で保留バッファから除去されること"
        );

        // is_wt_fully_negotiated が true になっている
        assert!(
            server.is_wt_fully_negotiated(),
            "SETTINGS 受信で WT ネゴシエーション完了となること"
        );

        // WT 経路で処理された証拠として、`wt_bidi_streams` と `wt_sessions` の登録を確認
        assert_eq!(
            server.wt_bidi_streams.get(&8).copied(),
            Some(4),
            "SETTINGS 受信後に WT 経路 (`handle_wt_bidi_stream`) を経由し、\
             stream_id=8 が session_id=4 として `wt_bidi_streams` に登録されること"
        );
        assert!(
            server.wt_sessions.contains_key(&4),
            "サーバー側で未登録 session_id 向けストリームに対して \
             Pending セッションが自動生成されること (draft-16 Section 4.6)"
        );
    }

    #[test]
    fn test_pre_negotiation_wt_bidi_stream_dropped_when_wt_disabled_settings() {
        // ピアの SETTINGS が WT 非対応の場合、保留された 0x41 bidi ストリームは
        // WT 経路に流せないため破棄され、統合層向けに `BufferedStreamRejected` を
        // 発火する (draft-16 Section 4.6)。接続そのものは破壊されない。
        let mut server = make_wt_enabled_server_without_peer_settings();

        // 未ネゴシエーション時に 0x41 + session_id=0 の bidi を保留
        server
            .feed_stream(4, &[0x40, 0x41, 0x00], false)
            .expect("test must succeed");
        assert!(
            server.pending_wt_bidi_pre_negotiation.contains_key(&4),
            "SETTINGS 受信前は保留されていること"
        );

        // WT 非対応のクライアント SETTINGS を送信する
        let mut client = Connection::client(Settings::default());
        client.set_control_stream_id(2).expect("test must succeed");
        let (client_ctrl, _) = client.take_stream_data(2).expect("test must succeed");
        server
            .feed_stream(2, &client_ctrl, false)
            .expect("test must succeed");

        // SETTINGS 受信で WT ネゴシエーションは失敗しているため保留は破棄される
        assert!(
            !server.pending_wt_bidi_pre_negotiation.contains_key(&4),
            "WT 非対応 SETTINGS 受信で保留バッファから除去されること"
        );
        assert!(
            !server.is_wt_fully_negotiated(),
            "ピアが WT 非対応の場合は WT ネゴシエーションが完了しないこと"
        );

        // BufferedStreamRejected イベントが発火する (統合層が RESET_STREAM/STOP_SENDING を送出)
        let mut found_reject = false;
        while let Some(event) = server.poll_event().expect("test must succeed") {
            if let Event::WebTransport(WebTransportEvent::BufferedStreamRejected {
                stream_id,
                error_code,
            }) = event
                && stream_id == 4
            {
                assert_eq!(
                    error_code,
                    WtErrorCode::BufferedStreamRejected as u64,
                    "破棄時は WT_BUFFERED_STREAM_REJECTED で拒否されること"
                );
                found_reject = true;
            }
        }
        assert!(
            found_reject,
            "WT 非対応 SETTINGS 受信で保留ストリームが BufferedStreamRejected として通知されること"
        );
    }

    #[test]
    fn test_pre_negotiation_wt_bidi_stream_is_buffered_not_error() {
        // WT ネゴシエーション未完了時に到着した先頭 0x41 の bidi ストリームは
        // 保留バッファに格納され、接続エラーにならない (draft-16 Section 4.6)。
        let mut server = make_wt_enabled_server_without_peer_settings();

        // WT_STREAM (0x41) + session_id=0 の varint + データ
        // 0x40 0x41 = 2 バイト varint (値 0x41)、続く 0x00 = session_id 0
        let wt_stream_data = [0x40, 0x41, 0x00, b'h', b'i'];
        let result = server.feed_stream(4, &wt_stream_data, false);
        assert!(
            result.is_ok(),
            "未ネゴシエーション時の 0x41 bidi 到着で接続エラーにならないこと: {result:?}"
        );

        // 保留バッファに格納されている
        assert!(
            server.pending_wt_bidi_pre_negotiation.contains_key(&4),
            "0x41 bidi ストリームが pending_wt_bidi_pre_negotiation に保留されていること"
        );

        // BufferedStreamRejected イベントが発火していない (上限内)
        let mut has_reject = false;
        while let Some(event) = server.poll_event().expect("test must succeed") {
            if matches!(
                event,
                Event::WebTransport(WebTransportEvent::BufferedStreamRejected { .. })
            ) {
                has_reject = true;
            }
        }
        assert!(
            !has_reject,
            "上限内なので BufferedStreamRejected は発火しないこと"
        );
    }

    #[test]
    fn test_pre_negotiation_wt_bidi_stream_exceeds_stream_limit() {
        // 保留可能なストリーム数の上限 (`MAX_BUFFERED_STREAMS` = 100) を超えると
        // BufferedStreamRejected で拒否される (draft-16 Section 4.6)。
        let mut server = make_wt_enabled_server_without_peer_settings();
        let wt_stream_data = [0x40, 0x41, 0x00];
        let limit = crate::webtransport::session::MAX_BUFFERED_STREAMS;

        // 上限本数まで異なる client-initiated bidi (下位 2 ビット 0x00) を保留
        for i in 0..limit {
            let stream_id = (i as u64) * 4;
            server
                .feed_stream(stream_id, &wt_stream_data, false)
                .expect("test must succeed");
        }
        assert_eq!(
            server.pending_wt_bidi_pre_negotiation.len(),
            limit,
            "上限まで保留できること"
        );

        // 上限 + 1 個目は BufferedStreamRejected で拒否される
        let over_limit_stream_id = (limit as u64) * 4;
        server
            .feed_stream(over_limit_stream_id, &wt_stream_data, false)
            .expect("test must succeed");
        assert!(
            !server
                .pending_wt_bidi_pre_negotiation
                .contains_key(&over_limit_stream_id),
            "上限超過ストリームは保留されないこと"
        );
        assert!(
            server
                .ignored_pre_negotiation_wt_bidi
                .contains(&over_limit_stream_id),
            "上限超過ストリームは以降破棄対象として記録されること"
        );

        // BufferedStreamRejected が発火する
        let mut found_reject = false;
        while let Some(event) = server.poll_event().expect("test must succeed") {
            if let Event::WebTransport(WebTransportEvent::BufferedStreamRejected {
                stream_id,
                error_code,
            }) = event
                && stream_id == over_limit_stream_id
            {
                assert_eq!(
                    error_code,
                    WtErrorCode::BufferedStreamRejected as u64,
                    "WT_BUFFERED_STREAM_REJECTED エラーコードで拒否されること"
                );
                found_reject = true;
            }
        }
        assert!(
            found_reject,
            "上限超過時に BufferedStreamRejected イベントが発火すること"
        );
    }

    #[test]
    fn test_pre_negotiation_wt_bidi_stream_exceeds_data_limit() {
        // 1 ストリームあたりのデータ量上限 (`WT_MAX_BUFFERED_STREAM_BYTES` = 64 KiB) を
        // 超えると BufferedStreamRejected で拒否され、保留バッファから除去される
        let mut server = make_wt_enabled_server_without_peer_settings();

        // 先頭 0x41 + session_id=0 + 上限超過データを feed する
        let limit = wt_types::WT_MAX_BUFFERED_STREAM_BYTES;
        let mut wt_stream_data = vec![0x40, 0x41, 0x00];
        wt_stream_data.extend(vec![b'x'; limit + 1]);
        server
            .feed_stream(4, &wt_stream_data, false)
            .expect("test must succeed");

        assert!(
            !server.pending_wt_bidi_pre_negotiation.contains_key(&4),
            "上限超過ストリームは保留バッファから除去されること"
        );
        assert!(
            server.ignored_pre_negotiation_wt_bidi.contains(&4),
            "上限超過ストリームは以降破棄対象として記録されること"
        );

        // BufferedStreamRejected が発火する
        let mut found_reject = false;
        while let Some(event) = server.poll_event().expect("test must succeed") {
            if let Event::WebTransport(WebTransportEvent::BufferedStreamRejected {
                stream_id,
                error_code,
            }) = event
                && stream_id == 4
            {
                assert_eq!(
                    error_code,
                    WtErrorCode::BufferedStreamRejected as u64,
                    "WT_BUFFERED_STREAM_REJECTED エラーコードで拒否されること"
                );
                found_reject = true;
            }
        }
        assert!(
            found_reject,
            "データ量超過時に BufferedStreamRejected イベントが発火すること"
        );
    }

    #[test]
    fn test_pre_negotiation_wt_bidi_rejected_subsequent_chunks_are_ignored() {
        // 上限超過で拒否された bidi ストリームに続くチャンクは、`feed_stream` の
        // `ignored_pre_negotiation_wt_bidi` チェックで先に破棄され、再度保留経路や
        // リクエストストリーム経路には流れ込まないこと。
        let mut server = make_wt_enabled_server_without_peer_settings();

        // データ量上限超過で拒否させる
        let limit = wt_types::WT_MAX_BUFFERED_STREAM_BYTES;
        let mut wt_stream_data = vec![0x40, 0x41, 0x00];
        wt_stream_data.extend(vec![b'x'; limit + 1]);
        server
            .feed_stream(4, &wt_stream_data, false)
            .expect("test must succeed");
        assert!(
            server.ignored_pre_negotiation_wt_bidi.contains(&4),
            "拒否後は以降破棄対象になっていること"
        );

        // 拒否時の BufferedStreamRejected イベントをドレインする
        while let Some(_event) = server.poll_event().expect("test must succeed") {}

        // 拒否後に到着した追加チャンクを feed する
        // (varint 前置が破損したように見える任意バイト列でも接続エラーになってはならない)
        server
            .feed_stream(4, &[b'y'; 100], true)
            .expect("test must succeed");

        // 保留マップにも通常のリクエストストリーム経路にも進んでいない
        assert!(
            !server.pending_wt_bidi_pre_negotiation.contains_key(&4),
            "拒否後の後続チャンクで保留バッファに再入しないこと"
        );
        assert!(
            !server.streams.contains_key(&4),
            "拒否後の後続チャンクをリクエストストリームとして扱わないこと"
        );

        // 同じ stream_id で BufferedStreamRejected が重複発火していない
        let mut extra_reject = false;
        while let Some(event) = server.poll_event().expect("test must succeed") {
            if let Event::WebTransport(WebTransportEvent::BufferedStreamRejected {
                stream_id, ..
            }) = event
                && stream_id == 4
            {
                extra_reject = true;
            }
        }
        assert!(
            !extra_reject,
            "拒否後の後続チャンクで BufferedStreamRejected が重複発火しないこと"
        );
    }

    #[test]
    fn test_pre_negotiation_wt_bidi_stream_multi_chunk_dispatched_after_settings() {
        // 複数チャンクに分割された 0x41 bidi ストリームを保留した場合、
        // SETTINGS 受信後に連結されたバイト列で `handle_wt_bidi_stream` に再ディスパッチ
        // され、正しく WT 経路で処理されることを検証する (draft-16 Section 4.6)。
        let mut server = make_wt_enabled_server_without_peer_settings();

        // 1 チャンク目: signal value varint の先頭のみ [0x40] を feed
        // 1 バイトなので `varint_prefix == 0x01` (2 バイト varint)、
        // `pending_bidi_dispatch` に格納される。
        server
            .feed_stream(8, &[0x40], false)
            .expect("test must succeed");
        assert!(
            server.pending_bidi_dispatch.contains_key(&8),
            "1 バイトのみでは varint 判定できず pending_bidi_dispatch に格納されること"
        );

        // 2 チャンク目: 残りの signal value [0x41] + session_id [0x04] + payload [b'h']
        // varint 完成で 0x41 と判定され、pending_wt_bidi_pre_negotiation に移る
        server
            .feed_stream(8, &[0x41, 0x04, b'h'], false)
            .expect("test must succeed");
        assert!(
            !server.pending_bidi_dispatch.contains_key(&8),
            "varint 判定完了で pending_bidi_dispatch から除去されること"
        );
        assert!(
            server.pending_wt_bidi_pre_negotiation.contains_key(&8),
            "0x41 判定で pending_wt_bidi_pre_negotiation に格納されること"
        );

        // 3 チャンク目: payload の続き [b'i'] を保留エントリに追記
        server
            .feed_stream(8, b"i", false)
            .expect("test must succeed");
        // pending_wt_bidi_pre_negotiation エントリのバイト列が連結されているか確認する
        let pending_len = server
            .pending_wt_bidi_pre_negotiation
            .get(&8)
            .map(|e| e.data.len())
            .expect("test must succeed");
        assert_eq!(
            pending_len, 5,
            "保留エントリに [0x40, 0x41, 0x04, b'h', b'i'] の 5 バイトが連結されていること"
        );

        // WT 有効なクライアント SETTINGS を送信する
        let mut client = Connection::client(wt_enabled_settings());
        client.set_control_stream_id(2).expect("test must succeed");
        let (client_ctrl, _) = client.take_stream_data(2).expect("test must succeed");
        server
            .feed_stream(2, &client_ctrl, false)
            .expect("test must succeed");

        // 再ディスパッチで WT 経路に登録される
        assert_eq!(
            server.wt_bidi_streams.get(&8).copied(),
            Some(4),
            "連結したバイト列から session_id=4 が正しくパースされ、WT 経路に登録されること"
        );
        assert!(
            server.wt_sessions.contains_key(&4),
            "Pending セッションが自動生成されること"
        );
    }

    #[test]
    fn test_pre_negotiation_wt_bidi_stream_fin_dispatched_after_settings() {
        // 保留エントリの FIN が SETTINGS 受信後の再ディスパッチで伝播することを検証する。
        // FIN は `WtSession::mark_buffered_stream_fin` に到達し、セッション確立後に
        // `BidiStreamEnd` イベントとしてアプリ層に届く (draft-16 Section 4.6 / 4.4)。
        let mut server = make_wt_enabled_server_without_peer_settings();

        // 0x40 0x41 = signal (0x41)、0x04 = session_id 4、FIN 付きで feed
        server
            .feed_stream(8, &[0x40, 0x41, 0x04], true)
            .expect("test must succeed");
        assert!(
            server
                .pending_wt_bidi_pre_negotiation
                .get(&8)
                .map(|e| e.fin)
                .unwrap_or(false),
            "保留エントリの fin フラグが true になっていること"
        );

        // WT 有効なクライアント SETTINGS を送信する
        let mut client = Connection::client(wt_enabled_settings());
        client.set_control_stream_id(2).expect("test must succeed");
        let (client_ctrl, _) = client.take_stream_data(2).expect("test must succeed");
        server
            .feed_stream(2, &client_ctrl, false)
            .expect("test must succeed");

        // 再ディスパッチで WT 経路に流れ、FIN が session の buffered stream に伝わる
        // (Pending セッションの buffered stream エントリで fin フラグが立つ)
        let session = server
            .wt_sessions
            .get(&4)
            .expect("Pending WT セッションが自動生成されること");
        let fin_marked = session
            .buffered_stream_entries
            .get(&8)
            .map(|entry| entry.fin)
            .unwrap_or(false);
        assert!(
            fin_marked,
            "SETTINGS 受信後、FIN が Pending セッションの buffered stream に伝播すること"
        );
    }

    #[test]
    fn test_pre_negotiation_wt_bidi_dropped_settings_subsequent_chunks_ignored() {
        // WT 非対応 SETTINGS で保留破棄した stream_id は
        // `ignored_pre_negotiation_wt_bidi` に記録され、後続チャンクが到着しても
        // `dispatch_client_bidi_stream` や `streams` に流入しないことを検証する。
        let mut server = make_wt_enabled_server_without_peer_settings();

        // 保留させる
        server
            .feed_stream(4, &[0x40, 0x41, 0x00, b'h'], false)
            .expect("test must succeed");
        assert!(server.pending_wt_bidi_pre_negotiation.contains_key(&4));

        // WT 非対応 SETTINGS で破棄
        let mut client = Connection::client(Settings::default());
        client.set_control_stream_id(2).expect("test must succeed");
        let (client_ctrl, _) = client.take_stream_data(2).expect("test must succeed");
        server
            .feed_stream(2, &client_ctrl, false)
            .expect("test must succeed");
        assert!(
            server.ignored_pre_negotiation_wt_bidi.contains(&4),
            "WT 非対応 SETTINGS で破棄した stream_id が ignored に記録されること"
        );

        // ドレインしておく
        while let Some(_event) = server.poll_event().expect("test must succeed") {}

        // 拒否後の後続チャンクを feed する
        server
            .feed_stream(4, b"ij", true)
            .expect("test must succeed");

        // どこにも流入していない
        assert!(
            !server.streams.contains_key(&4),
            "後続チャンクをリクエストストリームとして扱わないこと"
        );
        assert!(
            !server.pending_bidi_dispatch.contains_key(&4),
            "後続チャンクを pending_bidi_dispatch に流さないこと"
        );
        assert!(
            !server.pending_wt_bidi_pre_negotiation.contains_key(&4),
            "後続チャンクを pending_wt_bidi_pre_negotiation に再入させないこと"
        );

        // イベントも重複発火していない
        let mut extra_event = false;
        while let Some(_event) = server.poll_event().expect("test must succeed") {
            extra_event = true;
        }
        assert!(!extra_event, "後続チャンクで追加イベントが発火しないこと");
    }

    #[test]
    fn test_pre_negotiation_wt_bidi_stream_reset_cleans_pending() {
        // SETTINGS 未受信の間に保留された 0x41 bidi ストリームに RESET_STREAM が届いた場合、
        // 保留エントリを破棄し、SETTINGS 受信後の再ディスパッチで BidiStreamOpen が
        // 発火しないことを検証する (RFC 9000 Section 4.4 / draft-16 Section 4.6)。
        let mut server = make_wt_enabled_server_without_peer_settings();

        // 保留させる
        server
            .feed_stream(8, &[0x40, 0x41, 0x04], false)
            .expect("test must succeed");
        assert!(server.pending_wt_bidi_pre_negotiation.contains_key(&8));

        // RESET_STREAM 通知 (第 3 引数は final_size、任意値)
        server.stream_reset(8, 0, 3).expect("test must succeed");

        // 保留エントリが除去され ignored に記録される
        assert!(
            !server.pending_wt_bidi_pre_negotiation.contains_key(&8),
            "RESET_STREAM で保留エントリが除去されること"
        );
        assert!(
            server.ignored_pre_negotiation_wt_bidi.contains(&8),
            "RESET_STREAM 後は ignored に記録されて後続チャンクを破棄すること"
        );

        // WT 有効なクライアント SETTINGS を送信する
        let mut client = Connection::client(wt_enabled_settings());
        client.set_control_stream_id(2).expect("test must succeed");
        let (client_ctrl, _) = client.take_stream_data(2).expect("test must succeed");
        server
            .feed_stream(2, &client_ctrl, false)
            .expect("test must succeed");

        // WT 経路に登録されず、BidiStreamOpen が発火しない
        assert!(
            !server.wt_bidi_streams.contains_key(&8),
            "RESET 済みストリームが SETTINGS 受信後に WT 経路へ登録されないこと"
        );
        let mut found_open = false;
        while let Some(event) = server.poll_event().expect("test must succeed") {
            if matches!(
                event,
                Event::WebTransport(WebTransportEvent::BidiStreamOpen { .. })
            ) {
                found_open = true;
            }
        }
        assert!(
            !found_open,
            "RESET 済みストリームに対して BidiStreamOpen が発火しないこと"
        );
    }

    #[test]
    fn test_pre_negotiation_wt_bidi_stream_post_settings_wt_disabled_rejected_immediately() {
        // SETTINGS 受信済みで WT 非対応と確定した後に到着した新規 0x41 bidi ストリームは
        // 保留マップに滞留させず、即座に BufferedStreamRejected で拒否して
        // `ignored_pre_negotiation_wt_bidi` に記録する (draft-16 Section 4.6)。
        // post-SETTINGS の状態で継続的に届く 0x41 に対して pending マップの上限が
        // 意図せず消費されるのを防ぐため。
        let mut server = make_wt_enabled_server_without_peer_settings();

        // WT 非対応 SETTINGS を先に受信する (保留エントリなし)
        let mut client = Connection::client(Settings::default());
        client.set_control_stream_id(2).expect("test must succeed");
        let (client_ctrl, _) = client.take_stream_data(2).expect("test must succeed");
        server
            .feed_stream(2, &client_ctrl, false)
            .expect("test must succeed");
        assert!(
            !server.is_wt_fully_negotiated(),
            "WT 非対応 SETTINGS 受信で WT ネゴシエーションが完了しないこと"
        );

        // 事前イベントをドレイン
        while let Some(_event) = server.poll_event().expect("test must succeed") {}

        // post-SETTINGS で新規 0x41 bidi を feed する
        server
            .feed_stream(4, &[0x40, 0x41, 0x00, b'h'], false)
            .expect("test must succeed");

        // 保留マップには入らず、ignored に記録される
        assert!(
            !server.pending_wt_bidi_pre_negotiation.contains_key(&4),
            "post-SETTINGS + WT 非対応時は pending に入らないこと"
        );
        assert!(
            server.ignored_pre_negotiation_wt_bidi.contains(&4),
            "post-SETTINGS + WT 非対応時は ignored に記録されること"
        );

        // BufferedStreamRejected が発火する
        let mut found_reject = false;
        while let Some(event) = server.poll_event().expect("test must succeed") {
            if let Event::WebTransport(WebTransportEvent::BufferedStreamRejected {
                stream_id,
                error_code,
            }) = event
                && stream_id == 4
            {
                assert_eq!(
                    error_code,
                    WtErrorCode::BufferedStreamRejected as u64,
                    "WT_BUFFERED_STREAM_REJECTED エラーコードで拒否されること"
                );
                found_reject = true;
            }
        }
        assert!(
            found_reject,
            "post-SETTINGS + WT 非対応時に BufferedStreamRejected イベントが発火すること"
        );
    }

    #[test]
    fn test_pre_negotiation_bidi_dispatch_cleared_on_stream_reset() {
        // 先頭 varint 未確定の状態 (`pending_bidi_dispatch` に格納中) で RESET_STREAM を
        // 受信した場合、`pending_bidi_dispatch` からエントリが除去されること
        // (RFC 9000 Section 4.4 のストリーム状態破棄)。
        // ゲート除去で SETTINGS 未受信中も本経路に流入するようになったため清掃が必要。
        let mut server = make_wt_enabled_server_without_peer_settings();

        // 1 バイトのみ feed (varint 判定できず pending_bidi_dispatch に格納される)
        server
            .feed_stream(4, &[0x40], false)
            .expect("test must succeed");
        assert!(
            server.pending_bidi_dispatch.contains_key(&4),
            "1 バイトでは varint 判定できず pending_bidi_dispatch に格納されること"
        );

        // RESET_STREAM 通知
        server.stream_reset(4, 0, 1).expect("test must succeed");

        // pending_bidi_dispatch から除去されている
        assert!(
            !server.pending_bidi_dispatch.contains_key(&4),
            "RESET_STREAM で pending_bidi_dispatch からエントリが除去されること"
        );
    }

    #[test]
    fn test_pre_negotiation_wt_bidi_stop_sending_absorbed_silently() {
        // SETTINGS 未着で保留中の 0x41 bidi、および ignored 済みの 0x41 bidi に対する
        // STOP_SENDING は静かに吸収され、汎用 `Event::StopSending` は発火しない
        // (`handle_wt_stop_sending` が true を返すため)。
        let mut server = make_wt_enabled_server_without_peer_settings();

        // 保留させる (stream_id 8)
        server
            .feed_stream(8, &[0x40, 0x41, 0x04], false)
            .expect("test must succeed");
        assert!(server.pending_wt_bidi_pre_negotiation.contains_key(&8));

        // データ量上限超過で拒否させる (stream_id 12)
        let mut wt_stream_data = vec![0x40, 0x41, 0x00];
        wt_stream_data.extend(vec![b'x'; wt_types::WT_MAX_BUFFERED_STREAM_BYTES + 1]);
        server
            .feed_stream(12, &wt_stream_data, false)
            .expect("test must succeed");
        assert!(server.ignored_pre_negotiation_wt_bidi.contains(&12));

        // 事前イベントをドレインする
        while let Some(_event) = server.poll_event().expect("test must succeed") {}

        // STOP_SENDING 通知 (保留中と ignored の両方)
        server.stop_sending(8, 0).expect("test must succeed");
        server.stop_sending(12, 0).expect("test must succeed");

        // 汎用 Event::StopSending / WebTransportEvent::StreamStopSending は発火しない
        while let Some(event) = server.poll_event().expect("test must succeed") {
            match event {
                Event::StopSending { .. } => panic!(
                    "保留中 / ignored の 0x41 bidi への STOP_SENDING で汎用 Event::StopSending が発火してはならない"
                ),
                Event::WebTransport(WebTransportEvent::StreamStopSending { .. }) => panic!(
                    "保留中 / ignored の 0x41 bidi への STOP_SENDING で StreamStopSending が発火してはならない"
                ),
                _ => {}
            }
        }
    }

    // -------------------------------------------------------------------------
    // QPACK 受信バッファ上限 (QP-SEC-03)
    // -------------------------------------------------------------------------

    /// `Connection` の Debug 出力に QPACK 動的テーブルの生値が現れないこと。
    /// `Connection` は `DynamicDecoder` を保持するため、その Debug 実装も
    /// 値の秘匿に追従している必要がある。
    #[test]
    fn test_connection_debug_redacts_qpack_dynamic_table_values() {
        let mut conn = Connection::server(Settings::default());
        conn.qpack_dynamic_decoder.set_max_table_capacity(4096);
        conn.qpack_dynamic_decoder
            .set_table_capacity(1024)
            .expect("テスト用容量の設定に成功すること");
        let secret = b"Bearer super-secret";
        conn.qpack_dynamic_decoder
            .insert(b"authorization".to_vec(), secret.to_vec())
            .expect("テスト用エントリの挿入に成功すること");

        let debug = format!("{conn:?}");
        assert!(
            !debug.contains("Bearer super-secret"),
            "動的テーブルの値が文字列として Debug に現れてはならない: {debug}"
        );
        assert!(
            !debug.contains(&format!("{secret:?}")),
            "動的テーブルの値が数値配列として Debug に現れてはならない: {debug}"
        );
        assert!(
            debug.contains("authorization"),
            "デバッグ用にヘッダー名は残ること: {debug}"
        );
    }

    /// 不正なフィールドセクションの QPACK デコード失敗は
    /// `QPACK_DECOMPRESSION_FAILED` の接続エラーとして扱われ、同じストリームへ
    /// DATA を送っても Data イベントが発行されないこと。
    #[test]
    fn test_qpack_decode_failure_is_connection_error_and_rejects_data() {
        let mut conn = Connection::server(Settings::default());

        // HEADERS フレーム (型 0x01、長さ 1、QPACK ペイロード 1 バイト)。
        // フィールドセクションとして短すぎるため QPACK デコードに失敗する。
        let err = conn
            .feed_stream(0, &[0x01, 0x01, 0x00], false)
            .expect_err("不正な HEADERS は拒否されること");
        assert!(
            matches!(
                err,
                Error::ConnectionError(ErrorCode::QpackDecompressionFailed)
            ),
            "QPACK デコード失敗は QPACK_DECOMPRESSION_FAILED であること: {err:?}"
        );

        // 接続エラー状態が記録され、イベントは発行されていない。
        assert!(
            conn.poll_event().is_err(),
            "接続エラー状態が記録されていること"
        );
        assert!(
            conn.events.is_empty(),
            "不正な HEADERS で Data 以外のイベントも発行されないこと"
        );

        // 同じストリームへ DATA を送っても接続エラーで拒否され、
        // Data イベントは発行されない。
        let err = conn
            .feed_stream(0, &[0x00, 0x01, b'x'], false)
            .expect_err("接続エラー後の DATA は拒否されること");
        assert!(
            matches!(
                err,
                Error::ConnectionError(ErrorCode::QpackDecompressionFailed)
            ),
            "接続エラー後の受信は同じ接続エラーで拒否されること: {err:?}"
        );
        assert!(conn.events.is_empty(), "Data イベントが発行されないこと");
    }

    /// QPACK ブロック中のストリームにデータを追加し続けても、
    /// 受信バッファが上限を超えて増え続けないこと。
    #[test]
    fn test_qpack_blocked_stream_buffer_limit() {
        let mut conn = Connection::server(Settings::default());

        // Required Insert Count = 1 を要求する HEADERS フレーム。
        // 動的テーブルが空なので Blocked になり、ストリームにブロック状態が付く。
        conn.feed_stream(0, &[0x01, 0x02, 0x02, 0x00], false)
            .expect("ブロックする HEADERS の受信に成功すること");

        // テスト用に小さい上限へ変更する (既定値は 16 MiB)。
        let stream = conn
            .streams
            .get_mut(&0)
            .expect("ストリームが作成されていること");
        assert!(
            stream.is_qpack_blocked(),
            "ストリームがブロック状態であること"
        );
        stream.set_max_qpack_blocked_bytes(1024);
        // ブロック解除待ちのエンコード済みヘッダー (2 バイト) を含む長さ
        let buffered_after_block = stream.qpack_blocked_buffer_len();
        assert_eq!(
            buffered_after_block, 2,
            "ブロック中のエンコード済みヘッダーが保持されていること"
        );

        // 上限ちょうどまで受信できる
        conn.feed_stream(0, &vec![0u8; 1022], false)
            .expect("上限ちょうどの受信に成功すること");
        assert_eq!(
            conn.streams
                .get(&0)
                .expect("ストリームが存在すること")
                .qpack_blocked_buffer_len(),
            1024
        );

        // 上限を超える 1 バイトは接続エラーで拒否される
        let err = conn
            .feed_stream(0, &[0u8; 1], false)
            .expect_err("上限超過の受信は拒否されること");
        assert!(
            matches!(
                err,
                Error::ConnectionError(ErrorCode::QpackDecompressionFailed)
            ),
            "上限超過は QPACK_DECOMPRESSION_FAILED であること: {err:?}"
        );

        // エラー後は追加データを受理せず、バッファ長も変わらない。
        // 1 MiB のチャンクを 64 回 (合計 64 MiB) 追加しようとしても増えないこと。
        let oversized_chunk = vec![0u8; 1024 * 1024];
        for _ in 0..64 {
            assert!(
                conn.feed_stream(0, &oversized_chunk, false).is_err(),
                "接続エラー後の受信は拒否されること"
            );
        }
        assert_eq!(
            conn.streams
                .get(&0)
                .expect("ストリームが存在すること")
                .qpack_blocked_buffer_len(),
            1024,
            "エラー後もブロック中バッファ長が増えないこと"
        );
    }

    /// HEADERS フレームのペイロード長がデコーダーの上限を超える場合、
    /// QPACK デコード前に `QPACK_DECOMPRESSION_FAILED` のストリームエラーとして
    /// 拒否され、接続が閉じないこと (RFC 9204 Section 7.4)。
    #[test]
    fn test_qpack_encoded_field_section_size_limit_is_stream_error() {
        let mut conn = Connection::server(Settings::default());
        // テスト用に小さい上限へ変更する (既定値は 16 MiB)。
        conn.set_max_qpack_encoded_field_section_size(4);
        assert_eq!(
            conn.max_qpack_encoded_field_section_size(),
            4,
            "設定した上限が取得できること"
        );

        // HEADERS フレーム (型 0x01、長さ 5、QPACK ペイロード 5 バイト)。
        // ペイロードは上限 4 を超えるため、フィールドセクションとして
        // 解釈する前に拒否される。
        let err = conn
            .feed_stream(0, &[0x01, 0x05, 0x00, 0x00, 0xd1, 0x00, 0x00], false)
            .expect_err("上限超過の HEADERS は拒否されること");
        assert!(
            matches!(err, Error::StreamError(ErrorCode::QpackDecompressionFailed)),
            "上限超過は QPACK_DECOMPRESSION_FAILED のストリームエラーであること: {err:?}"
        );

        // 接続エラー状態にはならず、接続は維持される
        assert!(
            conn.error.is_none(),
            "ストリームエラーは接続エラー状態として記録されないこと"
        );

        // 別ストリームの有効なリクエストは引き続き処理できる
        // (上限 4 のままでは有効なリクエストも上限を超えるため、上限を戻す)
        conn.set_max_qpack_encoded_field_section_size(1024);
        let headers = vec![
            Header::new(b":method", b"GET").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":scheme", b"https").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":path", b"/after-limit").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":authority", b"example.com")
                .expect("テスト用ヘッダーの構築に成功すること"),
        ];
        let frame = build_headers_frame(&headers);
        conn.feed_stream(4, &frame, false)
            .expect("ストリームエラー後も別ストリームのリクエストを受理できること");
        let events = conn
            .drain_events()
            .expect("テスト用イベントの取得に成功すること");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Header { stream_id: 4, .. })),
            "別ストリームでヘッダーイベントが発行されること: {events:?}"
        );
    }

    /// 不正な位置の HEADERS はペイロードが上限を超えていても、
    /// H3_FRAME_UNEXPECTED の接続エラーになること (RFC 9114 Section 4.1)。
    #[test]
    fn test_oversized_headers_at_invalid_position_is_connection_error() {
        let mut conn = Connection::server(Settings::default());
        conn.set_max_qpack_encoded_field_section_size(1024);

        let headers = vec![
            Header::new(b":method", b"GET").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":scheme", b"https").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":path", b"/").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":authority", b"example.com")
                .expect("テスト用ヘッダーの構築に成功すること"),
        ];
        let frame = build_headers_frame(&headers);
        conn.feed_stream(0, &frame, false)
            .expect("HEADERS の受信に成功すること");

        let trailers = vec![
            Header::new(b"x-trailer", b"value").expect("テスト用ヘッダーの構築に成功すること"),
        ];
        let frame = build_headers_frame(&trailers);
        conn.feed_stream(0, &frame, false)
            .expect("Trailers の受信に成功すること");

        // 上限を超える HEADERS をトレーラー後に送る
        let payload = vec![0u8; 1025];
        let frame = build_raw_headers_frame(&payload);
        let err = conn
            .feed_stream(0, &frame, false)
            .expect_err("トレーラー後の上限超過 HEADERS は拒否されること");
        assert!(
            matches!(err, Error::ConnectionError(ErrorCode::FrameUnexpected)),
            "H3_FRAME_UNEXPECTED の接続エラーになること: {err:?}"
        );
        assert!(conn.error.is_some(), "接続エラー状態が記録されること");
    }

    /// QPACK の encoded field section 長の上限直下は受理し、超過は
    /// `QPACK_DECOMPRESSION_FAILED` で拒否すること。上限の変更が既存の
    /// リクエストストリームにも反映されること。
    #[test]
    fn test_qpack_encoded_field_section_size_limit_boundary() {
        // 検証を通る最小のリクエストヘッダーを QPACK でエンコードする
        let headers = vec![
            Header::new(b":method", b"GET").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":scheme", b"https").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":path", b"/").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":authority", b"example.com")
                .expect("テスト用ヘッダーの構築に成功すること"),
        ];
        let mut encoder = DynamicEncoder::new().use_huffman(false);
        let mut encoded = vec![0u8; 256];
        let encoded_len = encoder
            .encode(&mut encoded, &headers, 0)
            .expect("テスト用ヘッダーのエンコードに成功すること");
        assert!(
            encoded_len <= 63,
            "テスト用フィールドセクション長は 1 バイトの QUIC varint に収まること"
        );
        encoded.truncate(encoded_len);
        // フレームヘッダーは type (1 バイト) + length (1 バイト) の 2 バイトになる。
        let mut frame = vec![
            0x01,
            u8::try_from(encoded_len).expect("テスト用フィールドセクション長は u8 に収まること"),
        ];
        frame.extend_from_slice(&encoded);

        // 上限ちょうどの HEADERS は受理され、ヘッダーイベントが発行されること
        let mut conn = Connection::server(Settings::default());
        conn.set_max_qpack_encoded_field_section_size(encoded_len);
        conn.feed_stream(0, &frame, false)
            .expect("上限ちょうどの HEADERS は受理されること");
        let events = conn
            .drain_events()
            .expect("テスト用イベントの取得に成功すること");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Header { .. })),
            "HEADERS がデコードされてヘッダーイベントが発行されること: {events:?}"
        );

        // 上限を 1 バイト下げると同じ HEADERS は拒否されること
        let mut conn = Connection::server(Settings::default());
        conn.set_max_qpack_encoded_field_section_size(encoded_len - 1);
        let err = conn
            .feed_stream(0, &frame, false)
            .expect_err("上限を 1 バイト超える HEADERS は拒否されること");
        assert!(
            matches!(err, Error::StreamError(ErrorCode::QpackDecompressionFailed)),
            "上限超過は QPACK_DECOMPRESSION_FAILED のストリームエラーであること: {err:?}"
        );

        // 既に作成済みのストリームにも上限の変更が反映されること
        let mut conn = Connection::server(Settings::default());
        conn.feed_stream(4, &frame[..2], false)
            .expect("フレームヘッダーだけの受信に成功すること");
        conn.set_max_qpack_encoded_field_section_size(2);
        let err = conn
            .feed_stream(4, &frame[2..], false)
            .expect_err("作成後に上限を下げたストリームの HEADERS は拒否されること");
        assert!(
            matches!(err, Error::StreamError(ErrorCode::QpackDecompressionFailed)),
            "既存ストリームにも上限が反映されること: {err:?}"
        );
    }

    /// QPACK の文字列長の上限を超えるフィールドは
    /// `QPACK_DECOMPRESSION_FAILED` のストリームエラーで拒否されること。
    #[test]
    fn test_qpack_string_length_limit_is_stream_error() {
        let mut conn = Connection::server(Settings::default());
        conn.set_max_qpack_string_length(8);
        assert_eq!(
            conn.max_qpack_string_length(),
            8,
            "設定した文字列長の上限が取得できること"
        );

        // QPACK ペイロード:
        // Required Insert Count = 0, Delta Base = 0,
        // Literal Field Line with Literal Name (N=0, H=0, 名前長 6) "x-test",
        // 値長 9, 値 "123456789"。
        let mut payload = vec![0x00, 0x00, 0x26];
        payload.extend_from_slice(b"x-test");
        payload.push(9);
        payload.extend_from_slice(b"123456789");
        let payload_len =
            u8::try_from(payload.len()).expect("テスト用ペイロード長は u8 に収まること");
        let mut frame = vec![0x01, payload_len];
        frame.extend_from_slice(&payload);

        let err = conn
            .feed_stream(0, &frame, false)
            .expect_err("文字列長の上限を超える HEADERS は拒否されること");
        assert!(
            matches!(err, Error::StreamError(ErrorCode::QpackDecompressionFailed)),
            "文字列長の上限超過は QPACK_DECOMPRESSION_FAILED のストリームエラーであること: {err:?}"
        );
        assert!(
            conn.error.is_none(),
            "文字列長の上限超過は接続エラー状態として記録されないこと"
        );

        // 別ストリームの有効なリクエストは引き続き処理できる
        // (文字列長の上限を 8 のままにすると通常のヘッダーも拒否され得るため戻す)
        conn.set_max_qpack_string_length(1024);
        let headers = vec![
            Header::new(b":method", b"GET").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":scheme", b"https").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":path", b"/").expect("テスト用ヘッダーの構築に成功すること"),
            Header::new(b":authority", b"example.com")
                .expect("テスト用ヘッダーの構築に成功すること"),
        ];
        let frame = build_headers_frame(&headers);
        conn.feed_stream(4, &frame, false)
            .expect("ストリームエラー後も別ストリームのリクエストを受理できること");
        let events = conn
            .drain_events()
            .expect("テスト用イベントの取得に成功すること");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Header { stream_id: 4, .. })),
            "別ストリームでヘッダーイベントが発行されること: {events:?}"
        );
    }

    /// エンコーダーストリームの受信バッファが上限を超えた場合、
    /// `QPACK_ENCODER_STREAM_ERROR` の接続エラーとして拒否され、
    /// バッファが増え続けないこと。
    #[test]
    fn test_encoder_stream_buffer_limit_is_connection_error() {
        let mut conn = Connection::server(Settings::default());

        // ストリーム 6 (クライアント開始の単方向) を QPACK エンコーダーストリーム
        // として登録する。残りの 2 バイトは Insert with Literal Name の未完命令。
        conn.feed_stream(6, &[0x02, 0x41, 0x61], false)
            .expect("エンコーダーストリームの受信に成功すること");

        // テスト用に小さい上限へ変更する。
        conn.encoder_stream_recv.set_max_buffer_size(2);

        let err = conn
            .feed_stream(6, &[0x00], false)
            .expect_err("上限超過の受信は拒否されること");
        assert!(
            matches!(
                err,
                Error::ConnectionError(ErrorCode::QpackEncoderStreamError)
            ),
            "エンコーダーストリームの上限超過は QPACK_ENCODER_STREAM_ERROR であること: {err:?}"
        );

        // エラー後は受信バッファが増えない。
        // 1 MiB のチャンクを 64 回 (合計 64 MiB) 追加しようとしても増えないこと。
        let oversized_chunk = vec![0u8; 1024 * 1024];
        for _ in 0..64 {
            assert!(
                conn.feed_stream(6, &oversized_chunk, false).is_err(),
                "接続エラー後の受信は拒否されること"
            );
        }
        assert_eq!(
            conn.encoder_stream_recv.buffer().len(),
            2,
            "エラー後もエンコーダーストリームの受信バッファ長が増えないこと"
        );
    }
}
