//! QPACK 静的テーブル (RFC 9204 Appendix A)
//!
//! 99 エントリの静的テーブルを提供する。エントリはすべて
//! `Header::from_static` で組み立てるため、RFC 違反のリテラルがあれば
//! コンパイル時 (`const` 評価) に検出される。

use super::header::Header;

/// 静的テーブル (99 エントリ, RFC 9204 Appendix A)
pub static STATIC_TABLE: &[Header] = &[
    // 0
    Header::from_static(b":authority", b""),
    // 1
    Header::from_static(b":path", b"/"),
    // 2
    Header::from_static(b"age", b"0"),
    // 3
    Header::from_static(b"content-disposition", b""),
    // 4
    Header::from_static(b"content-length", b"0"),
    // 5
    Header::from_static(b"cookie", b""),
    // 6
    Header::from_static(b"date", b""),
    // 7
    Header::from_static(b"etag", b""),
    // 8
    Header::from_static(b"if-modified-since", b""),
    // 9
    Header::from_static(b"if-none-match", b""),
    // 10
    Header::from_static(b"last-modified", b""),
    // 11
    Header::from_static(b"link", b""),
    // 12
    Header::from_static(b"location", b""),
    // 13
    Header::from_static(b"referer", b""),
    // 14
    Header::from_static(b"set-cookie", b""),
    // 15
    Header::from_static(b":method", b"CONNECT"),
    // 16
    Header::from_static(b":method", b"DELETE"),
    // 17
    Header::from_static(b":method", b"GET"),
    // 18
    Header::from_static(b":method", b"HEAD"),
    // 19
    Header::from_static(b":method", b"OPTIONS"),
    // 20
    Header::from_static(b":method", b"POST"),
    // 21
    Header::from_static(b":method", b"PUT"),
    // 22
    Header::from_static(b":scheme", b"http"),
    // 23
    Header::from_static(b":scheme", b"https"),
    // 24
    Header::from_static(b":status", b"103"),
    // 25
    Header::from_static(b":status", b"200"),
    // 26
    Header::from_static(b":status", b"304"),
    // 27
    Header::from_static(b":status", b"404"),
    // 28
    Header::from_static(b":status", b"503"),
    // 29
    Header::from_static(b"accept", b"*/*"),
    // 30
    Header::from_static(b"accept", b"application/dns-message"),
    // 31
    Header::from_static(b"accept-encoding", b"gzip, deflate, br"),
    // 32
    Header::from_static(b"accept-ranges", b"bytes"),
    // 33
    Header::from_static(b"access-control-allow-headers", b"cache-control"),
    // 34
    Header::from_static(b"access-control-allow-headers", b"content-type"),
    // 35
    Header::from_static(b"access-control-allow-origin", b"*"),
    // 36
    Header::from_static(b"cache-control", b"max-age=0"),
    // 37
    Header::from_static(b"cache-control", b"max-age=2592000"),
    // 38
    Header::from_static(b"cache-control", b"max-age=604800"),
    // 39
    Header::from_static(b"cache-control", b"no-cache"),
    // 40
    Header::from_static(b"cache-control", b"no-store"),
    // 41
    Header::from_static(b"cache-control", b"public, max-age=31536000"),
    // 42
    Header::from_static(b"content-encoding", b"br"),
    // 43
    Header::from_static(b"content-encoding", b"gzip"),
    // 44
    Header::from_static(b"content-type", b"application/dns-message"),
    // 45
    Header::from_static(b"content-type", b"application/javascript"),
    // 46
    Header::from_static(b"content-type", b"application/json"),
    // 47
    Header::from_static(b"content-type", b"application/x-www-form-urlencoded"),
    // 48
    Header::from_static(b"content-type", b"image/gif"),
    // 49
    Header::from_static(b"content-type", b"image/jpeg"),
    // 50
    Header::from_static(b"content-type", b"image/png"),
    // 51
    Header::from_static(b"content-type", b"text/css"),
    // 52
    Header::from_static(b"content-type", b"text/html; charset=utf-8"),
    // 53
    Header::from_static(b"content-type", b"text/plain"),
    // 54
    Header::from_static(b"content-type", b"text/plain;charset=utf-8"),
    // 55
    Header::from_static(b"range", b"bytes=0-"),
    // 56
    Header::from_static(b"strict-transport-security", b"max-age=31536000"),
    // 57
    Header::from_static(
        b"strict-transport-security",
        b"max-age=31536000; includesubdomains",
    ),
    // 58
    Header::from_static(
        b"strict-transport-security",
        b"max-age=31536000; includesubdomains; preload",
    ),
    // 59
    Header::from_static(b"vary", b"accept-encoding"),
    // 60
    Header::from_static(b"vary", b"origin"),
    // 61
    Header::from_static(b"x-content-type-options", b"nosniff"),
    // 62
    Header::from_static(b"x-xss-protection", b"1; mode=block"),
    // 63
    Header::from_static(b":status", b"100"),
    // 64
    Header::from_static(b":status", b"204"),
    // 65
    Header::from_static(b":status", b"206"),
    // 66
    Header::from_static(b":status", b"302"),
    // 67
    Header::from_static(b":status", b"400"),
    // 68
    Header::from_static(b":status", b"403"),
    // 69
    Header::from_static(b":status", b"421"),
    // 70
    Header::from_static(b":status", b"425"),
    // 71
    Header::from_static(b":status", b"500"),
    // 72
    Header::from_static(b"accept-language", b""),
    // 73
    Header::from_static(b"access-control-allow-credentials", b"FALSE"),
    // 74
    Header::from_static(b"access-control-allow-credentials", b"TRUE"),
    // 75
    Header::from_static(b"access-control-allow-headers", b"*"),
    // 76
    Header::from_static(b"access-control-allow-methods", b"get"),
    // 77
    Header::from_static(b"access-control-allow-methods", b"get, post, options"),
    // 78
    Header::from_static(b"access-control-allow-methods", b"options"),
    // 79
    Header::from_static(b"access-control-expose-headers", b"content-length"),
    // 80
    Header::from_static(b"access-control-request-headers", b"content-type"),
    // 81
    Header::from_static(b"access-control-request-method", b"get"),
    // 82
    Header::from_static(b"access-control-request-method", b"post"),
    // 83
    Header::from_static(b"alt-svc", b"clear"),
    // 84
    Header::from_static(b"authorization", b""),
    // 85
    Header::from_static(
        b"content-security-policy",
        b"script-src 'none'; object-src 'none'; base-uri 'none'",
    ),
    // 86
    Header::from_static(b"early-data", b"1"),
    // 87
    Header::from_static(b"expect-ct", b""),
    // 88
    Header::from_static(b"forwarded", b""),
    // 89
    Header::from_static(b"if-range", b""),
    // 90
    Header::from_static(b"origin", b""),
    // 91
    Header::from_static(b"purpose", b"prefetch"),
    // 92
    Header::from_static(b"server", b""),
    // 93
    Header::from_static(b"timing-allow-origin", b"*"),
    // 94
    Header::from_static(b"upgrade-insecure-requests", b"1"),
    // 95
    Header::from_static(b"user-agent", b""),
    // 96
    Header::from_static(b"x-forwarded-for", b""),
    // 97
    Header::from_static(b"x-frame-options", b"deny"),
    // 98
    Header::from_static(b"x-frame-options", b"sameorigin"),
];

