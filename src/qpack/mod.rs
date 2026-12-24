//! QPACK ヘッダー圧縮 (RFC 9204)
//!
//! HTTP/3 で使用される QPACK ヘッダー圧縮のエンコード/デコード機能を提供。
//!
//! ## 機能
//!
//! - 静的テーブル (99 エントリ) を使用したヘッダー圧縮
//! - 動的テーブルを使用したヘッダー圧縮
//! - ハフマン符号化による文字列圧縮
//! - エンコーダー/デコーダーストリームの処理
//!
//! ## 使用例
//!
//! ```rust
//! use shiguredo_http3::qpack::{Encoder, Decoder, Header};
//!
//! // エンコード
//! let mut encoder = Encoder::new();
//! let headers = vec![
//!     Header::new(b":method", b"GET").expect("infallible: implementation bug if this panics"),
//!     Header::new(b":path", b"/").expect("infallible: implementation bug if this panics"),
//! ];
//! let mut buf = vec![0u8; 128];
//! let len = encoder.encode(&mut buf, &headers, 0).expect("infallible: implementation bug if this panics");
//!
//! // デコード
//! let decoder = Decoder::new();
//! let decoded = decoder.decode(&buf[..len]).expect("infallible: implementation bug if this panics");
//! assert_eq!(decoded[0].name(), b":method");
//! ```

mod decoder;
pub mod decoder_stream;
pub mod dynamic_table;
mod encoder;
pub mod encoder_stream;
mod header;
pub mod huffman;
pub mod integer;
pub mod table;
pub(crate) mod wire;

/// QPACK エンコーダーストリームの未完命令を保持するバッファの上限 (バイト)
///
/// エンコーダーストリームの命令は unframed であり、文字列長を宣言してから
/// 本体を送る (RFC 9204 Section 4.3)。遠隔ピアが巨大な文字列長を宣言して
/// 本体を送らない場合、デコーダーの受信バッファが増え続けるため上限を設ける
/// (RFC 9204 Section 7.4)。上限を超えた場合は
/// [`QpackError::DecodeFailed`](crate::error::QpackError::DecodeFailed) で拒否する。
pub const DEFAULT_MAX_ENCODER_STREAM_BUFFER_SIZE: usize = 16 * 1024 * 1024;

/// QPACK のブロック中ストリームが保持する受信データの上限 (バイト)
///
/// RFC 9204 Section 2.2.1 はブロック中のデータをフロー制御ウィンドウに残すことを
/// 推奨するが、実装が無制限に保持するとメモリ枯渇につながる。接続層はブロック中の
/// ストリームの受信バッファがこの値を超えたら接続エラー
/// (`QPACK_DECOMPRESSION_FAILED`) で拒否する。これはメモリを守るための実装独自の
/// リソース上限であり、RFC 9204 Section 7.4 の実装上限 (リクエストストリームでは
/// ストリームエラー) の対象ではない。
pub const DEFAULT_MAX_QPACK_BLOCKED_STREAM_BYTES: usize = 16 * 1024 * 1024;

/// エンコード済みフィールドセクション長の既定上限 (バイト)
///
/// RFC 9204 Section 7.4 は整数値・整数エンコード長・文字列長の上限を実装に求めて
/// いる。本実装はそれに加えて encoded field section 全体の長さにも実装独自の上限を
/// 設ける。デコーダーは復号を始める前に `data.len()` を検査し、上限を超えた場合は
/// [`QpackError::EncodedFieldSectionTooLarge`](crate::error::QpackError::EncodedFieldSectionTooLarge)
/// で拒否する。リクエストストリームでは `QPACK_DECOMPRESSION_FAILED` のストリーム
/// エラーとして扱う (RFC 9204 Section 7.4)。制御ストリームでは接続エラーとして
/// 拒否する。
/// Huffman 復号後の展開は最大でも約 1.6 倍のため、この上限で復号に使うメモリの
/// 上限も抑えられる。
pub const DEFAULT_MAX_ENCODED_FIELD_SECTION_SIZE: usize = 16 * 1024 * 1024;

/// QPACK 文字列長の既定上限 (バイト)
///
/// RFC 9204 Section 7.4 は、実装が文字列長の上限を設けることを求めている。
/// デコーダーは宣言された長さと Huffman 復号後の上界
/// (`(8 * length) / 5 + 1`) を復号・確保の前に検査し、上限を超えた場合は
/// [`QpackError::StringTooLong`](crate::error::QpackError::StringTooLong) で拒否する。
/// 位置が有効な HEADERS / Trailers では `QPACK_DECOMPRESSION_FAILED` のストリーム
/// エラーとして扱う (RFC 9204 Section 7.4)。
pub const DEFAULT_MAX_QPACK_STRING_LENGTH: usize = 16 * 1024 * 1024;

pub use decoder::{DecodeOutput, Decoder, DynamicDecoder};
pub use decoder_stream::{DecoderInstruction, DecoderStream, DecoderStreamReceiver};
pub use dynamic_table::{DynamicEntry, DynamicTable};
pub use encoder::{DynamicEncoder, Encoder, estimate_encoded_size};
pub use encoder_stream::{EncoderInstruction, EncoderStream, EncoderStreamReceiver};
pub(crate) use header::is_sensitive_header_name;
pub use header::{Header, HeaderError};
pub use table::{STATIC_TABLE, STATIC_TABLE_LEN, find_static_entry, get_static_entry};