/// 静的テーブルのエントリ数
pub const STATIC_TABLE_LEN: usize = 99;

/// インデックスから静的テーブルエントリを取得する
#[inline]
pub fn get_static_entry(index: usize) -> Option<&'static Header> {
    STATIC_TABLE.get(index)
}

/// `u64` のインデックスから静的テーブルエントリを取得する
///
/// 32 bit 環境では `u64` を `usize` へ変換すると巨大なインデックスが
/// 切り詰められ、別のエントリとして受理される。範囲検査を `u64` のまま行い、
/// `usize` に収まる場合だけ変換する。
#[inline]
pub(crate) fn get_static_entry_u64(index: u64) -> Option<&'static Header> {
    let index = usize::try_from(index).ok()?;
    get_static_entry(index)
}

/// 名前の辞書順に並べた静的テーブルのインデックス
///
/// `find_static_entry` の二分探索に使う。同じ名前のエントリは元のインデックス
/// 昇順に並ぶため、名前のみ一致の「最初のインデックス」を先頭要素から取得できる。
static STATIC_TABLE_BY_NAME: [u16; STATIC_TABLE_LEN] = build_static_table_by_name();

/// 静的名前の辞書順比較
///
/// 名前が同じ場合は元のインデックス昇順になるよう `a < b` を返す。
const fn static_name_less(a: u16, b: u16) -> bool {
    let a_name = STATIC_TABLE[a as usize].name();
    let b_name = STATIC_TABLE[b as usize].name();

    let mut i = 0;
    while i < a_name.len() && i < b_name.len() {
        if a_name[i] != b_name[i] {
            return a_name[i] < b_name[i];
        }
        i += 1;
    }
    if a_name.len() != b_name.len() {
        return a_name.len() < b_name.len();
    }
    a < b
}

/// コンパイル時に `STATIC_TABLE_BY_NAME` を構築する
///
/// 要素数が 99 と小さいため、単純な挿入ソートで十分である。
const fn build_static_table_by_name() -> [u16; STATIC_TABLE_LEN] {
    let mut indices = [0u16; STATIC_TABLE_LEN];
    let mut i = 0;
    while i < STATIC_TABLE_LEN {
        indices[i] = i as u16;
        i += 1;
    }

    i = 1;
    while i < STATIC_TABLE_LEN {
        let current = indices[i];
        let mut j = i;
        while j > 0 && static_name_less(current, indices[j - 1]) {
            indices[j] = indices[j - 1];
            j -= 1;
        }
        indices[j] = current;
        i += 1;
    }
    indices
}

/// 名前と値のペアで静的テーブルを検索する
///
/// 完全一致のインデックスと、名前のみ一致した最初のインデックスを返す。
/// 完全一致した場合は、従来実装と同じく両方にそのインデックスを返す。
/// 名前の辞書順インデックスを二分探索し、同じ名前のエントリだけを走査するため、
/// 比較回数は O(log 99 + 同名エントリ数) である。
pub fn find_static_entry(name: &[u8], value: &[u8]) -> (Option<usize>, Option<usize>) {
    // 名前が一致するエントリ範囲の先頭 (lower bound) を求める
    let mut low = 0usize;
    let mut high = STATIC_TABLE_LEN;
    while low < high {
        let mid = low + (high - low) / 2;
        let entry = &STATIC_TABLE[STATIC_TABLE_BY_NAME[mid] as usize];
        if entry.name() < name {
            low = mid + 1;
        } else {
            high = mid;
        }
    }

    let mut name_match = None;
    let mut i = low;
    while i < STATIC_TABLE_LEN {
        let index = STATIC_TABLE_BY_NAME[i] as usize;
        let entry = &STATIC_TABLE[index];
        if entry.name() != name {
            break;
        }
        if entry.value() == value {
            // 従来実装と同じく、完全一致の場合は両方にそのインデックスを返す
            return (Some(index), Some(index));
        }
        // 同じ名前のエントリは元のインデックス昇順に並ぶため、最初の一致が
        // 従来実装と同じ「名前のみ一致の最初のインデックス」になる
        if name_match.is_none() {
            name_match = Some(index);
        }
        i += 1;
    }

    (None, name_match)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_static_table_len() {
        assert_eq!(STATIC_TABLE.len(), STATIC_TABLE_LEN);
        assert_eq!(STATIC_TABLE_LEN, 99);
    }

    #[test]
    fn test_get_static_entry() {
        let entry = get_static_entry(0).expect("test must succeed");
        assert_eq!(entry.name(), b":authority");
        assert_eq!(entry.value(), b"");

        let entry = get_static_entry(17).expect("test must succeed");
        assert_eq!(entry.name(), b":method");
        assert_eq!(entry.value(), b"GET");

        let entry = get_static_entry(25).expect("test must succeed");
        assert_eq!(entry.name(), b":status");
        assert_eq!(entry.value(), b"200");

        let entry = get_static_entry(98).expect("test must succeed");
        assert_eq!(entry.name(), b"x-frame-options");
        assert_eq!(entry.value(), b"sameorigin");

        assert!(get_static_entry(99).is_none());
    }

    #[test]
    fn test_find_static_entry_exact_match() {
        let (exact, name_only) = find_static_entry(b":method", b"GET");
        assert_eq!(exact, Some(17));
        assert_eq!(name_only, Some(17));

        let (exact, name_only) = find_static_entry(b":status", b"200");
        assert_eq!(exact, Some(25));
        assert_eq!(name_only, Some(25));
    }

    #[test]
    fn test_find_static_entry_name_only() {
        let (exact, name_only) = find_static_entry(b":method", b"PATCH");
        assert_eq!(exact, None);
        assert_eq!(name_only, Some(15)); // First :method entry

        let (exact, name_only) = find_static_entry(b":status", b"201");
        assert_eq!(exact, None);
        assert_eq!(name_only, Some(24)); // First :status entry
    }

    #[test]
    fn test_find_static_entry_not_found() {
        let (exact, name_only) = find_static_entry(b"x-custom-header", b"value");
        assert_eq!(exact, None);
        assert_eq!(name_only, None);
    }

    /// 改善前の線形探索 (テスト専用の参照実装)
    fn find_static_entry_linear_reference(
        name: &[u8],
        value: &[u8],
    ) -> (Option<usize>, Option<usize>) {
        let mut name_match = None;

        for (index, entry) in STATIC_TABLE.iter().enumerate() {
            if entry.name() == name {
                if entry.value() == value {
                    return (Some(index), Some(index));
                }
                if name_match.is_none() {
                    name_match = Some(index);
                }
            }
        }

        (None, name_match)
    }

    /// 二分探索による検索が従来の線形探索と常に一致すること
    ///
    /// 全エントリの名前と、静的テーブルに現れるすべての値 (および未知の値) の
    /// 組み合わせを網羅し、完全一致・名前のみ一致・不一致の 3 経路を比較する。
    #[test]
    fn test_find_static_entry_matches_linear_reference() {
        let mut values: Vec<&[u8]> = STATIC_TABLE.iter().map(|entry| entry.value()).collect();
        values.push(b"");
        values.push(b"x-unknown-value");

        for entry in STATIC_TABLE.iter() {
            for value in &values {
                assert_eq!(
                    find_static_entry(entry.name(), value),
                    find_static_entry_linear_reference(entry.name(), value),
                    "name={:?} value={:?} の検索結果が参照実装と一致すること",
                    entry.name(),
                    value
                );
            }
        }

        // 静的テーブルに存在しない名前は、値によらず不一致になること
        for name in [b"x-custom-header".as_slice(), b":protocol", b""] {
            for value in &values {
                assert_eq!(
                    find_static_entry(name, value),
                    find_static_entry_linear_reference(name, value),
                    "name={name:?} value={value:?} の検索結果が参照実装と一致すること"
                );
            }
        }
    }

    /// 名前インデックスが辞書順に並び、同名は元のインデックス昇順であること
    #[test]
    fn test_static_table_name_index_is_sorted() {
        for i in 1..STATIC_TABLE_LEN {
            let previous_index = STATIC_TABLE_BY_NAME[i - 1] as usize;
            let current_index = STATIC_TABLE_BY_NAME[i] as usize;
            let previous = &STATIC_TABLE[previous_index];
            let current = &STATIC_TABLE[current_index];

            assert!(
                previous.name() <= current.name(),
                "index {i}: {:?} は {:?} より大きくならないこと",
                previous.name(),
                current.name()
            );
            if previous.name() == current.name() {
                assert!(
                    previous_index < current_index,
                    "同名エントリは元のインデックス昇順を保つこと"
                );
            }
        }
    }
}
